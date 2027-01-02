//! Per-document security state: what a tab's security indicator reads.
//!
//! The main document's hops are folded into a record while its request is fetched. The tab
//! takes that record when the navigation ends ([`SecuritySlot::commit`],
//! [`SecuritySlot::fail`]), and the document's subresources count into it from then on.
//!
//! The slot lives in the tab's [`TabSink`](crate::tab::sink::TabSink) and is registered here
//! by tab, so the fetch side, which only knows the tab id, writes to the same one.
//!
//! The outcome of a failed navigation comes from its [`LoadError`], not from the fetch
//! events: across the network process `TlsFailed` and `Blocked` arrive as a plain `Failed`.
//! A subresource blocked as mixed content is read the same way.

use crate::engine::events::EngineEvent;
use crate::engine::types::{EventChannel, NavigationId};
use crate::engine::LoadError;
use crate::net::detail::{CacheOutcome, TlsFailureKind, UpgradeReason};
use crate::net::emitter::{report_url, NetObserver};
use crate::net::events::NetEvent;
use crate::net::protocols::{transport, Transport};
use crate::net::types::ResourceKind;
use crate::net::BlockReason;
use crate::tab::TabId;
use crate::util::spawn_named;
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use url::Url;

/// Security state of what a tab shows: the committed document, or the error page of a
/// navigation that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SecurityInfo {
    /// The document's URL, or for a failure the hop that failed, which can differ from the
    /// address bar.
    pub url: Url,
    /// How it came over the network. `None` for what did not (`file:`, `data:`, `about:`,
    /// internal pages).
    pub transport: Option<Transport>,
    /// What happened to the final hop.
    pub outcome: SecurityOutcome,
    /// Why the final hop was rewritten to `https`, if it was.
    pub upgrade: Option<UpgradeReason>,
    /// Where the response came from.
    pub source: ResponseSource,
    /// The document's subresources so far.
    pub subresources: SubresourceSummary,
    /// Subresources the document asked for in cleartext that were blocked or upgraded as
    /// mixed content, in the order they were refused or rewritten. Only the first
    /// [`MAX_MIXED_CONTENT`]; `subresources` counts all of them. One that is already listed is
    /// not listed or counted again; past the cap a finding is counted for every load.
    ///
    /// Known gap: a load that sonar joins onto the same request already in flight (from
    /// another tab, say) gets none of its `SecurityUpgraded`, so an upgrade is listed only for
    /// the load that started the fetch (GOS-722).
    ///
    /// Shared between the states a tab goes through: a change to anything else, or a finding
    /// past the cap, does not copy it.
    pub mixed_content: Arc<Vec<MixedContentFinding>>,
}

/// The most mixed-content findings a document keeps.
pub const MAX_MIXED_CONTENT: usize = 256;

/// A subresource the document asked for in cleartext, which was not loaded as asked
/// (Mixed Content section 4).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MixedContentFinding {
    /// The insecure URL, as the hop that was refused or rewritten had it. As every URL the
    /// embedder is told about: without its username and password, unless the embedder lets
    /// sensitive values through when the finding is made (see [`report_url`]).
    pub url: Url,
    /// What the document loaded it as, which decides between the two outcomes (see
    /// [`ResourceKind::mixed_content`]): an image or media is upgraded, anything else is
    /// blocked, an image picked from `srcset` or `<picture>` too (Mixed Content section 4.1).
    pub kind: ResourceKind,
    /// What was done with it.
    pub outcome: MixedContentOutcome,
}

/// What happened to a mixed-content subresource.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MixedContentOutcome {
    /// Not sent.
    Blocked,
    /// Sent over `https` instead, to `to`.
    Upgraded {
        /// The URL that was fetched, credentials as for [`MixedContentFinding::url`].
        to: Url,
    },
}

/// What happened to a navigation's final hop.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SecurityOutcome {
    /// The document loaded.
    Loaded,
    /// The TLS handshake with `host` failed.
    TlsFailed {
        /// What went wrong, classified.
        kind: TlsFailureKind,
        /// The host the handshake was with.
        host: String,
        /// The SHA-256 of the new certificate, when a `gemini://` server showed another one than
        /// the pinned one. `None` for any other failure.
        fingerprint: Option<[u8; 32]>,
    },
    /// Refused by policy before it was sent.
    Blocked {
        /// What refused it.
        reason: BlockReason,
    },
    /// Failed another way: no connection, a timeout, a broken transfer. The error itself is
    /// on `NavigationEvent::Failed`.
    Failed,
}

/// Where a document's response came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ResponseSource {
    /// Fetched, or not cached at all.
    #[default]
    Network,
    /// The HTTP cache served it; `revalidated` when the server confirmed it with a `304`.
    Cache {
        /// The server confirmed the stored response.
        revalidated: bool,
    },
}

/// A document's subresources, counted as they finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct SubresourceSummary {
    /// Loaded over an encrypted transport.
    pub over_tls: u32,
    /// Loaded in cleartext.
    pub cleartext: u32,
    /// Failed their TLS handshake.
    pub failed_tls: u32,
    /// Distinct hosts among all of the above.
    pub hosts: u32,
    /// Blocked as mixed content.
    pub mixed_blocked: u32,
    /// Upgraded to `https` as mixed content.
    pub mixed_upgraded: u32,
}

/// Subresource updates are announced at most this often.
const ANNOUNCE_INTERVAL: Duration = Duration::from_millis(250);

/// Every tab's slot, by tab.
pub(crate) static SECURITY: LazyLock<SecurityRegistry> = LazyLock::new(SecurityRegistry::default);

#[derive(Default)]
pub(crate) struct SecurityRegistry {
    tabs: RwLock<HashMap<TabId, Arc<SecuritySlot>>>,
}

impl SecurityRegistry {
    pub(crate) fn register(&self, tab_id: TabId, slot: Arc<SecuritySlot>) {
        self.tabs.write().insert(tab_id, slot);
    }

    pub(crate) fn remove(&self, tab_id: TabId) {
        self.tabs.write().remove(&tab_id);
    }

    fn get(&self, tab_id: TabId) -> Option<Arc<SecuritySlot>> {
        self.tabs.read().get(&tab_id).cloned()
    }
}

/// A tab's security state, shared by the tab and the requests it makes.
#[derive(Default)]
pub struct SecuritySlot {
    state: Mutex<SlotState>,
}

#[derive(Default)]
struct SlotState {
    /// The navigation in flight and what its document's hops have shown so far.
    pending: Option<(NavigationId, Hop)>,
    current: Option<Arc<SecurityInfo>>,
    /// The navigation whose document (or error page) `current` describes.
    committed: Option<NavigationId>,
    /// The address of the failed navigation `current` describes; `None` while it is a document.
    failed_at: Option<Url>,
    /// Hosts the current document's subresources came from.
    hosts: HashSet<String>,
    /// When a subresource update was last announced, and whether one is waiting.
    announced: Option<Instant>,
    announce_due: bool,
}

/// The current hop of a navigation's document request, and the subresources its parse
/// loaded before the document committed.
#[derive(Default)]
struct Hop {
    url: Option<Url>,
    upgrade: Option<UpgradeReason>,
    source: ResponseSource,
    subresources: SubresourceSummary,
    hosts: HashSet<String>,
    mixed_content: Arc<Vec<MixedContentFinding>>,
    /// A redirect on the way turned the request into a GET: a 301, 302 or 303 does that to
    /// a POST (Fetch 4.4), a 307 or 308 keeps the method.
    as_get: bool,
}

impl SecuritySlot {
    pub(crate) fn get(&self) -> Option<Arc<SecurityInfo>> {
        self.state.lock().current.clone()
    }

    fn committed(&self) -> Option<NavigationId> {
        self.state.lock().committed
    }

    /// Navigation `nav` started: from now on only its document events are recorded.
    pub(crate) fn begin(&self, nav: NavigationId) {
        self.state.lock().pending = Some((nav, Hop::default()));
    }

    /// Whether a redirect of navigation `nav`'s document request made it a GET. Asked before
    /// [`Self::commit`], which ends the hop.
    pub(crate) fn redirected_to_get(&self, nav: NavigationId) -> bool {
        self.state
            .lock()
            .pending
            .as_ref()
            .is_some_and(|(id, hop)| *id == nav && hop.as_get)
    }

    /// Navigation `nav` committed a document at `url`: from now on the tab shows it.
    pub(crate) fn commit(&self, nav: NavigationId, url: &Url) -> Arc<SecurityInfo> {
        let mut state = self.state.lock();
        let hop = take_hop(&mut state, nav);
        let info = Arc::new(SecurityInfo {
            url: url.clone(),
            transport: transport(url),
            outcome: SecurityOutcome::Loaded,
            upgrade: hop.upgrade,
            source: hop.source,
            subresources: hop.subresources,
            mixed_content: hop.mixed_content,
        });
        state.hosts = hop.hosts;
        state.committed = Some(nav);
        state.failed_at = None;
        state.current = Some(Arc::clone(&info));
        info
    }

    /// Whether the tab shows the failure of a navigation to `url`: HTML the shell loads at
    /// that address is its page for the failure, not a document of its own.
    pub(crate) fn shows_failure_at(&self, url: &Url) -> bool {
        self.state.lock().failed_at.as_ref() == Some(url)
    }

    /// Navigation `nav` to `url` failed with `error`: the tab shows its error page. `None`
    /// for a cancelled one, and for one a newer navigation replaced, which leave the tab where
    /// it was.
    pub(crate) fn fail(&self, nav: NavigationId, url: &Url, error: &LoadError) -> Option<Arc<SecurityInfo>> {
        let mut state = self.state.lock();
        // Its result can come in after the next navigation began, the shell's error page too.
        if state.pending.as_ref().is_some_and(|(id, _)| *id != nav) {
            return None;
        }
        let hop = take_hop(&mut state, nav);
        let outcome = match error {
            LoadError::Cancelled { .. } => return None,
            LoadError::Tls {
                kind,
                host,
                fingerprint,
                ..
            } => SecurityOutcome::TlsFailed {
                kind: *kind,
                host: host.clone(),
                fingerprint: *fingerprint,
            },
            LoadError::Blocked { reason } => SecurityOutcome::Blocked { reason: *reason },
            _ => SecurityOutcome::Failed,
        };
        state.failed_at = Some(url.clone());
        let url = hop.url.unwrap_or_else(|| url.clone());
        let info = Arc::new(SecurityInfo {
            transport: transport(&url),
            url,
            outcome,
            upgrade: hop.upgrade,
            source: hop.source,
            subresources: SubresourceSummary::default(),
            mixed_content: Arc::default(),
        });
        state.hosts.clear();
        state.committed = Some(nav);
        state.current = Some(Arc::clone(&info));
        Some(info)
    }

    /// Navigation `nav` ended without changing what the tab shows (a download, a cancel), or
    /// committed the shell's page for the failure it shows: the state stays the failure's, and
    /// the loads made for that page do not count into it. A load that names no navigation
    /// still counts into whatever the tab shows.
    pub(crate) fn abandon(&self, nav: NavigationId) {
        take_hop(&mut self.state.lock(), nav);
    }

    /// Fold one of navigation `nav`'s document events into its hop.
    fn record_hop(&self, nav: NavigationId, ev: &NetEvent) {
        let mut state = self.state.lock();
        // A cancelled navigation's request can still report after the next one began.
        let Some((_, hop)) = state.pending.as_mut().filter(|(id, _)| *id == nav) else {
            return;
        };
        match ev {
            NetEvent::Accepted { url, .. } => hop.url = Some(url.clone()),
            NetEvent::Redirected { to, status, .. } => {
                hop.as_get |= matches!(status, 301..=303);
                hop.url = Some(to.clone());
                hop.upgrade = None;
                hop.source = ResponseSource::Network;
            }
            NetEvent::SecurityUpgraded { to, reason, .. } => {
                hop.url = Some(to.clone());
                hop.upgrade = Some(UpgradeReason::from_net(*reason));
            }
            NetEvent::Cache { outcome, .. } => match CacheOutcome::from_net(*outcome) {
                CacheOutcome::Hit | CacheOutcome::Stale => hop.source = ResponseSource::Cache { revalidated: false },
                CacheOutcome::Validated => hop.source = ResponseSource::Cache { revalidated: true },
                _ => {}
            },
            _ => {}
        }
    }

    /// Count a subresource's end into the document of navigation `nav`, or into the current
    /// document when the request names none. `true` when the summary the tab shows changed.
    ///
    /// The parse loads subresources before its document commits; those are kept with the
    /// navigation and carried over by [`commit`](Self::commit). An older navigation's are
    /// dropped.
    fn count_subresource(&self, nav: Option<NavigationId>, ev: &NetEvent) -> bool {
        let (url, tls_failed) = match ev {
            NetEvent::Finished { url, .. } => (url, false),
            NetEvent::TlsFailed { url, .. } => (url, true),
            _ => return false,
        };
        let mut guard = self.state.lock();
        let state = &mut *guard;
        if let Some((_, hop)) = state.pending.as_mut().filter(|(id, _)| nav == Some(*id)) {
            tally(&mut hop.subresources, &mut hop.hosts, url, tls_failed);
            return false;
        }
        if nav.is_some() && nav != state.committed {
            return false;
        }
        let Some(current) = state.current.clone() else {
            return false;
        };
        let mut summary = current.subresources;
        if !tally(&mut summary, &mut state.hosts, url, tls_failed) {
            return false;
        }
        state.current = Some(Arc::new(SecurityInfo {
            subresources: summary,
            ..(*current).clone()
        }));
        true
    }

    /// Add a subresource blocked or upgraded as mixed content to the document of navigation
    /// `nav`, or to the current document when the request names none; kept with the
    /// navigation before its commit, as [`count_subresource`](Self::count_subresource) does.
    /// `true` when what the tab shows changed.
    fn record_mixed_content(&self, nav: Option<NavigationId>, finding: MixedContentFinding) -> bool {
        let mut guard = self.state.lock();
        let state = &mut *guard;
        if let Some((_, hop)) = state.pending.as_mut().filter(|(id, _)| nav == Some(*id)) {
            add_finding(&mut hop.subresources, &mut hop.mixed_content, finding);
            return false;
        }
        if nav.is_some() && nav != state.committed {
            return false;
        }
        let Some(current) = state.current.clone() else {
            return false;
        };
        let mut info = (*current).clone();
        add_finding(&mut info.subresources, &mut info.mixed_content, finding);
        state.current = Some(Arc::new(info));
        true
    }

    /// Tell the embedder the summary changed, at most once per [`ANNOUNCE_INTERVAL`]; a change
    /// inside the interval is announced when it ends. Without a `runtime` to wait on, every
    /// change is announced at once.
    fn announce(self: &Arc<Self>, tab_id: TabId, event_tx: &EventChannel, runtime: Option<&Handle>) {
        let wait = {
            let mut state = self.state.lock();
            if state.announce_due {
                return;
            }
            match state.announced.map(|at| at.elapsed()) {
                Some(since) if since < ANNOUNCE_INTERVAL && runtime.is_some() => {
                    state.announce_due = true;
                    ANNOUNCE_INTERVAL - since
                }
                _ => {
                    state.announced = Some(Instant::now());
                    Duration::ZERO
                }
            }
        };
        let Some(runtime) = runtime.filter(|_| !wait.is_zero()) else {
            let _ = event_tx.send(EngineEvent::SecurityChanged { tab_id });
            return;
        };
        let slot = Arc::clone(self);
        let event_tx = event_tx.clone();
        let _entered = runtime.enter();
        spawn_named("security-announce", async move {
            tokio::time::sleep(wait).await;
            {
                let mut state = slot.state.lock();
                state.announce_due = false;
                state.announced = Some(Instant::now());
            }
            let _ = event_tx.send(EngineEvent::SecurityChanged { tab_id });
        });
    }
}

/// Add a subresource's end to `summary`. `false` for one that did not come over the network.
fn tally(summary: &mut SubresourceSummary, hosts: &mut HashSet<String>, url: &Url, tls_failed: bool) -> bool {
    match (tls_failed, transport(url)) {
        (true, _) => summary.failed_tls += 1,
        (false, Some(Transport::Encrypted)) => summary.over_tls += 1,
        (false, Some(Transport::Cleartext)) => summary.cleartext += 1,
        (false, None) => return false,
    }
    if let Some(host) = url.host_str() {
        hosts.insert(host.to_string());
        summary.hosts = hosts.len() as u32;
    }
    true
}

/// Count `finding` into `summary` and keep it in `list` while there is room. A finding already
/// listed is not counted again: an image is fetched once for layout and once for its script.
fn add_finding(
    summary: &mut SubresourceSummary,
    list: &mut Arc<Vec<MixedContentFinding>>,
    finding: MixedContentFinding,
) {
    if list.contains(&finding) {
        return;
    }
    match finding.outcome {
        MixedContentOutcome::Blocked => summary.mixed_blocked += 1,
        MixedContentOutcome::Upgraded { .. } => summary.mixed_upgraded += 1,
    }
    if list.len() < MAX_MIXED_CONTENT {
        // A copy only while the list is shared with a state the tab already showed.
        Arc::make_mut(list).push(finding);
    }
}

/// Take navigation `nav`'s hop, or an empty one when it had none (nothing was fetched).
fn take_hop(state: &mut SlotState, nav: NavigationId) -> Hop {
    match state.pending.take() {
        Some((id, hop)) if id == nav => hop,
        other => {
            state.pending = other;
            Hop::default()
        }
    }
}

/// What a request is to its tab's security state.
pub(crate) enum Role {
    /// The document request of a navigation.
    Document(NavigationId),
    /// Anything a document loads: the navigation it was loaded under, or `None` for loads
    /// that name only the tab's page (a renderer's, the brokered loader's), which
    /// [`SecurityRecorder::wrap`] pins to the page shown when the request starts.
    Subresource(Option<NavigationId>),
}

/// [`NetObserver`] decorator that feeds a request's events into its tab's [`SecuritySlot`]
/// and forwards them on unchanged.
pub(crate) struct SecurityRecorder {
    inner: Arc<dyn NetObserver + Send + Sync>,
    slot: Arc<SecuritySlot>,
    role: Role,
    /// What the request loads, for its mixed-content finding.
    kind: ResourceKind,
    /// In process a mixed-content block is reported twice, as `Blocked` and then as the
    /// `Failed` that ends the request; across the network process only the `Failed` arrives.
    blocked: AtomicBool,
    /// The hops whose upgrade is listed already.
    upgraded: Mutex<Vec<Url>>,
    tab_id: TabId,
    event_tx: EventChannel,
    /// The runtime the request was made on. Events can arrive off it, on the network
    /// process's reader thread, and a delayed announcement still needs a timer.
    runtime: Option<Handle>,
}

impl SecurityRecorder {
    /// Wrap `inner` for a request of `tab_id`'s that loads a `kind`; `inner` as it is when
    /// the tab is gone.
    pub(crate) fn wrap(
        inner: Arc<dyn NetObserver + Send + Sync>,
        tab_id: TabId,
        role: Role,
        kind: ResourceKind,
        event_tx: &EventChannel,
    ) -> Arc<dyn NetObserver + Send + Sync> {
        let Some(slot) = SECURITY.get(tab_id) else {
            return inner;
        };
        // A brokered load registers the navigation its render pass was for. One that did not
        // (a loader bound to no committed page) is for the page shown now, pinned to it so a
        // load still running at the next commit stays out of the new page.
        let role = match role {
            Role::Subresource(None) => Role::Subresource(slot.committed()),
            role => role,
        };
        Arc::new(Self {
            inner,
            slot,
            role,
            kind,
            blocked: AtomicBool::new(false),
            upgraded: Mutex::new(Vec::new()),
            tab_id,
            event_tx: event_tx.clone(),
            runtime: Handle::try_current().ok(),
        })
    }

    /// The mixed-content finding `ev` reports, if it reports one.
    fn mixed_content(&self, ev: &NetEvent) -> Option<MixedContentFinding> {
        use gosub_sonar::net::types::{BlockReason as NetBlockReason, UpgradeReason as NetUpgradeReason};
        let (url, outcome) = match ev {
            NetEvent::SecurityUpgraded {
                from,
                to,
                reason: NetUpgradeReason::MixedContent,
            } => {
                // A retried request runs its hops again and reports the same upgrade again.
                // A load joined onto another's fetch never gets here: sonar sends this event
                // to the load that started the fetch only.
                let mut upgraded = self.upgraded.lock();
                if upgraded.contains(from) {
                    return None;
                }
                upgraded.push(from.clone());
                (
                    from,
                    MixedContentOutcome::Upgraded {
                        to: report_url(to).into_owned(),
                    },
                )
            }
            NetEvent::Blocked {
                url,
                reason: NetBlockReason::MixedContent,
            } => {
                self.blocked.store(true, Ordering::Relaxed);
                (url, MixedContentOutcome::Blocked)
            }
            NetEvent::Failed { url, error }
                if !self.blocked.load(Ordering::Relaxed)
                    && matches!(
                        LoadError::from(error),
                        LoadError::Blocked {
                            reason: BlockReason::MixedContent
                        }
                    ) =>
            {
                (url, MixedContentOutcome::Blocked)
            }
            _ => return None,
        };
        Some(MixedContentFinding {
            url: report_url(url).into_owned(),
            kind: self.kind,
            outcome,
        })
    }
}

impl NetObserver for SecurityRecorder {
    fn on_event(&self, ev: NetEvent) {
        match self.role {
            Role::Document(nav) => self.slot.record_hop(nav, &ev),
            Role::Subresource(nav) => {
                let changed = match self.mixed_content(&ev) {
                    Some(finding) => self.slot.record_mixed_content(nav, finding),
                    None => self.slot.count_subresource(nav, &ev),
                };
                if changed {
                    self.slot.announce(self.tab_id, &self.event_tx, self.runtime.as_ref());
                }
            }
        }
        self.inner.on_event(ev);
    }

    fn body_capture_limit(&self, headers: &http::HeaderMap, content_length: Option<u64>) -> Option<usize> {
        self.inner.body_capture_limit(headers, content_length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::emitter::null_emitter::NullEmitter;
    use gosub_sonar::net::cache::CacheOutcome as NetCacheOutcome;
    use gosub_sonar::net::tls::{TlsError, TlsErrorKind};
    use gosub_sonar::net::types::{BlockReason as NetBlockReason, UpgradeReason as NetUpgradeReason};

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    /// A tab with a registered slot, and a recorder for one of its requests.
    fn tab(role: Role) -> (TabId, Arc<SecuritySlot>, Arc<dyn NetObserver + Send + Sync>) {
        let tab_id = TabId::new();
        let slot = Arc::new(SecuritySlot::default());
        SECURITY.register(tab_id, Arc::clone(&slot));
        if let Role::Document(nav) = role {
            slot.begin(nav);
        }
        let (event_tx, _) = tokio::sync::broadcast::channel(16);
        let recorder = SecurityRecorder::wrap(Arc::new(NullEmitter), tab_id, role, ResourceKind::Other, &event_tx);
        (tab_id, slot, recorder)
    }

    fn accepted(s: &str) -> NetEvent {
        NetEvent::Accepted {
            url: url(s),
            joined: None,
        }
    }

    fn finished(s: &str) -> NetEvent {
        NetEvent::Finished {
            received_bytes: 0,
            elapsed: Duration::ZERO,
            url: url(s),
        }
    }

    fn tls_error(host: &str) -> LoadError {
        LoadError::Tls {
            kind: TlsFailureKind::UnknownIssuer,
            host: host.into(),
            fingerprint: Some([7; 32]),
            message: "self-signed".into(),
        }
    }

    /// A 301, 302 or 303 on the way makes the document's request a GET; a 307 or 308 keeps
    /// its method. Only the navigation's own hops count.
    #[test]
    fn a_redirect_says_whether_the_request_became_a_get() {
        let redirected = |status| {
            let nav = NavigationId::new();
            let (_tab_id, slot, rec) = tab(Role::Document(nav));
            rec.on_event(accepted("https://site.test/a"));
            rec.on_event(NetEvent::Redirected {
                from: url("https://site.test/a"),
                to: url("https://site.test/b"),
                status,
            });
            let other = slot.redirected_to_get(NavigationId::new());
            (slot.redirected_to_get(nav), other)
        };
        for status in [301, 302, 303] {
            assert_eq!(redirected(status), (true, false), "{status}");
        }
        for status in [307, 308] {
            assert_eq!(redirected(status), (false, false), "{status}");
        }
    }

    #[test]
    fn a_page_over_http_is_cleartext() {
        let nav = NavigationId::new();
        let (tab_id, slot, rec) = tab(Role::Document(nav));
        rec.on_event(accepted("http://site.test/"));
        let info = slot.commit(nav, &url("http://site.test/"));
        assert_eq!(info.transport, Some(Transport::Cleartext));
        assert_eq!(info.outcome, SecurityOutcome::Loaded);
        assert_eq!(info.source, ResponseSource::Network);
        assert_eq!(info.upgrade, None);
        assert_eq!(slot.get(), Some(info));
        SECURITY.remove(tab_id);
    }

    #[test]
    fn a_page_over_https_is_encrypted() {
        let nav = NavigationId::new();
        let (tab_id, slot, rec) = tab(Role::Document(nav));
        rec.on_event(accepted("https://site.test/"));
        let info = slot.commit(nav, &url("https://site.test/"));
        assert_eq!(info.transport, Some(Transport::Encrypted));
        assert_eq!(info.outcome, SecurityOutcome::Loaded);
        SECURITY.remove(tab_id);
    }

    /// Nothing fetched (an internal page): no transport, and nothing from an earlier hop.
    #[test]
    fn a_local_page_has_no_transport() {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        let info = slot.commit(NavigationId::new(), &url("about:blank"));
        assert_eq!(info.transport, None);
        assert_eq!(info.outcome, SecurityOutcome::Loaded);
        SECURITY.remove(tab_id);
    }

    #[test]
    fn a_tls_failure_on_the_final_hop() {
        let nav = NavigationId::new();
        let (tab_id, slot, rec) = tab(Role::Document(nav));
        rec.on_event(accepted("https://bad.test/"));
        let info = slot
            .fail(nav, &url("https://bad.test/"), &tls_error("bad.test"))
            .expect("a failure is shown");
        assert_eq!(info.url, url("https://bad.test/"));
        assert_eq!(info.transport, Some(Transport::Encrypted));
        assert_eq!(
            info.outcome,
            SecurityOutcome::TlsFailed {
                kind: TlsFailureKind::UnknownIssuer,
                host: "bad.test".into(),
                fingerprint: Some([7; 32]),
            }
        );
        SECURITY.remove(tab_id);
    }

    /// The failure names the hop that failed, not the URL the user asked for.
    #[test]
    fn a_tls_failure_on_a_redirect_hop_names_the_target() {
        let nav = NavigationId::new();
        let (tab_id, slot, rec) = tab(Role::Document(nav));
        rec.on_event(accepted("http://site.test/"));
        rec.on_event(NetEvent::Redirected {
            from: url("http://site.test/"),
            to: url("https://bad.test/landing"),
            status: 302,
        });
        rec.on_event(NetEvent::TlsFailed {
            url: url("https://bad.test/landing"),
            error: TlsError {
                record: None,
                kind: TlsErrorKind::UnknownIssuer,
                host: "bad.test".into(),
                message: "self-signed".into(),
                certificate: None,
                fingerprint: None,
            },
        });
        let info = slot
            .fail(nav, &url("http://site.test/"), &tls_error("bad.test"))
            .expect("a failure is shown");
        assert_eq!(info.url, url("https://bad.test/landing"));
        assert_eq!(info.transport, Some(Transport::Encrypted));
        assert!(matches!(&info.outcome, SecurityOutcome::TlsFailed { host, .. } if host == "bad.test"));
        SECURITY.remove(tab_id);
    }

    #[test]
    fn a_blocked_navigation_is_not_a_tls_failure() {
        let nav = NavigationId::new();
        let (tab_id, slot, _) = tab(Role::Document(nav));
        let error = LoadError::Blocked {
            reason: BlockReason::MixedContent,
        };
        let info = slot.fail(nav, &url("http://site.test/"), &error).unwrap();
        assert_eq!(
            info.outcome,
            SecurityOutcome::Blocked {
                reason: BlockReason::MixedContent
            }
        );
        let error = LoadError::Connect {
            message: "refused".into(),
        };
        let info = slot.fail(nav, &url("http://site.test/"), &error).unwrap();
        assert_eq!(info.outcome, SecurityOutcome::Failed);
        SECURITY.remove(tab_id);
    }

    /// A cancelled navigation leaves the tab on what it showed.
    #[test]
    fn a_cancelled_navigation_changes_nothing() {
        let nav = NavigationId::new();
        let (tab_id, slot, _) = tab(Role::Document(nav));
        let shown = slot.commit(NavigationId::new(), &url("https://site.test/"));
        let next = NavigationId::new();
        let error = LoadError::Cancelled { message: "new".into() };
        assert_eq!(slot.fail(next, &url("http://other.test/"), &error), None);
        assert_eq!(slot.get(), Some(shown));
        SECURITY.remove(tab_id);
    }

    /// A navigation that fails after the shell's error page began loading does not take the
    /// place of the failure the page is for.
    #[test]
    fn a_replaced_navigation_failing_late_changes_nothing() {
        let failed = NavigationId::new();
        let (tab_id, slot, rec) = tab(Role::Document(failed));
        rec.on_event(accepted("https://bad.test/"));
        let shown = slot
            .fail(failed, &url("https://bad.test/"), &tls_error("bad.test"))
            .expect("a failure is shown");
        let replaced = NavigationId::new();
        slot.begin(replaced);
        let page = NavigationId::new();
        slot.begin(page);
        let error = LoadError::Connect {
            message: "refused".into(),
        };
        assert_eq!(slot.fail(replaced, &url("https://bad.test/"), &error), None);
        slot.abandon(page);
        assert_eq!(slot.get(), Some(shown));
        assert!(slot.shows_failure_at(&url("https://bad.test/")));
        SECURITY.remove(tab_id);
    }

    #[test]
    fn a_cache_hit_and_a_revalidation() {
        let nav = NavigationId::new();
        let (tab_id, slot, rec) = tab(Role::Document(nav));
        rec.on_event(accepted("https://site.test/"));
        rec.on_event(NetEvent::Cache {
            url: url("https://site.test/"),
            outcome: NetCacheOutcome::Hit,
        });
        let info = slot.commit(nav, &url("https://site.test/"));
        assert_eq!(info.source, ResponseSource::Cache { revalidated: false });

        let nav = NavigationId::new();
        slot.begin(nav);
        let rec = SecurityRecorder::wrap(
            Arc::new(NullEmitter),
            tab_id,
            Role::Document(nav),
            ResourceKind::Other,
            &tokio::sync::broadcast::channel(1).0,
        );
        rec.on_event(NetEvent::Cache {
            url: url("https://site.test/"),
            outcome: NetCacheOutcome::Validated,
        });
        let info = slot.commit(nav, &url("https://site.test/"));
        assert_eq!(info.source, ResponseSource::Cache { revalidated: true });
        SECURITY.remove(tab_id);
    }

    #[test]
    fn an_hsts_upgrade_is_kept_until_a_redirect() {
        let nav = NavigationId::new();
        let (tab_id, slot, rec) = tab(Role::Document(nav));
        rec.on_event(accepted("http://site.test/"));
        rec.on_event(NetEvent::SecurityUpgraded {
            from: url("http://site.test/"),
            to: url("https://site.test/"),
            reason: NetUpgradeReason::Hsts,
        });
        let info = slot.commit(nav, &url("https://site.test/"));
        assert_eq!(info.upgrade, Some(UpgradeReason::Hsts));
        assert_eq!(info.transport, Some(Transport::Encrypted));

        // The upgraded hop redirected on: the final hop was not upgraded.
        let nav = NavigationId::new();
        slot.begin(nav);
        let rec = SecurityRecorder::wrap(
            Arc::new(NullEmitter),
            tab_id,
            Role::Document(nav),
            ResourceKind::Other,
            &tokio::sync::broadcast::channel(1).0,
        );
        rec.on_event(NetEvent::SecurityUpgraded {
            from: url("http://site.test/"),
            to: url("https://site.test/"),
            reason: NetUpgradeReason::Hsts,
        });
        rec.on_event(NetEvent::Redirected {
            from: url("https://site.test/"),
            to: url("https://www.site.test/"),
            status: 301,
        });
        let info = slot.commit(nav, &url("https://www.site.test/"));
        assert_eq!(info.upgrade, None);
        SECURITY.remove(tab_id);
    }

    /// An older navigation's leftovers never reach a newer one.
    #[test]
    fn a_hop_belongs_to_its_own_navigation() {
        let old = NavigationId::new();
        let (tab_id, slot, rec) = tab(Role::Document(old));
        rec.on_event(NetEvent::SecurityUpgraded {
            from: url("http://site.test/"),
            to: url("https://site.test/"),
            reason: NetUpgradeReason::Hsts,
        });
        let info = slot.commit(NavigationId::new(), &url("http://other.test/"));
        assert_eq!(info.upgrade, None);
        SECURITY.remove(tab_id);
    }

    /// A cancelled navigation that reports after the next one began does not wipe its hop.
    #[test]
    fn a_cancelled_navigation_reporting_late_is_ignored() {
        let old = NavigationId::new();
        let (tab_id, slot, old_rec) = tab(Role::Document(old));
        old_rec.on_event(accepted("http://old.test/"));

        let nav = NavigationId::new();
        slot.abandon(old);
        slot.begin(nav);
        let rec = SecurityRecorder::wrap(
            Arc::new(NullEmitter),
            tab_id,
            Role::Document(nav),
            ResourceKind::Other,
            &tokio::sync::broadcast::channel(1).0,
        );
        rec.on_event(accepted("http://site.test/"));
        rec.on_event(NetEvent::SecurityUpgraded {
            from: url("http://site.test/"),
            to: url("https://site.test/"),
            reason: NetUpgradeReason::Hsts,
        });
        old_rec.on_event(NetEvent::Redirected {
            from: url("http://old.test/"),
            to: url("http://old.test/next"),
            status: 302,
        });
        old_rec.on_event(NetEvent::Cancelled {
            url: url("http://old.test/next"),
            reason: "request cancelled",
        });

        let info = slot.commit(nav, &url("https://site.test/"));
        assert_eq!(info.upgrade, Some(UpgradeReason::Hsts));
        SECURITY.remove(tab_id);
    }

    #[test]
    fn subresources_count_into_the_committed_document() {
        let (tab_id, slot, sub) = tab(Role::Subresource(None));
        // Nothing committed yet: nothing to count into.
        sub.on_event(finished("https://cdn.test/a.css"));
        assert_eq!(slot.get(), None);

        slot.commit(NavigationId::new(), &url("https://site.test/"));
        sub.on_event(finished("https://cdn.test/a.css"));
        sub.on_event(finished("https://cdn.test/b.js"));
        sub.on_event(finished("http://img.test/c.png"));
        sub.on_event(NetEvent::TlsFailed {
            url: url("https://bad.test/d.js"),
            error: TlsError {
                record: None,
                kind: TlsErrorKind::Expired,
                host: "bad.test".into(),
                message: "expired".into(),
                certificate: None,
                fingerprint: None,
            },
        });
        sub.on_event(finished("data:text/plain,x"));
        let summary = slot.get().unwrap().subresources;
        assert_eq!(
            (summary.over_tls, summary.cleartext, summary.failed_tls, summary.hosts),
            (2, 1, 1, 3)
        );

        // A new document starts from nothing.
        let info = slot.commit(NavigationId::new(), &url("https://site.test/next"));
        assert_eq!(info.subresources, SubresourceSummary::default());
        SECURITY.remove(tab_id);
    }

    /// The parse loads subresources before its document commits: they count into that
    /// document, not the one still shown, and an older navigation's never count.
    #[test]
    fn subresources_loaded_before_the_commit_count_into_their_document() {
        let shown = NavigationId::new();
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(shown, &url("https://old.test/"));
        let old = SecurityRecorder::wrap(
            Arc::new(NullEmitter),
            tab_id,
            Role::Subresource(Some(shown)),
            ResourceKind::Other,
            &tokio::sync::broadcast::channel(1).0,
        );

        let nav = NavigationId::new();
        slot.begin(nav);
        let preload = SecurityRecorder::wrap(
            Arc::new(NullEmitter),
            tab_id,
            Role::Subresource(Some(nav)),
            ResourceKind::Other,
            &tokio::sync::broadcast::channel(1).0,
        );
        preload.on_event(finished("https://cdn.test/a.css"));
        preload.on_event(finished("http://img.test/b.png"));
        assert_eq!(
            slot.get().unwrap().subresources,
            SubresourceSummary::default(),
            "the page still shown is unchanged"
        );

        let info = slot.commit(nav, &url("https://site.test/"));
        assert_eq!(
            (
                info.subresources.over_tls,
                info.subresources.cleartext,
                info.subresources.hosts
            ),
            (1, 1, 2)
        );

        old.on_event(finished("http://late.test/c.png"));
        preload.on_event(finished("https://cdn.test/d.js"));
        let summary = slot.get().unwrap().subresources;
        assert_eq!(
            (summary.over_tls, summary.cleartext, summary.hosts),
            (2, 1, 2),
            "the old page's late load is not this page's"
        );
        SECURITY.remove(tab_id);
    }

    /// A renderer's load names only the tab's page; one still running when the next page
    /// commits belongs to the page it was made for.
    #[test]
    fn a_brokered_load_finishing_after_the_next_commit_stays_with_its_page() {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(NavigationId::new(), &url("https://old.test/"));
        let wrap = || {
            SecurityRecorder::wrap(
                Arc::new(NullEmitter),
                tab_id,
                Role::Subresource(None),
                ResourceKind::Other,
                &tokio::sync::broadcast::channel(1).0,
            )
        };
        let slow = wrap();

        let nav = NavigationId::new();
        slot.begin(nav);
        slot.commit(nav, &url("https://site.test/"));
        slow.on_event(finished("http://late.test/a.png"));
        assert_eq!(slot.get().unwrap().subresources, SubresourceSummary::default());

        wrap().on_event(finished("https://cdn.test/b.png"));
        assert_eq!(slot.get().unwrap().subresources.over_tls, 1);
        SECURITY.remove(tab_id);
    }

    /// The first change is announced at once, the rest of a burst once when the interval
    /// ends.
    #[tokio::test]
    async fn subresource_changes_are_announced_throttled() {
        let tab_id = TabId::new();
        let slot = Arc::new(SecuritySlot::default());
        SECURITY.register(tab_id, Arc::clone(&slot));
        let (event_tx, mut events) = tokio::sync::broadcast::channel(16);
        let sub = SecurityRecorder::wrap(
            Arc::new(NullEmitter),
            tab_id,
            Role::Subresource(None),
            ResourceKind::Other,
            &event_tx,
        );
        slot.commit(NavigationId::new(), &url("https://site.test/"));

        for _ in 0..5 {
            sub.on_event(finished("https://cdn.test/a.css"));
        }
        assert!(matches!(events.try_recv(), Ok(EngineEvent::SecurityChanged { .. })));
        assert!(events.try_recv().is_err(), "the burst was announced at once");

        tokio::time::sleep(ANNOUNCE_INTERVAL * 2).await;
        assert!(matches!(events.try_recv(), Ok(EngineEvent::SecurityChanged { .. })));
        assert!(events.try_recv().is_err());
        assert_eq!(slot.get().unwrap().subresources.over_tls, 5);
        SECURITY.remove(tab_id);
    }

    /// The network process's reader thread is not on the runtime; the burst is still
    /// announced when the interval ends.
    #[tokio::test]
    async fn changes_from_a_plain_thread_are_announced_throttled() {
        let tab_id = TabId::new();
        let slot = Arc::new(SecuritySlot::default());
        SECURITY.register(tab_id, Arc::clone(&slot));
        let (event_tx, mut events) = tokio::sync::broadcast::channel(16);
        let sub = SecurityRecorder::wrap(
            Arc::new(NullEmitter),
            tab_id,
            Role::Subresource(None),
            ResourceKind::Other,
            &event_tx,
        );
        slot.commit(NavigationId::new(), &url("https://site.test/"));

        std::thread::spawn(move || {
            for _ in 0..5 {
                sub.on_event(finished("https://cdn.test/a.css"));
            }
        })
        .join()
        .unwrap();
        assert!(matches!(events.try_recv(), Ok(EngineEvent::SecurityChanged { .. })));
        assert!(events.try_recv().is_err());

        tokio::time::sleep(ANNOUNCE_INTERVAL * 2).await;
        assert!(matches!(events.try_recv(), Ok(EngineEvent::SecurityChanged { .. })));
        assert!(events.try_recv().is_err());
        SECURITY.remove(tab_id);
    }

    /// With no runtime at all, nothing waits and nothing is swallowed.
    #[test]
    fn without_a_runtime_every_change_is_announced() {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        let (event_tx, mut events) = tokio::sync::broadcast::channel(16);
        let sub = SecurityRecorder::wrap(
            Arc::new(NullEmitter),
            tab_id,
            Role::Subresource(None),
            ResourceKind::Other,
            &event_tx,
        );
        slot.commit(NavigationId::new(), &url("https://site.test/"));

        for _ in 0..3 {
            sub.on_event(finished("https://cdn.test/a.css"));
        }
        for _ in 0..3 {
            assert!(matches!(events.try_recv(), Ok(EngineEvent::SecurityChanged { .. })));
        }
        SECURITY.remove(tab_id);
    }

    /// A recorder for a `kind` loaded by the tab's page.
    fn load(tab_id: TabId, kind: ResourceKind) -> Arc<dyn NetObserver + Send + Sync> {
        SecurityRecorder::wrap(
            Arc::new(NullEmitter),
            tab_id,
            Role::Subresource(None),
            kind,
            &tokio::sync::broadcast::channel(16).0,
        )
    }

    const SCRIPT: ResourceKind = ResourceKind::Script { blocking: true };
    const IMAGE: ResourceKind = ResourceKind::Image { imageset: false };

    fn blocked(s: &str, reason: NetBlockReason) -> NetEvent {
        NetEvent::Blocked { url: url(s), reason }
    }

    /// The `Failed` that ends a blocked request, in process.
    fn failed_blocked(s: &str, reason: NetBlockReason) -> NetEvent {
        NetEvent::Failed {
            url: url(s),
            error: anyhow::Error::new(crate::net::types::NetError::Blocked { reason, url: url(s) }),
        }
    }

    fn upgraded(from: &str, reason: NetUpgradeReason) -> NetEvent {
        let from = url(from);
        let mut to = from.clone();
        to.set_scheme("https").unwrap();
        NetEvent::SecurityUpgraded { from, to, reason }
    }

    fn finding(s: &str, kind: ResourceKind, outcome: MixedContentOutcome) -> MixedContentFinding {
        MixedContentFinding {
            url: url(s),
            kind,
            outcome,
        }
    }

    /// `ev` as the broker gets it from the network process.
    #[cfg(feature = "process-isolation")]
    fn across(ev: &NetEvent) -> NetEvent {
        crate::net::process::protocol::NetEventWire::from_net(ev)
            .and_then(|wire| wire.into_net(0))
            .expect("crosses the link")
    }

    fn retrying(s: &str) -> NetEvent {
        NetEvent::Retrying {
            url: url(s),
            attempt: 1,
            delay: Duration::from_millis(250),
            reason: "connect failed".into(),
        }
    }

    /// A retry runs the request's hops again, and reports their upgrades again: one finding
    /// per hop. A later hop upgraded on the way is its own.
    fn retried_upgrade_is_listed_once(cross: impl Fn(NetEvent) -> NetEvent) {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(NavigationId::new(), &url("https://site.test/"));
        let image = load(tab_id, IMAGE);
        for ev in [
            upgraded("http://img.test/a.png", NetUpgradeReason::MixedContent),
            retrying("https://img.test/a.png"),
            upgraded("http://img.test/a.png", NetUpgradeReason::MixedContent),
            upgraded("http://img.test/b.png", NetUpgradeReason::MixedContent),
        ] {
            image.on_event(cross(ev));
        }

        let info = slot.get().unwrap();
        let listed: Vec<&str> = info.mixed_content.iter().map(|f| f.url.as_str()).collect();
        assert_eq!(listed, ["http://img.test/a.png", "http://img.test/b.png"]);
        assert_eq!(info.subresources.mixed_upgraded, 2);
        SECURITY.remove(tab_id);
    }

    #[test]
    fn a_retried_upgrade_is_listed_once() {
        retried_upgrade_is_listed_once(|ev| ev);
    }

    #[cfg(feature = "process-isolation")]
    #[test]
    fn a_retried_upgrade_through_the_network_process_is_listed_once() {
        retried_upgrade_is_listed_once(|ev| across(&ev));
    }

    /// An https load redirected to http is refused at that hop; the finding names the hop,
    /// not the URL the document asked for. In process the block ends with its `Failed`, across
    /// the link the block crosses as that `Failed`.
    fn block_on_a_redirect_hop_names_the_hop(cross: impl Fn(NetEvent) -> NetEvent, end: Option<NetEvent>) {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(NavigationId::new(), &url("https://site.test/"));
        let script = load(tab_id, SCRIPT);
        for ev in [
            accepted("https://cdn.test/a.js"),
            NetEvent::Redirected {
                from: url("https://cdn.test/a.js"),
                to: url("http://cdn.test/moved.js"),
                status: 302,
            },
            blocked("http://cdn.test/moved.js", NetBlockReason::MixedContent),
        ]
        .into_iter()
        .chain(end)
        {
            script.on_event(cross(ev));
        }

        assert_eq!(
            *slot.get().unwrap().mixed_content,
            vec![finding(
                "http://cdn.test/moved.js",
                SCRIPT,
                MixedContentOutcome::Blocked
            )]
        );
        SECURITY.remove(tab_id);
    }

    #[test]
    fn a_block_on_a_redirect_hop_names_the_hop() {
        let end = failed_blocked("http://cdn.test/moved.js", NetBlockReason::MixedContent);
        block_on_a_redirect_hop_names_the_hop(|ev| ev, Some(end));
    }

    #[cfg(feature = "process-isolation")]
    #[test]
    fn a_block_on_a_redirect_hop_through_the_network_process_names_the_hop() {
        block_on_a_redirect_hop_names_the_hop(|ev| across(&ev), None);
    }

    /// Credentials in a URL are left out, as they are from every URL the engine reports.
    fn finding_carries_no_credentials(cross: impl Fn(NetEvent) -> NetEvent) {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(NavigationId::new(), &url("https://site.test/"));
        load(tab_id, SCRIPT).on_event(cross(blocked(
            "http://alice:hunter2@cdn.test/a.js",
            NetBlockReason::MixedContent,
        )));
        load(tab_id, IMAGE).on_event(cross(upgraded(
            "http://alice:hunter2@img.test/a.png",
            NetUpgradeReason::MixedContent,
        )));

        let info = slot.get().unwrap();
        assert_eq!(info.mixed_content.len(), 2);
        for f in info.mixed_content.iter() {
            let to = match &f.outcome {
                MixedContentOutcome::Upgraded { to } => Some(to),
                MixedContentOutcome::Blocked => None,
            };
            for u in std::iter::once(&f.url).chain(to) {
                assert_eq!((u.username(), u.password()), ("", None), "{u}");
            }
        }
        SECURITY.remove(tab_id);
    }

    #[test]
    fn a_finding_carries_no_credentials() {
        finding_carries_no_credentials(|ev| ev);
    }

    #[cfg(feature = "process-isolation")]
    #[test]
    fn a_finding_through_the_network_process_carries_no_credentials() {
        finding_carries_no_credentials(|ev| across(&ev));
    }

    /// In process a block arrives as `Blocked` and then as the `Failed` that ends it: one
    /// finding, named by the hop that was refused.
    #[test]
    fn a_script_blocked_as_mixed_content_is_listed_once() {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(NavigationId::new(), &url("https://site.test/"));
        let script = load(tab_id, SCRIPT);
        script.on_event(accepted("https://site.test/a.js"));
        script.on_event(blocked("http://cdn.test/a.js", NetBlockReason::MixedContent));
        script.on_event(failed_blocked("http://cdn.test/a.js", NetBlockReason::MixedContent));

        let info = slot.get().unwrap();
        assert_eq!(
            *info.mixed_content,
            vec![finding("http://cdn.test/a.js", SCRIPT, MixedContentOutcome::Blocked)]
        );
        assert_eq!(
            (info.subresources.mixed_blocked, info.subresources.mixed_upgraded),
            (1, 0)
        );
        SECURITY.remove(tab_id);
    }

    #[test]
    fn an_image_upgraded_as_mixed_content_is_listed_with_its_target() {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(NavigationId::new(), &url("https://site.test/"));
        let image = load(tab_id, IMAGE);
        image.on_event(upgraded("http://img.test/a.png", NetUpgradeReason::MixedContent));
        image.on_event(finished("https://img.test/a.png"));

        let info = slot.get().unwrap();
        assert_eq!(
            *info.mixed_content,
            vec![finding(
                "http://img.test/a.png",
                IMAGE,
                MixedContentOutcome::Upgraded {
                    to: url("https://img.test/a.png")
                }
            )]
        );
        assert_eq!(
            (
                info.subresources.mixed_blocked,
                info.subresources.mixed_upgraded,
                info.subresources.over_tls
            ),
            (0, 1, 1)
        );
        SECURITY.remove(tab_id);
    }

    /// An image fetched twice, for layout and for its script, is upgraded twice and listed
    /// and counted once.
    #[test]
    fn an_image_upgraded_twice_is_listed_once() {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(NavigationId::new(), &url("https://site.test/"));
        for _ in 0..2 {
            let image = load(tab_id, IMAGE);
            image.on_event(upgraded("http://img.test/a.png", NetUpgradeReason::MixedContent));
            image.on_event(finished("https://img.test/a.png"));
        }

        let info = slot.get().unwrap();
        assert_eq!(
            *info.mixed_content,
            vec![finding(
                "http://img.test/a.png",
                IMAGE,
                MixedContentOutcome::Upgraded {
                    to: url("https://img.test/a.png")
                }
            )]
        );
        assert_eq!(info.subresources.mixed_upgraded, 1);
        SECURITY.remove(tab_id);
    }

    /// Across the network process a block is only the `Failed` that ends the request, and an
    /// upgrade crosses as itself. Both are listed as they are in process.
    #[cfg(feature = "process-isolation")]
    #[test]
    fn mixed_content_through_the_network_process_is_listed() {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(NavigationId::new(), &url("https://site.test/"));
        let block = across(&blocked("http://cdn.test/a.css", NetBlockReason::MixedContent));
        assert!(matches!(block, NetEvent::Failed { .. }), "{block:?}");
        load(tab_id, ResourceKind::Stylesheet).on_event(block);
        load(tab_id, IMAGE).on_event(across(&upgraded(
            "http://img.test/a.png",
            NetUpgradeReason::MixedContent,
        )));

        assert_eq!(
            *slot.get().unwrap().mixed_content,
            vec![
                finding(
                    "http://cdn.test/a.css",
                    ResourceKind::Stylesheet,
                    MixedContentOutcome::Blocked
                ),
                finding(
                    "http://img.test/a.png",
                    IMAGE,
                    MixedContentOutcome::Upgraded {
                        to: url("https://img.test/a.png")
                    }
                ),
            ]
        );
        SECURITY.remove(tab_id);
    }

    /// An HSTS upgrade, a block for another reason and any other failure are not mixed
    /// content.
    #[test]
    fn only_mixed_content_is_listed() {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(NavigationId::new(), &url("https://site.test/"));
        load(tab_id, IMAGE).on_event(upgraded("http://hsts.test/a.png", NetUpgradeReason::Hsts));
        let refused = load(tab_id, ResourceKind::Fetch);
        refused.on_event(blocked("http://other.test/api", NetBlockReason::UrlPolicy));
        refused.on_event(failed_blocked("http://other.test/api", NetBlockReason::UrlPolicy));
        load(tab_id, SCRIPT).on_event(failed_blocked("http://other.test/b.js", NetBlockReason::BadPort));
        load(tab_id, SCRIPT).on_event(NetEvent::Failed {
            url: url("http://down.test/c.js"),
            error: anyhow::anyhow!("connection refused"),
        });

        let info = slot.get().unwrap();
        assert_eq!(*info.mixed_content, Vec::new());
        assert_eq!(
            (info.subresources.mixed_blocked, info.subresources.mixed_upgraded),
            (0, 0)
        );
        SECURITY.remove(tab_id);
    }

    /// What the parse ran into before its document committed is that document's; an older
    /// navigation's late finding is not, and each document starts from an empty list.
    #[test]
    fn mixed_content_goes_with_its_document() {
        let shown = NavigationId::new();
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(shown, &url("https://old.test/"));
        let wrap = |nav| {
            SecurityRecorder::wrap(
                Arc::new(NullEmitter),
                tab_id,
                Role::Subresource(Some(nav)),
                SCRIPT,
                &tokio::sync::broadcast::channel(1).0,
            )
        };
        let old = wrap(shown);

        let nav = NavigationId::new();
        slot.begin(nav);
        wrap(nav).on_event(blocked("http://cdn.test/early.js", NetBlockReason::MixedContent));
        assert_eq!(
            *slot.get().unwrap().mixed_content,
            Vec::new(),
            "the page still shown is unchanged"
        );

        let info = slot.commit(nav, &url("https://site.test/"));
        assert_eq!(
            *info.mixed_content,
            vec![finding(
                "http://cdn.test/early.js",
                SCRIPT,
                MixedContentOutcome::Blocked
            )]
        );
        assert_eq!(info.subresources.mixed_blocked, 1);

        old.on_event(blocked("http://late.test/old.js", NetBlockReason::MixedContent));
        assert_eq!(
            slot.get().unwrap().mixed_content.len(),
            1,
            "the old page's late block is not this page's"
        );

        let info = slot.commit(NavigationId::new(), &url("https://site.test/next"));
        assert_eq!(*info.mixed_content, Vec::new());
        assert_eq!(info.subresources.mixed_blocked, 0);

        let next = NavigationId::new();
        slot.begin(next);
        wrap(next).on_event(blocked("http://cdn.test/early.js", NetBlockReason::MixedContent));
        let error = LoadError::Connect {
            message: "refused".into(),
        };
        let info = slot.fail(next, &url("https://gone.test/"), &error).unwrap();
        assert_eq!(*info.mixed_content, Vec::new(), "an error page has no subresources");
        SECURITY.remove(tab_id);
    }

    /// The list keeps the first findings; the counters keep counting.
    #[test]
    fn the_list_is_bounded_and_the_count_is_not() {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(NavigationId::new(), &url("https://site.test/"));
        let script = load(tab_id, SCRIPT);
        for n in 0..MAX_MIXED_CONTENT + 10 {
            script.on_event(blocked(
                &format!("http://cdn.test/{n}.js"),
                NetBlockReason::MixedContent,
            ));
        }
        let info = slot.get().unwrap();
        assert_eq!(info.mixed_content.len(), MAX_MIXED_CONTENT);
        assert_eq!(info.mixed_content[0].url, url("http://cdn.test/0.js"));
        assert_eq!(info.subresources.mixed_blocked as usize, MAX_MIXED_CONTENT + 10);
        SECURITY.remove(tab_id);
    }

    /// A count that moves and a finding past the cap leave the list as it was, shared, not
    /// copied: a page with many findings and many loads would copy it on every load.
    #[test]
    fn the_list_is_not_copied_when_it_does_not_change() {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        slot.commit(NavigationId::new(), &url("https://site.test/"));
        let script = load(tab_id, SCRIPT);
        for n in 0..MAX_MIXED_CONTENT {
            script.on_event(blocked(
                &format!("http://cdn.test/{n}.js"),
                NetBlockReason::MixedContent,
            ));
        }
        let full = slot.get().unwrap();

        load(tab_id, IMAGE).on_event(finished("https://site.test/a.png"));
        let counted = slot.get().unwrap();
        assert_eq!(counted.subresources.over_tls, full.subresources.over_tls + 1);
        assert!(Arc::ptr_eq(&counted.mixed_content, &full.mixed_content));

        script.on_event(blocked("http://cdn.test/more.js", NetBlockReason::MixedContent));
        let past_cap = slot.get().unwrap();
        assert_eq!(
            past_cap.subresources.mixed_blocked,
            counted.subresources.mixed_blocked + 1
        );
        assert!(Arc::ptr_eq(&past_cap.mixed_content, &full.mixed_content));
        SECURITY.remove(tab_id);
    }

    /// A finding in the shown page is announced like any other change.
    #[test]
    fn a_finding_is_announced() {
        let (tab_id, slot, _) = tab(Role::Subresource(None));
        let (event_tx, mut events) = tokio::sync::broadcast::channel(16);
        let script = SecurityRecorder::wrap(
            Arc::new(NullEmitter),
            tab_id,
            Role::Subresource(None),
            SCRIPT,
            &event_tx,
        );
        slot.commit(NavigationId::new(), &url("https://site.test/"));
        script.on_event(blocked("http://cdn.test/a.js", NetBlockReason::MixedContent));
        assert!(matches!(events.try_recv(), Ok(EngineEvent::SecurityChanged { .. })));
        script.on_event(failed_blocked("http://cdn.test/a.js", NetBlockReason::MixedContent));
        assert!(events.try_recv().is_err(), "the request's end is not a second finding");
        SECURITY.remove(tab_id);
    }

    /// A request of a tab that is gone is reported as before, and recorded nowhere.
    #[test]
    fn a_closed_tab_gets_no_recorder() {
        let (event_tx, _) = tokio::sync::broadcast::channel(1);
        let inner: Arc<dyn NetObserver + Send + Sync> = Arc::new(NullEmitter);
        let wrapped = SecurityRecorder::wrap(
            Arc::clone(&inner),
            TabId::new(),
            Role::Subresource(None),
            ResourceKind::Other,
            &event_tx,
        );
        assert!(Arc::ptr_eq(&inner, &wrapped));
    }
}
