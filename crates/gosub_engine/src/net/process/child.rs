//! The network process: the only part of the engine that may open a socket.
//!
//! What only Linux can do - pass a ring fd for a streamed body, hold a direct
//! line to the cookie vault - lives in `platform`; the same API elsewhere
//! declines, so this file has no platform branches of its own.

use crate::net::dns_chains::DnsChains;
use crate::net::emitter::null_emitter::NullEmitter;
use crate::net::fetcher::Fetcher;
use crate::net::process::protocol::{
    flatten_headers, rebuild_headers, CookieScope, FetchOutcome, FromNet, NetEventWire, NetFetch, PinAnswer,
    RequestTag, SeenCertificate, ToNet,
};
use crate::net::protocols::known_hosts::CertPin;
use crate::net::resettable_fetcher::ResettableFetcher;
use crate::net::ssrf::{AddressSpace, ProxyNames};
use crate::net::types::{FetchRequest, FetchResult, NetError, RequestBody};
use crate::zone::DnsCache;
use gosub_ipc::Endpoint;
use gosub_sonar::net::tls::TlsError;
use http::Method;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use url::Url;

#[cfg(target_os = "linux")]
#[path = "child/linux.rs"]
mod platform;
#[cfg(not(target_os = "linux"))]
#[path = "child/portable.rs"]
mod platform;

use platform::{Streamed, VaultLink};

/// How long a shutdown drain waits for in-flight requests before giving up.
/// Shorter than the broker's `SHUTDOWN_GRACE`, so a draining child exits on
/// its own rather than being killed mid-drain.
const DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// Run as the network process until the broker disconnects or says to stop.
pub fn serve(link: Endpoint, vault: Option<Endpoint>) -> i32 {
    // A vault that stops answering must cost one request its cookies, not
    // wedge every request behind the mutex.
    let vault: Arc<Mutex<Option<VaultLink>>> = Arc::new(Mutex::new(vault.map(VaultLink::new)));
    gosub_sandbox::capture_process_title_region();
    gosub_sandbox::set_process_title("gosub-net", "gosub: network process");

    // Ready the system resolver *now*, while this process may still open what it
    // needs: glibc `dlopen`s its NSS modules on first use, macOS connects to
    // mDNSResponder. The sandbox denies both: names would resolve without them, or
    // not at all. Same shape as the font warm-up in the renderer: do the thing that
    // needs the privilege before dropping it.
    gosub_sandbox::preload_resolver();

    // Read-only, and only these: the resolver configuration and the trust store.
    // A network stack that cannot read them cannot resolve a name or verify a
    // certificate, so denying files outright (as a renderer is) is not an option
    // here - the paths are scoped instead. Before the runtime: Landlock binds
    // this thread and the threads created after it, and the runtime's workers,
    // where every response is parsed, would otherwise start unscoped.
    let paths = gosub_sandbox::net_filesystem_paths();
    let fs_allow: Vec<(&std::path::Path, bool)> = paths.iter().map(|p| (p.as_path(), false)).collect();
    gosub_sandbox::scope_net_filesystem(&fs_allow);

    // Built before the seccomp half, which covers its threads too (TSYNC):
    // building it makes syscalls the allowlist has no reason to carry.
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[net] could not start a runtime: {e}");
            return 1;
        }
    };
    gosub_sandbox::lock_down_net();

    // Requests run concurrently: each Fetch is spawned onto the runtime and
    // replies through the shared writer, tagged, so a slow response never
    // holds up the ones behind it. The broker bounds how many are in flight.
    let (link_tx, mut link_rx) = link.split();
    let link_tx = Arc::new(Mutex::new(link_tx));
    // How much body each request in flight wants previewed, by tag; what the
    // observer answers when the response headers are in.
    let previews: Arc<Mutex<HashMap<RequestTag, usize>>> = Arc::new(Mutex::new(HashMap::new()));

    // The vault ticket of each request in flight that has one, by tag; what
    // the fetcher's cookie hooks ask the vault under, hop by hop.
    let tickets: Tickets = Arc::new(Mutex::new(HashMap::new()));
    // The cookies the broker attached to each request in flight without a
    // ticket, by tag; what the fetcher's cookie hooks answer with instead.
    let attached: Attached = Arc::new(Mutex::new(HashMap::new()));

    // The broker's `net.*` and `dns.*` settings come first: without them the fetchers
    // would go out with sonar's own user agent and limits, not the engine's, and resolve
    // names the way the broker was told not to.
    let asker = Arc::new(LinkAsker::new(Arc::clone(&link_tx)));
    // The broker hears the names a lookup failed on waiting for the answer before the reply of
    // the request: both go over this link, in order.
    let note: crate::net::dns_chains::NotePending = {
        let link_tx = Arc::clone(&link_tx);
        Arc::new(move |host, server, reason| {
            let _ = link_tx.lock().send(&FromNet::DnsFallbackPending {
                host: host.to_string(),
                server: server.to_string(),
                reason,
            });
        })
    };
    let settings = match link_rx.recv::<ToNet>() {
        Ok(ToNet::Configure(settings)) => *settings,
        Ok(_) => {
            eprintln!("[net] the broker sent a request before the fetcher settings");
            return 1;
        }
        Err(_) => return 0,
    };
    crate::net::protocols::socks::use_proxies(settings.proxy.for_protocols());
    let (config, dns) = configured(&settings, Some(asker.clone()), note);
    // In-process, `EngineNetContext` turns the fetcher's events into engine
    // events and resolves request references against engine state. This
    // process holds no tab map, no jar, no event bus, so its observer sends
    // each event back over the link tagged for its request, and the broker's
    // own observer for that request takes it from there. Its cookie hooks
    // keep no jar either: they ask the vault, under the request's ticket.
    let build = |reach: AddressSpace, dns_cache: DnsCache| {
        Fetcher::new(
            crate::net::fetcher::reach_config(&config, reach, &dns.get(dns_cache)),
            Arc::new(NetProcessContext {
                reach,
                proxies: ProxyNames::of(&config.proxy),
                dns: dns.get(dns_cache),
                link_tx: Arc::clone(&link_tx),
                previews: Arc::clone(&previews),
                vault: Arc::clone(&vault),
                tickets: Arc::clone(&tickets),
                attached: Arc::clone(&attached),
            }),
        )
        .map(ResettableFetcher::new)
    };
    // One fetcher per address space a document can be in (see `net::ssrf`):
    // loopback reaches anything the user navigates to, local refuses loopback,
    // public refuses both. Each twice: with the DNS cache and without it, as
    // zones choose; this process serves every zone. The broker says which
    // serves a request.
    //
    // None with a proxy variable or a system proxy that is not usable: every http(s) request
    // then fails, saying why. Ending the process would have the broker go on without one. The
    // engine's own protocols need no fetcher, and judge `ALL_PROXY` for themselves.
    let unusable_proxy = settings.proxy.unusable();
    let caches: &[DnsCache] = match unusable_proxy {
        Some(_) => &[],
        None => &[DnsCache::Shared, DnsCache::Off],
    };
    let mut fetchers = Vec::new();
    for &dns_cache in caches {
        for reach in [AddressSpace::Loopback, AddressSpace::Local, AddressSpace::Public] {
            match build(reach, dns_cache) {
                Ok(fetcher) => fetchers.push(((reach, dns_cache), fetcher)),
                Err(e) => {
                    eprintln!("[net] could not build the fetcher: {e}");
                    return 1;
                }
            }
        }
    }
    let fetchers: HashMap<(AddressSpace, DnsCache), ResettableFetcher> = fetchers.into_iter().collect();

    let shutdown = CancellationToken::new();
    // `run` opens each queue as it is called, before the loops are handed to the runtime.
    let loops: Vec<_> = fetchers
        .values()
        .map(|fetcher| fetcher.get().run(shutdown.clone()))
        .collect();
    runtime.spawn(async move {
        futures_util::future::join_all(loops).await;
    });

    let cancels: Arc<Mutex<HashMap<RequestTag, CancellationToken>>> = Arc::new(Mutex::new(HashMap::new()));
    let pin_answers: PinAnswers = Arc::new(Mutex::new(HashMap::new()));
    let tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

    // A read error ends the loop: it means the broker went away, which is a
    // normal end - the network process exists only to serve it.
    let mut drain = false;
    while let Ok(msg) = link_rx.recv::<ToNet>() {
        match msg {
            // Taken once, before the fetchers were built; they keep it.
            ToNet::Configure(_) => {}
            ToNet::Ping => {
                if link_tx.lock().send(&FromNet::Pong).is_err() {
                    break;
                }
            }
            ToNet::Shutdown => {
                drain = true;
                break;
            }
            ToNet::Cancel(tag) => {
                if let Some(token) = cancels.lock().remove(&tag) {
                    token.cancel();
                }
            }
            ToNet::Pin { tag, answer } => {
                if let Some(waiter) = pin_answers.lock().remove(&tag) {
                    let _ = waiter.send(answer);
                }
            }
            // Requests in flight finish on their connection and their resolver; the next
            // ones resolve again, through the new one. A fetcher that cannot drop its
            // connections now does it before its next request.
            ToNet::Dns(config) => {
                dns.replace(settings.dns_chains(&config, Some(asker.clone())));
                for fetcher in fetchers.values() {
                    if let Err(e) = fetcher.reset_connections() {
                        eprintln!("[net] could not drop the pooled connections: {e}");
                    }
                }
            }
            ToNet::FlushDns => dns.flush(),
            ToNet::DnsFallback { id, answer } => asker.answered(id, answer),
            // On a runtime worker, not here: requests run there, so that is
            // where the confinement has to hold. The main thread proved
            // nothing about them once - it reported Landlock active while
            // the workers, started before it, ran without it.
            ToNet::Audit { tag } => {
                let link_tx = link_tx.clone();
                runtime.spawn(async move {
                    let report = platform::escape_audit();
                    let _ = link_tx.lock().send(&FromNet::Audit { tag, report });
                });
            }
            // The vault was respawned: its new line follows on the link.
            ToNet::VaultLine => match platform::adopt_vault_line(&mut link_rx) {
                Ok(line) => *vault.lock() = Some(line),
                Err(e) => eprintln!("[net] the new vault line did not arrive: {e}"),
            },
            ToNet::Fetch(fetch) => {
                let fetch = *fetch;
                let tag = fetch.tag;
                let token = CancellationToken::new();
                cancels.lock().insert(tag, token.clone());
                let previews = Arc::clone(&previews);
                let fetcher = fetchers
                    .get(&(fetch.reach, fetch.dns_cache))
                    .map(ResettableFetcher::get)
                    .ok_or_else(|| unusable_proxy.clone().unwrap_or_default());
                let link_tx = link_tx.clone();
                let cancels = cancels.clone();
                let tickets = tickets.clone();
                let attached = attached.clone();
                let pin_answers = pin_answers.clone();
                let dns = dns.get(fetch.dns_cache);
                // A scheme the engine speaks itself goes to its own client, not the fetcher.
                let protocol = fetch
                    .url
                    .split_once(':')
                    .and_then(|(scheme, _)| crate::net::protocols::lookup(scheme));
                let handle = runtime.spawn(async move {
                    let performed = match protocol {
                        Some(protocol) => perform_protocol(protocol, fetch, token, &link_tx, &pin_answers, &dns).await,
                        None => match &fetcher {
                            Ok(fetcher) => perform(fetcher, fetch, token, &tickets, &attached, &previews).await,
                            Err(why) => Performed::Done(FetchOutcome::Error(why.clone())),
                        },
                    };
                    cancels.lock().remove(&tag);
                    match performed {
                        Performed::Done(outcome) => {
                            let mut link_tx = link_tx.lock();
                            let Some(outcome) = share_large_body(&mut link_tx, tag, outcome) else {
                                return;
                            };
                            if let Err(e) = link_tx.send(&FromNet::Reply { tag, outcome }) {
                                // A reply the link cannot carry (a body past the frame cap)
                                // is refused before any of it is written, so the link is
                                // still good: answer with an error rather than leave the
                                // broker waiting out its timeout for a reply that never
                                // comes. Any other write error means the broker went away,
                                // which the recv loop notices and ends the process on.
                                if e.kind() == std::io::ErrorKind::InvalidData {
                                    let outcome = FetchOutcome::Error(format!(
                                        "response too large to cross the process boundary: {e}"
                                    ));
                                    let _ = link_tx.send(&FromNet::Reply { tag, outcome });
                                }
                            }
                        }
                        Performed::Streaming(streamed) => streamed.deliver(tag, &link_tx).await,
                    }
                });
                let mut tasks = tasks.lock();
                tasks.retain(|h| !h.is_finished());
                tasks.push(handle);
            }
        }
    }

    // Shutdown promises to finish in-flight work (see `ToNet::Shutdown`): stop
    // reading (done - the loop ended), then flush what is still running so its
    // replies reach the broker. Bounded: the broker kills a child that lingers.
    if drain {
        let pending: Vec<_> = std::mem::take(&mut *tasks.lock());
        runtime.block_on(async {
            let _ = tokio::time::timeout(DRAIN_GRACE, futures_util::future::join_all(pending)).await;
        });
    }

    shutdown.cancel();
    0
}

/// Largest body a [`FetchOutcome::Ok`] carries in-band: half a frame, leaving
/// the head room. Past it the frame cannot be sent at all.
#[cfg(target_os = "linux")]
const MAX_IN_BAND_BODY: usize = gosub_ipc::MAX_FRAME_LEN as usize / 2;

/// Send a buffered body too large for one frame as [`FromNet::SharedReply`] and a
/// sealed memfd behind it, under the one hold of `link_tx` so nothing comes in
/// between. `None` once sent; otherwise the outcome to send as it is - in-band,
/// or, where no memfd can carry it, an error the link can.
#[cfg(target_os = "linux")]
fn share_large_body(
    link_tx: &mut gosub_ipc::EndpointTx,
    tag: RequestTag,
    outcome: FetchOutcome,
) -> Option<FetchOutcome> {
    let FetchOutcome::Ok {
        status,
        status_text,
        final_url,
        headers,
        body,
        peer_addr,
        opaque,
        certificates,
    } = outcome
    else {
        return Some(outcome);
    };
    if body.len() <= MAX_IN_BAND_BODY {
        return Some(FetchOutcome::Ok {
            status,
            status_text,
            final_url,
            headers,
            body,
            peer_addr,
            opaque,
            certificates,
        });
    }
    let len = body.len();
    let fd = match gosub_ipc::shm::create_sealed_blob(len, |buf| buf.copy_from_slice(&body)) {
        Ok(fd) => fd,
        Err(e) => {
            return Some(FetchOutcome::Error(format!(
                "a {len}-byte response cannot cross the process boundary: {e}"
            )))
        }
    };
    let head = FromNet::SharedReply {
        tag,
        status,
        status_text,
        final_url,
        headers,
        peer_addr,
        opaque,
        len: len as u64,
        certificates,
    };
    // A write error means the broker went away; the recv loop ends the process.
    if link_tx.send(&head).is_ok() {
        if let Err(e) = link_tx.send_fd(std::os::fd::AsRawFd::as_raw_fd(&fd)) {
            fd_never_followed(&e);
        }
    }
    None
}

/// A head that announced an fd went out and the fd did not. The broker's reader
/// now waits for an fd that will never come, then reads the next frame as one,
/// and no later message puts the link back in step. Closing this end does not
/// close the link (the recv loop holds the socket too), so the process ends:
/// the broker sees the link close and fails what was in flight.
#[cfg(target_os = "linux")]
fn fd_never_followed(e: &std::io::Error) -> ! {
    eprintln!("[net] an fd announced to the broker could not be sent ({e}); the link is out of step, exiting");
    std::process::exit(1)
}

/// No memfd to share a body through: every outcome goes as it is, and one past
/// the frame cap is answered with an error.
#[cfg(not(target_os = "linux"))]
fn share_large_body(_: &mut gosub_ipc::EndpointTx, _: RequestTag, outcome: FetchOutcome) -> Option<FetchOutcome> {
    Some(outcome)
}

/// The network process has no engine around it: no jar, no tabs. Its events
/// go back over the link to the broker's observer of the request; its cookie
/// hooks ask the vault under the request's ticket; what it does enforce
/// itself is the per-hop URL policy of its fetchers.
struct NetProcessContext {
    reach: AddressSpace,
    /// The proxies its fetchers go through, whose names a page may not ask for.
    proxies: ProxyNames,
    /// Its fetchers' resolver, for the names the user blocked.
    dns: Arc<dyn gosub_dns::Resolver>,
    link_tx: Arc<Mutex<gosub_ipc::EndpointTx>>,
    previews: Arc<Mutex<HashMap<RequestTag, usize>>>,
    vault: Arc<Mutex<Option<VaultLink>>>,
    tickets: Tickets,
    attached: Attached,
}

/// A request's vault ticket, and how the last `Set-Cookie` it handed the
/// vault went: `(url, stored)`. The last one is the final response's when
/// that had any, which decides whether the reply may drop its cookies.
struct TicketState {
    scope: CookieScope,
    last_store: Option<(String, bool)>,
}

type Tickets = Arc<Mutex<HashMap<RequestTag, TicketState>>>;

/// The `Cookie` the broker attached to a request that has no ticket, and the
/// origin it was attached for. It reaches the fetcher through its cookie hook,
/// not as a header: a request with an initiating origin may not set `Cookie`
/// itself (Fetch §2.2.2), and the fetcher removes it.
type Attached = Arc<Mutex<HashMap<RequestTag, (url::Origin, String)>>>;

impl NetProcessContext {
    /// The ticket of the request `reference` names, if it has one.
    fn scope_of(&self, reference: gosub_sonar::RequestReference) -> Option<(RequestTag, CookieScope)> {
        let gosub_sonar::RequestReference::Tagged(tag) = reference else {
            return None;
        };
        let scope = self.tickets.lock().get(&tag)?.scope.clone();
        Some((tag, scope))
    }
}

/// The observer of one request in this process: each event the fetcher
/// reports goes over the link, tagged, to the broker.
struct LinkObserver {
    tag: RequestTag,
    link_tx: Arc<Mutex<gosub_ipc::EndpointTx>>,
    /// How much body the broker asked to see, if any.
    preview: Option<usize>,
    /// Bytes at the last progress event sent: the fetcher reports progress
    /// per read chunk, far too often to put each on the link.
    last_progress: std::sync::atomic::AtomicU64,
}

/// One progress event per this many bytes (and the one that completes the
/// body): the same rule the broker's emitter applies before the embedder.
const PROGRESS_STEP: u64 = 64 * 1024;

/// Where a page the protocol serves declares its mirrors: to the broker, on the link.
struct LinkMirrors {
    tag: RequestTag,
    link_tx: Arc<Mutex<gosub_ipc::EndpointTx>>,
}

impl crate::net::protocols::DeclareMirrors for LinkMirrors {
    fn mirror(&self, page: &Url, item: &Url, mirror: &Url) {
        let _ = self.link_tx.lock().send(&FromNet::Mirror {
            tag: self.tag,
            page: page.to_string(),
            item: item.to_string(),
            mirror: mirror.to_string(),
        });
    }
}

impl gosub_sonar::net::observer::NetObserver for LinkObserver {
    fn on_event(&self, event: crate::net::events::NetEvent) {
        use std::sync::atomic::Ordering;
        if let crate::net::events::NetEvent::Progress {
            received_bytes,
            expected_length,
            ..
        } = &event
        {
            let last = self.last_progress.load(Ordering::Relaxed);
            let complete = *expected_length == Some(*received_bytes);
            if received_bytes.saturating_sub(last) < PROGRESS_STEP && !complete {
                return;
            }
            self.last_progress.store(*received_bytes, Ordering::Relaxed);
        }
        let Some(event) = NetEventWire::from_net(&event) else {
            return;
        };
        // A link that no longer takes events no longer takes replies either;
        // the serve loop notices that and ends the process.
        let _ = self.link_tx.lock().send(&FromNet::Event { tag: self.tag, event });
    }

    fn body_capture_limit(&self, headers: &http::HeaderMap, content_length: Option<u64>) -> Option<usize> {
        self.preview
            .and_then(|cap| crate::net::emitter::capture_decision(true, cap, headers, content_length))
    }
}

impl gosub_sonar::net::fetcher_context::FetcherContext for NetProcessContext {
    fn observer_for(
        &self,
        reference: gosub_sonar::RequestReference,
        _: gosub_sonar::types::RequestId,
        _: gosub_sonar::net::types::ResourceKind,
        _: gosub_sonar::net::types::Initiator,
    ) -> Arc<dyn gosub_sonar::net::observer::NetObserver + Send + Sync> {
        // `perform` references every request by its tag; anything else the
        // fetcher asks about (nothing today) has nobody to report to.
        match reference {
            gosub_sonar::RequestReference::Tagged(tag) => Arc::new(LinkObserver {
                tag,
                link_tx: Arc::clone(&self.link_tx),
                preview: self.previews.lock().get(&tag).copied(),
                last_progress: std::sync::atomic::AtomicU64::new(0),
            }),
            _ => Arc::new(NullEmitter),
        }
    }
    // A revalidation the fetcher starts itself has no request on the broker's
    // side: reported under its tag, it would land in the row of the request it
    // refreshes, which may still be open, and could end it.
    fn background_observer_for(
        &self,
        _: gosub_sonar::RequestReference,
        _: gosub_sonar::types::RequestId,
        _: gosub_sonar::net::types::ResourceKind,
        _: gosub_sonar::net::types::Initiator,
    ) -> Arc<dyn gosub_sonar::net::observer::NetObserver + Send + Sync> {
        Arc::new(NullEmitter)
    }
    fn on_ref_active(&self, _: gosub_sonar::RequestReference) {}
    fn on_ref_done(&self, _: gosub_sonar::RequestReference) {}

    // Asked at every hop. The vault answers each in a context it works out
    // from the grant itself and the chain it has seen, so a hop this process
    // made up buys nothing the page could not have had (see
    // `cookie_vault::child::serve_net`). The hop's method only narrows it.
    fn cookies_for_hop(
        &self,
        reference: gosub_sonar::RequestReference,
        hop: &gosub_sonar::CookieHop<'_>,
    ) -> Option<String> {
        let Some((_, scope)) = self.scope_of(reference) else {
            // Without a ticket the broker attached the cookies for the URL
            // it asked for: they ride on every hop to that origin, as they
            // did as a header, and on no other.
            let gosub_sonar::RequestReference::Tagged(tag) = reference else {
                return None;
            };
            let attached = self.attached.lock();
            let (origin, cookie) = attached.get(&tag)?;
            return (hop.url.origin() == *origin).then(|| cookie.clone());
        };
        tokio::task::block_in_place(|| {
            platform::vault_cookies(&self.vault, &scope, hop.url.as_str(), hop.method.is_safe())
        })
    }

    // Two tickets get the same answers from the vault when their grants say
    // the same: zone, document, context and URL. Only then may their
    // requests share a fetch, the leader's ticket asking for both.
    fn cookie_jar_key(&self, reference: gosub_sonar::RequestReference) -> String {
        match self.scope_of(reference) {
            Some((_, scope)) => format!(
                "{} {} {} {:?} {} {}",
                scope.zone,
                scope.top_level.as_deref().unwrap_or(""),
                scope.site.as_deref().unwrap_or(""),
                scope.samesite,
                scope.navigation,
                scope.url
            ),
            // The broker's cookies are the request's own: two requests share a
            // fetch only when they carry the same.
            None => match reference {
                gosub_sonar::RequestReference::Tagged(tag) => self
                    .attached
                    .lock()
                    .get(&tag)
                    .map(|(_, cookie)| format!("attached {cookie}"))
                    .unwrap_or_default(),
                _ => String::new(),
            },
        }
    }

    fn on_cookies_received(&self, reference: gosub_sonar::RequestReference, url: &Url, values: &[&str]) {
        let Some((tag, scope)) = self.scope_of(reference) else {
            return;
        };
        let set_cookie = values.iter().map(|v| v.to_string()).collect();
        let stored =
            tokio::task::block_in_place(|| platform::vault_store(&self.vault, &scope, url.as_str(), set_cookie));
        if let Some(ticket) = self.tickets.lock().get_mut(&tag) {
            ticket.last_store = Some((url.to_string(), stored));
        }
    }

    fn is_url_allowed(&self, url: &Url) -> bool {
        match crate::net::ssrf::url_verdict(url, self.reach, &self.proxies, &*self.dns) {
            Some(reason) => {
                eprintln!("[net] blocked {url}: {reason}");
                false
            }
            None => true,
        }
    }
}

/// What `perform` produced: a reply that travels whole, or a response head
/// whose body is still arriving and will follow it (see [`Streamed`]).
enum Performed {
    Done(FetchOutcome),
    Streaming(Streamed),
}

/// Perform one request and flatten the result to something that can travel.
async fn perform(
    fetcher: &Arc<Fetcher>,
    fetch: NetFetch,
    cancel: CancellationToken,
    tickets: &Tickets,
    attached: &Attached,
    previews: &Mutex<HashMap<RequestTag, usize>>,
) -> Performed {
    let streaming = fetch.streaming && platform::STREAMING;
    // Known before the fetcher asks its observer, taken back when the
    // request is over either way.
    let tag = fetch.tag;
    if let Some(cap) = fetch.body_preview {
        previews.lock().insert(tag, cap);
    }
    if let Some(scope) = fetch.cookies.clone() {
        tickets.lock().insert(
            tag,
            TicketState {
                scope,
                last_store: None,
            },
        );
    }
    let performed = perform_inner(fetcher, fetch, cancel, tickets, attached, streaming).await;
    previews.lock().remove(&tag);
    tickets.lock().remove(&tag);
    attached.lock().remove(&tag);
    performed
}

/// What each request waiting on [`ToNet::Pin`] is answered through, by tag.
type PinAnswers = Arc<Mutex<HashMap<RequestTag, tokio::sync::oneshot::Sender<PinAnswer>>>>;

/// How long a request waits for the broker to say what is pinned at a server.
const PIN_ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A request's pins in this process: the one the broker sent with it, for the server it was
/// asked for, and for any other server a redirect leads to, the broker's answer over the
/// link. The broker keeps the pins; nothing here is remembered past the request.
struct LinkPins {
    tag: RequestTag,
    asked_for: Option<(String, u16)>,
    pin: Option<CertPin>,
    link_tx: Arc<Mutex<gosub_ipc::EndpointTx>>,
    answers: PinAnswers,
}

#[async_trait::async_trait]
impl crate::net::protocols::known_hosts::Pins for LinkPins {
    async fn pin(&self, host: &str, port: u16) -> Result<Option<CertPin>, String> {
        if let Some((asked_host, asked_port)) = &self.asked_for {
            if *asked_port == port && asked_host.eq_ignore_ascii_case(host) {
                return Ok(self.pin.clone());
            }
        }
        let (answer_tx, answer_rx) = tokio::sync::oneshot::channel();
        self.answers.lock().insert(self.tag, answer_tx);
        let ask = FromNet::AskPin {
            tag: self.tag,
            host: host.to_string(),
            port,
        };
        if self.link_tx.lock().send(&ask).is_err() {
            self.answers.lock().remove(&self.tag);
            return Err("the broker went away".into());
        }
        match tokio::time::timeout(PIN_ANSWER_TIMEOUT, answer_rx).await {
            Ok(Ok(PinAnswer::Pinned(text))) => CertPin::parse(&text)
                .map(Some)
                .ok_or_else(|| format!("the broker sent a malformed pin for {host}:{port}")),
            Ok(Ok(PinAnswer::None)) => Ok(None),
            Ok(Ok(PinAnswer::Refused)) => Err(format!("the broker would not say what is pinned at {host}:{port}")),
            Ok(Err(_)) | Err(_) => {
                self.answers.lock().remove(&self.tag);
                Err(format!("the broker did not say what is pinned at {host}:{port}"))
            }
        }
    }
}

/// Serve a request for one of the engine's own protocols (`net::protocols`): no fetcher, so
/// no cookies or cache, and the protocol follows its own redirects. The broker has already
/// judged it against the protocol's policy; its events go over the link as a fetcher's would.
async fn perform_protocol(
    protocol: &'static dyn crate::net::protocols::Protocol,
    fetch: NetFetch,
    cancel: CancellationToken,
    link_tx: &Arc<Mutex<gosub_ipc::EndpointTx>>,
    answers: &PinAnswers,
    dns: &Arc<dyn gosub_dns::Resolver>,
) -> Performed {
    let done = Performed::Done;
    let streaming = fetch.streaming && platform::STREAMING;
    let url = match Url::parse(&fetch.url) {
        Ok(u) => u,
        Err(e) => return done(FetchOutcome::Error(format!("bad url {}: {e}", fetch.url))),
    };
    let observer = Arc::new(LinkObserver {
        tag: fetch.tag,
        link_tx: Arc::clone(link_tx),
        preview: None,
        last_progress: std::sync::atomic::AtomicU64::new(0),
    });
    // A pin that is not one is the broker's mistake; checking against nothing would turn
    // trust on first use into trust on every use, so the request fails instead.
    let pin = match fetch.pin.as_deref().map(CertPin::parse) {
        None => None,
        Some(Some(pin)) => Some(pin),
        Some(None) => return done(FetchOutcome::Error(format!("malformed certificate pin for {url}"))),
    };
    let pins = LinkPins {
        tag: fetch.tag,
        asked_for: crate::net::protocols::known_hosts::key(&url, protocol.default_port()),
        pin,
        link_tx: Arc::clone(link_tx),
        answers: Arc::clone(answers),
    };
    let identity = fetch
        .identity
        .clone()
        .map(crate::net::protocols::identities::ClientIdentity::from);
    let from = fetch.from.as_deref().and_then(|from| Url::parse(from).ok());
    let declare: Arc<dyn crate::net::protocols::DeclareMirrors> = Arc::new(LinkMirrors {
        tag: fetch.tag,
        link_tx: Arc::clone(link_tx),
    });
    let request = crate::net::protocols::ProtocolRequest {
        url: &url,
        policy: &crate::net::ssrf::ReachPolicy::new(Arc::clone(dns), fetch.reach),
        pins: protocol
            .pins_certificates()
            .then_some(&pins as &dyn crate::net::protocols::known_hosts::Pins),
        identity: identity.as_ref(),
        zone: fetch.zone.as_deref(),
        from: from.as_ref(),
        body: fetch.body.as_deref(),
        declare: protocol.serves_mirrors().then_some(&declare),
    };
    let served = crate::net::protocols::run(protocol, request, &cancel, observer).await;
    answers.lock().remove(&fetch.tag);
    let Some(served) = served else {
        return done(FetchOutcome::Error("cancelled by the broker".into()));
    };
    let certificates: Vec<SeenCertificate> = served
        .certificates
        .into_iter()
        .map(|seen| SeenCertificate {
            host: seen.host,
            port: seen.port,
            pin: seen.pin.to_string(),
        })
        .collect();
    let result = match served.result {
        // A streamed reply carries no certificates; none of the protocols that pin streams.
        FetchResult::Stream { meta, peek_buf, shared } if streaming && certificates.is_empty() => {
            let headers = flatten_headers(&meta.headers);
            let head = streamed_reply(meta, headers, peek_buf.as_ref());
            return match platform::begin_stream(head, None, shared) {
                Ok(streamed) => Performed::Streaming(streamed),
                Err(e) => done(FetchOutcome::Error(format!("could not set up a body stream: {e}"))),
            };
        }
        // Where the body cannot follow the reply, it travels in it, under the socket's cap.
        FetchResult::Stream { meta, peek_buf, shared } => {
            match crate::net::protocols::collect(peek_buf, shared, crate::net::protocols::socket::MAX_RESPONSE_BYTES)
                .await
            {
                Ok(body) => FetchResult::Buffered { meta, body },
                Err(e) => FetchResult::Error(e),
            }
        }
        result => result,
    };
    done(match result {
        FetchResult::Buffered { meta, body } => {
            let headers = flatten_headers(&meta.headers);
            whole_reply(meta, headers, &body, certificates)
        }
        FetchResult::Error(NetError::Tls(TlsError {
            message,
            fingerprint: Some(seen),
            ..
        })) => FetchOutcome::CertificateChanged {
            message,
            seen: CertPin::from_digest(&seen).to_string(),
            certificates,
        },
        FetchResult::Error(e) => match crate::net::protocols::identities::IdentityAsked::of(&e) {
            Some(asked) => FetchOutcome::IdentityAsked {
                url: asked.url.to_string(),
                status: asked.status,
                message: asked.message.clone(),
                presented: asked.presented,
                certificates,
            },
            None if certificates.is_empty() => failure(&e),
            None => FetchOutcome::Failed {
                message: e.to_string(),
                certificates,
            },
        },
        FetchResult::Stream { .. } => FetchOutcome::Error(format!("{} answered with a stream", protocol.scheme())),
    })
}

/// [`perform`] proper; split so the preview and ticket entries are removed on
/// every return.
async fn perform_inner(
    fetcher: &Arc<Fetcher>,
    fetch: NetFetch,
    cancel: CancellationToken,
    tickets: &Tickets,
    attached: &Attached,
    streaming: bool,
) -> Performed {
    let done = Performed::Done;
    // Cookies come from the vault, never from the broker, when this process
    // has its own line to it: the fetcher asks for them at every hop, under
    // the ticket (see `NetProcessContext::cookies_for`).
    let scope = fetch.cookies.clone();
    let fetch_tag = fetch.tag;
    let url = match Url::parse(&fetch.url) {
        Ok(u) => u,
        Err(e) => return done(FetchOutcome::Error(format!("bad url {}: {e}", fetch.url))),
    };
    let method = match Method::from_str(&fetch.method) {
        Ok(m) => m,
        Err(e) => return done(FetchOutcome::Error(format!("bad method {}: {e}", fetch.method))),
    };

    let mut headers = rebuild_headers(&fetch.headers);
    // Under a vault scope the broker's `Cookie` never counts: the vault's
    // answer for each hop does, or none at all. Without one, the broker
    // attached the cookies itself, and they go through the cookie hook (see
    // [`Attached`]).
    if scope.is_some() {
        headers.remove(http::header::COOKIE);
    } else {
        let cookie: Vec<&str> = headers
            .get_all(http::header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if !cookie.is_empty() {
            attached.lock().insert(fetch_tag, (url.origin(), cookie.join("; ")));
        }
        headers.remove(http::header::COOKIE);
    }

    // The tag is how this request's observer finds the link (see
    // `NetProcessContext::observer_for`).
    let builder = FetchRequest::builder(method, url)
        .with_reference(gosub_sonar::RequestReference::Tagged(fetch.tag))
        .with_headers(headers)
        .with_streaming(streaming)
        .with_auto_decode(true);
    let mut builder = fetch.context.apply(builder);
    if fetch.no_total_body_timeout {
        builder = builder.without_total_body_timeout();
    }
    if let Some(mode) = fetch.cache_mode {
        builder = builder.with_cache_mode(mode.mode());
    }
    if let Some(max_bytes) = fetch.max_bytes {
        builder = builder.with_max_bytes(max_bytes);
    }
    if let Some(id) = fetch.req_id {
        builder = builder.with_req_id(gosub_sonar::types::RequestId(id));
    }
    if let Some(body) = fetch.body {
        // Plain bytes: the Content-Type already travelled in the headers.
        builder = builder.with_body(RequestBody::bytes(body));
    }
    let req = builder.build();

    let (tx, rx) = tokio::sync::oneshot::channel::<FetchResult>();
    fetcher.submit(req, cancel.clone(), tx).await;

    let result = tokio::select! {
        _ = cancel.cancelled() => return done(FetchOutcome::Error("cancelled by the broker".into())),
        r = rx => r,
    };
    // `Set-Cookie` went to the vault hop by hop, the final response's last;
    // the broker never sees it: the reply drops it once the vault has it. One
    // the vault did not take stays on the reply instead, and the broker stores
    // it through its own jar - the values pass the broker on that path, rather
    // than being lost. A final response whose cookies the fetcher never handed
    // over (credentials kept off it, or none it could read) has nothing the
    // vault should have taken.
    let vaulted = match (&scope, result.as_ref().ok().and_then(|r| r.meta())) {
        (Some(_), Some(meta)) => {
            let last = tickets.lock().get(&fetch_tag).and_then(|t| t.last_store.clone());
            match last {
                Some((url, stored)) if url == meta.final_url.as_str() => stored,
                _ => true,
            }
        }
        _ => false,
    };
    let reply_headers = |headers: &http::HeaderMap| reply_headers(headers, vaulted);
    match result {
        Ok(FetchResult::Buffered { meta, body }) => {
            let headers = reply_headers(&meta.headers);
            done(whole_reply(meta, headers, &body, Vec::new()))
        }
        Ok(FetchResult::Stream { meta, peek_buf, shared }) => {
            // What `Content-Length` promises past the peek, when it says.
            let expected = meta
                .headers
                .get(http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
                .map(|len| len.saturating_sub(peek_buf.len() as u64));
            let headers = reply_headers(&meta.headers);
            let head = streamed_reply(meta, headers, peek_buf.as_ref());
            match platform::begin_stream(head, expected, shared) {
                Ok(streamed) => Performed::Streaming(streamed),
                Err(e) => done(FetchOutcome::Error(format!("could not set up a body stream: {e}"))),
            }
        }
        Ok(FetchResult::Error(e)) => done(failure(&e)),
        Err(_) => done(FetchOutcome::Error("the fetcher dropped the request".into())),
    }
}

/// The fetcher configuration and the resolvers of the process, with the DNS cache and without
/// it: every fetcher and protocol asks the one its request names, through the policy for its
/// reach. [`ToNet::Dns`] replaces what they hold.
fn configured(
    settings: &crate::net::FetcherSettings,
    ask: Option<Arc<dyn gosub_dns::AskFallback>>,
    note: crate::net::dns_chains::NotePending,
) -> (gosub_sonar::FetcherConfig, DnsChains) {
    (
        settings.fetcher_config(),
        DnsChains::new(settings.dns_chains(&settings.dns, ask), note),
    )
}

/// Puts the resolver's DNS fallback questions to the broker, which asks the embedder.
struct LinkAsker {
    link_tx: Arc<Mutex<gosub_ipc::EndpointTx>>,
    next: std::sync::atomic::AtomicU64,
    /// The questions out, by id.
    waiting: Mutex<HashMap<u64, gosub_dns::FallbackReply>>,
}

impl LinkAsker {
    fn new(link_tx: Arc<Mutex<gosub_ipc::EndpointTx>>) -> LinkAsker {
        LinkAsker {
            link_tx,
            // Not from 1: a late answer meant for a process this one replaced finds no question.
            next: std::sync::atomic::AtomicU64::new(u64::from(std::process::id()) << 32),
            waiting: Mutex::default(),
        }
    }

    /// The broker's answer to question `id`.
    fn answered(&self, id: u64, answer: gosub_dns::FallbackAnswer) {
        let reply = self.waiting.lock().remove(&id);
        if let Some(reply) = reply {
            reply.answer(answer);
        }
    }

    /// Take back the questions no resolver waits for any more.
    fn withdraw(&self) {
        let mut gone = Vec::new();
        self.waiting.lock().retain(|id, reply| {
            let wanted = reply.wanted();
            if !wanted {
                gone.push(*id);
            }
            wanted
        });
        for id in gone {
            let _ = self.link_tx.lock().send(&FromNet::DnsFallbackWithdrawn { id });
        }
    }
}

impl gosub_dns::AskFallback for LinkAsker {
    fn ask(&self, question: gosub_dns::FallbackQuestion, reply: gosub_dns::FallbackReply) {
        self.withdraw();
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // The link is held from before the question is kept until it is sent: a withdrawal of
        // it cannot reach the broker ahead of the question.
        let failed = {
            let mut link = self.link_tx.lock();
            self.waiting.lock().insert(id, reply);
            link.send(&FromNet::AskDnsFallback { id, question }).is_err()
        };
        if failed {
            // Dropped unanswered, not under the link: a no, which may ask about the next name.
            let reply = self.waiting.lock().remove(&id);
            drop(reply);
        }
        // The server may have answered since the question was numbered, before it was kept
        // here for `withdrawn` to find.
        self.withdraw();
    }

    fn withdrawn(&self) {
        self.withdraw();
    }
}

/// A failed request for the reply to the broker: its text, but the size limit as itself.
fn failure(e: &NetError) -> FetchOutcome {
    match e {
        NetError::BodyTooLarge { max } => FetchOutcome::TooLarge { max: *max },
        e => FetchOutcome::Error(e.to_string()),
    }
}

/// A response whose body is there, as the reply to the broker.
fn whole_reply(
    meta: crate::net::types::FetchResultMeta,
    headers: crate::net::process::protocol::HeaderList,
    body: &[u8],
    certificates: Vec<SeenCertificate>,
) -> FetchOutcome {
    FetchOutcome::Ok {
        status: meta.status,
        status_text: meta.status_text,
        final_url: meta.final_url.to_string(),
        headers,
        body: body.to_vec(),
        peer_addr: meta.peer_addr,
        opaque: meta.tainting == gosub_sonar::ResponseTainting::Opaque,
        certificates,
    }
}

/// The head of a response whose body follows in a stream, as the reply to the broker.
fn streamed_reply(
    meta: crate::net::types::FetchResultMeta,
    headers: crate::net::process::protocol::HeaderList,
    peek: &[u8],
) -> FetchOutcome {
    FetchOutcome::Streaming {
        status: meta.status,
        status_text: meta.status_text,
        final_url: meta.final_url.to_string(),
        headers,
        peek: peek.to_vec(),
        peer_addr: meta.peer_addr,
        opaque: meta.tainting == gosub_sonar::ResponseTainting::Opaque,
    }
}

/// A response's headers for the reply to the broker. Once the vault has the
/// cookies, only what it was given leaves: a value it could not be sent stays,
/// for the broker's jar to judge.
fn reply_headers(headers: &http::HeaderMap, vaulted: bool) -> crate::net::process::protocol::HeaderList {
    let mut list = flatten_headers(headers);
    if vaulted {
        list.retain(|(name, value)| {
            !name.eq_ignore_ascii_case(http::header::SET_COOKIE.as_str()) || set_cookie_text(value).is_none()
        });
    }
    list
}

/// A `Set-Cookie` value as the vault takes it: text, read the way a cookie
/// jar reads it (UTF-8, so a non-ASCII value counts). Decides both what is
/// sent to the vault and what leaves the reply, so the two cannot disagree.
pub(crate) fn set_cookie_text(value: &[u8]) -> Option<&str> {
    std::str::from_utf8(value).ok()
}

#[cfg(test)]
mod configure_tests {
    use super::configured;

    /// The process resolves through what the broker's settings describe, not the system
    /// resolver regardless: settings it cannot use fail closed here as in the broker.
    #[tokio::test]
    async fn the_resolver_is_built_from_the_settings_sent() {
        let cfg = crate::engine::settings_store::default_config();
        let storage = gosub_config::storage::MemoryStorageAdapter::new();
        gosub_config::StorageAdapter::set(
            &storage,
            "dns.mode",
            gosub_config::settings::Setting::String("doq".into()),
        )
        .unwrap();
        cfg.set_storage(Box::new(storage));
        let settings = crate::net::FetcherSettings::from_config(&cfg);

        let dns = configured(&settings, None, std::sync::Arc::new(|_, _, _| {}))
            .1
            .get(crate::zone::DnsCache::Shared);
        let err = gosub_dns::lookup(&*dns, "example.test", gosub_dns::Purpose::Page)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            gosub_dns::ResolveError::Misconfigured("dns.mode: 'doq' is not a mode this engine has".into())
        );

        // The default settings give the system resolver, asked here past `lookup`, which
        // would answer `localhost` itself.
        let dns = configured(
            &crate::net::FetcherSettings::default(),
            None,
            std::sync::Arc::new(|_, _, _| {}),
        )
        .1
        .get(crate::zone::DnsCache::Shared);
        let Ok(gosub_dns::Host::Name(name)) = gosub_dns::Host::parse("localhost") else {
            panic!("localhost is a name");
        };
        let answer = gosub_dns::Resolver::resolve(&*dns, &name, gosub_dns::Purpose::Page)
            .await
            .unwrap();
        assert_eq!(answer.source, gosub_dns::Source::System);
    }
}

#[cfg(test)]
mod overrides_tests {
    use super::configured;

    #[tokio::test]
    async fn the_overrides_sent_are_answered() {
        let cfg = crate::engine::settings_store::default_config();
        let storage = gosub_config::storage::MemoryStorageAdapter::new();
        gosub_config::StorageAdapter::set(
            &storage,
            "dns.local.table",
            gosub_config::settings::Setting::Map(vec!["a.test=127.0.0.1".into(), "b.test=".into()]),
        )
        .unwrap();
        cfg.set_storage(Box::new(storage));
        let dns = configured(
            &crate::net::FetcherSettings::from_config(&cfg),
            None,
            std::sync::Arc::new(|_, _, _| {}),
        )
        .1
        .get(crate::zone::DnsCache::Shared);
        let answer = gosub_dns::lookup(&*dns, "a.test", gosub_dns::Purpose::Page)
            .await
            .unwrap();
        assert_eq!(answer.source, gosub_dns::Source::Override);
        assert_eq!(answer.addrs, ["127.0.0.1:0".parse().unwrap()]);
        let blocked = gosub_dns::lookup(&*dns, "b.test", gosub_dns::Purpose::Page)
            .await
            .unwrap_err();
        assert_eq!(blocked, gosub_dns::ResolveError::Blocked);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)] // test-only
mod asker_tests {
    use super::{configured, DnsChains, LinkAsker};
    use crate::net::process::protocol::FromNet;
    use crate::zone::DnsCache;
    use gosub_config::settings::Setting;
    use gosub_dns::{FallbackAnswer, Name, Purpose, ResolveError, Resolver, Resolving};
    use parking_lot::Mutex;
    use std::sync::mpsc::Receiver;
    use std::sync::Arc;
    use std::time::Duration;

    /// What the broker is sent: a question with its id and host, or the id of one taken back.
    #[derive(Debug, PartialEq, Eq)]
    enum Sent {
        Asked(u64, String),
        Withdrawn(u64),
        /// What [`Process::sent_so_far`] ends on.
        End,
    }

    /// A system resolver that answers once the test says so.
    struct Held(tokio::sync::watch::Receiver<bool>);

    impl Resolver for Held {
        fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
            let mut go = self.0.clone();
            Box::pin(async move {
                let _ = go.wait_for(|go| *go).await;
                Err(ResolveError::NotFound)
            })
        }

        fn blocks(&self, _name: &Name) -> bool {
            false
        }

        fn flush(&self) {}
    }

    /// The network process's resolver and asker, without the process, and the broker's end.
    struct Process {
        asker: Arc<LinkAsker>,
        dns: Arc<DnsChains>,
        sent: Receiver<Sent>,
        /// Lets the system resolver of `chains` answer.
        go: tokio::sync::watch::Sender<bool>,
        port: u16,
        /// Kept here and not by the reader, which ends when this end is closed.
        _link_rx: gosub_ipc::EndpointRx,
        _closed: gosub_dns::test_server::ClosedPort,
    }

    impl Process {
        fn new() -> Process {
            let (ours, theirs) = gosub_ipc::channel::Channel::pair().unwrap();
            let (link_tx, link_rx) = gosub_ipc::Endpoint::from_channel(ours).unwrap().split();
            let (broker_tx, mut broker_rx) = gosub_ipc::Endpoint::from_channel(theirs).unwrap().split();
            let (sent_tx, sent) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                // Kept: the link is whole while the test runs.
                let _broker_tx = broker_tx;
                while let Ok(msg) = broker_rx.recv::<FromNet>() {
                    let _ = sent_tx.send(match msg {
                        FromNet::AskDnsFallback { id, question } => Sent::Asked(id, question.host),
                        FromNet::DnsFallbackWithdrawn { id } => Sent::Withdrawn(id),
                        FromNet::Pong => Sent::End,
                        other => panic!("{other:?}"),
                    });
                }
            });
            let (_closed, port) = gosub_dns::test_server::closed_port().unwrap();
            let asker = Arc::new(LinkAsker::new(Arc::new(Mutex::new(link_tx))));
            let settings = crate::net::FetcherSettings::default();
            let (_, dns) = configured(&settings, Some(asker.clone()), Arc::new(|_, _, _| {}));
            let process = Process {
                asker,
                dns: Arc::new(dns),
                sent,
                go: tokio::sync::watch::channel(false).0,
                port,
                _link_rx: link_rx,
                _closed,
            };
            process.change("doh", 2);
            process
        }

        /// The chains for `mode` at a DoH server that refuses the connection.
        fn chains(&self, mode: &str, timeout: usize) -> gosub_dns::Chains {
            let cfg = crate::engine::settings_store::default_config();
            let storage = gosub_config::storage::MemoryStorageAdapter::new();
            let url = format!("https://dns.test:{}/q", self.port);
            for (key, value) in [
                ("dns.mode", Setting::String(mode.into())),
                ("dns.remote.doh.url", Setting::String(url)),
                ("dns.remote.bootstrap", Setting::Map(vec!["127.0.0.1".into()])),
                ("dns.remote.fallback", Setting::String("ask".into())),
                ("dns.remote.timeout", Setting::UInt(timeout)),
            ] {
                gosub_config::StorageAdapter::set(&storage, key, value).unwrap();
            }
            cfg.set_storage(Box::new(storage));
            let mut config = crate::net::FetcherSettings::from_config(&cfg).dns;
            config.prompt = true;
            let system = Arc::new(Held(self.go.subscribe()));
            gosub_dns::build_asking_with(&config, Some(self.asker.clone()), None, system)
        }

        /// What the process does with changed `dns.*` settings.
        fn change(&self, mode: &str, timeout: usize) {
            self.dns.replace(self.chains(mode, timeout));
        }

        /// Looks `host` up, which fails waiting for the answer.
        async fn waits(&self, host: &str) {
            let result = gosub_dns::lookup(&*self.dns.get(DnsCache::Shared), host, Purpose::Page).await;
            assert!(
                matches!(result, Err(ResolveError::FallbackPending { .. })),
                "{host}: {result:?}"
            );
        }

        fn sent(&self) -> Sent {
            self.sent.recv_timeout(Duration::from_secs(5)).unwrap()
        }

        /// The id of the question sent now, about `host`.
        fn asked(&self, host: &str) -> u64 {
            match self.sent() {
                Sent::Asked(id, about) if about == host => id,
                other => panic!("want a question about {host}, got {other:?}"),
            }
        }

        /// All that was sent and not read yet.
        fn sent_so_far(&self) -> Vec<Sent> {
            self.asker.link_tx.lock().send(&FromNet::Pong).unwrap();
            std::iter::from_fn(|| Some(self.sent()).filter(|sent| *sent != Sent::End)).collect()
        }
    }

    /// Changed settings take the question of the resolver before them back at once when no lookup
    /// runs on it, whatever the mode they change to, and for each change.
    #[tokio::test]
    async fn a_settings_change_takes_the_open_question_back() {
        let process = Process::new();
        for (mode, timeout) in [("doh", 3), ("doh", 4), ("system", 4)] {
            process.waits("a.test").await;
            let id = process.asked("a.test");
            process.change(mode, timeout);
            assert_eq!(process.sent(), Sent::Withdrawn(id), "{mode}, {timeout}");
            assert!(process.asker.waiting.lock().is_empty());
        }
        // Nothing out.
        process.change("doh", 2);
        process.change("doh", 3);
        assert_eq!(process.sent_so_far(), []);
    }

    /// A lookup that still runs on the replaced resolver keeps its question out, also when the
    /// new resolver has asked its own by then, which stays.
    #[tokio::test]
    async fn a_running_lookup_keeps_the_question_of_its_resolver() {
        let process = Process::new();
        process.waits("a.test").await;
        let first = process.asked("a.test");
        process.asker.answered(first, FallbackAnswer::ThisName);
        // Allowed, so this one waits for the system resolver.
        let chain = process.dns.get(DnsCache::Shared);
        let running = tokio::spawn(async move { gosub_dns::lookup(&*chain, "a.test", Purpose::Page).await });
        process.waits("b.test").await;
        let old = process.asked("b.test");

        process.change("doh", 3);
        process.change("doh", 4);
        process.waits("c.test").await;
        let new = process.asked("c.test");
        assert_eq!(process.sent_so_far(), []);

        process.go.send(true).unwrap();
        assert!(running.await.unwrap().is_err());
        assert_eq!(process.sent(), Sent::Withdrawn(old));
        let out: Vec<u64> = process.asker.waiting.lock().keys().copied().collect();
        assert_eq!(out, [new]);
        assert_eq!(process.sent_so_far(), []);
    }

    /// An answer that comes in with the change: the next name's question goes out or it does
    /// not, but none is left behind, and none is taken back before it was put.
    #[tokio::test]
    async fn an_answer_during_the_change_leaves_no_question_behind() {
        let process = Process::new();
        for _ in 0..50 {
            process.waits("a.test").await;
            process.waits("b.test").await;
            let first = process.asked("a.test");
            let new = process.chains("doh", 2);
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    process.asker.answered(first, FallbackAnswer::ThisName);
                });
                start.wait();
                process.dns.replace(new);
            });
            assert!(process.asker.waiting.lock().is_empty());
            match process.sent_so_far().as_slice() {
                [] => {}
                [Sent::Withdrawn(id)] => assert_eq!(*id, first),
                [Sent::Asked(id, host), Sent::Withdrawn(gone)] => assert_eq!((id, host.as_str()), (gone, "b.test")),
                other => panic!("{other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod reply_tests {
    use super::{failure, reply_headers};
    use crate::net::process::protocol::FetchOutcome;
    use crate::net::types::NetError;

    /// The size limit goes to the broker as itself; any other failure as its text.
    #[test]
    fn a_failure_goes_to_the_broker_typed_only_for_the_limit() {
        assert!(matches!(
            failure(&NetError::BodyTooLarge { max: 1024 }),
            FetchOutcome::TooLarge { max: 1024 }
        ));
        assert!(matches!(
            failure(&NetError::Timeout("read idle timeout".into())),
            FetchOutcome::Error(e) if e.contains("read idle timeout")
        ));
    }

    /// The vault is given every `Set-Cookie` that reads as text, a non-ASCII
    /// one included, and only those leave the reply; one that does not read
    /// stays, rather than being lost with the rest.
    #[test]
    fn only_what_the_vault_was_given_leaves_the_reply() {
        let mut headers = http::HeaderMap::new();
        headers.append(http::header::SET_COOKIE, "a=1".parse().unwrap());
        headers.append(
            http::header::SET_COOKIE,
            http::HeaderValue::from_bytes("b=caf\u{e9}".as_bytes()).unwrap(),
        );
        headers.append(
            http::header::SET_COOKIE,
            http::HeaderValue::from_bytes(b"c=\xff\xfe").unwrap(),
        );
        headers.append(http::header::CONTENT_TYPE, "text/html".parse().unwrap());

        let kept = reply_headers(&headers, true);
        assert_eq!(
            kept,
            vec![
                ("set-cookie".to_string(), b"c=\xff\xfe".to_vec()),
                ("content-type".to_string(), b"text/html".to_vec()),
            ]
        );
        assert_eq!(reply_headers(&headers, false).len(), 4, "not vaulted: all stay");
    }

    /// Every reply says whether the response is opaque: whole, as the head of a stream, and with
    /// its body in shared memory.
    #[test]
    fn a_reply_says_whether_the_response_is_opaque() {
        use super::{streamed_reply, whole_reply};

        let meta = |tainting| {
            let mut meta = crate::net::types::FetchResultMeta::synthetic("https://cdn.test/a.js".parse().unwrap());
            meta.tainting = tainting;
            meta
        };
        for (tainting, expected) in [
            (gosub_sonar::ResponseTainting::Opaque, true),
            (gosub_sonar::ResponseTainting::Basic, false),
        ] {
            let whole = whole_reply(meta(tainting), Vec::new(), b";", Vec::new());
            assert!(matches!(whole, FetchOutcome::Ok { opaque, .. } if opaque == expected));
            let head = streamed_reply(meta(tainting), Vec::new(), b";");
            assert!(matches!(head, FetchOutcome::Streaming { opaque, .. } if opaque == expected));

            #[cfg(target_os = "linux")]
            {
                use crate::net::process::protocol::FromNet;

                let (ours, theirs) = gosub_ipc::channel::Channel::pair().unwrap();
                let mut link = gosub_ipc::Endpoint::from_channel(ours).unwrap();
                let mut broker = gosub_ipc::Endpoint::from_channel(theirs).unwrap();
                let body = vec![b';'; super::MAX_IN_BAND_BODY + 1];
                let whole = whole_reply(meta(tainting), Vec::new(), &body, Vec::new());
                assert!(
                    super::share_large_body(&mut link.tx, 1, whole).is_none(),
                    "sent in the reply"
                );
                let reply = broker.recv::<FromNet>().unwrap();
                assert!(matches!(reply, FromNet::SharedReply { opaque, .. } if opaque == expected));
            }
        }
    }
}
