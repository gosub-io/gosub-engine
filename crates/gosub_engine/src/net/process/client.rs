//! The broker's side of the network process: spawn it, talk to it, notice when
//! it dies.

use crate::net::dns_fallback::{DnsFallbackAnswer, DnsFallbackPrompt};
use crate::net::emitter::NetObserver;
use crate::net::fetcher::FetcherSettings;
use crate::net::process::declared::{self, Declared};
use crate::net::process::protocol::{
    cut_string, rebuild_headers, CookieScope, FetchOutcome, FromNet, HeaderList, NetEventWire, NetFetch, PinAnswer,
    RequestContext, RequestTag, ToNet, MAX_EVENT_STRING, MAX_REPLY_HEADERS, MAX_REPLY_HEADER_BYTES, MAX_REPLY_URL,
};
use crate::net::protocols::known_hosts::RequestPins;
use crate::net::ssrf::AddressSpace;
use crate::net::types::NetError;
use gosub_ipc::{Endpoint, EndpointTx};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// One request for the network process, as the broker hands it over.
#[derive(Debug)]
pub struct Outbound {
    pub url: String,
    pub method: String,
    pub headers: HeaderList,
    pub body: Option<Vec<u8>>,
    /// The most private address space the request may reach: its document's
    /// (see `net::ssrf`); `Loopback` refuses nothing.
    pub reach: AddressSpace,
    /// Whether its lookups go through the DNS cache; see `NetFetch::dns_cache`.
    pub dns_cache: crate::zone::DnsCache,
    /// Deliver the body through a ring as it arrives, where the link can carry one.
    pub streaming: bool,
    /// Whose cookies to attach, resolved by the network process against the
    /// cookie vault. `None` when the broker attached the header itself.
    pub cookies: Option<CookieScope>,
    /// How much of the response body to preview, in bytes; `None` for none.
    pub body_preview: Option<usize>,
    /// Who is asking: origin, referrer and mixed-content handling.
    pub context: RequestContext,
    /// No deadline for the whole body; see `NetFetch::no_total_body_timeout`.
    pub no_total_body_timeout: bool,
    /// The certificate pin an engine protocol checks against; see `NetFetch::pin`.
    pub pin: Option<String>,
    /// Where the pin of each other server the request is redirected to is looked up, when
    /// the network process asks ([`FromNet::AskPin`]); `None` refuses every ask.
    pub pins: Option<Arc<RequestPins>>,
    /// The client certificate the request presents; see `NetFetch::identity`.
    pub identity: Option<crate::net::process::protocol::IdentityWire>,
    /// The zone the request is made in; see `NetFetch::zone`.
    pub zone: Option<String>,
    /// The page that started the navigation; see `NetFetch::from`.
    pub from: Option<String>,
    /// The request's cache mode; see `NetFetch::cache_mode`.
    pub cache_mode: Option<crate::net::process::protocol::CacheModeWire>,
    /// The most body the requester takes; see `NetFetch::max_bytes`.
    pub max_bytes: Option<usize>,
    /// The engine's id of the request; see `NetFetch::req_id`.
    pub req_id: Option<gosub_sonar::types::RequestId>,
}

impl Outbound {
    /// A plain GET with no body and no special handling.
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
            reach: AddressSpace::Loopback,
            dns_cache: crate::zone::DnsCache::Shared,
            streaming: false,
            cookies: None,
            body_preview: None,
            context: RequestContext::default(),
            no_total_body_timeout: false,
            pin: None,
            pins: None,
            identity: None,
            zone: None,
            from: None,
            cache_mode: None,
            max_bytes: None,
            req_id: None,
        }
    }
}

/// The broker's observer of one request in the network process. Events the
/// child reports pass through to `inner` - the engine's emitter for the
/// request - and whether a terminal one has passed is remembered, so the
/// request can be ended here when the child never ends it: cancelled before
/// anything went out, a child that died, a reply with no `Finished` behind it.
/// The embedder's request log hangs on a request that never ends.
pub struct ReportedRequest {
    inner: Arc<dyn NetObserver + Send + Sync>,
    url: String,
    started: std::time::Instant,
    /// [`OPEN`], [`ATTEMPT_ENDED`], [`REPLIED`] or [`CLOSED`]. Whether the
    /// reply is in is part of the same value, so the reader's terminal event
    /// and the reply cannot each act on a stale view of the other.
    state: AtomicU8,
    /// Longest body preview accepted from the child, in bytes.
    preview_cap: usize,
    /// Non-terminal events other than progress passed on so far; see
    /// [`MAX_EVENTS_PER_REQUEST`].
    events: std::sync::atomic::AtomicUsize,
    /// When progress was last passed on; see [`PROGRESS_INTERVAL`].
    last_progress: Mutex<Option<std::time::Instant>>,
    /// Whether the progress event that completes the body has been passed on.
    completed: AtomicBool,
    /// Where the child said the request was redirected, kept apart from the
    /// event budget: a vault ticket's hops are checked against these, and a
    /// flood of other events must not push a real redirect out.
    redirects: Mutex<Vec<String>>,
}

/// The request is under way: nothing has ended it yet.
const OPEN: u8 = 0;
/// The child ended an attempt before the reply came. The network stack
/// retries a connect failure or a `503` as a new attempt under the same
/// request, announced by `Retrying`, so this end is final only once the reply
/// arrives without one.
const ATTEMPT_ENDED: u8 = 1;
/// The reply is in and nothing has ended the request yet: a streamed body is
/// still arriving. No attempt follows a reply, so the child's terminal event
/// from here closes the request.
const REPLIED: u8 = 2;
/// Over for good: ended after the reply, or by the broker. Nothing reopens it.
const CLOSED: u8 = 3;

/// Redirects kept per request for the vault's check: well past any chain a
/// ticket's claims can cover.
const MAX_REPORTED_REDIRECTS: usize = 128;

/// Non-terminal events a request may report, progress aside. A redirect hop
/// costs a handful (resolved, connected, sent, redirected) and there are at
/// most twenty; past this the child is flooding, and the rest is dropped.
const MAX_EVENTS_PER_REQUEST: usize = 256;

/// Progress is passed on at most this often per request: a progress bar needs
/// no more, and a child sending it for every byte would otherwise fill the
/// embedder's control bus.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);

/// After a streamed body ends, how long the child's own terminal event has to
/// arrive over the link before the broker ends the request itself.
const STREAM_END_GRACE: Duration = Duration::from_secs(2);

impl ReportedRequest {
    fn new(inner: Arc<dyn NetObserver + Send + Sync>, url: String, preview_cap: usize) -> Self {
        Self {
            inner,
            url,
            started: std::time::Instant::now(),
            state: AtomicU8::new(OPEN),
            preview_cap,
            events: std::sync::atomic::AtomicUsize::new(0),
            last_progress: Mutex::new(None),
            completed: AtomicBool::new(false),
            redirects: Mutex::new(Vec::new()),
        }
    }

    /// The redirects the child reported for the request so far.
    fn redirects(&self) -> Vec<String> {
        self.redirects.lock().clone()
    }

    /// Whether the request has had an end reported, for now: an attempt the
    /// child ended can still be followed by a retry until the reply is in.
    pub fn is_done(&self) -> bool {
        matches!(self.state.load(Ordering::Relaxed), ATTEMPT_ENDED | CLOSED)
    }

    /// Whether the request is over for good, and its observer can be let go.
    fn is_closed(&self) -> bool {
        self.state.load(Ordering::Relaxed) == CLOSED
    }

    /// Claim the end for the broker; `true` when nothing had ended the
    /// request, so the broker reports the end. Either way the request is then
    /// closed, so a retry the child announces afterwards cannot reopen it.
    fn claim_end(&self) -> bool {
        matches!(self.state.swap(CLOSED, Ordering::Relaxed), OPEN | REPLIED)
    }

    /// Move to the state `next` gives for the current one, in one step;
    /// `false` when it gives none and nothing changed.
    fn transition(&self, next: impl Fn(u8) -> Option<u8>) -> bool {
        let mut current = self.state.load(Ordering::Relaxed);
        loop {
            let Some(to) = next(current) else {
                return false;
            };
            match self
                .state
                .compare_exchange_weak(current, to, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// An event the child reported. A terminal one claims the end first, so
    /// a cancel racing it on another thread finds the request already ended.
    ///
    /// Everything here came from the child, so it is held to what a real
    /// request produces: progress at most every [`PROGRESS_INTERVAL`] (and the
    /// completing one once), at most [`MAX_EVENTS_PER_REQUEST`] others, and a
    /// terminal event that cannot be read still ends the request, as failed.
    ///
    /// A `Retrying` after the child ended an attempt reopens the request, the
    /// way the in-process emitter takes the next attempt's events, unless the
    /// broker has ended it meanwhile. It is admitted first: each reopening
    /// costs the budget, so a child cannot end a request without limit.
    fn on_wire(&self, event: NetEventWire) {
        if let NetEventWire::Redirected { to, .. } = &event {
            let mut redirects = self.redirects.lock();
            if !self.is_done() && redirects.len() < MAX_REPORTED_REDIRECTS {
                redirects.push(to.clone());
            }
        }
        let terminal = event.is_terminal();
        if terminal {
            let ended = self.transition(|state| match state {
                OPEN => Some(ATTEMPT_ENDED),
                REPLIED => Some(CLOSED),
                _ => None,
            });
            if !ended {
                return;
            }
        } else if matches!(event, NetEventWire::Retrying { .. }) {
            if self.is_closed() || !self.admit(&event) {
                return;
            }
            match self
                .state
                .compare_exchange(ATTEMPT_ENDED, OPEN, Ordering::Relaxed, Ordering::Relaxed)
            {
                // The next attempt reads its body from the start again.
                Ok(_) => self.completed.store(false, Ordering::Relaxed),
                Err(CLOSED) => return,
                Err(_) => {}
            }
        } else if self.is_done() || !self.admit(&event) {
            return;
        }
        match event.into_net(self.preview_cap) {
            Some(event) => self.inner.on_event(event),
            // The end was claimed above; nothing else will report it.
            None if terminal => self.emit_failed("the network process reported an end the broker could not read"),
            None => {}
        }
    }

    /// Whether a non-terminal event is within the request's budget.
    fn admit(&self, event: &NetEventWire) -> bool {
        let NetEventWire::Progress {
            received_bytes,
            expected_length,
            ..
        } = event
        else {
            return self.events.fetch_add(1, Ordering::Relaxed) < MAX_EVENTS_PER_REQUEST;
        };
        if *expected_length == Some(*received_bytes) {
            return !self.completed.swap(true, Ordering::Relaxed);
        }
        let mut last = self.last_progress.lock();
        let now = std::time::Instant::now();
        if last.is_some_and(|at| now.duration_since(at) < PROGRESS_INTERVAL) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// The streamed body is over, however it ended. The child's terminal event
    /// follows it over the link; if it has not come within `grace`, the
    /// request ends here - a child that never sends one would otherwise leave
    /// it open in the embedder's log for good.
    fn body_ended(&self, end: BodyEnd, grace: Duration) {
        std::thread::sleep(grace);
        if self.is_done() {
            return;
        }
        match end {
            BodyEnd::Complete(received_bytes) => {
                if !self.claim_end() {
                    return;
                }
                let Ok(url) = url::Url::parse(&self.url) else {
                    return;
                };
                self.inner.on_event(crate::net::events::NetEvent::Finished {
                    received_bytes,
                    elapsed: self.started.elapsed(),
                    url,
                });
            }
            BodyEnd::Failed(message) => self.fail(&message),
            BodyEnd::Abandoned => self.cancel(),
        }
    }

    /// The reply is in: end the request here if the child did not. A
    /// streamed head is not the end - the body is still arriving, and the
    /// child's `Finished` follows it over the link.
    fn finish(&self, outcome: &FetchOutcome) {
        // No attempt follows the reply, so an attempt the child ended is the
        // request's end.
        self.transition(|state| match state {
            OPEN => Some(REPLIED),
            ATTEMPT_ENDED => Some(CLOSED),
            _ => None,
        });
        let Ok(url) = url::Url::parse(&self.url) else {
            return;
        };
        match outcome {
            FetchOutcome::Streaming { .. } => {}
            FetchOutcome::Ok { body, .. } => {
                if self.claim_end() {
                    self.inner.on_event(crate::net::events::NetEvent::Finished {
                        received_bytes: body.len() as u64,
                        elapsed: self.started.elapsed(),
                        url,
                    });
                }
            }
            FetchOutcome::Error(message)
            | FetchOutcome::Failed { message, .. }
            | FetchOutcome::CertificateChanged { message, .. }
            | FetchOutcome::IdentityAsked { message, .. } => self.fail(message),
            FetchOutcome::TooLarge { max } => self.fail(&NetError::BodyTooLarge { max: *max }.to_string()),
        }
    }

    /// End the request as failed, unless it has ended.
    fn fail(&self, message: &str) {
        if !self.claim_end() {
            return;
        }
        self.emit_failed(message);
    }

    /// Report the failure; the caller has claimed the end.
    fn emit_failed(&self, message: &str) {
        let Ok(url) = url::Url::parse(&self.url) else {
            return;
        };
        self.inner.on_event(crate::net::events::NetEvent::Failed {
            url,
            error: anyhow::Error::new(crate::engine::LoadError::Other {
                message: message.to_string(),
            }),
        });
    }

    /// End the request as cancelled, unless it has ended.
    fn cancel(&self) {
        if !self.claim_end() {
            return;
        }
        let Ok(url) = url::Url::parse(&self.url) else {
            return;
        };
        self.inner.on_event(crate::net::events::NetEvent::Cancelled {
            url,
            reason: "cancelled by the broker",
        });
    }
}

type Reported = Arc<Mutex<HashMap<RequestTag, Arc<ReportedRequest>>>>;

/// How a streamed body ended, as the broker saw it.
enum BodyEnd {
    Complete(u64),
    Failed(String),
    /// Nothing read the body to its end.
    Abandoned,
}

/// Ends a request whose `fetch` was dropped before its reply, as a cancel
/// would: the embedder sees it end, nothing waits for its reply, and the child
/// is told to stop working on it.
struct Registration {
    tag: RequestTag,
    request: Option<Arc<ReportedRequest>>,
    reported: Reported,
    pending: Pending,
    tx: Arc<Mutex<EndpointTx>>,
    /// Cleared once the reply is in, after which `fetch` decides itself.
    armed: bool,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.pending.lock().remove(&self.tag);
        self.reported.lock().remove(&self.tag);
        if let Some(request) = &self.request {
            request.cancel();
        }
        // Best-effort, like `send_cancel`: the pipe write may block, so it
        // goes to a blocking thread, and with no runtime left to run one the
        // child is about to lose its link anyway.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let (tx, tag) = (Arc::clone(&self.tx), self.tag);
            runtime.spawn_blocking(move || {
                let _ = tx.lock().send(&ToNet::Cancel(tag));
            });
        }
    }
}

/// A streamed request still open when its reply arrived: what ends it once
/// the body has, if the child does not (see [`ReportedRequest::body_ended`]).
pub struct StreamEnd {
    request: Arc<ReportedRequest>,
    reported: Reported,
    tag: RequestTag,
}

impl StreamEnd {
    fn ended(self, end: BodyEnd) {
        self.request.body_ended(end, STREAM_END_GRACE);
        self.reported.lock().remove(&self.tag);
    }
}

impl std::fmt::Debug for StreamEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamEnd")
            .field("tag", &self.tag)
            .finish_non_exhaustive()
    }
}

/// The ring's descriptor, where one can exist; nothing where it cannot.
#[cfg(target_os = "linux")]
type RingFd = std::os::fd::OwnedFd;
#[cfg(not(target_os = "linux"))]
type RingFd = std::convert::Infallible;

/// A reply as the broker sees it: the wire outcome plus, for a streamed body,
/// the ring fd that followed it on the link.
#[derive(Debug)]
pub struct NetReply {
    pub outcome: FetchOutcome,
    pub ring: Option<RingFd>,
    /// For a streamed reply whose request is still open: ends it once the body
    /// has, should the child not.
    pub stream_end: Option<StreamEnd>,
    /// Where the network process reported the request was redirected, in
    /// order: what a vault ticket's hops are checked against. `None` when the
    /// child never answered (cancelled, timed out, gone): its redirect events
    /// may still be on their way then, so the list proves nothing either way.
    pub redirects: Option<Vec<String>>,
}

impl NetReply {
    fn error(msg: impl Into<String>) -> Self {
        Self {
            outcome: FetchOutcome::Error(msg.into()),
            ring: None,
            stream_end: None,
            redirects: None,
        }
    }
}

#[cfg(target_os = "linux")]
fn recv_ring(rx: &mut gosub_ipc::EndpointRx) -> std::io::Result<RingFd> {
    rx.recv_fd()
}

/// The body behind a [`FromNet::SharedReply`]: its sealed memfd, read out whole.
#[cfg(target_os = "linux")]
fn recv_shared_body(rx: &mut gosub_ipc::EndpointRx, len: u64) -> std::io::Result<Vec<u8>> {
    let fd = rx.recv_fd()?;
    let len = usize::try_from(len).map_err(|_| std::io::Error::other("shared body length out of range"))?;
    gosub_ipc::shm::read_sealed_blob(fd, len)
}

#[cfg(not(target_os = "linux"))]
fn recv_shared_body(_rx: &mut gosub_ipc::EndpointRx, _len: u64) -> std::io::Result<Vec<u8>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no fd passing on this platform",
    ))
}

#[cfg(not(target_os = "linux"))]
fn recv_ring(_rx: &mut gosub_ipc::EndpointRx) -> std::io::Result<RingFd> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no fd passing on this platform",
    ))
}

/// The argv role name the broker re-execs itself with.
pub const NET_ROLE: &str = "net";

/// The network process's end of a line to the cookie vault (Linux); an opaque
/// channel elsewhere, never created.
pub struct VaultLine(pub gosub_ipc::channel::Channel);

/// How long a caller waits for a reply before giving up on the network process.
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);

/// How many requests may be in flight in the network process at once. Callers
/// past this bound wait for a slot rather than being refused: subresource
/// bursts are the normal case, and backpressure degrades better than errors.
const MAX_INFLIGHT: usize = 16;

/// How long to wait for the child to identify itself. Short: it answers before
/// doing any work, so anything slower means it is not a network process at all.
const READY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long shutdown waits for the child to finish in-flight work and exit on
/// its own before killing it. A little longer than the child's own drain grace,
/// so a well-behaved child is never killed mid-drain.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// A network process that died is respawned at most this often.
const RESPAWN_COOLDOWN: Duration = Duration::from_secs(5);

/// How a respawned network process's vault line reaches the vault: the
/// vault's end of a fresh channel, whose other end the new process inherited.
pub type Relink = Box<dyn Fn(gosub_ipc::channel::Channel) + Send + Sync>;

/// Requests waiting for a reply, by tag.
type Pending = Arc<Mutex<HashMap<RequestTag, tokio::sync::oneshot::Sender<NetReply>>>>;

/// The pins each request in flight may ask about, by tag.
type Askers = Arc<Mutex<HashMap<RequestTag, Arc<RequestPins>>>>;

/// Takes a request's pins out of [`Askers`] however its wait ends.
struct Asking {
    askers: Askers,
    tag: RequestTag,
}

impl Drop for Asking {
    fn drop(&mut self) {
        self.askers.lock().remove(&self.tag);
    }
}

/// A running network process and the link to it. One that dies is respawned
/// on the next use (see [`NetProcess::ensure_alive`]); what was in flight on
/// it fails.
pub struct NetProcess {
    /// The broker's observer of each request that asked for one, by tag;
    /// kept until the request's last event, which for a streamed body comes
    /// after its reply.
    reported: Reported,
    tx: Arc<Mutex<EndpointTx>>,
    pending: Pending,
    askers: Askers,
    next_tag: AtomicU64,
    child: Mutex<Option<gosub_sandbox::spawn::Child>>,
    /// Bounds concurrent requests (see [`MAX_INFLIGHT`]).
    inflight: Arc<tokio::sync::Semaphore>,
    /// The child holds a direct line to the cookie vault: requests may carry a
    /// cookie scope instead of a header. A respawned one is given a line too.
    vault_linked: bool,
    /// Who is waiting for an audit report, if anyone.
    audit_waiter: AuditWaiter,
    /// The mirrors pages declared for their items, which a navigation from such a page may
    /// end on.
    declared: Arc<Declared>,
    /// Cleared by the reader thread of the current link when it ends.
    alive: Mutex<Arc<AtomicBool>>,
    /// Serializes respawns and remembers the last attempt.
    respawn: Mutex<Option<std::time::Instant>>,
    /// Set by `shutdown`: no respawn after the engine let go.
    closed: AtomicBool,
    /// How a respawned process's vault line is handed to the vault.
    relink: Mutex<Option<Relink>>,
    /// What the fetchers are built from; a respawned process gets the same, with the DNS
    /// configuration it was last sent.
    settings: Mutex<FetcherSettings>,
    /// Where the process's DNS fallback questions go.
    dns_fallback: DnsFallback,
}

/// The engine's DNS fallback prompt, and the bus its question goes out on; `None` answers
/// every question no.
type DnsFallback = Option<(Arc<DnsFallbackPrompt>, crate::engine::types::EventChannel)>;

/// How many of the network process's DNS fallback questions may be out at once. Its resolver
/// asks one at a time, and takes back the one it no longer waits for before it asks again
/// ([`FromNet::DnsFallbackWithdrawn`]); past the cap a question goes unanswered.
const MOST_DNS_FALLBACK_QUESTIONS: usize = 4;

/// The network process's questions out, by its id.
type LinkQuestions = Arc<Mutex<std::collections::HashSet<u64>>>;

/// Where the answer to one of the network process's questions goes: back over the link that
/// asked it, while that process lives and still waits for it.
struct LinkReply {
    id: u64,
    tx: Arc<Mutex<EndpointTx>>,
    /// The asking process's reader is still running; a respawned process has another.
    alive: Arc<AtomicBool>,
    open: LinkQuestions,
}

impl crate::net::dns_fallback::Reply for LinkReply {
    fn wanted(&self) -> bool {
        self.alive.load(Ordering::Acquire) && self.open.lock().contains(&self.id)
    }

    /// Sent before this returns: a request made after it reaches the process after the answer.
    fn answer(self: Box<Self>, answer: DnsFallbackAnswer) {
        if self.wanted() {
            let _ = self.tx.lock().send(&ToNet::DnsFallback { id: self.id, answer });
        }
    }
}

impl Drop for LinkReply {
    fn drop(&mut self) {
        self.open.lock().remove(&self.id);
    }
}

/// Audits in flight, by tag: each call waits for its own answer, and a late one
/// finds no waiter rather than the next caller's.
type AuditWaiter =
    Arc<Mutex<HashMap<RequestTag, std::sync::mpsc::SyncSender<Option<gosub_sandbox::audit::AuditReport>>>>>;

impl std::fmt::Debug for NetProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetProcess").finish_non_exhaustive()
    }
}

/// A freshly spawned network process, before anything was sent to it.
struct Launched {
    tx: EndpointTx,
    rx: gosub_ipc::EndpointRx,
    child: gosub_sandbox::spawn::Child,
    vault_linked: bool,
}

/// Re-exec this binary as the network process; the link is connected and
/// `settings` sent, nothing else. With `vault`, the child also inherits its
/// line to the vault.
fn launch(vault: Option<VaultLine>, settings: &FetcherSettings) -> anyhow::Result<Launched> {
    // A process that carries a child role but is running broker code got here
    // because the embedder never dispatched, so re-exec put it into its own
    // `main`. Spawning from here would do the same thing again, and again:
    // an unbounded chain of processes, each opening whatever the embedder
    // opens. Refuse, and name the omission.
    if crate::child_process::is_child_process() {
        anyhow::bail!(
            "this process was started as an engine child role but is running embedder startup, \
             which means gosub_engine::child_process::dispatch() was not called at the top of \
             main(); refusing to spawn further processes"
        );
    }

    let exe = std::env::current_exe()?;
    let (ours, theirs) = gosub_ipc::channel::Channel::pair()?;

    // The vault line rides along as an extra inherited fd, named in argv
    // before the primary link (which `spawn` appends).
    let vault_spec = vault.as_ref().map(|line| line.0.to_argv());
    let mut args: Vec<&str> = vec![crate::child_process::ROLE_FLAG, NET_ROLE];
    if let Some(spec) = vault_spec.as_deref() {
        args.push(spec);
    }
    #[cfg(target_os = "linux")]
    let extra_fds: Vec<i32> = vault.iter().map(|line| line.0.raw()).collect();
    #[cfg(not(target_os = "linux"))]
    let extra_fds: Vec<i32> = Vec::new();

    let mut child = gosub_sandbox::spawn::spawn(
        &exe,
        &args,
        theirs,
        // The one component that keeps its network namespace.
        gosub_sandbox::NamespaceIsolation::KeepNetwork,
        gosub_sandbox::spawn::ContainerProfile {
            name: "gosub-net",
            internet: true,
            fs_grant: None,
            data_limit: None,
            extra_fds: &extra_fds,
            // A multi-thread runtime plus its blocking pool.
            max_tasks: 1024,
            file_size_limit: None,
        },
    )?;
    drop(vault); // the child holds its copy of the vault line

    if let Err(e) = gosub_sandbox::confine_spawned_child(&child) {
        log::warn!("could not apply parent-side confinement to the network process: {e}");
    }

    let mut endpoint = Endpoint::from_channel(ours)?;
    // A child that stops reading must not pin blocking-pool threads forever.
    let _ = endpoint.tx.set_write_timeout(Some(REPLY_TIMEOUT));
    let (mut tx, rx) = endpoint.split();
    // First on the link: the child builds its fetchers from it.
    if let Err(e) = tx.send(&ToNet::Configure(Box::new(settings.clone()))) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e.into());
    }
    Ok(Launched {
        tx,
        rx,
        child,
        vault_linked: !extra_fds.is_empty(),
    })
}

/// How many of the network process's pin questions are answered at once, each on a thread
/// of its own. A process asks one at a time per request, so only one flooding the broker
/// meets the cap; a question past it goes unanswered, and its request fails on the
/// network process's own timeout.
const MOST_PIN_ANSWERS: usize = 16;

/// The pin answers in flight, at most [`MOST_PIN_ANSWERS`].
#[derive(Default)]
struct PinAnswerSlots(Arc<std::sync::atomic::AtomicUsize>);

impl PinAnswerSlots {
    /// A slot for one more answer, held until it is sent; `None` when all are taken.
    fn take(&self) -> Option<PinAnswerSlot> {
        if self.0.fetch_add(1, Ordering::AcqRel) >= MOST_PIN_ANSWERS {
            self.0.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(PinAnswerSlot(Arc::clone(&self.0)))
    }
}

/// One answer's slot, given back when dropped.
struct PinAnswerSlot(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for PinAnswerSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How many of the broker's own answers to DNS fallback questions (a no) wait to be sent. A
/// child that asks past them without reading its answers is not a working one: the link is
/// closed.
const MOST_QUEUED_FALLBACK_ANSWERS: usize = 16;

/// Sends the broker's own answers to DNS fallback questions, one after another on one thread:
/// the reader must not wait on the link, and a child that does not read gets no more threads.
struct FallbackAnswers(std::sync::mpsc::SyncSender<Box<dyn FnOnce() + Send>>);

impl FallbackAnswers {
    fn start() -> std::io::Result<FallbackAnswers> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Box<dyn FnOnce() + Send>>(MOST_QUEUED_FALLBACK_ANSWERS);
        std::thread::Builder::new()
            .name("net-process-dns-fallback".into())
            .spawn(move || {
                for answer in rx {
                    answer();
                }
            })?;
        Ok(FallbackAnswers(tx))
    }

    /// False when as many answers wait already.
    fn send(&self, answer: impl FnOnce() + Send + 'static) -> bool {
        self.0.try_send(Box::new(answer)).is_ok()
    }
}

/// Read the link until it ends: replies to their waiters, events to their
/// observers. At the end `alive` is cleared and everything still waiting is
/// woken, as failed.
#[allow(clippy::too_many_arguments)]
fn start_reader(
    mut rx: gosub_ipc::EndpointRx,
    tx: Arc<Mutex<EndpointTx>>,
    waiters: Pending,
    askers: Askers,
    observers: Reported,
    audit_reply: AuditWaiter,
    declared: Arc<Declared>,
    dns_fallback: DnsFallback,
    ready_tx: std::sync::mpsc::SyncSender<()>,
    alive: Arc<AtomicBool>,
) -> std::io::Result<()> {
    // A plain thread, not a task: it blocks on the link, and must keep
    // draining even when every runtime worker is busy waiting on a reply.
    std::thread::Builder::new()
        .name("net-process-reader".into())
        .spawn(move || {
            let pin_answers = PinAnswerSlots::default();
            let fallback_questions = LinkQuestions::default();
            let fallback_answers = FallbackAnswers::start()
                .inspect_err(|e| log::error!("no thread for DNS fallback answers ({e}); one closes the link"))
                .ok();
            let answer_no = |answer: Box<dyn FnOnce() + Send>| {
                let sent = fallback_answers.as_ref().is_some_and(|answers| answers.send(answer));
                if !sent {
                    log::error!(
                        "the network process asks DNS fallback questions without reading the answers; \
                         the link is closed"
                    );
                }
                sent
            };
            while let Ok(msg) = rx.recv::<FromNet>() {
                match msg {
                    FromNet::Pong => {
                        let _ = ready_tx.send(());
                    }
                    FromNet::Audit { tag, report } => {
                        if let Some(waiter) = audit_reply.lock().remove(&tag) {
                            let _ = waiter.send(report);
                        }
                    }
                    // Answered from the request's own pins, and only those: a request
                    // that pins nothing, or one past its servers, is refused. Off this
                    // thread, which must keep reading: the store may be slow, and the
                    // write can wait on a child that is itself waiting to be read.
                    FromNet::AskPin { tag, host, port } => {
                        let Some(slot) = pin_answers.take() else {
                            log::warn!(
                                "the network process asked more than {MOST_PIN_ANSWERS} pin questions at once; \
                                 one goes unanswered"
                            );
                            continue;
                        };
                        let pins = askers.lock().get(&tag).cloned();
                        let tx = Arc::clone(&tx);
                        let host = cut_string(host, MAX_EVENT_STRING);
                        let answered = std::thread::Builder::new()
                            .name("net-process-pin".into())
                            .spawn(move || {
                                let answer = match pins.map(|pins| pins.lookup(&host, port)) {
                                    Some(Ok(Some(pin))) => PinAnswer::Pinned(pin.to_string()),
                                    Some(Ok(None)) => PinAnswer::None,
                                    Some(Err(e)) => {
                                        log::warn!("the network process asked for a pin it may not have: {e}");
                                        PinAnswer::Refused
                                    }
                                    None => PinAnswer::Refused,
                                };
                                let _ = tx.lock().send(&ToNet::Pin { tag, answer });
                                drop(slot);
                            });
                        if let Err(e) = answered {
                            log::error!("could not answer the network process's pin question: {e}");
                        }
                    }
                    // The answer comes from the user, through `LinkReply`. A no for want of a
                    // prompt, or of room, goes off this thread, as a pin answer does.
                    FromNet::AskDnsFallback { id, mut question } => {
                        question.server = cut_string(question.server, MAX_EVENT_STRING);
                        question.host = cut_string(question.host, MAX_EVENT_STRING);
                        let room = {
                            let mut open = fallback_questions.lock();
                            open.len() < MOST_DNS_FALLBACK_QUESTIONS && open.insert(id)
                        };
                        if !room {
                            log::warn!(
                                "the network process has more than {MOST_DNS_FALLBACK_QUESTIONS} DNS fallback \
                                 questions out; one is answered no"
                            );
                            // Its resolver would wait for an answer that does not come.
                            let tx = Arc::clone(&tx);
                            let no = move || {
                                let _ = tx.lock().send(&ToNet::DnsFallback {
                                    id,
                                    answer: DnsFallbackAnswer::Deny,
                                });
                            };
                            if !answer_no(Box::new(no)) {
                                break;
                            }
                            continue;
                        }
                        let reply: Box<dyn crate::net::dns_fallback::Reply> = Box::new(LinkReply {
                            id,
                            tx: Arc::clone(&tx),
                            alive: Arc::clone(&alive),
                            open: Arc::clone(&fallback_questions),
                        });
                        let refused = match &dns_fallback {
                            Some((prompt, events)) => prompt.ask(question, reply, events).err(),
                            None => Some(reply),
                        };
                        if let Some(reply) = refused {
                            if !answer_no(Box::new(move || reply.answer(DnsFallbackAnswer::Deny))) {
                                break;
                            }
                        }
                    }
                    FromNet::DnsFallbackWithdrawn { id } => {
                        fallback_questions.lock().remove(&id);
                    }
                    FromNet::DnsFallbackPending { host, server, reason } => {
                        if let Some((prompt, _)) = &dns_fallback {
                            // The server cut as the question's is, so the two still match.
                            let server = cut_string(server, MAX_EVENT_STRING);
                            prompt.note_pending(&cut_string(host, MAX_EVENT_STRING), &server, reason);
                        }
                    }
                    // Kept only for a request opened for it, under its own page.
                    FromNet::Mirror {
                        tag,
                        page,
                        item,
                        mirror,
                    } => declared.declare(tag, &page, &item, &mirror),
                    // Only to an observer this side registered for the tag: a
                    // child cannot report on a request nobody asked it about.
                    FromNet::Event { tag, event } => {
                        let observer = observers.lock().get(&tag).cloned();
                        if let Some(observer) = observer {
                            observer.on_wire(event);
                            // An attempt the child ended stays registered:
                            // a retry may follow it.
                            if observer.is_closed() {
                                observers.lock().remove(&tag);
                            }
                        }
                    }
                    FromNet::Reply { tag, outcome } => {
                        // A streamed head is followed by its ring fd; take it
                        // now, before the next message, whoever is waiting.
                        let reply = match outcome {
                            FetchOutcome::Streaming { .. } => match recv_ring(&mut rx) {
                                Ok(ring) => NetReply {
                                    outcome,
                                    ring: Some(ring),
                                    stream_end: None,
                                    redirects: Some(Vec::new()),
                                },
                                Err(e) => NetReply::error(format!("body stream fd did not arrive: {e}")),
                            },
                            outcome => NetReply {
                                outcome,
                                ring: None,
                                stream_end: None,
                                redirects: Some(Vec::new()),
                            },
                        };
                        if let Some(waiter) = waiters.lock().remove(&tag) {
                            let _ = waiter.send(reply);
                        }
                    }
                    // A body too large for a frame follows as a sealed memfd: read
                    // it now, before the next message, and hand on the plain `Ok`
                    // it stands for.
                    FromNet::SharedReply {
                        tag,
                        status,
                        status_text,
                        final_url,
                        headers,
                        peer_addr,
                        opaque,
                        len,
                        certificates,
                    } => {
                        let reply = match recv_shared_body(&mut rx, len) {
                            Ok(body) => NetReply {
                                outcome: FetchOutcome::Ok {
                                    status,
                                    status_text,
                                    final_url,
                                    headers,
                                    body,
                                    peer_addr,
                                    opaque,
                                    certificates,
                                },
                                ring: None,
                                stream_end: None,
                                redirects: Some(Vec::new()),
                            },
                            Err(e) => NetReply::error(format!("shared body did not arrive: {e}")),
                        };
                        if let Some(waiter) = waiters.lock().remove(&tag) {
                            let _ = waiter.send(reply);
                        }
                    }
                }
            }
            // The link is gone, so no reply will ever arrive. Dropping the
            // senders wakes every waiter with a disconnect instead of leaving
            // them to time out one by one.
            waiters.lock().clear();
            audit_reply.lock().clear();
            // Whatever was still being reported on ends here, as failed:
            // its events died with the process.
            let abandoned: Vec<Arc<ReportedRequest>> = observers.lock().drain().map(|(_, r)| r).collect();
            for request in abandoned {
                request.fail("the network process went away");
            }
            // The reader may have stopped on a child that misbehaves: the link is closed for it
            // as well, though the writer may still hold it.
            #[cfg(unix)]
            rx.shutdown();
            // Only then marked dead: the maps are shared with the process a
            // respawn starts, and a request that finds this one dead respawns
            // and registers there. Cleared after that, it would be failed
            // with this process. One that reaches the dead link before this
            // store fails its send and removes itself.
            alive.store(false, Ordering::Release);
        })?;
    Ok(())
}

impl NetProcess {
    /// Re-exec this binary as the network process and connect to it. Its
    /// fetchers are built from `settings`, the hosts file in them cut where it
    /// does not fit the message. With `vault`, the child also
    /// inherits its line to the cookie vault. Its DNS fallback questions are
    /// answered no.
    pub fn spawn(vault: Option<VaultLine>, settings: FetcherSettings) -> anyhow::Result<Self> {
        Self::spawn_asking(vault, settings, None)
    }

    /// [`NetProcess::spawn`], with the process's DNS fallback questions put to `dns_fallback`.
    pub(crate) fn spawn_asking(
        vault: Option<VaultLine>,
        mut settings: FetcherSettings,
        dns_fallback: DnsFallback,
    ) -> anyhow::Result<Self> {
        settings.dns = crate::net::fetcher::fit_message(settings.dns);
        let launched = launch(vault, &settings)?;
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let askers: Askers = Arc::new(Mutex::new(HashMap::new()));
        let reported: Reported = Arc::new(Mutex::new(HashMap::new()));
        let audit_waiter: AuditWaiter = Arc::new(Mutex::new(HashMap::new()));
        let declared = Arc::new(Declared::default());
        let alive = Arc::new(AtomicBool::new(true));
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let tx = Arc::new(Mutex::new(launched.tx));
        start_reader(
            launched.rx,
            Arc::clone(&tx),
            Arc::clone(&pending),
            Arc::clone(&askers),
            Arc::clone(&reported),
            Arc::clone(&audit_waiter),
            Arc::clone(&declared),
            dns_fallback.clone(),
            ready_tx,
            Arc::clone(&alive),
        )?;

        let net = Self {
            reported,
            tx,
            pending,
            askers,
            next_tag: AtomicU64::new(1),
            child: Mutex::new(Some(launched.child)),
            inflight: Arc::new(tokio::sync::Semaphore::new(MAX_INFLIGHT)),
            vault_linked: launched.vault_linked,
            audit_waiter,
            declared,
            alive: Mutex::new(alive),
            respawn: Mutex::new(None),
            closed: AtomicBool::new(false),
            relink: Mutex::new(None),
            settings: Mutex::new(settings),
            dns_fallback,
        };

        // Confirm the child really is a network process before returning it as
        // one. Without this, a child that answers nothing (see `ToNet::Ping`)
        // would only be noticed when the first request timed out.
        net.tx.lock().send(&ToNet::Ping)?;
        match ready_rx.recv_timeout(READY_TIMEOUT) {
            Ok(()) => {}
            // The reader thread ended, so the link is gone: the child died
            // rather than went quiet. Report how it died, not a bogus timeout.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let fate = net
                    .child
                    .lock()
                    .take()
                    .map_or_else(|| "already reaped".to_string(), |mut c| c.wait_describe());
                anyhow::bail!("the network process died before answering ({fate})");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                net.shutdown();
                anyhow::bail!("the spawned process did not answer as a network process within {READY_TIMEOUT:?}");
            }
        }

        Ok(net)
    }

    /// The network process's pid, while it has one.
    pub fn pid(&self) -> Option<u32> {
        self.child.lock().as_ref().map(gosub_sandbox::spawn::Child::id)
    }

    /// Whether the current link is up.
    pub fn is_alive(&self) -> bool {
        self.alive.lock().load(Ordering::Acquire)
    }

    /// Register how a respawned process's vault line reaches the vault.
    pub fn on_relink(&self, relink: Relink) {
        *self.relink.lock() = Some(relink);
    }

    /// Respawn a dead network process: a new one, with a new line to the
    /// vault when this one had one, in place of the old. At most once per
    /// [`RESPAWN_COOLDOWN`]; until it is back, requests fail. Blocking, up to
    /// [`READY_TIMEOUT`]: call it off the runtime's workers.
    pub fn ensure_alive(&self) {
        if self.is_alive() || self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut last = self.respawn.lock();
        if self.is_alive() || self.closed.load(Ordering::Acquire) {
            return;
        }
        if last.is_some_and(|at| at.elapsed() < RESPAWN_COOLDOWN) {
            return;
        }
        *last = Some(std::time::Instant::now());
        log::warn!("the network process died; respawning it");
        self.kill();

        // A new line for the vault, never none in place of one: without it
        // the vaulted requests would have no cookies, and the broker would
        // not attach them either.
        #[cfg(target_os = "linux")]
        let (vault_end, net_line) = if self.vault_linked {
            match gosub_ipc::channel::Channel::pair() {
                Ok((vault_end, net_end)) => (Some(vault_end), Some(VaultLine(net_end))),
                Err(e) => {
                    log::error!("no vault line for a new network process ({e}); requests fail");
                    return;
                }
            }
        } else {
            (None, None)
        };
        #[cfg(not(target_os = "linux"))]
        let (vault_end, net_line): (Option<gosub_ipc::channel::Channel>, Option<VaultLine>) = (None, None);

        let settings = self.settings.lock().clone();
        let launched = match launch(net_line, &settings) {
            Ok(launched) => launched,
            Err(e) => {
                log::error!("the network process could not be respawned ({e}); requests fail");
                return;
            }
        };
        let alive = Arc::new(AtomicBool::new(true));
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
        // Answers go through `self.tx`, which holds this link's sender before any request
        // goes out on it, so before any can ask.
        if let Err(e) = start_reader(
            launched.rx,
            Arc::clone(&self.tx),
            Arc::clone(&self.pending),
            Arc::clone(&self.askers),
            Arc::clone(&self.reported),
            Arc::clone(&self.audit_waiter),
            Arc::clone(&self.declared),
            self.dns_fallback.clone(),
            ready_tx,
            Arc::clone(&alive),
        ) {
            log::error!("the network process reader could not start ({e}); requests fail");
            return;
        }
        let mut tx = launched.tx;
        *self.child.lock() = Some(launched.child);
        if tx.send(&ToNet::Ping).is_err() || ready_rx.recv_timeout(READY_TIMEOUT).is_err() {
            log::error!("the respawned network process did not answer; requests fail");
            self.kill();
            return;
        }
        *self.tx.lock() = tx;
        *self.alive.lock() = alive;

        // Handed over once the new process is in place. `respawn` and
        // `relink` are still held; a vault that respawns on the way relinks
        // through `relink_vault`, which takes neither.
        if let Some(vault_end) = vault_end {
            match self.relink.lock().as_ref() {
                Some(relink) => relink(vault_end),
                None => log::warn!("no way to hand the vault the new network line; requests go without cookies"),
            }
        }
        log::info!("the network process is back");
    }

    /// The child misbehaved in a way only a compromised one would: end it now.
    /// Its requests fail, and the next request respawns a fresh one.
    pub fn condemn(&self) {
        self.kill();
    }

    /// End the current child at once and reap it.
    fn kill(&self) {
        if let Some(mut child) = self.child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Whether the child resolves cookies against the vault itself.
    pub fn vault_linked(&self) -> bool {
        self.vault_linked
    }

    /// The escape audit, run inside the network process. Blocking.
    pub fn audit(&self) -> anyhow::Result<Option<gosub_sandbox::audit::AuditReport>> {
        let tag = self.next_tag.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.audit_waiter.lock().insert(tag, tx);
        if let Err(e) = self.tx.lock().send(&ToNet::Audit { tag }) {
            self.audit_waiter.lock().remove(&tag);
            return Err(e.into());
        }
        let answer = rx.recv_timeout(Duration::from_secs(30));
        // Gone either way: answered, timed out, or woken by a closed link.
        self.audit_waiter.lock().remove(&tag);
        answer.map_err(|_| anyhow::anyhow!("the network process did not answer the audit"))
    }

    /// Look names up by `dns` from now on, also in a process respawned later. Its hosts
    /// file is cut where it does not fit the message. Blocking.
    pub fn set_dns(&self, dns: gosub_dns::DnsConfig) {
        let dns = crate::net::fetcher::fit_message(dns);
        // Under `respawn`: a respawn under way launches with the old configuration, and is
        // the process this goes to.
        let _respawn = self.respawn.lock();
        self.settings.lock().dns = dns.clone();
        // A process left on the old configuration would resolve names the settings no longer
        // allow. Ended, it is respawned with the new one at the next request, or stays down.
        if let Err(e) = self.tx.lock().send(&ToNet::Dns(Box::new(dns))) {
            log::warn!("could not send the network process its new DNS settings, ending it ({e})");
            self.kill();
        }
    }

    /// Drop the resolver's cached answers in the network process. Blocking.
    pub fn flush_dns(&self) {
        if let Err(e) = self.tx.lock().send(&ToNet::FlushDns) {
            log::warn!("could not ask the network process to clear its DNS cache ({e})");
        }
    }

    /// Hand the child a new line to a respawned vault, over its own link. The
    /// fd goes twice: the child may not `dup`, and an endpoint is two halves.
    #[cfg(target_os = "linux")]
    pub fn relink_vault(&self, line: VaultLine) {
        let mut tx = self.tx.lock();
        if tx.send(&ToNet::VaultLine).is_err() || tx.send_fd(line.0.raw()).is_err() || tx.send_fd(line.0.raw()).is_err()
        {
            log::warn!("could not hand the network process its new vault line");
        }
        // `line` drops here: the child holds its duplicates.
    }

    /// Send a request and wait for the network process to answer. Bounded by
    /// [`MAX_INFLIGHT`]; a caller past the bound waits for a slot. Cancelling
    /// `cancel` abandons the wait and tells the child to drop the request.
    ///
    /// `observer`, when given, hears what the network process reports about
    /// the request - the same events an in-process fetch would raise - and
    /// is guaranteed exactly one terminal event, from the child or from here.
    pub async fn fetch(
        &self,
        out: Outbound,
        cancel: &CancellationToken,
        observer: Option<Arc<dyn NetObserver + Send + Sync>>,
    ) -> NetReply {
        let tag = self.next_tag.fetch_add(1, Ordering::Relaxed);
        // A request under a vault ticket is always followed, observer or not:
        // its redirects are what the ticket's hops are checked against.
        let observer = match observer {
            None if out.cookies.is_some() => {
                Some(Arc::new(crate::net::emitter::null_emitter::NullEmitter) as Arc<dyn NetObserver + Send + Sync>)
            }
            observer => observer,
        };
        let reported = observer.map(|inner| {
            Arc::new(ReportedRequest::new(
                inner,
                out.url.clone(),
                out.body_preview.unwrap_or(0),
            ))
        });
        // Registered before anything goes out: the child's first event may
        // arrive before the send returns.
        if let Some(reported) = &reported {
            self.reported.lock().insert(tag, Arc::clone(reported));
        }
        // A caller that drops this future before the reply gets what a cancel
        // gives: the request ends, and the child stops. Nothing else would end
        // it, and the reader keeps an attempt the child ended registered,
        // since a retry may follow it.
        let mut registration = Registration {
            tag,
            request: reported.clone(),
            reported: Arc::clone(&self.reported),
            pending: Arc::clone(&self.pending),
            tx: Arc::clone(&self.tx),
            armed: true,
        };
        let mut reply = self.fetch_tagged(tag, out, cancel).await;
        registration.armed = false;
        if let Some(reported) = reported {
            if let Some(redirects) = reply.redirects.as_mut() {
                *redirects = reported.redirects();
            }
            if cancel.is_cancelled() {
                reported.cancel();
            } else {
                reported.finish(&reply.outcome);
            }
            // A streamed body is still being reported on; the reader loop
            // lets go of it at its last event, or the body's end does.
            if reported.is_done() {
                self.reported.lock().remove(&tag);
            } else if reply.ring.is_some() {
                reply.stream_end = Some(StreamEnd {
                    request: reported,
                    reported: Arc::clone(&self.reported),
                    tag,
                });
            }
        }
        reply
    }

    async fn fetch_tagged(&self, tag: RequestTag, out: Outbound, cancel: &CancellationToken) -> NetReply {
        let Outbound {
            url,
            method,
            headers,
            body,
            reach,
            dns_cache,
            streaming,
            cookies,
            body_preview,
            context,
            no_total_body_timeout,
            pin,
            pins,
            identity,
            zone,
            from,
            cache_mode,
            max_bytes,
            req_id,
        } = out;
        let permit = tokio::select! {
            _ = cancel.cancelled() => return NetReply::error("cancelled"),
            p = self.inflight.clone().acquire_owned() => p,
        };
        let Ok(_permit) = permit else {
            return NetReply::error("the network process is shutting down");
        };

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel::<NetReply>();
        self.pending.lock().insert(tag, reply_tx);
        let requested = url.clone();
        // A navigation over a protocol that serves mirrors may end on one the page it came
        // from declared, and its own page may declare more.
        let navigation = context.mode == Some(crate::net::process::protocol::Mode::Navigate);
        let serves_mirrors = navigation
            && url::Url::parse(&url)
                .ok()
                .and_then(|url| crate::net::protocols::lookup(url.scheme()))
                .is_some_and(|protocol| protocol.serves_mirrors());
        let mirrors = match (&zone, &from) {
            (Some(zone), Some(from)) if serves_mirrors => self.declared.mirrors(zone, from, &url),
            _ => Vec::new(),
        };
        if let Some(zone) = zone.as_deref().filter(|_| serves_mirrors) {
            self.declared.open(tag, zone, &url, &mirrors);
        }
        let _asking = pins.map(|pins| {
            self.askers.lock().insert(tag, pins);
            Asking {
                askers: Arc::clone(&self.askers),
                tag,
            }
        });

        let msg = ToNet::Fetch(Box::new(NetFetch {
            tag,
            url,
            method,
            headers,
            body,
            reach,
            dns_cache,
            streaming,
            cookies,
            body_preview,
            context,
            no_total_body_timeout,
            pin,
            identity,
            zone,
            from,
            cache_mode,
            max_bytes,
            req_id: req_id.map(|id| id.0),
        }));
        // The link write can block on a full pipe (bodies can be large), so it
        // runs on a blocking thread rather than a runtime worker.
        let tx = self.tx.clone();
        let sent = tokio::task::spawn_blocking(move || tx.lock().send(&msg)).await;
        match sent {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                self.pending.lock().remove(&tag);
                return NetReply::error(format!("could not reach the network process: {e}"));
            }
            Err(e) => {
                self.pending.lock().remove(&tag);
                return NetReply::error(format!("could not dispatch to the network process: {e}"));
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => {
                self.pending.lock().remove(&tag);
                self.send_cancel(tag);
                NetReply::error("cancelled")
            }
            reply = tokio::time::timeout(REPLY_TIMEOUT, reply_rx) => match reply {
                Ok(Ok(reply)) => Self::plausible_reply(reply, &requested, &mirrors),
                Ok(Err(_)) => NetReply::error("the network process exited"),
                Err(_) => {
                    self.pending.lock().remove(&tag);
                    // Without this the child would keep working the request (and
                    // holding its resources) long after anyone cared.
                    self.send_cancel(tag);
                    NetReply::error("the network process did not answer")
                }
            },
        }
    }

    /// The child's word on where a request ended is checked against what was
    /// asked: a `final_url` must be a web URL, and stay on the requested URL's
    /// scheme family - a redirect chain cannot land on `file:` or an internal
    /// page, whatever the child reports. One of the engine's own protocols
    /// (`net::protocols`) follows its own redirects, so its request ends on its own
    /// scheme. Where it landed is still the child's word; only the broker following
    /// redirects itself could fix that. The certificates the child reports, for the
    /// broker to pin, must be pins' text form, no more than the servers one request
    /// reaches, or the reply is refused; which of them are pinned is `RequestPins::record`'s
    /// call.
    ///
    /// Its size is checked too, since the frame cap is the only other bound: a
    /// failure's message and a status text are cut to [`MAX_EVENT_STRING`], and
    /// a reply past [`MAX_REPLY_HEADERS`], [`MAX_REPLY_HEADER_BYTES`] or
    /// [`MAX_REPLY_URL`] is refused.
    fn plausible_reply(mut reply: NetReply, requested: &str, mirrors: &[String]) -> NetReply {
        {
            use crate::net::protocols::known_hosts::{CertPin, MOST_OTHER_SERVERS};
            let certificates = reply.outcome.certificates();
            if certificates.len() > MOST_OTHER_SERVERS + 1
                || certificates
                    .iter()
                    .any(|seen| CertPin::parse(&seen.pin).is_none() || seen.host.len() > MAX_EVENT_STRING)
            {
                return NetReply::error(format!(
                    "the network process reported malformed certificate pins for {requested}"
                ));
            }
        }
        let (status_text, final_url, headers) = match &mut reply.outcome {
            FetchOutcome::Ok {
                status_text,
                final_url,
                headers,
                ..
            }
            | FetchOutcome::Streaming {
                status_text,
                final_url,
                headers,
                ..
            } => (status_text, final_url, headers),
            FetchOutcome::Error(message) | FetchOutcome::Failed { message, .. } => {
                *message = cut_string(std::mem::take(message), MAX_EVENT_STRING);
                return reply;
            }
            FetchOutcome::TooLarge { .. } => return reply,
            // An answer from a server the request reached over its own scheme, which pins and
            // so presents identities: what the user is asked to make one for.
            FetchOutcome::IdentityAsked {
                url, status, message, ..
            } => {
                let reached = url.len() <= MAX_REPLY_URL
                    && url::Url::parse(url).is_ok_and(|url| {
                        crate::net::protocols::lookup(url.scheme()).is_some_and(|p| p.pins_certificates())
                            && url::Url::parse(requested).is_ok_and(|requested| requested.scheme() == url.scheme())
                    });
                if !(60..=69).contains(status) || !reached {
                    return NetReply::error(format!(
                        "the network process reported an implausible certificate request for {requested}"
                    ));
                }
                *message = cut_string(std::mem::take(message), MAX_EVENT_STRING);
                return reply;
            }
            FetchOutcome::CertificateChanged { message, seen, .. } => {
                if crate::net::protocols::known_hosts::CertPin::parse(seen).is_none() {
                    return NetReply::error(format!(
                        "the network process reported a malformed certificate pin for {requested}"
                    ));
                }
                *message = cut_string(std::mem::take(message), MAX_EVENT_STRING);
                return reply;
            }
        };
        *status_text = cut_string(std::mem::take(status_text), MAX_EVENT_STRING);
        let header_bytes: usize = headers.iter().map(|(n, v)| n.len() + v.len()).sum();
        if headers.len() > MAX_REPLY_HEADERS || header_bytes > MAX_REPLY_HEADER_BYTES {
            return NetReply::error(format!(
                "the network process sent {} headers ({header_bytes} bytes) for {requested}",
                headers.len()
            ));
        }
        if final_url.len() > MAX_REPLY_URL {
            return NetReply::error(format!(
                "the network process reported a {}-byte final url for {requested}",
                final_url.len()
            ));
        }
        let Ok(parsed) = url::Url::parse(final_url) else {
            return NetReply::error(format!(
                "the network process reported an unparsable final url for {requested}"
            ));
        };
        // An engine protocol's page comes from the URL asked for, or from where a redirect on
        // its scheme led: on the same server, or for a protocol that pins certificates on any,
        // each server on the way held to the pin the broker gave for it. A navigation from a
        // page may land on one of the `mirrors` that page declared for the item
        // (`declared`).
        let own_protocol = crate::net::protocols::lookup(parsed.scheme()).is_some_and(|protocol| {
            final_url.as_str() == requested
                || url::Url::parse(requested).is_ok_and(|requested| {
                    use crate::net::protocols::known_hosts::key;
                    let server = |url: &url::Url| key(url, protocol.default_port());
                    requested.scheme() == parsed.scheme()
                        && server(&requested).is_some()
                        && (protocol.pins_certificates()
                            || declared::key(final_url).is_some_and(|url| mirrors.contains(&url))
                            || server(&requested) == server(&parsed))
                })
        });
        if !matches!(parsed.scheme(), "http" | "https") && !own_protocol {
            return NetReply::error(format!(
                "the network process reported a non-web final url ({}) for {requested}",
                parsed.scheme()
            ));
        }
        reply
    }

    /// Tell the child to drop a request nobody is waiting for anymore.
    /// Best-effort, on a blocking thread: the pipe write may block, and there
    /// is no reply to wait for - a child that already answered simply finds no
    /// waiter.
    fn send_cancel(&self, tag: RequestTag) {
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let _ = tx.lock().send(&ToNet::Cancel(tag));
        });
    }

    /// Ask the process to stop, then make sure it has. The child drains its
    /// in-flight requests before exiting (see [`ToNet::Shutdown`]), so give it
    /// [`SHUTDOWN_GRACE`] to do that; kill only one that fails to.
    pub fn shutdown(&self) {
        // Under `respawn`: a respawn under way finishes first, and its child
        // is the one ended here; one that starts after sees `closed`.
        let _respawn = self.respawn.lock();
        self.closed.store(true, Ordering::Release);
        let _ = self.tx.lock().send(&ToNet::Shutdown);

        let Some(mut child) = self.child.lock().take() else {
            return;
        };
        let deadline = std::time::Instant::now() + SHUTDOWN_GRACE;
        while std::time::Instant::now() < deadline {
            match child.try_wait() {
                Ok(true) => return,
                Ok(false) => std::thread::sleep(Duration::from_millis(50)),
                // The child cannot be observed; fall through to the kill.
                Err(_) => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for NetProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Rebuild the engine's own result type from what came back over the wire.
pub fn outcome_to_result(reply: NetReply) -> Result<crate::net::types::FetchResult, NetError> {
    let stream_end = reply.stream_end;
    let (status, status_text, final_url, headers, peer_addr, opaque, body) = match reply.outcome {
        FetchOutcome::Ok {
            status,
            status_text,
            final_url,
            headers,
            body,
            peer_addr,
            opaque,
            certificates: _,
        } => (
            status,
            status_text,
            final_url,
            headers,
            peer_addr,
            opaque,
            Body::Whole(body),
        ),
        FetchOutcome::Streaming {
            status,
            status_text,
            final_url,
            headers,
            peek,
            peer_addr,
            opaque,
        } => {
            let Some(ring) = reply.ring else {
                return Err(net_error("streamed reply without its ring"));
            };
            (
                status,
                status_text,
                final_url,
                headers,
                peer_addr,
                opaque,
                Body::Ring { peek, ring },
            )
        }
        // The broker turns a changed certificate into a TLS error before this, for a request
        // that pins; for any other it is a failure like the rest.
        FetchOutcome::Error(e)
        | FetchOutcome::Failed { message: e, .. }
        | FetchOutcome::CertificateChanged { message: e, .. } => return Err(net_error(e)),
        FetchOutcome::TooLarge { max } => return Err(NetError::BodyTooLarge { max }),
        // Checked where the reply was received (`plausible_reply`).
        FetchOutcome::IdentityAsked {
            url,
            status,
            message,
            presented,
            ..
        } => {
            return Err(match url::Url::parse(&url) {
                Ok(url) => crate::net::protocols::identities::IdentityAsked {
                    url,
                    status,
                    message,
                    presented,
                }
                .into_net_error(),
                Err(_) => net_error(message),
            })
        }
    };

    let final_url = url::Url::parse(&final_url).map_err(|e| net_error(format!("bad final url: {e}")))?;

    let header_map = rebuild_headers(&headers);

    let content_type = header_map
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_length = header_map
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());

    let meta = |has_body: bool| {
        let mut meta = crate::net::types::FetchResultMeta::synthetic(final_url);
        meta.status = status;
        meta.status_text = status_text;
        meta.headers = header_map;
        meta.content_length = content_length;
        meta.content_type = content_type;
        meta.has_body = has_body;
        meta.peer_addr = peer_addr;
        if opaque {
            meta.tainting = gosub_sonar::ResponseTainting::Opaque;
        }
        meta
    };
    Ok(match body {
        Body::Whole(body) => crate::net::types::FetchResult::Buffered {
            meta: meta(!body.is_empty()),
            body: bytes::Bytes::from(body),
        },
        Body::Ring { peek, ring } => crate::net::types::FetchResult::Stream {
            meta: meta(true),
            peek_buf: gosub_sonar::types::PeekBuf::from_vec(peek),
            shared: drain_ring(ring, stream_end),
        },
    })
}

/// A reply's body as it came off the wire.
enum Body {
    Whole(Vec<u8>),
    /// The head arrived; the body streams through this ring.
    Ring {
        peek: Vec<u8>,
        ring: RingFd,
    },
}

/// Per-subscriber queue for a ring-fed body, in chunks: the same order of
/// magnitude gosub-sonar uses for its own streamed responses.
const RING_BODY_QUEUE: usize = 64;
/// Chunks read off the ring and not yet taken by the body's pump. Bounded,
/// so a body nobody reads stalls the ring (and, past the ring's patience,
/// the network process ends the stream) rather than filling this process.
const RING_CHUNKS_AHEAD: usize = 8;
/// How long the body may go without a byte before it is ended: longer than
/// the network process's own read-idle timeout on the origin, so origin
/// silence is judged there, by the fetcher, with its configured bound.
const RING_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Feed a [`SharedBody`] from a ring. The ring's reads block (bounded by its
/// stall timeout), so they run on a thread of their own; what it reads goes
/// through [`SharedBody::from_reader`], whose pump does not start consuming
/// until the first subscriber attaches - a `SharedBody` replays nothing to
/// a late subscriber, and the body's consumer attaches only after the
/// `Stream` result has crossed into the requester's task, by which time the
/// network process has long written the head of the body into the ring.
/// Pushing straight from the thread lost that head. The body ends when the
/// producer finishes; a producer that aborts or stalls ends it with an error.
/// Must run inside the I/O runtime, which the pump is spawned on.
///
/// [`SharedBody`]: gosub_sonar::net::shared_body::SharedBody
fn drain_ring(ring: RingFd, stream_end: Option<StreamEnd>) -> Arc<gosub_sonar::net::shared_body::SharedBody> {
    use gosub_sonar::net::shared_body::{ReaderOptions, SharedBody};
    let (chunks_tx, chunks_rx) = tokio::sync::mpsc::channel::<std::io::Result<bytes::Bytes>>(RING_CHUNKS_AHEAD);
    let spawned = std::thread::Builder::new()
        .name("net-ring-consumer".into())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            let end = (|| {
                let mut consumer = match gosub_ipc::ring::RingConsumer::open(ring) {
                    Ok(c) => c,
                    Err(e) => {
                        let message = format!("body stream could not be opened: {e}");
                        let _ = chunks_tx.blocking_send(Err(std::io::Error::other(message.clone())));
                        return BodyEnd::Failed(message);
                    }
                };
                let mut buf = vec![0u8; 64 * 1024];
                let mut received = 0u64;
                loop {
                    match consumer.read(&mut buf) {
                        // EOF: dropping the sender ends the stream cleanly.
                        Ok(0) => return BodyEnd::Complete(received),
                        Ok(n) => {
                            received += n as u64;
                            if chunks_tx
                                .blocking_send(Ok(bytes::Bytes::copy_from_slice(&buf[..n])))
                                .is_err()
                            {
                                return BodyEnd::Abandoned; // the body was dropped unread
                            }
                        }
                        Err(e) => {
                            let message = format!("body stream failed: {e}");
                            let _ = chunks_tx.blocking_send(Err(std::io::Error::other(message.clone())));
                            return BodyEnd::Failed(message);
                        }
                    }
                }
            })();
            #[cfg(not(target_os = "linux"))]
            let end = {
                let _ = ring;
                let message = "body streams are not carried on this platform".to_string();
                let _ = chunks_tx.blocking_send(Err(std::io::Error::other(message.clone())));
                BodyEnd::Failed(message)
            };
            // The body is over for its reader; the request may still be open.
            drop(chunks_tx);
            if let Some(stream_end) = stream_end {
                stream_end.ended(end);
            }
        });
    if spawned.is_err() {
        let shared = Arc::new(SharedBody::new(RING_BODY_QUEUE));
        shared.error(net_error("could not start the body stream consumer"));
        return shared;
    }
    let chunks = Box::pin(futures::stream::unfold(chunks_rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    SharedBody::from_reader(
        tokio_util::io::StreamReader::new(chunks),
        ReaderOptions {
            capacity: RING_BODY_QUEUE,
            buf_size: 64 * 1024,
            cancel: None,
            idle_timeout: Some(RING_IDLE_TIMEOUT),
            total_timeout: None,
            // No cap: nothing here holds the body, and the in-process path has none.
            max_size: None,
            // Only counts towards `max_size`.
            already_read: 0,
            // What the in-process fetcher keeps for a subscriber that attaches late.
            replay_limit: gosub_sonar::net::shared_body::DEFAULT_REPLAY_LIMIT,
        },
    )
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use futures::StreamExt;

    /// The broker places a document by the address its response came from, so
    /// the network process's answer must carry it across the link; dropped, every
    /// private page in the isolated tier would count as public.
    #[test]
    fn the_peer_address_and_the_tainting_cross_the_link() {
        let peer: std::net::SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let wire = serde_json::to_vec(&FetchOutcome::Ok {
            status: 200,
            status_text: "OK".into(),
            final_url: "http://localhost:8080/".into(),
            headers: Vec::new(),
            body: b"hi".to_vec(),
            peer_addr: Some(peer),
            opaque: true,
            certificates: Vec::new(),
        })
        .unwrap();
        let outcome: FetchOutcome = serde_json::from_slice(&wire).unwrap();
        let result = outcome_to_result(NetReply {
            outcome,
            ring: None,
            stream_end: None,
            redirects: None,
        })
        .unwrap();
        let meta = result.meta().unwrap();
        assert_eq!(meta.peer_addr, Some(peer));
        // the errors of a script from another origin are muted by it
        assert_eq!(meta.tainting, gosub_sonar::ResponseTainting::Opaque);
    }

    /// A body over its limit comes back from the network process as the error the
    /// in-process fetcher gives, not as text: a caller can tell the limit from other
    /// failures, and the request's observer hears it failed.
    #[test]
    fn a_body_over_its_limit_crosses_as_body_too_large() {
        let wire = serde_json::to_vec(&FetchOutcome::TooLarge { max: 1024 }).unwrap();
        let outcome: FetchOutcome = serde_json::from_slice(&wire).unwrap();
        let reply = NetProcess::plausible_reply(
            NetReply {
                outcome,
                ring: None,
                stream_end: None,
                redirects: None,
            },
            "https://site.test/",
            &[],
        );
        let (seen, request) = reported();
        request.finish(&reply.outcome);
        assert_eq!(*seen.0.lock(), vec!["failed"]);
        assert!(matches!(
            outcome_to_result(reply),
            Err(NetError::BodyTooLarge { max: 1024 })
        ));
    }

    /// A reply's strings and headers are the child's: cut where cutting keeps
    /// the meaning, refused whole where it would not.
    #[test]
    fn a_reply_is_bounded_on_receipt() {
        let ok = |status_text: String, final_url: String, headers: HeaderList| NetReply {
            outcome: FetchOutcome::Ok {
                status: 200,
                status_text,
                final_url,
                headers,
                body: Vec::new(),
                peer_addr: None,
                opaque: false,
                certificates: Vec::new(),
            },
            ring: None,
            stream_end: None,
            redirects: None,
        };
        let url = "https://site.test/".to_string();
        let failed = |reply: NetReply| match reply.outcome {
            FetchOutcome::Error(message) => message,
            other => panic!("not refused: {other:?}"),
        };

        let reply =
            NetProcess::plausible_reply(ok("x".repeat(MAX_EVENT_STRING * 2), url.clone(), Vec::new()), &url, &[]);
        match reply.outcome {
            FetchOutcome::Ok { status_text, .. } => assert_eq!(status_text.len(), MAX_EVENT_STRING),
            other => panic!("refused: {other:?}"),
        }

        let many: HeaderList = (0..=MAX_REPLY_HEADERS)
            .map(|i| (format!("x-{i}"), b"v".to_vec()))
            .collect();
        assert!(failed(NetProcess::plausible_reply(
            ok("OK".into(), url.clone(), many),
            &url,
            &[]
        ))
        .contains("headers"));

        let heavy = vec![("x-big".to_string(), vec![b'v'; MAX_REPLY_HEADER_BYTES])];
        assert!(failed(NetProcess::plausible_reply(
            ok("OK".into(), url.clone(), heavy),
            &url,
            &[]
        ))
        .contains("headers"));

        let long = format!("https://site.test/{}", "a".repeat(MAX_REPLY_URL));
        assert!(failed(NetProcess::plausible_reply(
            ok("OK".into(), long, Vec::new()),
            &url,
            &[]
        ))
        .contains("final url"));

        let error = NetReply::error("e".repeat(MAX_EVENT_STRING * 2));
        assert_eq!(
            failed(NetProcess::plausible_reply(error, &url, &[])).len(),
            MAX_EVENT_STRING
        );
    }

    /// An engine protocol's reply passes only on the server it was asked: a
    /// redirect it follows stays there (gemini), so a request cannot end on
    /// another server's URL, and a web request cannot end on one at all.
    #[cfg(feature = "gopher")]
    #[test]
    fn an_own_protocol_reply_ends_where_it_was_asked() {
        let ok = |final_url: &str| NetReply {
            outcome: FetchOutcome::Ok {
                status: 200,
                status_text: "OK".into(),
                final_url: final_url.into(),
                headers: Vec::new(),
                body: Vec::new(),
                peer_addr: None,
                opaque: false,
                certificates: Vec::new(),
            },
            ring: None,
            stream_end: None,
            redirects: None,
        };
        let passes_listed = |final_url: &str, requested: &str, mirrors: &[&str]| {
            let mirrors: Vec<String> = mirrors.iter().map(|m| m.to_string()).collect();
            !matches!(
                NetProcess::plausible_reply(ok(final_url), requested, &mirrors).outcome,
                FetchOutcome::Error(_)
            )
        };
        let passes = |final_url: &str, requested: &str| passes_listed(final_url, requested, &[]);
        assert!(passes("gopher://h/1/", "gopher://h/1/"));
        assert!(passes("gopher://H/0/other", "gopher://h/1/"));
        assert!(!passes("gopher://127.0.0.1:6379/1/", "gopher://h/1/"));
        assert!(!passes("gopher://h:71/1/", "gopher://h/1/"));
        #[cfg(feature = "finger")]
        assert!(!passes("finger://h/bob", "gopher://h/1/"));
        assert!(!passes("gopher://h/1/", "https://site.test/"));
        assert!(!passes("file:///etc/passwd", "file:///etc/passwd"));
        // A navigation from a menu may end on a mirror the menu declared for the item, and on
        // no other server.
        let listed = ["gopher://mirror.test:7070/1/"];
        assert!(passes_listed("gopher://mirror.test:7070/1/", "gopher://h/1/", &listed));
        assert!(passes_listed(
            "gopher://mirror.test:7070/1/#top",
            "gopher://h/1/",
            &listed
        ));
        assert!(!passes_listed("gopher://other.test/1/", "gopher://h/1/", &listed));
        assert!(!passes_listed("gopher://mirror.test:7070/1/", "gopher://h/1/", &[]));
        assert!(!passes_listed(
            "gopher://mirror.test:7070/1/",
            "gopher://h/0/x",
            &["gopher://mirror.test:7070/0/x"]
        ));
        assert!(!passes_listed(
            "file:///etc/passwd",
            "gopher://h/1/",
            &["file:///etc/passwd"]
        ));
        // A protocol that holds each server to its pin may end on another server.
        #[cfg(feature = "gemini")]
        {
            assert!(passes("gemini://other.test:7000/x", "gemini://h/"));
            assert!(!passes("gopher://h/1/", "gemini://h/"));
        }
    }

    /// The broker's own answers wait for one thread, so many at once; past the queue it says
    /// so, and the reader closes the link rather than start another thread.
    #[test]
    fn the_brokers_own_dns_fallback_answers_are_bounded() {
        let answers = FallbackAnswers::start().unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (taken_tx, taken) = std::sync::mpsc::channel::<()>();
        // The thread is busy with this one, as with a child that does not read.
        let first = taken_tx.clone();
        assert!(answers.send(move || {
            first.send(()).unwrap();
            let _ = held.recv();
        }));
        taken.recv().unwrap();
        assert!(answers.send(move || taken_tx.send(()).unwrap()));
        for _ in 1..MOST_QUEUED_FALLBACK_ANSWERS {
            assert!(answers.send(|| {}));
        }
        assert!(!answers.send(|| {}));
        release.send(()).unwrap();
        // The next one is taken off the queue: there is room again.
        taken.recv().unwrap();
        assert!(answers.send(|| {}));
    }

    /// A link with the broker's reader at one end, which has `dns_fallback` and nothing else.
    struct ReaderLink {
        /// The broker's writer.
        tx: Arc<Mutex<EndpointTx>>,
        child_tx: EndpointTx,
        child_rx: gosub_ipc::EndpointRx,
        /// Whether the reader still reads.
        alive: Arc<AtomicBool>,
    }

    #[allow(clippy::unwrap_used)] // test-only
    fn reader_link(dns_fallback: DnsFallback) -> ReaderLink {
        let (ours, theirs) = gosub_ipc::channel::Channel::pair().unwrap();
        let (tx, rx) = gosub_ipc::Endpoint::from_channel(ours).unwrap().split();
        let (child_tx, child_rx) = gosub_ipc::Endpoint::from_channel(theirs).unwrap().split();
        let (tx, alive) = (Arc::new(Mutex::new(tx)), Arc::new(AtomicBool::new(true)));
        let (ready_tx, _) = std::sync::mpsc::sync_channel::<()>(1);
        start_reader(
            rx,
            Arc::clone(&tx),
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::default(),
            dns_fallback,
            ready_tx,
            Arc::clone(&alive),
        )
        .unwrap();
        ReaderLink {
            tx,
            child_tx,
            child_rx,
            alive,
        }
    }

    /// The question the child asks as `id`.
    fn ask(id: u64) -> FromNet {
        let question = gosub_dns::FallbackQuestion {
            server: "dns.test".into(),
            host: format!("n{id}.test"),
            reason: crate::net::dns_fallback::DnsFallbackReason::Unreachable,
            proxy: false,
        };
        FromNet::AskDnsFallback { id, question }
    }

    /// A child that asks past the queue without reading its answers loses the link.
    #[test]
    fn a_child_that_does_not_read_its_dns_fallback_answers_loses_the_link() {
        let ReaderLink {
            tx,
            mut child_tx,
            child_rx,
            alive,
        } = reader_link(None);
        // The writer is held, as by an answer stuck on a child that does not read.
        let held = tx.lock();
        // No prompt: each question is answered no by the broker.
        for id in 1..=(MOST_QUEUED_FALLBACK_ANSWERS as u64 + 4) {
            if child_tx.send(&ask(id)).is_err() {
                break;
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while alive.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!alive.load(Ordering::Acquire), "the broker still reads the link");
        assert!(!child_rx.peer_alive(), "the link stayed open for the child");
        drop(held);
    }

    /// A DNS fallback question past the ones the broker keeps is answered no, so the network
    /// process's resolver does not wait for it; the ones kept wait for the user.
    #[test]
    fn a_dns_fallback_question_past_the_cap_is_answered_no() {
        let prompt = Arc::new(DnsFallbackPrompt::default());
        prompt.set_enabled(true);
        let (events, _events_rx) = tokio::sync::broadcast::channel(16);
        let ReaderLink {
            mut child_tx,
            mut child_rx,
            ..
        } = reader_link(Some((prompt, events)));
        let (answers_tx, answers) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(msg) = child_rx.recv::<ToNet>() {
                let _ = answers_tx.send(msg);
            }
        });
        for id in 1..=MOST_DNS_FALLBACK_QUESTIONS as u64 + 1 {
            child_tx.send(&ask(id)).unwrap();
        }
        let answer = answers.recv_timeout(std::time::Duration::from_secs(5));
        assert!(
            matches!(
                answer,
                Ok(ToNet::DnsFallback { id, answer: DnsFallbackAnswer::Deny }) if id == MOST_DNS_FALLBACK_QUESTIONS as u64 + 1
            ),
            "{answer:?}"
        );
        assert!(answers.recv_timeout(std::time::Duration::from_millis(200)).is_err());
    }

    /// Two resolvers of the network process ask at once: a navigation follows the answer to the
    /// question its own lookup waits for, in either order, and not the other one's. One whose
    /// question is taken back is not started again.
    #[test]
    fn a_navigation_follows_its_own_question_over_the_link() {
        use crate::engine::types::{NavigationId, TabMessage};
        use crate::net::dns_fallback::FailedTab;
        use crate::tab::TabId;
        use DnsFallbackAnswer::{Deny, UntilRecovered};

        /// Waits for what the reader does with a message.
        fn until<T>(what: &str, mut get: impl FnMut() -> Option<T>) -> T {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Some(got) = get() {
                    return got;
                }
                assert!(std::time::Instant::now() < deadline, "{what}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        // The answers to the question of new-dns.test, which the lookup waits for, and to that
        // of old-dns.test; `None` takes it back.
        for (own, other, started) in [
            (Some(UntilRecovered), Deny, true),
            (Some(Deny), UntilRecovered, false),
            (None, UntilRecovered, false),
        ] {
            for own_first in [true, false] {
                let what = format!("own {own:?}, other {other:?}, own first {own_first}");
                let prompt = Arc::new(DnsFallbackPrompt::default());
                prompt.set_enabled(true);
                let (events, _events_rx) = tokio::sync::broadcast::channel(16);
                let ReaderLink {
                    mut child_tx,
                    child_rx: _child_rx,
                    ..
                } = reader_link(Some((Arc::clone(&prompt), events.clone())));
                let servers = ["new-dns.test", "old-dns.test"];
                for id in if own_first { [0, 1] } else { [1, 0] } {
                    let question = gosub_dns::FallbackQuestion {
                        server: servers[id].into(),
                        host: "a.test".into(),
                        reason: gosub_dns::FallbackReason::Unreachable,
                        proxy: false,
                    };
                    let id = id as u64;
                    child_tx.send(&FromNet::AskDnsFallback { id, question }).unwrap();
                }
                child_tx
                    .send(&FromNet::DnsFallbackPending {
                        host: "a.test".into(),
                        server: servers[0].into(),
                        reason: gosub_dns::FallbackReason::Unreachable,
                    })
                    .unwrap();
                let (tab, mut commands) = tokio::sync::mpsc::channel(4);
                let error = format!("host a.test did not resolve: {}", gosub_dns::FALLBACK_PENDING);
                let (tab_id, nav_id) = (TabId::new(), NavigationId::new());
                until(&what, || {
                    let failed = FailedTab {
                        nav_id,
                        tx: tab.downgrade(),
                    };
                    prompt.note_failed(tab_id, &error, failed).then_some(())
                });
                if own.is_none() {
                    child_tx.send(&FromNet::DnsFallbackWithdrawn { id: 0 }).unwrap();
                    until(&what, || {
                        let told = prompt.question(&events)?;
                        (told.server == servers[1] && prompt.waiting_tabs() == 0).then_some(())
                    });
                }
                while let Some(told) = prompt.question(&events) {
                    let answer = if told.server == servers[0] { own.unwrap() } else { other };
                    prompt.answer(told.token, answer, &events);
                    // No runtime here, so the tab is told before `answer` returns.
                    let retried =
                        matches!(commands.try_recv(), Ok(TabMessage::RetryAfterDnsFallback(id)) if id == nav_id);
                    assert_eq!(retried, started && told.server == servers[0], "{what}: {}", told.server);
                }
                assert_eq!(prompt.waiting_tabs(), 0, "{what}");
            }
        }
    }

    /// Pin answers past the cap get no slot until one in flight is sent.
    #[test]
    fn pin_answers_in_flight_are_bounded() {
        let slots = PinAnswerSlots::default();
        let mut taken: Vec<_> = (0..MOST_PIN_ANSWERS).map(|_| slots.take().expect("a slot")).collect();
        assert!(slots.take().is_none());
        taken.pop();
        let again = slots.take();
        assert!(again.is_some());
        assert!(slots.take().is_none(), "one given back, one taken");
    }

    /// The certificates a reply reports pass only as pins, no more than one request reaches.
    #[test]
    fn reported_certificates_are_pins_and_few() {
        use crate::net::process::protocol::SeenCertificate;
        let ok = |certificates: Vec<SeenCertificate>| NetReply {
            outcome: FetchOutcome::Ok {
                status: 200,
                status_text: "OK".into(),
                final_url: "gemini://h/".into(),
                headers: Vec::new(),
                body: Vec::new(),
                peer_addr: None,
                opaque: false,
                certificates,
            },
            ring: None,
            stream_end: None,
            redirects: None,
        };
        let seen = |host: &str, pin: &str| SeenCertificate {
            host: host.into(),
            port: 1965,
            pin: pin.into(),
        };
        let pin = crate::net::protocols::known_hosts::CertPin::of(b"cert").to_string();
        let refused = |reply: NetReply| {
            matches!(
                NetProcess::plausible_reply(reply, "gemini://h/", &[]).outcome,
                FetchOutcome::Error(e) if e.contains("malformed certificate pins")
            )
        };
        let most = crate::net::protocols::known_hosts::MOST_OTHER_SERVERS + 1;
        assert!(!refused(ok(vec![seen("h", &pin); most])));
        assert!(refused(ok(vec![seen("h", &pin); most + 1])));
        assert!(refused(ok(vec![seen("h", "nope")])));
        assert!(refused(ok(vec![seen(&"h".repeat(MAX_EVENT_STRING + 1), &pin)])));

        // A failure reports them under the same bounds.
        let failed = |certificates: Vec<SeenCertificate>| NetReply {
            outcome: FetchOutcome::Failed {
                message: "failed".into(),
                certificates,
            },
            ring: None,
            stream_end: None,
            redirects: None,
        };
        let asked = |certificates: Vec<SeenCertificate>| NetReply {
            outcome: FetchOutcome::IdentityAsked {
                url: "gemini://h/".into(),
                status: 60,
                message: String::new(),
                presented: false,
                certificates,
            },
            ring: None,
            stream_end: None,
            redirects: None,
        };
        assert!(!refused(failed(vec![seen("h", &pin)])));
        assert!(refused(failed(vec![seen("h", "nope")])));
        assert!(!refused(asked(vec![seen("h", &pin)])));
        assert!(refused(asked(vec![seen("h", &pin); most + 1])));
    }

    /// A changed certificate's report passes only with a pin's text form as what was seen:
    /// it is what the user may be asked to trust.
    #[test]
    fn a_changed_certificate_names_a_pin() {
        let changed = |seen: &str| NetReply {
            outcome: FetchOutcome::CertificateChanged {
                message: "x".repeat(MAX_EVENT_STRING * 2),
                seen: seen.into(),
                certificates: Vec::new(),
            },
            ring: None,
            stream_end: None,
            redirects: None,
        };
        let url = "gemini://h.test/";
        let pin = crate::net::protocols::known_hosts::CertPin::of(b"cert").to_string();
        match NetProcess::plausible_reply(changed(&pin), url, &[]).outcome {
            FetchOutcome::CertificateChanged { message, seen, .. } => {
                assert_eq!(seen, pin);
                assert_eq!(message.len(), MAX_EVENT_STRING);
            }
            other => panic!("refused: {other:?}"),
        }
        assert!(matches!(
            NetProcess::plausible_reply(changed("AB:CD"), url, &[]).outcome,
            FetchOutcome::Error(e) if e.contains("malformed certificate pin")
        ));
    }

    /// What a request's observer was told, by kind.
    #[derive(Default)]
    struct Recorded(Mutex<Vec<&'static str>>);

    impl NetObserver for Recorded {
        fn on_event(&self, event: crate::net::events::NetEvent) {
            use crate::net::events::NetEvent;
            self.0.lock().push(match event {
                NetEvent::Finished { .. } => "finished",
                NetEvent::Failed { .. } => "failed",
                NetEvent::Cancelled { .. } => "cancelled",
                NetEvent::Progress { .. } => "progress",
                NetEvent::DnsResolved { .. } => "dns",
                NetEvent::Started { .. } => "started",
                NetEvent::Retrying { .. } => "retrying",
                _ => "other",
            });
        }
    }

    fn reported() -> (Arc<Recorded>, ReportedRequest) {
        let seen = Arc::new(Recorded::default());
        let request = ReportedRequest::new(seen.clone(), "https://site.test/".into(), 0);
        (seen, request)
    }

    /// A terminal event whose URL cannot be read still ends the request: it
    /// claims the end, so nothing else would.
    #[test]
    fn an_unreadable_end_still_ends_the_request() {
        let (seen, request) = reported();
        request.on_wire(NetEventWire::Finished {
            received_bytes: 1,
            elapsed_us: 1,
            url: "not a url".into(),
        });
        assert!(request.is_done());
        assert_eq!(*seen.0.lock(), vec!["failed"]);
    }

    /// A fetch dropped before its reply ends its request as a cancel would:
    /// the embedder sees it cancelled, and neither the reply slot nor the
    /// request stays registered. One that got its reply leaves that to `fetch`.
    #[test]
    fn a_dropped_fetch_ends_its_request() {
        let registration = |request: &Arc<ReportedRequest>, armed: bool| {
            let reported: Reported = Arc::new(Mutex::new(HashMap::new()));
            let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
            reported.lock().insert(7, Arc::clone(request));
            pending.lock().insert(7, tokio::sync::oneshot::channel().0);
            let guard = Registration {
                tag: 7,
                request: Some(Arc::clone(request)),
                reported: Arc::clone(&reported),
                pending: Arc::clone(&pending),
                tx: Arc::new(Mutex::new(EndpointTx::Broken)),
                armed,
            };
            (guard, reported, pending)
        };

        let (seen, request) = reported();
        let request = Arc::new(request);
        request.on_wire(NetEventWire::Started {
            url: "https://site.test/".into(),
        });
        let (guard, reported_map, pending) = registration(&request, true);
        drop(guard);
        assert!(reported_map.lock().is_empty() && pending.lock().is_empty());
        assert_eq!(*seen.0.lock(), vec!["started", "cancelled"]);

        let (seen, request) = reported();
        let request = Arc::new(request);
        let (guard, reported_map, pending) = registration(&request, false);
        drop(guard);
        assert_eq!((reported_map.lock().len(), pending.lock().len()), (1, 1));
        assert!(seen.0.lock().is_empty());
    }

    /// The reply and the child's terminal event can arrive in either order,
    /// from two threads; either way the request closes, so the reader lets go
    /// of it. Both orders go through the one state, which is what keeps a
    /// reply that lands between the two halves of the other from being lost.
    #[test]
    fn a_reply_and_a_terminal_event_close_the_request_in_either_order() {
        let failed = || NetEventWire::Failed {
            url: "https://site.test/".into(),
            error: crate::engine::LoadError::Connect {
                message: "refused".into(),
            },
        };
        let streaming = || FetchOutcome::Streaming {
            status: 200,
            status_text: "OK".into(),
            final_url: "https://site.test/".into(),
            headers: Vec::new(),
            peek: Vec::new(),
            peer_addr: None,
            opaque: false,
        };

        let (_, request) = reported();
        request.on_wire(failed());
        request.finish(&streaming());
        assert!(request.is_closed());

        let (_, request) = reported();
        request.finish(&streaming());
        assert!(!request.is_done(), "a streamed body is still arriving");
        request.on_wire(failed());
        assert!(request.is_closed());
    }

    /// A retried request is reported attempt by attempt, as the in-process
    /// fetcher reports it: the first attempt's failure does not swallow the
    /// retry and the attempt that follows it.
    #[test]
    fn a_retry_after_a_failed_attempt_is_reported() {
        let url = || "https://site.test/".to_string();
        let started = || NetEventWire::Started { url: url() };
        let failed = || NetEventWire::Failed {
            url: url(),
            error: crate::engine::LoadError::Connect {
                message: "refused".into(),
            },
        };
        let retrying = || NetEventWire::Retrying {
            url: url(),
            attempt: 1,
            delay_us: 1,
            reason: "refused".into(),
        };
        let finished = || NetEventWire::Finished {
            received_bytes: 1,
            elapsed_us: 1,
            url: url(),
        };

        let (seen, request) = reported();
        request.on_wire(started());
        request.on_wire(failed());
        assert!(request.is_done() && !request.is_closed(), "a retry may still follow");
        request.on_wire(retrying());
        assert!(!request.is_done());
        request.on_wire(started());
        request.on_wire(finished());
        request.finish(&FetchOutcome::Ok {
            status: 200,
            status_text: "OK".into(),
            final_url: url(),
            headers: Vec::new(),
            body: vec![1],
            peer_addr: None,
            opaque: false,
            certificates: Vec::new(),
        });
        assert!(request.is_closed());
        assert_eq!(
            *seen.0.lock(),
            vec!["started", "failed", "retrying", "started", "finished"]
        );

        // An end the broker claimed is final: a retry announced after it
        // reports nothing more.
        let (seen, request) = reported();
        request.on_wire(started());
        request.on_wire(failed());
        request.cancel();
        request.on_wire(retrying());
        request.on_wire(started());
        request.on_wire(finished());
        assert_eq!(*seen.0.lock(), vec!["started", "failed"]);

        // So is an attempt the child ended once the reply is in: no attempt
        // follows a reply.
        let (seen, request) = reported();
        request.on_wire(failed());
        request.finish(&FetchOutcome::Error("refused".into()));
        request.on_wire(retrying());
        request.on_wire(failed());
        assert!(request.is_closed());
        assert_eq!(*seen.0.lock(), vec!["failed"]);

        // Ending and reopening costs the budget, so a child repeating it does
        // not end a request without limit.
        let (seen, request) = reported();
        for _ in 0..10_000 {
            request.on_wire(failed());
            request.on_wire(retrying());
        }
        let count = seen.0.lock().iter().filter(|k| **k == "failed").count();
        assert_eq!(count, MAX_EVENTS_PER_REQUEST + 1);
    }

    /// A streamed body that ends without the child saying so is ended by the
    /// broker, the way the body ended.
    #[test]
    fn a_stream_without_a_terminal_event_is_ended_by_its_body() {
        let (seen, request) = reported();
        request.body_ended(BodyEnd::Complete(10), Duration::ZERO);
        assert_eq!(*seen.0.lock(), vec!["finished"]);

        let (seen, request) = reported();
        request.body_ended(BodyEnd::Failed("cut off".into()), Duration::ZERO);
        assert_eq!(*seen.0.lock(), vec!["failed"]);

        // The child's own end, when it comes in time, is the one reported.
        let (seen, request) = reported();
        request.on_wire(NetEventWire::Finished {
            received_bytes: 10,
            elapsed_us: 1,
            url: "https://site.test/".into(),
        });
        request.body_ended(BodyEnd::Abandoned, Duration::ZERO);
        assert_eq!(*seen.0.lock(), vec!["finished"]);
    }

    /// A child repeating events gets a request's worth through, not a flood:
    /// the completing progress once, other progress at most every interval,
    /// and at most a fixed number of anything else.
    #[test]
    fn a_flooding_child_is_held_to_a_requests_worth_of_events() {
        let (seen, request) = reported();
        for _ in 0..10_000 {
            request.on_wire(NetEventWire::Progress {
                received_bytes: 100,
                expected_length: Some(100),
                elapsed_us: 1,
            });
        }
        for i in 0..10_000u64 {
            request.on_wire(NetEventWire::Progress {
                received_bytes: i * 65_536,
                expected_length: None,
                elapsed_us: 1,
            });
        }
        for _ in 0..10_000 {
            request.on_wire(NetEventWire::DnsResolved {
                host: "site.test".into(),
                elapsed_us: 1,
                addr_count: 1,
                addrs: vec!["192.0.2.1:0".parse().unwrap()],
                source: None,
                cached: false,
            });
        }
        let seen = seen.0.lock();
        let count = |kind| seen.iter().filter(|k| **k == kind).count();
        assert_eq!(count("dns"), MAX_EVENTS_PER_REQUEST);
        // One completing, then whatever the interval let through while the
        // loop ran - a handful, not ten thousand.
        assert!(count("progress") < 50, "{} progress events", count("progress"));
    }

    /// The body's consumer attaches after the head has already crossed the
    /// ring; it must still see every byte.
    #[test]
    fn a_streamed_body_is_whole_for_a_late_subscriber() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let body: Vec<u8> = (0..300 * 1024).map(|i| (i % 253) as u8).collect();
        let (mut producer, fd) = gosub_ipc::ring::RingProducer::create(64 * 1024).unwrap();
        let expected = body.clone();
        // The ring is smaller than the body: the producer blocks until the
        // consumer drains, exactly as the network process would.
        let writer = std::thread::spawn(move || {
            producer.write_all(&body).unwrap();
            producer.finish();
        });
        let shared = {
            let _in_rt = rt.enter();
            drain_ring(fd, None)
        };
        // Late, as the real consumer is: the head of the body is in the ring,
        // and the consumer thread has had every chance to read it.
        std::thread::sleep(Duration::from_millis(200));
        let got = rt.block_on(async move {
            let mut stream = shared.subscribe_stream();
            let mut got = Vec::new();
            while let Some(chunk) = stream.next().await {
                got.extend_from_slice(&chunk.expect("a body chunk"));
            }
            got
        });
        writer.join().unwrap();
        assert_eq!(got.len(), expected.len(), "the late subscriber missed part of the body");
        assert_eq!(got, expected);
    }
}

/// A failure that came from (or about) the network process, as the engine's own
/// error type. `Other` because the cause is a broker↔child protocol problem
/// rather than any of the transport-specific variants.
pub fn net_error(msg: impl Into<String>) -> NetError {
    NetError::Other(std::sync::Arc::new(anyhow::anyhow!(msg.into())))
}
