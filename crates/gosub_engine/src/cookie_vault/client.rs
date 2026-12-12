//! The broker's side of the cookie vault: spawn it, talk to it, persist what
//! it reports, and stand in for it as a [`CookieJar`] for everything in the
//! engine that expects one.

use crate::cookie_vault::protocol::{CookieScope, FromVault, SameSite, Tag, ToVault, VAULT_ROLE};
use crate::engine::cookies::{
    Cookie, CookieJar, CookieJarHandle, CookieStoreHandle, DefaultCookieJar, SameSiteContext,
};
use crate::engine::zone::ZoneId;
use gosub_ipc::{Endpoint, EndpointTx};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use url::Url;

/// How long a query waits for the vault. Generous: the vault does no I/O, so
/// anything near this means it is gone.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the child to identify itself.
const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long shutdown waits before killing a lingering vault.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// A reply the reader thread routed to a waiting query.
enum Reply {
    Cookies(Option<String>),
    All(Vec<(String, String)>),
    Listed(Vec<(String, Vec<Cookie>)>),
    Granted(bool),
    Audit(gosub_sandbox::audit::AuditReport),
    Revoked(Vec<String>),
}

/// Why a zone's snapshot would be expected right now. A snapshot for a zone
/// with none of these is the vault's claim alone, and is dropped: a
/// compromised vault must not write into arbitrary zones' stores.
#[derive(Default)]
struct Activity {
    /// Requests granted a ticket and not yet revoked.
    grants: usize,
    /// When the last grant was revoked: its snapshot may still be in flight.
    released: Option<Instant>,
    /// Mutations this side sent, each answered by one snapshot.
    credits: usize,
}

/// How long after a request ends its `Store` snapshot may still arrive.
const RELEASE_GRACE: Duration = Duration::from_secs(10);

type Activities = Arc<Mutex<HashMap<String, Activity>>>;

/// A running vault and the broker's link to it. A vault that dies is
/// respawned on the next use: zones are reopened from their stores'
/// persisted snapshots and the network process is handed a fresh line.
pub struct CookieVault {
    tx: Mutex<EndpointTx>,
    pending: Arc<Mutex<HashMap<Tag, mpsc::SyncSender<Reply>>>>,
    next_tag: AtomicU64,
    /// The zones' persisting stores, for the snapshots the vault sends back.
    stores: Arc<Mutex<HashMap<String, (ZoneId, CookieStoreHandle)>>>,
    /// Per zone, what makes a snapshot expected (see [`Activity`]).
    activity: Activities,
    child: Mutex<Option<gosub_sandbox::spawn::Child>>,
    /// Whether a network process was given its own line to this vault.
    net_linked: bool,
    /// Cleared by the reader thread of the current link when it ends.
    alive: Mutex<Arc<AtomicBool>>,
    /// Every zone opened and not closed, to reopen after a respawn.
    open_zones: Mutex<HashMap<String, (ZoneId, Option<CookieStoreHandle>)>>,
    /// How to hand the network process a new line after a respawn.
    relink: Mutex<Option<Relink>>,
    /// Serializes respawns and remembers the last attempt.
    respawn: Mutex<Option<Instant>>,
    /// Set by `shutdown`: no respawn after the engine let go.
    closed: AtomicBool,
}

impl std::fmt::Debug for CookieVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CookieVault").finish_non_exhaustive()
    }
}

/// The network process's end of its direct line to the vault, to hand over at
/// its spawn.
pub struct NetVaultLink(pub gosub_ipc::channel::Channel);

/// A freshly spawned vault process, before anything was sent to it.
struct Launched {
    tx: EndpointTx,
    rx: gosub_ipc::EndpointRx,
    child: gosub_sandbox::spawn::Child,
    net_link: Option<NetVaultLink>,
}

/// How the network process is handed a new vault line.
pub type Relink = Box<dyn Fn(NetVaultLink) + Send + Sync>;

/// A vault that died is respawned at most this often.
const RESPAWN_COOLDOWN: Duration = Duration::from_secs(5);

/// Re-exec this binary as the vault; the link is connected, nothing sent.
fn launch(with_net_link: bool) -> anyhow::Result<Launched> {
    if crate::child_process::is_child_process() {
        anyhow::bail!(
            "this process was started as an engine child role but is running embedder startup, \
             which means gosub_engine::child_process::dispatch() was not called at the top of \
             main(); refusing to spawn further processes"
        );
    }

    let exe = std::env::current_exe()?;
    let (ours, theirs) = gosub_ipc::channel::Channel::pair()?;
    let net_pair = if with_net_link {
        Some(gosub_ipc::channel::Channel::pair()?)
    } else {
        None
    };

    // The vault's end of the network line rides along as an extra inherited
    // fd, named in argv before the primary link (which `spawn` appends).
    let net_spec = net_pair.as_ref().map(|(vault_end, _)| vault_end.to_argv());
    let mut args: Vec<&str> = vec![crate::child_process::ROLE_FLAG, VAULT_ROLE];
    if let Some(spec) = net_spec.as_deref() {
        args.push(spec);
    }
    let extra_fds: Vec<i32> = net_pair.iter().map(|(vault_end, _)| vault_end.raw()).collect();

    let child = gosub_sandbox::spawn::spawn(
        &exe,
        &args,
        theirs,
        // No PID namespace: the vault serves its two links on two threads,
        // and a process that unshared its PID namespace cannot create one.
        gosub_sandbox::NamespaceIsolation::NoPidNamespace,
        gosub_sandbox::spawn::ContainerProfile {
            name: "gosub-vault",
            internet: false,
            fs_grant: None,
            data_limit: None,
            extra_fds: &extra_fds,
            max_tasks: 16,
            file_size_limit: None,
        },
    )?;
    if let Err(e) = gosub_sandbox::confine_spawned_child(&child) {
        log::warn!("could not confine the cookie vault: {e}");
    }
    let net_link = net_pair.map(|(vault_end, net_end)| {
        drop(vault_end); // the child holds its copy
        NetVaultLink(net_end)
    });

    let endpoint = Endpoint::from_channel(ours)?;
    let (mut tx, rx) = endpoint.split();
    let _ = tx.set_write_timeout(Some(REPLY_TIMEOUT));
    Ok(Launched {
        tx,
        rx,
        child,
        net_link,
    })
}

/// The reader thread of one link: routes replies to waiters, persists
/// snapshots, and clears `alive` when the link ends.
#[allow(clippy::too_many_arguments)]
fn start_reader(
    mut rx: gosub_ipc::EndpointRx,
    waiters: Arc<Mutex<HashMap<Tag, mpsc::SyncSender<Reply>>>>,
    persist: Arc<Mutex<HashMap<String, (ZoneId, CookieStoreHandle)>>>,
    expected: Activities,
    ready_tx: mpsc::SyncSender<()>,
    alive: Arc<AtomicBool>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("cookie-vault-reader".into())
        .spawn(move || {
            while let Ok(msg) = rx.recv::<FromVault>() {
                match msg {
                    FromVault::Pong => {
                        let _ = ready_tx.send(());
                    }
                    FromVault::Cookies { tag, header } => {
                        if let Some(waiter) = waiters.lock().remove(&tag) {
                            let _ = waiter.send(Reply::Cookies(header));
                        }
                    }
                    FromVault::All { tag, cookies } => {
                        if let Some(waiter) = waiters.lock().remove(&tag) {
                            let _ = waiter.send(Reply::All(cookies));
                        }
                    }
                    FromVault::Listed { tag, cookies } => {
                        if let Some(waiter) = waiters.lock().remove(&tag) {
                            let _ = waiter.send(Reply::Listed(cookies));
                        }
                    }
                    FromVault::Granted { tag } => {
                        if let Some(waiter) = waiters.lock().remove(&tag) {
                            let _ = waiter.send(Reply::Granted(true));
                        }
                    }
                    // The broker's own stores are fire-and-forget.
                    FromVault::Stored { .. } => {}
                    FromVault::Revoked { tag, unexplained } => {
                        if let Some(waiter) = waiters.lock().remove(&tag) {
                            let _ = waiter.send(Reply::Revoked(unexplained));
                        }
                    }
                    FromVault::Audit { tag, report } => {
                        if let Some(waiter) = waiters.lock().remove(&tag) {
                            let _ = waiter.send(Reply::Audit(report));
                        }
                    }
                    FromVault::Refused { tag } => {
                        if let Some(waiter) = waiters.lock().remove(&tag) {
                            let _ = waiter.send(Reply::Granted(false));
                        }
                    }
                    FromVault::Snapshot { zone, jar } => {
                        if snapshot_expected(&expected, &zone) {
                            persist_snapshot(&persist, &zone, jar);
                        } else {
                            log::warn!("the cookie vault sent a snapshot for zone {zone} nothing asked for; dropped");
                        }
                    }
                }
            }
            // Clear first: once `alive` reads false a respawn may start, and
            // its first requests put their waiters in this same map.
            waiters.lock().clear();
            alive.store(false, Ordering::Release);
        })
        .map(|_| ())
}

impl CookieVault {
    /// Re-exec this binary as the vault. With `with_net_link`, a second channel
    /// is created whose far end the network process is to inherit, so cookie
    /// values on requests never pass through this process.
    pub fn spawn(with_net_link: bool) -> anyhow::Result<(Self, Option<NetVaultLink>)> {
        let launched = launch(with_net_link)?;
        let pending: Arc<Mutex<HashMap<Tag, mpsc::SyncSender<Reply>>>> = Arc::new(Mutex::new(HashMap::new()));
        let stores: Arc<Mutex<HashMap<String, (ZoneId, CookieStoreHandle)>>> = Arc::new(Mutex::new(HashMap::new()));
        let activity: Activities = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
        start_reader(
            launched.rx,
            Arc::clone(&pending),
            Arc::clone(&stores),
            Arc::clone(&activity),
            ready_tx,
            Arc::clone(&alive),
        )?;

        let vault = Self {
            tx: Mutex::new(launched.tx),
            pending,
            next_tag: AtomicU64::new(1),
            stores,
            activity,
            child: Mutex::new(Some(launched.child)),
            net_linked: launched.net_link.is_some(),
            alive: Mutex::new(alive),
            open_zones: Mutex::new(HashMap::new()),
            relink: Mutex::new(None),
            respawn: Mutex::new(None),
            closed: AtomicBool::new(false),
        };
        vault.tx.lock().send(&ToVault::Ping)?;
        if ready_rx.recv_timeout(READY_TIMEOUT).is_err() {
            vault.kill();
            anyhow::bail!("the spawned process did not answer as a cookie vault within {READY_TIMEOUT:?}");
        }
        Ok((vault, launched.net_link))
    }

    /// The vault process's pid, while it has one.
    pub fn pid(&self) -> Option<u32> {
        self.child.lock().as_ref().map(gosub_sandbox::spawn::Child::id)
    }

    /// Register how the network process is given a new line when the vault
    /// is respawned.
    pub fn on_relink(&self, relink: Relink) {
        *self.relink.lock() = Some(relink);
    }

    /// Hand the vault its end of a respawned network process's line. The fd
    /// goes twice: the vault may not `dup`, and an endpoint is two halves.
    pub fn adopt_net_line(&self, line: NetVaultLink) {
        self.ensure_alive();
        let mut tx = self.tx.lock();
        if tx.send(&ToVault::NetLine).is_err() || tx.send_fd(line.0.raw()).is_err() || tx.send_fd(line.0.raw()).is_err()
        {
            log::warn!("could not hand the cookie vault the network process's new line");
        }
        // `line` drops here: the vault holds its duplicates.
    }

    /// Whether the current link is up.
    pub fn is_alive(&self) -> bool {
        self.alive.lock().load(Ordering::Acquire)
    }

    /// Respawn a dead vault before an operation: a new process, the zones
    /// reopened from what their stores hold (session cookies of a zone
    /// without a store are gone), the network process re-linked. At most once
    /// per cooldown; a vault that cannot come back leaves every request
    /// without cookies until it can.
    fn ensure_alive(&self) {
        if self.is_alive() || self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut last = self.respawn.lock();
        if self.is_alive() {
            return;
        }
        if last.is_some_and(|at| at.elapsed() < RESPAWN_COOLDOWN) {
            return;
        }
        *last = Some(Instant::now());
        log::warn!("the cookie vault died; respawning it");
        self.kill();

        let launched = match launch(self.net_linked) {
            Ok(launched) => launched,
            Err(e) => {
                log::error!("the cookie vault could not be respawned ({e}); requests go without cookies");
                return;
            }
        };
        let alive = Arc::new(AtomicBool::new(true));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
        if let Err(e) = start_reader(
            launched.rx,
            Arc::clone(&self.pending),
            Arc::clone(&self.stores),
            Arc::clone(&self.activity),
            ready_tx,
            Arc::clone(&alive),
        ) {
            log::error!("the cookie vault reader could not start ({e}); requests go without cookies");
            return;
        }
        // The new link stays private until the zones are back on it: a
        // request that reached the vault first would find no jar, and get or
        // store nothing. The link is ordered, so whatever is sent after the
        // `OpenZone`s finds them done.
        let mut tx = launched.tx;
        *self.child.lock() = Some(launched.child);
        if tx.send(&ToVault::Ping).is_err() || ready_rx.recv_timeout(READY_TIMEOUT).is_err() {
            log::error!("the respawned cookie vault did not answer; requests go without cookies");
            self.kill();
            return;
        }

        let zones: Vec<(String, ZoneId, Option<CookieStoreHandle>)> = self
            .open_zones
            .lock()
            .iter()
            .map(|(key, (id, store))| (key.clone(), *id, store.clone()))
            .collect();
        for (key, id, store) in zones {
            let snapshot = store.as_ref().and_then(|store| persisted_snapshot(store, id));
            if store.is_none() {
                log::warn!("zone {key}: its session cookies did not survive the vault");
            }
            let _ = tx.send(&ToVault::OpenZone { zone: key, snapshot });
        }
        // Grants of the old vault are gone with it; requests in flight will
        // find no cookies, the next ones ask again. Cleared before the link
        // is published, or it would wipe what the first new requests record.
        self.activity.lock().clear();

        match (launched.net_link, self.relink.lock().as_ref()) {
            (Some(link), Some(relink)) => relink(link),
            (Some(_), None) => log::warn!("no way to hand the network process the new vault line; it keeps none"),
            (None, _) => {}
        }
        *self.tx.lock() = tx;
        *self.alive.lock() = alive;
        log::info!("the cookie vault is back");
    }

    /// Whether the network process talks to this vault directly.
    pub fn net_linked(&self) -> bool {
        self.net_linked
    }

    /// Start holding `zone`'s cookies. Seeded from `store`'s persisted state
    /// when there is one, which also receives every later snapshot.
    pub fn open_zone(&self, zone: ZoneId, store: Option<CookieStoreHandle>) {
        self.ensure_alive();
        let key = zone.to_string();
        let snapshot = store.as_ref().and_then(|store| persisted_snapshot(store, zone));
        if let Some(store) = &store {
            self.stores.lock().insert(key.clone(), (zone, store.clone()));
        }
        self.open_zones.lock().insert(key.clone(), (zone, store));
        // A jar past the link's frame cap cannot be opened: the zone would
        // then answer every Get with nothing and store nothing, silently.
        if let Err(e) = self.tx.lock().send(&ToVault::OpenZone { zone: key, snapshot }) {
            log::error!("zone {zone} could not be opened in the cookie vault; it has no cookies there: {e}");
        }
    }

    /// Whether `zone`'s cookies are held here: opened and not yet closed.
    pub fn holds_zone(&self, zone: ZoneId) -> bool {
        self.open_zones.lock().contains_key(&zone.to_string())
    }

    /// Hold `zone`'s registration for the zone whose jar the engine
    /// provisioned here (see [`ZoneLease`]).
    pub(crate) fn lease(self: &Arc<Self>, zone: ZoneId) -> ZoneLease {
        ZoneLease {
            vault: Arc::clone(self),
            zone,
        }
    }

    pub fn close_zone(&self, zone: ZoneId) {
        let key = zone.to_string();
        // Not reopened by a respawn from here on.
        self.open_zones.lock().remove(&key);
        // The vault drops the jar first, so a store still arriving from the
        // network process finds none and changes nothing. Every change made
        // before that has its snapshot ahead of `CloseZone` on the broker
        // link, and the reader persists those before it routes the answer to
        // this round trip; only then can the store go.
        let _ = self.tx.lock().send(&ToVault::CloseZone { zone: key.clone() });
        let _ = self.get_all(&key);
        self.stores.lock().remove(&key);
    }

    fn ask(&self, build: impl FnOnce(Tag) -> ToVault) -> Option<Reply> {
        self.ensure_alive();
        let tag = self.next_tag.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Reply>(1);
        self.pending.lock().insert(tag, reply_tx);
        if self.tx.lock().send(&build(tag)).is_err() {
            self.pending.lock().remove(&tag);
            return None;
        }
        match reply_rx.recv_timeout(REPLY_TIMEOUT) {
            Ok(reply) => Some(reply),
            Err(_) => {
                self.pending.lock().remove(&tag);
                log::warn!("the cookie vault did not answer");
                None
            }
        }
    }

    /// The `Cookie` header for a request.
    pub fn get(&self, scope: CookieScope, url: &Url, visible_only: bool) -> Option<String> {
        match self.ask(|tag| ToVault::Get {
            tag,
            scope,
            url: url.to_string(),
            visible_only,
            safe_method: true,
        })? {
            Reply::Cookies(header) => header,
            Reply::All(_) | Reply::Listed(_) | Reply::Granted(_) | Reply::Audit(_) | Reply::Revoked(_) => None,
        }
    }

    pub fn store(&self, zone: &str, url: &Url, top_level: Option<&Url>, set_cookie: Vec<String>) {
        if set_cookie.is_empty() {
            return;
        }
        self.ensure_alive();
        // The credit goes in before the send: the reader thread may hold the
        // vault's snapshot before `send` has even returned, and would drop it
        // as unasked-for. A send that fails takes the credit back, since one
        // left over would admit an unasked-for snapshot later.
        self.expect_snapshot(zone);
        let sent = self.tx.lock().send(&ToVault::Store {
            tag: 0,
            scope: CookieScope {
                ticket: 0,
                url: url.to_string(),
                zone: zone.to_string(),
                top_level: top_level.map(|u| u.to_string()),
                site: None,
                samesite: SameSite::SameSite,
                navigation: false,
            },
            url: url.to_string(),
            set_cookie,
        });
        if let Err(e) = sent {
            self.withdraw_snapshot(zone);
            log::warn!("cookie store for zone {zone} did not reach the vault: {e}");
        }
    }

    /// The escape audit, run inside the vault process.
    pub fn audit(&self) -> Option<gosub_sandbox::audit::AuditReport> {
        match self.ask(|tag| ToVault::Audit { tag })? {
            Reply::Audit(report) => Some(report),
            _ => None,
        }
    }

    /// Let the network process act on `scope` for one request. `false` means
    /// the request goes without cookies.
    pub fn grant(&self, scope: &CookieScope) -> bool {
        let granted = matches!(
            self.ask(|tag| ToVault::Grant {
                tag,
                scope: scope.clone(),
            }),
            Some(Reply::Granted(true))
        );
        if granted {
            self.activity.lock().entry(scope.zone.clone()).or_default().grants += 1;
        }
        granted
    }

    /// The request is over; its `Store` snapshot, if any, may still be on its
    /// way. `redirects` are the hops the network process reported for it.
    /// Answers with the URLs the ticket was used at that none of them
    /// explains: empty from an honest network process. Blocking.
    pub fn revoke(&self, scope: &CookieScope, redirects: Vec<String>) -> Vec<String> {
        {
            let mut activity = self.activity.lock();
            let zone = activity.entry(scope.zone.clone()).or_default();
            zone.grants = zone.grants.saturating_sub(1);
            zone.released = Some(Instant::now());
        }
        match self.ask(|tag| ToVault::Revoke {
            tag,
            ticket: scope.ticket,
            redirects,
        }) {
            Some(Reply::Revoked(unexplained)) => unexplained,
            _ => Vec::new(),
        }
    }

    /// A mutation sent from this side is answered by one snapshot. Credited
    /// before the send, never after: the reader thread persists the answer
    /// the moment it arrives, and checks the credit then.
    fn expect_snapshot(&self, zone: &str) {
        self.activity.lock().entry(zone.to_string()).or_default().credits += 1;
    }

    /// The mutation never left, so its snapshot is not coming.
    fn withdraw_snapshot(&self, zone: &str) {
        if let Some(zone) = self.activity.lock().get_mut(zone) {
            zone.credits = zone.credits.saturating_sub(1);
        }
    }

    fn get_all(&self, zone: &str) -> Vec<(String, String)> {
        match self.ask(|tag| ToVault::GetAll {
            tag,
            zone: zone.to_string(),
        }) {
            Some(Reply::All(cookies)) => cookies,
            _ => Vec::new(),
        }
    }

    /// Fails when the vault refuses the listing (it does not fit one frame)
    /// or does not answer.
    fn list(&self, zone: &str) -> anyhow::Result<Vec<(String, Vec<Cookie>)>> {
        match self.ask(|tag| ToVault::List {
            tag,
            zone: zone.to_string(),
        }) {
            Some(Reply::Listed(cookies)) => Ok(cookies),
            Some(Reply::Granted(false)) => anyhow::bail!("the cookie vault refused the cookie listing of zone {zone}"),
            Some(_) => anyhow::bail!("unexpected reply to a cookie listing"),
            None => anyhow::bail!("the cookie vault did not answer a cookie listing"),
        }
    }

    /// A mutation on the broker's link (every `tell` is one).
    fn tell(&self, msg: ToVault) {
        self.ensure_alive();
        if let ToVault::Clear { zone }
        | ToVault::Remove { zone, .. }
        | ToVault::RemoveForUrl { zone, .. }
        | ToVault::RemoveForSite { zone, .. }
        | ToVault::PurgeExpired { zone } = &msg
        {
            let zone = zone.clone();
            self.expect_snapshot(&zone);
            if let Err(e) = self.tx.lock().send(&msg) {
                self.withdraw_snapshot(&zone);
                log::warn!("cookie mutation for zone {zone} did not reach the vault: {e}");
            }
            return;
        }
        let _ = self.tx.lock().send(&msg);
    }

    /// Ask the vault to exit, then make sure it did.
    pub fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        // A round trip first, as in `close_zone`: every snapshot sent before
        // the answer is persisted by then. `closed` keeps it from respawning
        // a vault that is already gone.
        let _ = self.get_all("");
        let _ = self.tx.lock().send(&ToVault::Shutdown);
        let Some(mut child) = self.child.lock().take() else {
            return;
        };
        let deadline = std::time::Instant::now() + SHUTDOWN_GRACE;
        while std::time::Instant::now() < deadline {
            match child.try_wait() {
                Ok(true) => return,
                Ok(false) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    fn kill(&self) {
        if let Some(mut child) = self.child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for CookieVault {
    fn drop(&mut self) {
        self.kill();
    }
}

/// What the store has for `zone`: the persisting jar's current state.
fn persisted_snapshot(store: &CookieStoreHandle, zone: ZoneId) -> Option<DefaultCookieJar> {
    let jar = store.jar_for(zone)?;
    let guard = jar.read();
    if let Some(persisting) = guard
        .as_any()
        .downcast_ref::<crate::engine::cookies::PersistentCookieJar>()
    {
        let inner = persisting.inner.read();
        return inner.as_any().downcast_ref::<DefaultCookieJar>().cloned();
    }
    guard.as_any().downcast_ref::<DefaultCookieJar>().cloned()
}

/// Whether a snapshot for `zone` answers something this side caused: a
/// live (or just-ended) granted request, or a mutation credit, which it consumes.
fn snapshot_expected(activity: &Activities, zone: &str) -> bool {
    let mut activity = activity.lock();
    let Some(zone) = activity.get_mut(zone) else {
        return false;
    };
    if zone.credits > 0 {
        zone.credits -= 1;
        return true;
    }
    zone.grants > 0 || zone.released.is_some_and(|at| at.elapsed() < RELEASE_GRACE)
}

/// A snapshot from the vault: written through the zone's store, and mirrored
/// into the store's own cached jar so its `release_zone`/`persist_all` paths
/// (which snapshot that cache) cannot resurrect stale state.
fn persist_snapshot(stores: &Mutex<HashMap<String, (ZoneId, CookieStoreHandle)>>, zone: &str, jar: DefaultCookieJar) {
    let Some((zone_id, store)) = stores.lock().get(zone).cloned() else {
        return;
    };
    if let Some(cached) = store.jar_for(zone_id) {
        let mut guard = cached.write();
        if let Some(persisting) = guard
            .as_any_mut()
            .downcast_mut::<crate::engine::cookies::PersistentCookieJar>()
        {
            let mut inner = persisting.inner.write();
            if let Some(inner) = inner.as_any_mut().downcast_mut::<DefaultCookieJar>() {
                *inner = jar.clone();
            }
        } else if let Some(inner) = guard.as_any_mut().downcast_mut::<DefaultCookieJar>() {
            *inner = jar.clone();
        }
    }
    store.persist_zone_from_snapshot(zone_id, &jar);
}

/// A [`CookieJar`] whose cookies live in the vault: every method is a message
/// across. This is what a vaulted zone's tabs hold as their jar, so the rest
/// of the engine (and the embedder API) is unchanged.
pub struct VaultCookieJar {
    vault: Arc<CookieVault>,
    zone: String,
}

impl VaultCookieJar {
    pub fn new(vault: Arc<CookieVault>, zone: ZoneId) -> Self {
        Self {
            vault,
            zone: zone.to_string(),
        }
    }

    /// Who this jar answers for, for a request that carries its scope instead.
    pub fn zone(&self) -> &str {
        &self.zone
    }

    pub fn vault(&self) -> &Arc<CookieVault> {
        &self.vault
    }

    pub fn handle(self) -> CookieJarHandle {
        self.into()
    }
}

impl std::fmt::Debug for VaultCookieJar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultCookieJar").field("zone", &self.zone).finish()
    }
}

impl CookieJar for VaultCookieJar {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn store_response_cookies(&mut self, url: &Url, headers: &http::HeaderMap, top_level: Option<&Url>) {
        let set_cookie: Vec<String> = headers
            .get_all(http::header::SET_COOKIE)
            .iter()
            // UTF-8, as cookies are read; `to_str` would drop a non-ASCII value.
            .filter_map(|v| std::str::from_utf8(v.as_bytes()).ok().map(str::to_string))
            .collect();
        self.vault.store(&self.zone, url, top_level, set_cookie);
    }

    fn get_request_cookies(&self, url: &Url, top_level: Option<&Url>, samesite: SameSiteContext) -> Option<String> {
        let scope = CookieScope {
            ticket: 0,
            url: url.to_string(),
            zone: self.zone.clone(),
            top_level: top_level.map(|u| u.to_string()),
            site: None,
            samesite: SameSite::from(samesite),
            navigation: false,
        };
        self.vault.get(scope, url, false)
    }

    fn clear(&mut self) {
        self.vault.tell(ToVault::Clear {
            zone: self.zone.clone(),
        });
    }

    fn get_all_cookies(&self) -> Vec<(Url, String)> {
        self.vault
            .get_all(&self.zone)
            .into_iter()
            .filter_map(|(url, cookie)| Url::parse(&url).ok().map(|url| (url, cookie)))
            .collect()
    }

    fn remove_cookie(&mut self, url: &Url, cookie_name: &str) {
        self.vault.tell(ToVault::Remove {
            zone: self.zone.clone(),
            url: url.to_string(),
            name: cookie_name.to_string(),
        });
    }

    fn remove_cookies_for_url(&mut self, url: &Url) {
        self.vault.tell(ToVault::RemoveForUrl {
            zone: self.zone.clone(),
            url: url.to_string(),
        });
    }

    fn cookies(&self) -> anyhow::Result<Vec<(Url, Cookie)>> {
        Ok(self
            .vault
            .list(&self.zone)?
            .into_iter()
            .filter_map(|(url, cookies)| Url::parse(&url).ok().map(|url| (url, cookies)))
            .flat_map(|(url, cookies)| cookies.into_iter().map(move |cookie| (url.clone(), cookie)))
            .collect())
    }

    fn remove_cookies_for_site(&mut self, host: &str) {
        self.vault.tell(ToVault::RemoveForSite {
            zone: self.zone.clone(),
            host: host.to_string(),
        });
    }

    fn purge_expired(&mut self) {
        self.vault.tell(ToVault::PurgeExpired {
            zone: self.zone.clone(),
        });
    }
}

/// A zone's registration in the vault, held by the zone whose jar the engine
/// provisioned there and given back when that zone goes, closed or merely
/// dropped: the vault then neither keeps the jar nor reopens it on a respawn.
/// A zone with an embedder-supplied jar has none, so its jar is never closed
/// here.
pub(crate) struct ZoneLease {
    vault: Arc<CookieVault>,
    zone: ZoneId,
}

impl Drop for ZoneLease {
    fn drop(&mut self) {
        // A vault the engine already shut down has nothing to give back, and
        // a round trip to it would only wait out the reply timeout.
        if !self.vault.closed.load(Ordering::Acquire) && self.vault.holds_zone(self.zone) {
            self.vault.close_zone(self.zone);
        }
    }
}
