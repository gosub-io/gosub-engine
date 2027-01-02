use crate::engine::context::{InputTaken, MediaPreferences, PageWheel, ScrollKey};
use crate::engine::errors::{LoadError, NavigationError};
use crate::engine::events::IoCommand;
use crate::engine::events::Modifiers;
use crate::engine::events::{ConsoleMessage, CursorShape, EngineEvent, NavigationEvent};
use crate::engine::events::{DownloadOfferId, PendingDownload, SourceBody};
use crate::engine::internal_pages::{InternalPages, TabView};
use crate::engine::resource_pipeline::ResourcePipelines;
use crate::engine::types::{NavigationId, RequestId, TabMessage};
use crate::engine::viewport_meta::PageScale;
use crate::engine::visual_viewport::VisualViewport;
use crate::engine::{BrowsingContext, UaPolicy};
use crate::events::TabCommand;
use crate::fork_server::protocol::InputEvent;
use crate::html::RenderConfiguration;
use crate::net::req_ref_tracker::{RequestReference, REF_REGISTRY};
use crate::net::security::SECURITY;
use crate::net::ssrf::AddressSpace;
use crate::net::types::{
    FetchHandle, FetchRequest, FetchResult, FetchResultMeta, Initiator, NetError, Priority, RequestBody, ResourceKind,
    SubresourceOf,
};
use crate::net::{route_response_for, submit_to_io, RequestDestination, RoutedOutcome};
use crate::storage::types::compute_partition_key;
use crate::storage::StorageHandles;
use crate::tab::history::{History, HistoryEntryId};
use crate::tab::scroll::{default_text_scroll, ScrollState};
use crate::tab::services::EffectiveTabServices;
use crate::tab::state::{TabRuntime, TabState};
use crate::tab::{TabId, TabSink};
use crate::util::spawn_named;
use crate::zone::{ZoneContext, ZoneId};
use anyhow::{anyhow, Context};
use gosub_config::{Config, SubscriptionId};
use gosub_interface::script::{ScriptError, ScriptNavigation, ScriptOrigin};
use gosub_render_pipeline::rasterizer::RasterStrategy;
use gosub_render_pipeline::render::backend::{
    CompositeView, CompositorSink, ErasedSurface, ExternalHandle, PresentMode, RenderBackend, SurfaceSize,
};
use gosub_render_pipeline::render::Viewport;
use gosub_sonar::CacheMode;
use http::{HeaderMap, Method};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::select;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use url::Url;

/// An icon larger than this is not an icon.
const MAX_FAVICON_BYTES: usize = 512 * 1024;

/// How long a zoom holds still before the page is rasterized again at it. Shorter, and a slow
/// pinch rasterizes at every pause in it; longer, and the text stays soft visibly long after the
/// fingers stop.
const PINCH_SETTLE: std::time::Duration = std::time::Duration::from_millis(120);

/// The most entries one document holds in the tab's history (Chrome and Firefox keep 50 a
/// tab). A `pushState` past it drops the document's oldest entry, as Chrome drops the tab's,
/// so a page cannot grow the history, and the snapshot every change sends, without end. The
/// realm keeps the same count (`gosub_js_api::history::MAX_ENTRIES`).
const MAX_DOCUMENT_ENTRIES: usize = 50;

/// The state key a realm is given for an entry another document made: it keeps no state for
/// it (`gosub_js_api::history::NOT_THIS_DOCUMENTS`).
const NOT_THIS_DOCUMENTS: u64 = u64::MAX;

/// The bit of the state keys the tab makes for entries of a document's own that its scripts
/// did not make (a fragment the user followed); the realm's keys count up from 0.
const TAB_STATE_KEYS: u64 = 1 << 63;

/// Move an accepted offer's spooled body to `target_path`, returning the bytes written.
/// Blocking; callers run it on the blocking pool.
///
/// `persist` renames first (same filesystem, no copy) and falls back to a copy across mount
/// points - the common case when the temp dir and the download directory differ.
fn place_spooled_download(spooled: tempfile::TempPath, target_path: &std::path::Path) -> anyhow::Result<u64> {
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if let Err(e) = spooled.persist(target_path) {
        std::fs::copy(&e.path, target_path).with_context(|| format!("copy to {}", target_path.display()))?;
        // `e.path` is still a TempPath, so the source is removed when it drops.
    }
    Ok(std::fs::metadata(target_path).map(|m| m.len()).unwrap_or(0))
}

/// Report a spool's progress through `report` until its body is all written (or writing
/// stopped), at most once per [`REPORT_EVERY`] bytes, and once more for the last of them.
async fn report_spool_progress(spool: &crate::net::Spool, report: impl Fn(u64)) {
    const REPORT_EVERY: u64 = 256 * 1024;
    let mut progress = spool.progress();
    let mut reported = 0;
    loop {
        let state = progress.borrow_and_update().clone();
        match state {
            crate::net::SpoolProgress::Writing(n) => {
                if n >= reported + REPORT_EVERY {
                    report(n);
                    reported = n;
                }
            }
            crate::net::SpoolProgress::Done(n) => {
                if n != reported {
                    report(n);
                }
                return;
            }
            crate::net::SpoolProgress::Failed(_) => return,
        }
        if progress.changed().await.is_err() {
            return;
        }
    }
}

/// A download offer awaiting the embedder's answer, its body being written to disk (or
/// written already) behind it.
struct PendingOffer {
    info: PendingDownload,
    body: crate::net::Spool,
    /// The body answers a POST: rendered, it is a page only a POST gets again.
    post: bool,
}

/// Where a locally loaded document's HTML comes from.
enum HtmlSource {
    Text(String),
    /// A download offer's body, waited for and read (bounded) on the load task rather than
    /// the worker.
    Spooled(crate::net::Spool),
}

/// Stream a response body to `path`, emitting `DownloadProgress` roughly every 256 KiB
/// and `DownloadFinished` once the file is fully written. `created` is set as `path` becomes
/// this download's file, so a cancel removes only what it wrote.
#[allow(clippy::too_many_arguments)]
async fn stream_to_file(
    id: crate::engine::events::DownloadId,
    tab_id: TabId,
    event_tx: &crate::engine::types::EventChannel,
    total_bytes: Option<u64>,
    peek_buf: crate::engine::types::PeekBuf,
    shared: Arc<crate::net::SharedBody>,
    path: &std::path::Path,
    created: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const REPORT_EVERY: u64 = 256 * 1024;
    // Lossless: the body waits for the disk rather than dropping this reader.
    let mut reader = crate::net::SharedBody::combined_reader_lossless(peek_buf, shared);
    // Before the create, not after: it runs on a blocking thread, so a cancel can drop this
    // future with the file already made (and an old one truncated).
    created.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut file = tokio::fs::File::create(path)
        .await
        .with_context(|| format!("create {}", path.display()))?;
    let mut received: u64 = 0;
    let mut last_reported: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).await.context("read body")?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .await
            .with_context(|| format!("write {}", path.display()))?;
        received += n as u64;
        if received - last_reported >= REPORT_EVERY {
            last_reported = received;
            let _ = event_tx.send(EngineEvent::DownloadProgress {
                tab_id,
                id,
                received_bytes: received,
                total_bytes,
            });
        }
    }
    file.flush().await.context("flush")?;
    let _ = event_tx.send(EngineEvent::DownloadFinished {
        tab_id,
        id,
        path: path.to_path_buf(),
        received_bytes: received,
    });
    Ok(())
}

/// Minimal scope guard: runs `f` on drop. Used where a task must clean up on every exit
/// path without pulling in a dependency.
fn scopeguard<F: FnMut()>(f: F) -> impl Drop {
    struct Guard<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Guard<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    Guard(f)
}

/// Fallback URL used when a navigation has no usable URL.
///
/// The one `unwrap` left in this crate, and deliberately: both callers need a concrete `Url` for
/// the navigation event API, so making this fallible would push an `Option` out through
/// `NavigationEvent` and `NavigationResult` to every consumer of a navigation event - a long way
/// to carry a case that cannot happen. `url` offers no infallible constructor, so parsing is the
/// only way to build one.
///
/// What makes "cannot happen" more than a comment is `about_blank_parses` below, which is the
/// test the old `// PANIC-SAFE: literal URL` was implicitly claiming existed.
#[allow(clippy::unwrap_used)]
fn about_blank() -> Url {
    Url::parse("about:blank").unwrap()
}

#[derive(Debug)]
pub enum NavigationResult<C: RenderConfiguration> {
    Ok {
        nav_id: NavigationId,
        final_url: Url,
        title: Option<String>,
        /// `None` when a renderer process parses the document instead.
        doc: Option<Arc<crate::html::EngineDocument<C>>>,
        /// The document's source text, captured when this engine renders
        /// out-of-process (the renderer re-parses it there).
        source: Option<Arc<str>>,
        /// The document's referrer policy: how much of its URL its requests send as `Referer`.
        referrer_policy: gosub_sonar::ReferrerPolicy,
        /// Web fonts fetched for the document but not registered, their media conditions not
        /// holding when it loaded; the context registers them once they do.
        deferred_fonts: crate::engine::resource_pipeline::webfonts::DeferredFonts,
    },
    Err {
        nav_id: NavigationId,
        error: NavigationError,
    },
    /// The response is non-renderable content: the navigation ends (page stays) and the
    /// metadata becomes a `DownloadRequested` offer to the embedder; `spool` is the body
    /// being written to disk.
    Download {
        nav_id: NavigationId,
        meta: FetchResultMeta,
        spool: crate::net::Spool,
    },
    /// The response was 204 or 205: the navigation ends and the page stays.
    NoContent { nav_id: NavigationId, url: Url },
}

// Current active navigation
struct ActiveNav {
    pub nav_id: NavigationId,
    pub cancel: CancellationToken,
    pub url: Url,
    /// How this navigation relates to session history, decided when it starts and applied
    /// when it commits (see `on_nav_result`).
    pub history: HistoryIntent,
    /// A POST: the entry it commits is marked, so a restored session can tell.
    pub post: bool,
    /// The shell's page for the failed load the tab shows (see `load_html`): it keeps that
    /// failure's security state.
    pub error_page: bool,
    pub start: NavStart,
}

impl ActiveNav {
    /// Whether an allow of the DNS fallback may start this navigation again after `failed`
    /// failed. Not a POST: its form would go out again without the user asking. Not a cancelled
    /// one either: its failure can come in after the cancel.
    fn may_start_again(&self, failed: NavigationId) -> bool {
        self.nav_id == failed && !self.post && !self.cancel.is_cancelled()
    }
}

/// How a navigation went out, to start it again the same way.
#[derive(Clone)]
struct NavStart {
    /// The document that started it, and the referrer policy the request went out with: the
    /// link's or form's own, else that document's.
    initiator: Option<Url>,
    referrer_policy: Option<gosub_sonar::ReferrerPolicy>,
    cache_mode: CacheMode,
}

/// A navigation that failed waiting for the user's answer on the DNS fallback, as it was
/// started: an allow starts it again ([`TabMessage::RetryAfterDnsFallback`]).
struct DnsRetry {
    nav_id: NavigationId,
    url: Url,
    history: HistoryIntent,
    start: NavStart,
    /// How far it might reach. Kept, as by the time it starts again the tab can show the
    /// shell's page for the failure, not the page that started it.
    reach: AddressSpace,
}

/// What the tab keeps while a navigation waits for the user's answer on the DNS fallback.
struct DnsWait {
    /// This tab's own command channel, weak so it does not keep the tab open: the engine
    /// tells the tab through it to start a navigation that failed waiting for the DNS
    /// fallback answer again.
    self_tx: mpsc::WeakSender<TabMessage>,
    /// The navigation that failed waiting for that answer, if the last one did.
    retry: Option<DnsRetry>,
    /// The failed navigations that were started again. The shell's page for one is dropped
    /// whenever it comes in: it would replace what the tab loads or shows since. One per
    /// allow, so never cleared.
    started_again: HashSet<NavigationId>,
}

/// What a navigation does to the tab's session history once it commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryIntent {
    /// A fresh navigation (URL bar, link click, LoadHtml other than a stand-in): push a new
    /// entry.
    Push,
    /// Reload: keep the current entry, refresh its URL, restore its scroll offset.
    Reload,
    /// A navigation to the document's own URL: a fresh load that takes the current entry's
    /// place instead of pushing one, as HTML's navigate does.
    Replace,
    /// Back/forward/jump: the cursor already moved to `entry` when the navigation started;
    /// on commit only the entry's saved scroll offset is restored.
    Traverse(HistoryEntryId),
    /// The shell's page for a load that failed on the current entry (a traversal, a restore, a
    /// reload): shown in the entry's place. The entry keeps what it holds of the real page,
    /// its title, mark and offset.
    StandIn,
}

struct NavJoin<C: RenderConfiguration> {
    cancel: CancellationToken,
    // Wrapped in Option so the receiver can be extracted into `pending_nav_rx`
    // without dropping the cancel token from self.load.
    rx: Option<oneshot::Receiver<NavigationResult<C>>>,
}

pub struct TabWorker<C: RenderConfiguration> {
    /// ID of the tab
    pub tab_id: TabId,
    /// ID of the zone in which this tab resides
    pub zone_id: ZoneId,

    /// Shared context from the tab
    zone_context: Arc<ZoneContext<C>>,
    // Effective tab services that we can use
    services: EffectiveTabServices,
    /// The script thread of the current document, started by its first script.
    script: Option<Arc<crate::engine::script::ScriptThread>>,
    /// The script thread of the document a navigation is loading: its parser runs the inline
    /// scripts there. It becomes `script` when that navigation commits.
    pending_script: Option<(NavigationId, Arc<crate::engine::script::ScriptThread>)>,
    /// The current document was handed to a renderer process as source: there is no page
    /// here to run a script in.
    document_in_renderer: bool,
    /// Counts the documents this tab committed. A script that was sent under an earlier
    /// count ran in a page that is gone.
    script_page: u64,
    /// The scripts sent to the page's document half that it has not answered yet.
    page_scripts_due: usize,
    /// Answers of the scripts that ran here before there was a document, from the script thread,
    /// each with the page it was sent to.
    local_script_replies: tokio::sync::mpsc::UnboundedSender<LocalScriptReply>,
    local_script_inbox: tokio::sync::mpsc::UnboundedReceiver<LocalScriptReply>,
    /// What the scripts of a page asked of the tab (`history.pushState`, `history.back()`),
    /// each with the thread they ran on.
    script_asks: tokio::sync::mpsc::UnboundedSender<ScriptAsk>,
    script_ask_inbox: tokio::sync::mpsc::UnboundedReceiver<ScriptAsk>,
    /// Asked by the scripts of the document a navigation is loading: carried out once that
    /// document commits, dropped when another one does.
    waiting_script_asks: Vec<ScriptAsk>,
    /// Answers of the scripts sent to the renderer, from the threads that waited for them.
    #[cfg_attr(not(all(feature = "process-isolation", target_os = "linux")), allow(dead_code))]
    remote_script_replies: tokio::sync::mpsc::UnboundedSender<RemoteScriptReply>,
    remote_script_inbox: tokio::sync::mpsc::UnboundedReceiver<RemoteScriptReply>,
    /// The number of the next script sent to the renderer, and of the next answer to
    /// publish; answers that came ahead of an earlier one wait in `remote_script_done`.
    #[cfg_attr(not(all(feature = "process-isolation", target_os = "linux")), allow(dead_code))]
    remote_script_next: u64,
    remote_script_published: u64,
    remote_script_done: RemoteScriptsDone<Vec<crate::fork_server::protocol::ScriptReport>>,

    /// Sink for sending events upwards
    sink: Arc<TabSink>,

    /// Receiver for incoming tab commands
    cmd_rx: mpsc::Receiver<TabMessage>,
    dns_wait: DnsWait,

    /// Browsing context running for this tab
    pub context: BrowsingContext<C>,
    /// State of the tab (idle, loading, loaded, etc.)
    pub state: TabState,

    /// Favicon binary data for the current tab
    pub favicon: Vec<u8>,
    /// Title of the current tab
    pub title: String,
    /// URL that ready to load or is loading
    pub pending_url: Option<Url>,
    /// Current URL that is now loaded
    pub current_url: Option<Url>,
    /// The loaded document's referrer policy, for the navigations it starts.
    referrer_policy: gosub_sonar::ReferrerPolicy,
    /// Is the current URL being loaded
    pub is_loading: bool,
    /// Is there an error in the current tab?
    pub is_error: bool,
    /// The offset was reset for a load that has not committed, and nothing has scrolled since:
    /// it is not the shown page's. Stays set when the load fails or is stopped and the old
    /// page stays up.
    scroll_reset: bool,

    // ** Backend rendering

    // Surface on which the browsing context can render the tab
    surface: Option<Box<dyn ErasedSurface + Send>>,
    // Present mode for the surface?
    present_mode: PresentMode,
    /// The newest viewport requested by the tab, which may differ from the committed one.
    desired_viewport: Viewport,
    /// The layout viewport and scale last reported with [`EngineEvent::PageScaleChanged`];
    /// `None` while it has always matched the screen.
    reported_page_scale: Option<crate::engine::viewport_meta::PageScale>,
    /// The part of the layout viewport on screen, and how large: what a pinch zoom changes.
    visual: VisualViewport,
    /// The visual viewport of the page shown, kept from the start of a navigation until that
    /// commits.
    document_visual: Option<VisualViewport>,
    /// Scale and offset last reported with [`EngineEvent::VisualViewportChanged`]; `None` while
    /// nothing has been reported since the layout viewport was last set up.
    reported_visual: Option<(f64, f64, f64)>,
    /// Device px per CSS px the embedder shows the tab at, page zoom included
    /// ([`TabCommand::SetDisplayScale`]).
    display_scale: Option<f32>,
    /// The view the GPU tile frame on screen was composited for: a pinch changes it without
    /// changing the page, and still needs a new frame.
    committed_view: Option<CompositeView>,
    /// When the last pinch step came in, while the zoom may still be moving; `None` once it has
    /// held for [`PINCH_SETTLE`] and the page has been drawn sharp at it.
    pinch_at: Option<std::time::Instant>,
    /// Current scroll offset in CSS pixels (updated by MouseScroll). Mirrors the integer-rounded
    /// position held by `scroll`; the rest of the worker reads these.
    scroll_x: i32,
    scroll_y: i32,
    /// Engine-side scroll position + smooth-scroll animation. Defaults to `Instant`, so behaviour is
    /// unchanged until the engine takes scrolling over from the embedder (see [`ScrollBehavior`]).
    scroll: ScrollState,
    /// Timestamp of the last scroll-animation step, for computing `dt`. `None` when not animating.
    scroll_anim_last: Option<std::time::Instant>,
    /// Last cursor shape sent to the embedder, so moves only emit on change.
    /// Keeps track of the tab worker runtime data
    pub(crate) runtime: TabRuntime,
    /// Current in-flight navigation (if any)
    load: Option<NavJoin<C>>,
    /// Current active navigation (if any)
    active_nav: Option<ActiveNav>,
    /// Timing scope for the navigation currently being loaded or displayed.
    timing_scope: Option<gosub_shared::timing::ScopeId>,
    /// Whether the next frame submitted is the first of the committed document, and so
    /// marks `page.first_paint`. Set when a navigation commits, cleared by that frame: frames
    /// of the old page drawn while the new one loads do not count.
    first_paint_due: bool,
    /// The document's thread ended under its page, with what it said: the tab ends as it does
    /// when the worker itself panics.
    document_gone: Option<String>,
    /// The committed navigation whose [`NavigationEvent::Diagnostics`] is still to be sent: with
    /// its first frame, once styles are computed (or, out of process, once the renderer has
    /// reported them).
    diagnostics_due: Option<NavigationId>,
    /// Session history (tree). Fresh navigations push, back/forward move the cursor.
    history: History,
    reported_cursor: CursorShape,
    /// The page holds the pointer (a drag, an open dropdown): for a resident renderer,
    /// moves and wheel go to it rather than through hover and page scrolling.
    page_capture: bool,
    /// What the page's input last said about focus: `Some(editable)` while something is
    /// focused. Decides which keys a resident renderer's page is sent.
    page_focus: Option<bool>,
    /// Scroll to apply once the just-committed document has laid out (positions and page
    /// height are only known then, and `set_scroll` clamps against the latter). Set by
    /// `on_nav_result`, consumed by `tick_draw`.
    pending_scroll: Option<PendingScroll>,
    /// Fragment navigations made while posts to the document half on its thread were
    /// unanswered, oldest first: each is made once the answers to those posts are acted on, in
    /// the order the commands came. A command that navigates or moves in history makes them
    /// at once; a scroll the user makes at the tab makes them at once without their scroll.
    waiting_navigations: std::collections::VecDeque<WaitingNavigation>,
    /// While waiting navigations are made without their scroll: the offset the user scrolled
    /// from, which the entry they leave keeps.
    unscrolled: Option<(i32, i32)>,
    /// The answers of the document half on its thread are being acted on: a fragment
    /// navigation one asks for is in their order already.
    acting_on_replies: bool,
    /// Download offers whose body is still held, oldest first; looked up by
    /// [`DownloadOfferId`]. Bounded by `remember_offer`.
    pending_offers: std::collections::VecDeque<PendingOffer>,
    /// Downloads started with `StartDownload` that may still be running: how to stop each
    /// one, and its task, by which finished ones are pruned.
    downloads: std::collections::HashMap<
        crate::engine::events::DownloadId,
        (tokio_util::sync::CancellationToken, tokio::task::JoinHandle<()>),
    >,
    /// Source of [`DownloadOfferId`]s; unique within the tab.
    next_offer: u64,
    /// The icon last fetched for the document a renderer process reported, so
    /// the renders that follow do not fetch it again. Cleared when a navigation
    /// commits a new document.
    remote_favicon: Option<Url>,
    /// The history entry the shown page is on: the one its document was
    /// committed to, or a fragment navigation's since. A traversal moves the
    /// cursor before its load commits, and a title the renderer reports
    /// meanwhile is still this document's, not the cursor's.
    document_entry: Option<HistoryEntryId>,
    /// The document shown is a [`HistoryIntent::StandIn`]: its scroll offset is not the
    /// entry's.
    stand_in: bool,
}

/// Says when one of the user's media preferences is set, for as long as it is kept. Several set
/// in a row may be said once.
struct PreferenceWatch {
    config: Config,
    subscription: SubscriptionId,
    changed: Arc<tokio::sync::Notify>,
}

impl PreferenceWatch {
    fn new(config: Config) -> Self {
        let changed = Arc::new(tokio::sync::Notify::new());
        let subscription = config.subscribe(MediaPreferences::KEYS, {
            let changed = Arc::clone(&changed);
            move |_, _| changed.notify_one()
        });
        Self {
            config,
            subscription,
            changed,
        }
    }
}

impl Drop for PreferenceWatch {
    fn drop(&mut self) {
        self.config.unsubscribe(self.subscription);
    }
}

/// A fragment navigation waiting for the answers to what was posted to the document thread
/// before it, as `navigate_request` was asked for it.
struct WaitingNavigation {
    /// The last command to the document half whose answer comes first (`page_seq`).
    after: u64,
    url: Url,
    method: Method,
    body: Option<RequestBody>,
    history: HistoryIntent,
    initiator: Option<Url>,
    referrer_policy: Option<gosub_sonar::ReferrerPolicy>,
    cache_mode: CacheMode,
}

/// Deferred scroll for a freshly committed document.
#[derive(Debug, Clone, PartialEq)]
enum PendingScroll {
    /// Restore a saved history offset (reload, back/forward).
    Offset(i32, i32),
    /// Scroll to the element the URL fragment indicates (fresh load of `…#anchor`).
    Fragment(String),
}

impl<C: RenderConfiguration> TabWorker<C> {
    /// Creates a new tab. Does NOT spawn the tab worker
    pub(crate) fn new(
        tab_id: TabId,
        zone_id: ZoneId,
        services: EffectiveTabServices,
        zone_context: Arc<ZoneContext<C>>,
        sink: Arc<TabSink>,
        cmd_rx: mpsc::Receiver<TabMessage>,
        self_tx: mpsc::WeakSender<TabMessage>,
    ) -> Self {
        let config_store = zone_context.config_store.clone();
        #[allow(unused_mut)] // mut only used on the isolation-capable platform below
        let mut context = BrowsingContext::with_loader(
            config_store.clone(),
            crate::net::brokered_loader::BrokeredLoader::new(zone_id, Some(tab_id), zone_context.io_tx.clone())
                .with_accept_language(services.accept_language.clone())
                .shared(),
        );

        // Install this tab's remote-render mode per the configured font
        // system's (static) confinement tier: `Full` renders through the
        // engine's warmed fork server, `FontPathsReadable` spawns a throwaway
        // exec'd renderer per render, `Unsupported` stays in-process. A remote
        // render hands back CPU tiles for the host to composite, so a backend
        // that presents a GPU texture instead (Vello) stays in-process too.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        if zone_context.render_backend.renders_to_gpu_texture() {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                log::info!(
                    "renderer process off: the {} backend presents a GPU texture, and remote renders \
                     produce CPU tiles",
                    zone_context.render_backend.name()
                )
            });
        } else {
            use crate::engine::context::RemoteRenderer;
            use gosub_interface::font_system::{Confinement, FontSystem as _};
            match C::FontSystem::confinement() {
                Confinement::Full => {
                    if let Some(pool) = zone_context.engine_context.renderer_pool.get() {
                        context.set_remote_renderer(
                            RemoteRenderer::Resident {
                                pool: Arc::clone(pool),
                                zone: zone_id,
                                tab: tab_id,
                            },
                            tab_id.to_string(),
                        );
                    } else if let Some(server) = zone_context.engine_context.renderer_process.get() {
                        context.set_remote_renderer(RemoteRenderer::ForkServer(Arc::clone(server)), tab_id.to_string());
                    }
                }
                Confinement::FontPathsReadable => {
                    if config_store.get_bool("security.renderer_process") {
                        context.set_remote_renderer(RemoteRenderer::ExecPerRender, tab_id.to_string());
                    }
                }
                Confinement::Unsupported(_) => {}
            }
        }
        let runtime = TabRuntime::with_fps(config_store.get_uint("renderer.tab.default_fps") as u32);

        let (remote_script_replies, remote_script_inbox) = tokio::sync::mpsc::unbounded_channel();
        let (local_script_replies, local_script_inbox) = tokio::sync::mpsc::unbounded_channel();
        let (script_asks, script_ask_inbox) = tokio::sync::mpsc::unbounded_channel();
        Self {
            tab_id,
            zone_id,
            services,
            script: None,
            pending_script: None,
            document_in_renderer: false,
            remote_script_replies,
            remote_script_inbox,
            remote_script_next: 0,
            script_page: 0,
            page_scripts_due: 0,
            local_script_replies,
            local_script_inbox,
            script_asks,
            script_ask_inbox,
            waiting_script_asks: Vec::new(),
            remote_script_published: 0,
            remote_script_done: Default::default(),
            zone_context,
            sink,
            cmd_rx,
            dns_wait: DnsWait {
                self_tx,
                retry: None,
                started_again: HashSet::new(),
            },
            context,
            state: TabState::Idle,
            favicon: vec![],
            title: config_store.get_string("useragent.tab.default_title"),
            pending_url: None,
            current_url: None,
            referrer_policy: gosub_sonar::ReferrerPolicy::default(),
            is_loading: false,
            is_error: false,
            scroll_reset: false,
            surface: None,
            present_mode: PresentMode::Fifo,
            desired_viewport: Default::default(),
            reported_page_scale: None,
            visual: VisualViewport::new(0, 0, PageScale::identity(0, 0)),
            document_visual: None,
            reported_visual: None,
            display_scale: None,
            committed_view: None,
            pinch_at: None,
            scroll_x: 0,
            scroll_y: 0,
            // The engine owns wheel-scroll smoothing; embedders send one delta per notch.
            scroll: ScrollState::new(default_text_scroll()),
            scroll_anim_last: None,
            runtime,
            load: None,
            active_nav: None,
            timing_scope: None,
            first_paint_due: false,
            document_gone: None,
            diagnostics_due: None,
            history: History::default(),
            reported_cursor: CursorShape::Default,
            page_capture: false,
            page_focus: None,
            pending_scroll: None,
            waiting_navigations: std::collections::VecDeque::new(),
            unscrolled: None,
            acting_on_replies: false,
            pending_offers: std::collections::VecDeque::new(),
            downloads: std::collections::HashMap::new(),
            next_offer: 0,
            remote_favicon: None,
            document_entry: None,
            stand_in: false,
        }
    }

    /// Spawns the tab worker into a new task and returns the join handle
    /// Give the media store somewhere to send the requests it cannot make itself.
    ///
    /// Here rather than in [`Self::new`], which is a synchronous public constructor: the
    /// source needs a runtime handle to spawn its fetches on -- its callers are plain threads
    /// waiting on the hand-off, with no runtime of their own -- and `Handle::current()`
    /// panics outside a runtime. `run_worker` is a future, so by definition something is
    /// polling it, and it runs before the first layout can ask for an image.
    fn wire_media_source(&mut self) {
        self.context.set_media_source(std::sync::Arc::new(
            crate::engine::media_source::EngineMediaSource::new(
                self.zone_id,
                self.tab_id,
                self.zone_context.io_tx.clone(),
                tokio::runtime::Handle::current(),
                self.services.accept_language.clone(),
            ),
        ));
    }

    pub fn spawn_worker(self) -> anyhow::Result<JoinHandle<()>> {
        let name = format!("Tab Worker {}", self.tab_id);
        let tab_id = self.tab_id;
        let zone_id = self.zone_id;
        let event_tx = self.zone_context.event_tx.clone();
        let tab_identities = self.zone_context.tab_identities.clone();
        let request_reference_map = self.zone_context.request_reference_map.clone();
        let dns_fallback = self.zone_context.engine_context.dns_fallback.clone();
        let worker = spawn_named(&name, self.run_worker());

        // Crash containment (in-process): a panic anywhere in the worker kills only its
        // task. This watchdog turns that into a `TabCrashed` event so the shell can show
        // a crashed-tab page and recreate the tab, instead of a silently dead handle.
        let join_handle = spawn_named(&format!("{name} watchdog"), async move {
            let Err(join_err) = worker.await else {
                return; // clean exit: TabClosed was emitted by the run loop
            };
            let error = if join_err.is_panic() {
                crate::engine::script::panic_message(join_err.into_panic().as_ref())
            } else {
                "worker task was cancelled".into()
            };
            log::error!("Tab[{tab_id:?}] worker crashed: {error}");
            // The run loop's own cleanup never ran: drop the jar reference here,
            // so a fetch the dead tab left behind goes out without cookies.
            tab_identities.remove(tab_id);
            dns_fallback.forget(tab_id);
            SECURITY.remove(tab_id);
            request_reference_map.write().retain(|_, owner| *owner != tab_id);
            let _ = event_tx.send(EngineEvent::TabCrashed { tab_id, zone_id, error });
        });

        Ok(join_handle)
    }

    /// One frame onto the telemetry firehose: how it was produced and what it
    /// cost, so a viewer can see stalls as they happen.
    fn report_frame(&self, path: &str, started: std::time::Instant) {
        if !crate::telemetry::enabled() {
            return;
        }
        crate::telemetry::emit(
            "tab.frame",
            serde_json::json!({
                "tab": self.tab_id.to_string(),
                "path": path,
                "frame_us": started.elapsed().as_micros() as u64,
                "scroll_y": self.context.scroll_xy().1,
            }),
        );
    }

    // Main loop of the tab worker
    async fn run_worker(mut self) {
        self.sink.set_worker_started_now();
        self.wire_media_source();

        // Publish this tab's jar to the I/O side, which attaches cookies on its
        // behalf from now on - the tab itself never handles a cookie value. The
        // zone's certificate pins and client identities go with it, for the same reason.
        self.zone_context.tab_identities.register(
            self.tab_id,
            self.services.cookie_jar.clone(),
            self.services.certificates.clone(),
        );
        // And its security slot, which the requests it makes write to.
        SECURITY.register(self.tab_id, Arc::clone(&self.sink.security));

        // Announce creation
        self.send_event(EngineEvent::TabCreated {
            tab_id: self.tab_id,
            zone_id: self.zone_id,
        });

        // Store the nav-result receiver OUTSIDE the select! loop so it survives across
        // iterations even when another arm fires first.  oneshot::Receiver is Unpin, so
        // `&mut pending_nav_rx.as_mut().unwrap()` is a stable borrow we can reuse.
        let mut pending_nav_rx: Option<oneshot::Receiver<NavigationResult<C>>> = None;
        let mut crashed = None;
        let preferences = PreferenceWatch::new(self.zone_context.config_store.clone());
        // what changed since the context read them
        self.context.follow_preferences();

        loop {
            self.follow_clamped_scroll();
            // A scroll since the reset makes the offset the shown page's again.
            if self.scroll_reset && !self.is_loading && (self.scroll_x, self.scroll_y) != (0, 0) {
                self.scroll_reset = false;
            }
            // Whatever the last event did to the scroll offset, for `TabHandle::history`. Not
            // while a navigation runs or a saved offset waits for layout: the offset reads 0
            // then, and the entry already holds the right one.
            let settled = self.scroll_settled();
            self.sink.set_scroll(
                self.document_entry
                    .filter(|_| settled)
                    .map(|entry| (entry, (self.scroll_x, self.scroll_y))),
            );

            // Sync pending_nav_rx with self.load so a freshly-set load is picked up.
            // Only take the receiver; leave self.load so the cancel token remains
            // reachable for CancelNavigation commands.
            if pending_nav_rx.is_none() {
                if let Some(load) = self.load.as_mut() {
                    if let Some(rx) = load.rx.take() {
                        pending_nav_rx = Some(rx);
                    }
                }
            }

            select! {
                // Handle tick for redraws
                _ = self.runtime.interval.tick(), if self.runtime.drawing_enabled => {
                    if let Err(e) = self.tick_draw().await {
                        self.state = TabState::Failed(format!("Tab {:?} tick error: {}", self.tab_id, e));
                        self.runtime.dirty = true;
                    }
                }

                // In-flight load completion - uses a persistent receiver so it is not
                // dropped when another arm fires in the same select! invocation.
                result = async {
                    match pending_nav_rx.as_mut() {
                        Some(rx) => rx.await,
                        None => std::future::pending().await,
                    }
                }, if pending_nav_rx.is_some() => {
                    pending_nav_rx = None;
                    match result {
                        Ok(res) => self.on_nav_result(res),
                        Err(e) => {
                            log::error!("Tab {:?} load receive error: {}", self.tab_id, e);
                        }
                    }
                }

                // The user's preferences changed
                () = preferences.changed.notified() => {
                    if self.context.follow_preferences() {
                        self.runtime.dirty = true;
                    }
                }

                // The answer of a script that ran in the renderer
                Some(reply) = self.remote_script_inbox.recv() => self.on_remote_script_reply(reply),

                // The answer of a script that ran here
                Some((sent_to, result)) = self.local_script_inbox.recv() => {
                    let event = local_script_event(self.tab_id, sent_to, self.script_page, result);
                    self.send_event(event);
                }

                // A history entry or traversal a page's scripts asked for
                Some(ask) = self.script_ask_inbox.recv() => self.on_script_ask(ask),

                // The answer of the document half on its thread, or its thread ending
                () = self.context.page_replies_ready(), if self.context.page_on_thread() => {
                    self.act_on_page_replies();
                    if std::mem::replace(&mut self.runtime.render_now, false) && self.runtime.drawing_enabled {
                        if let Err(e) = self.tick_draw().await {
                            self.state = TabState::Failed(format!("Tab {:?} immediate render error: {}", self.tab_id, e));
                            self.runtime.dirty = true;
                        }
                    }
                }

                // Handle incoming tab commands from the UA, and the engine's retries
                msg = self.cmd_rx.recv() => {
                    match msg {
                        Some(TabMessage::Command(cmd)) => {
                            if self.handle_tab_command(cmd).is_break() {
                                break;
                            }
                        }
                        Some(TabMessage::RetryAfterDnsFallback(nav_id)) => self.retry_after_dns_fallback(nav_id),
                        None => break,
                    }
                    // If the command (e.g. hover change) requested an immediate render,
                    // call tick_draw now instead of waiting up to 1/fps seconds for the tick.
                    // Not while drawing is suspended; the next tick after a resume draws it.
                    if std::mem::replace(&mut self.runtime.render_now, false) && self.runtime.drawing_enabled {
                        if let Err(e) = self.tick_draw().await {
                            self.state = TabState::Failed(format!("Tab {:?} immediate render error: {}", self.tab_id, e));
                            self.runtime.dirty = true;
                        }
                    }
                }
            }

            // Whichever arm found it: nothing of the page is left to show or to take input.
            if let Some(error) = self.document_gone.take() {
                crashed = Some(error);
                break;
            }
        }

        self.zone_context.engine_context.dns_fallback.forget(self.tab_id);
        // Drop the jar reference before announcing closure: a fetch that outlives
        // the tab then goes out without cookies rather than against a stale jar.
        self.zone_context.tab_identities.remove(self.tab_id);
        SECURITY.remove(self.tab_id);
        // The references this tab's requests were attributed by go with it.
        {
            let tab_id = self.tab_id;
            self.zone_context
                .request_reference_map
                .write()
                .retain(|_, owner| *owner != tab_id);
        }
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        self.context.release_remote_renderer();

        // Receiver may already be gone at shutdown; that is expected.
        let _ = self.zone_context.event_tx.send(match crashed {
            Some(error) => EngineEvent::TabCrashed {
                tab_id: self.tab_id,
                zone_id: self.zone_id,
                error,
            },
            None => EngineEvent::TabClosed {
                tab_id: self.tab_id,
                zone_id: self.zone_id,
            },
        });
        self.services.storage.drop_tab(self.zone_id, self.tab_id);
    }

    /// Fetch the document's icon through the zone fetcher (so it carries the UA, cookies and
    /// shows up in resource events) and emit `FavIconChanged` with its bytes on success.
    /// Fire-and-forget: runs on its own task, cancelled with the navigation.
    fn fetch_favicon(&self, icon_url: Url, nav_cancel: &CancellationToken) {
        let Some(base_url) = self.context.document_url().cloned() else {
            return;
        };
        // The icon URL is the page's (via the renderer): web schemes only,
        // plus a file page's own files.
        let allowed = matches!(icon_url.scheme(), "http" | "https")
            || (icon_url.scheme() == "file" && base_url.scheme() == "file");
        if !allowed {
            log::debug!("favicon {icon_url}: scheme not allowed, ignored");
            return;
        }
        let kind = ResourceKind::Image { imageset: false };
        let req_id = RequestId::new();
        REF_REGISTRY.register_request(req_id, kind, Initiator::Other);
        let mut headers = HeaderMap::new();
        if let Ok(val) = kind.accept_header().parse() {
            headers.insert(http::header::ACCEPT, val);
        }
        // The referrer marks the requesting document; it lets file:// pages load their
        // own icons (the file loader gates subresources on it).
        let req = FetchRequest::builder(Method::GET, icon_url.clone())
            .with_req_id(req_id)
            .with_headers(headers)
            .with_priority(Priority::Low)
            .with_kind(kind.to_net())
            .with_initiator(Initiator::Other.to_net())
            .subresource_of(&base_url, self.context.document_referrer_policy(), kind)
            .with_streaming(false)
            .with_auto_decode(true)
            .build();

        let tab_id = self.tab_id;
        let zone_id = self.zone_id;
        let io_tx = self.zone_context.io_tx.clone();
        let event_tx = self.zone_context.event_tx.clone();
        let cancel = nav_cancel.child_token();
        spawn_named("tab-favicon", async move {
            let Ok((handle, rx)) = submit_to_io(zone_id, Some(tab_id), req, io_tx, Some(cancel.clone())).await else {
                return;
            };
            let result = tokio::select! {
                _ = cancel.cancelled() => {
                    handle.cancel.cancel();
                    return;
                }
                r = rx => r,
            };
            let Ok(FetchResult::Buffered { meta, body }) = result else {
                return;
            };
            if meta.status != 200 || body.is_empty() || body.len() > MAX_FAVICON_BYTES {
                log::debug!(
                    "favicon {icon_url}: status {} ({} bytes), ignored",
                    meta.status,
                    body.len()
                );
                return;
            }
            // The embedder will hand these bytes to an image decoder in its
            // own process: at least require the response to say it is an image.
            // A missing or unreadable type says nothing of the kind.
            let is_image = meta
                .headers
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| {
                    // Media types are case-insensitive: `Image/PNG` is an image.
                    ct.trim_start()
                        .get(..6)
                        .is_some_and(|t| t.eq_ignore_ascii_case("image/"))
                });
            if !is_image {
                log::debug!("favicon {icon_url}: not an image content type, ignored");
                return;
            }
            let _ = event_tx.send(EngineEvent::FavIconChanged {
                tab_id,
                favicon: body.to_vec(),
            });
        });
    }

    /// The rasterizer this tab draws tiles with, and how: the backend's own. A backend without
    /// one gets the pages of a renderer process as tiles; the engine's own pages, rendered
    /// here, then get the renderer's rasterizer, so they come out as tiles too.
    fn tile_rasterizer(
        &self,
    ) -> Option<(
        Box<dyn gosub_render_pipeline::rasterizer::Rasterable + Send + Sync>,
        RasterStrategy,
    )> {
        let backend = &self.zone_context.render_backend;
        let fonts = self.zone_context.font_system.clone();
        // `create_rasterizer` is type-erased (the backend trait lives in `gosub_interface`,
        // which can't name the pipeline's `Rasterable`); recover it here.
        if let Some(rasterizer) =
            gosub_render_pipeline::rasterizer::downcast_rasterizer(backend.create_rasterizer(fonts.clone()))
        {
            return Some((rasterizer, backend.raster_strategy()));
        }
        if !self.context.has_remote_renderer() {
            return None;
        }
        C::forked_tile_rasterizer(fonts).map(|rasterizer| (rasterizer, RasterStrategy::ParallelCached))
    }

    /// Whether this tab's full renders go out-of-process (fork server or
    /// exec-per-render). Decides both the routing and whether navigation
    /// captures the document source (the renderer re-parses it there).
    fn remote_render_available(&self) -> bool {
        // What `new` installed for this tab, not what the engine could offer:
        // a backend that presents a GPU texture gets no renderer although the
        // engine has one, and a tab without one must parse its documents here.
        self.context.has_remote_renderer()
    }

    /// End a navigation that leaves the current document showing. Not an error: the
    /// Cancelled event stops the shell's spinner and puts its address bar back.
    fn end_navigation_in_place(&mut self, nav_id: NavigationId, url: Url, reason: &str) {
        self.sink.security.abandon(nav_id);
        // A superseded navigation's result: the tab's state is the newer one's.
        if self.active_nav.as_ref().is_some_and(|a| a.nav_id == nav_id) {
            self.active_nav = None;
            self.load = None;
            self.is_loading = false;
            self.is_error = false;
            self.state = TabState::Idle;
            self.pending_url = None;
            // The I/O side has had the target as the tab's document since the navigation
            // began; requests without a document of their own go back to the page that stays.
            if let Some(shown) = self.current_url.clone() {
                self.announce_top_level(&shown);
            }
            self.return_to_document_entry();
        }
        self.send_event(EngineEvent::Navigation {
            tab_id: self.tab_id,
            event: NavigationEvent::Cancelled {
                nav_id,
                url,
                reason: crate::engine::events::CancelReason::Custom(reason.into()),
            },
        });
    }

    /// Undo what the start of a navigation did to the page that stays: a traversal moved the
    /// history cursor, and every navigation scrolled to the top and unzoomed. The offset is the
    /// one saved on the document's entry when the navigation began.
    fn return_to_document_entry(&mut self) {
        // Not when the screen or the layout viewport changed meanwhile: that rebuilt the
        // visual viewport for them, unzoomed.
        if let Some(saved) = self.document_visual.take() {
            let (width, height) = (self.desired_viewport.width, self.desired_viewport.height);
            if saved.shows(width, height, &self.context.page_scale()) {
                self.visual = saved;
                self.report_visual_viewport();
            }
        }
        let Some(entry) = self.document_entry else {
            return;
        };
        if self.history.current() != Some(entry) && self.history.go_to(entry).is_some() {
            self.emit_history_changed();
        }
        if let Some((x, y)) = self.history.entry(entry).map(|e| e.scroll) {
            self.apply_scroll(x, y);
        }
    }

    fn on_nav_result(&mut self, res: NavigationResult<C>) {
        match res {
            NavigationResult::Ok {
                nav_id,
                final_url,
                title,
                doc,
                source,
                referrer_policy,
                deferred_fonts,
            } => {
                // A load that was cancelled or replaced can have sent its document before it
                // saw that; it is no longer this tab's to show.
                if !self.active_nav.as_ref().is_some_and(|a| a.nav_id == nav_id) {
                    log::debug!("Tab {:?}: dropping the document of an ended navigation", self.tab_id);
                    return;
                }
                let as_get = self.sink.security.redirected_to_get(nav_id);
                let error_page = self.active_nav.as_ref().is_some_and(|a| a.error_page);
                if error_page {
                    self.sink.security.abandon(nav_id);
                } else {
                    // Before the document is handed on: its subresources count into this.
                    self.sink.security.commit(nav_id, &final_url);
                }
                // The I/O side judges this document's loads by where this
                // navigation's response came from - before a renderer is handed
                // the document and can ask for anything.
                self.announce_commit(nav_id);
                // A new document: whatever icon the last one had is not this one's.
                self.remote_favicon = None;
                // Everything the pipeline records from here belongs to this navigation.
                // Set before the document so the first rebuild is already attributed.
                let scope = gosub_shared::timing::ScopeId(nav_id.0);
                self.context.set_timing_scope(Some(scope));
                self.timing_scope = Some(scope);
                self.first_paint_due = true;
                // Explicit scope rather than the thread-local one: this is the worker's
                // async loop, where a thread-local scope is not reliable.
                gosub_shared::timing::mark_in(
                    scope,
                    gosub_shared::timing::Timing::PageDomComplete,
                    Some(final_url.to_string()),
                );
                self.context.set_media_navigation(
                    Some(final_url.clone()),
                    referrer_policy,
                    crate::net::req_ref_tracker::RequestReference::Navigation(nav_id),
                );
                let nav_cancel = self
                    .active_nav
                    .as_ref()
                    .filter(|a| a.nav_id == nav_id)
                    .map(|a| a.cancel.clone());
                // scripts still running in the page this one replaces answer with an error
                self.script_page += 1;
                match (doc, source) {
                    (Some(doc), _) => {
                        // The thread the document was parsed on, which its scripts run on, or
                        // a new one when it was not parsed for this navigation's commit. The
                        // document half lives there, with the DOM its scripts change.
                        let thread =
                            adopt_pending(&mut self.pending_script, nav_id).unwrap_or_else(|| self.new_script_thread());
                        self.script = Some(Arc::clone(&thread));
                        self.give_up_page_scripts();
                        self.document_in_renderer = false;
                        self.context.set_document(Arc::clone(&doc), thread);
                        self.context.set_document_referrer_policy(referrer_policy);
                        self.context.set_document_navigation(nav_id);
                        self.context.set_deferred_fonts(deferred_fonts);
                        if let Some(cancel) = &nav_cancel {
                            if let Some(icon) = crate::html::favicon_url::<C>(&doc, &final_url) {
                                self.fetch_favicon(icon, cancel);
                            }
                        }
                    }
                    // The renderer process parses; title and icon arrive with
                    // its first render (see `apply_remote_document_meta`).
                    (None, Some(source)) => {
                        self.script = None;
                        // a newer navigation's thread stays for when that one commits
                        drop(adopt_pending(&mut self.pending_script, nav_id));
                        self.give_up_page_scripts();
                        self.document_in_renderer = true;
                        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
                        {
                            let scripts = self.remote_script_settings();
                            self.context.set_remote_scripts(scripts);
                        }
                        self.context.set_document_source(final_url.clone(), source);
                        self.context.set_document_referrer_policy(referrer_policy);
                        self.context.set_document_navigation(nav_id);
                    }
                    (None, None) => {
                        log::error!(
                            "Tab[{:?}] navigation produced neither a document nor its source",
                            self.tab_id
                        );
                    }
                }
                self.current_url = Some(final_url.clone());
                self.referrer_policy = referrer_policy;
                // The document's own title, if it has one yet: `self.title` may
                // still be the last page's (a remote page's comes later).
                let visit_title = title.clone().unwrap_or_default();
                let title_changed = title.as_ref().is_some_and(|t| *t != self.title);
                if let Some(t) = title.clone() {
                    self.title = t;
                }
                self.is_loading = false;
                self.is_error = false;
                self.state = TabState::Idle;
                self.runtime.dirty = true;

                // Commit to session history. The final URL is used so server redirects
                // collapse into one entry.
                // A POST's document is one only a POST gets again, unless a redirect on the
                // way made the request a GET.
                let (intent, post) = self
                    .active_nav
                    .as_ref()
                    .map(|a| (a.history, a.post && !as_get))
                    .unwrap_or((HistoryIntent::Push, false));
                let restore_scroll = match intent {
                    HistoryIntent::Push => {
                        self.history.push(final_url.clone(), title);
                        None
                    }
                    HistoryIntent::Reload => {
                        self.history.replace_current_url(final_url.clone());
                        self.history.set_current_title(title);
                        self.history.current_entry().map(|e| e.scroll)
                    }
                    HistoryIntent::Replace => {
                        self.history.replace_current_url(final_url.clone());
                        self.history.set_current_title(title);
                        None
                    }
                    HistoryIntent::Traverse(entry) => {
                        self.history.replace_current_url(final_url.clone());
                        self.history.set_current_title(title);
                        self.history.entry(entry).map(|e| e.scroll)
                    }
                    HistoryIntent::StandIn => None,
                };
                self.stand_in = matches!(intent, HistoryIntent::StandIn);
                // Whatever the entry was before, it now holds the document this fetch got.
                if let Some(entry) = self.history.current().filter(|_| !self.stand_in) {
                    self.history.set_post(entry, post);
                    self.history.set_document(entry, Some(self.script_page), None);
                }
                self.document_entry = self.history.current();
                self.scroll_reset = false;
                self.document_visual = None;
                // Where to land once layout exists: a saved offset wins (returning to an entry
                // the user scrolled), otherwise the URL's fragment, otherwise the top.
                self.pending_scroll = match restore_scroll {
                    Some(offset) if offset != (0, 0) => Some(PendingScroll::Offset(offset.0, offset.1)),
                    _ => final_url
                        .fragment()
                        .filter(|f| !f.is_empty())
                        .map(|f| PendingScroll::Fragment(f.to_string())),
                };

                // Global visited history (URL-bar completion, gosub://history). Only real
                // remote pages: internal pages and LoadHtml stand-ins are not "places".
                if let Some(places) = &self.services.places {
                    if crate::net::protocols::is_network_place(&final_url) {
                        places.record_visit(final_url.as_str(), &visit_title);
                    }
                }

                // The handle shows the new page before anyone woken by `Finished` reads it.
                self.publish_tab_state();
                // After the publish, so `tab.title()` already answers the new title.
                if title_changed {
                    self.send_event(EngineEvent::TitleChanged {
                        tab_id: self.tab_id,
                        title: self.title.clone(),
                    });
                }
                if !error_page {
                    self.send_event(EngineEvent::SecurityChanged { tab_id: self.tab_id });
                }
                self.send_event(EngineEvent::Navigation {
                    tab_id: self.tab_id,
                    event: NavigationEvent::Finished { nav_id, url: final_url },
                });
                self.diagnostics_due = Some(nav_id);
                self.emit_history_changed();
                // set_document cleared hover state; the next mouse move re-derives it.
                self.report_cursor(CursorShape::Default);
                // A new page: whatever the old one held or focused is gone.
                self.page_capture = false;
                self.page_focus = None;
                // what its scripts asked for while it was parsed
                for (from, navigation) in std::mem::take(&mut self.waiting_script_asks) {
                    if self
                        .script
                        .as_ref()
                        .is_some_and(|thread| std::ptr::eq(from.as_ptr(), Arc::as_ptr(thread)))
                    {
                        self.script_navigate(navigation);
                    }
                }
            }
            NavigationResult::NoContent { nav_id, url } => {
                self.end_navigation_in_place(nav_id, url, "no content");
            }
            NavigationResult::Download { nav_id, meta, spool } => {
                // Not an error and not a page change: the tab stays on its current document
                // and the shell gets a download offer.
                // The navigation ends here, without cancelling it: its token is the fetch's
                // parent, so the next navigation or a CancelNavigation would stop the body
                // under an accepted download. The spool owns the fetch from now on.
                let post = !self.sink.security.redirected_to_get(nav_id)
                    && self.active_nav.as_ref().is_some_and(|a| a.nav_id == nav_id && a.post);
                self.end_navigation_in_place(nav_id, meta.final_url.clone(), "download");
                let info = crate::net::types::ResponseInfo::from(&meta);
                self.next_offer += 1;
                let pending = PendingDownload {
                    offer: DownloadOfferId(self.next_offer),
                    suggested_filename: info.suggested_filename(),
                    content_type: info.content_type,
                    total_bytes: info.content_length,
                    url: info.final_url,
                };
                self.remember_offer(pending.clone(), spool, post);
                self.send_event(EngineEvent::DownloadRequested {
                    tab_id: self.tab_id,
                    offer: pending.offer,
                    url: pending.url,
                    suggested_filename: pending.suggested_filename,
                    content_type: pending.content_type,
                    total_bytes: pending.total_bytes,
                });
            }
            NavigationResult::Err { nav_id, error } => {
                // its thread goes; a newer navigation's stays
                drop(adopt_pending(&mut self.pending_script, nav_id));
                self.is_loading = false;
                self.is_error = true;
                // The zoom stays reset, and a later navigation keeps the zoom from then on. Not
                // for a superseded navigation's result: the newer one is keeping the page's zoom.
                if self.active_nav.as_ref().is_some_and(|a| a.nav_id == nav_id) {
                    self.document_visual = None;
                }
                self.state = TabState::Failed(error.to_string());
                self.runtime.dirty = true;

                let url = self
                    .active_nav
                    .as_ref()
                    .map(|a| a.url.clone())
                    .or_else(|| self.pending_url.clone())
                    .unwrap_or_else(about_blank);

                // Started again once the user allows the DNS fallback, if its lookup waited for
                // that.
                if let Some(nav) = self.active_nav.as_ref().filter(|a| a.may_start_again(nav_id)) {
                    let waits = self.zone_context.engine_context.dns_fallback.note_failed(
                        self.tab_id,
                        &error.to_string(),
                        crate::net::dns_fallback::FailedTab {
                            nav_id,
                            tx: self.dns_wait.self_tx.clone(),
                        },
                    );
                    if waits {
                        self.dns_wait.retry = Some(DnsRetry {
                            nav_id,
                            url: nav.url.clone(),
                            history: nav.history,
                            start: nav.start.clone(),
                            reach: self
                                .zone_context
                                .tab_identities
                                .get(self.tab_id)
                                .map_or(AddressSpace::Public, |id| id.protocol_navigation_reach(nav_id)),
                        });
                    }
                }
                let error = LoadError::from(error);
                if self.sink.security.fail(nav_id, &url, &error).is_some() {
                    self.send_event(EngineEvent::SecurityChanged { tab_id: self.tab_id });
                }
                self.send_event(EngineEvent::Navigation {
                    tab_id: self.tab_id,
                    event: NavigationEvent::Failed {
                        nav_id: Some(nav_id),
                        url,
                        error,
                    },
                });
            }
        }
    }

    /// Handle a key press. Keys act on the page (focus traversal, link activation,
    /// scrolling); the shell has already consumed its own shortcuts before forwarding.
    /// Text editing is not here yet - that arrives with the editing slice of M1.
    /// Where a page's link may take the tab, clicked or activated from the
    /// keyboard alike: to the web, or from a file page to another file - never
    /// to an internal page. `None` when it may not, or `href` does not resolve.
    fn page_link_target(&self, href: &str) -> Option<Url> {
        let current = self.current_url.as_ref()?;
        let url = current.join(href).ok()?;
        if !crate::engine::tab::page_may_navigate(current, &url) {
            log::debug!("link to {href} not followed: scheme not allowed from a page");
            return None;
        }
        Some(url)
    }

    fn handle_key_down(&mut self, key: &str, modifiers: Modifiers) -> ControlFlow {
        let scroll_key = ScrollKey::of(key, modifiers);
        // The page gets the key first and scrolls with it only when it does not take it (an
        // effect). With nothing focused on a resident renderer's page the page-scrolling keys
        // scroll here at once: nothing there would take them.
        let scrolls_here = self.remote_input_available() && self.page_focus.is_none() && scroll_key.is_some();
        if !scrolls_here {
            if let Some(taken) = self.forward_input(InputEvent::KeyDown {
                key: key.to_string(),
                modifiers: modifiers.bits(),
            }) {
                match taken {
                    InputTaken::Renderer => self.runtime.dirty = true,
                    // what it changed is noted with the reply
                    InputTaken::Posted => {}
                }
                return ControlFlow::Continue;
            }
        }
        match scroll_key {
            Some(key) => self.scroll_by_key(key),
            None => ControlFlow::Continue,
        }
    }

    /// Scroll the page as a key asks.
    fn scroll_by_key(&mut self, key: ScrollKey) -> ControlFlow {
        /// One arrow-key step, matching a wheel notch.
        const LINE: f32 = 40.0;
        /// "Almost to the end of the page" - clamped to the real maximum by the scroll state, so
        /// it means "top"/"bottom" for Home/End.
        const FAR: f32 = 1.0e9;
        let page = (self.context.viewport().height as f32 - LINE).max(LINE);
        match key {
            ScrollKey::LineDown => self.scroll_page_by(0.0, LINE, false),
            ScrollKey::LineUp => self.scroll_page_by(0.0, -LINE, false),
            ScrollKey::LineRight => self.scroll_page_by(LINE, 0.0, false),
            ScrollKey::LineLeft => self.scroll_page_by(-LINE, 0.0, false),
            ScrollKey::PageDown => self.scroll_page_by(0.0, page, false),
            ScrollKey::PageUp => self.scroll_page_by(0.0, -page, false),
            ScrollKey::Home => self.scroll_page_by(0.0, -FAR, false),
            ScrollKey::End => self.scroll_page_by(0.0, FAR, false),
        }
    }

    /// Hold an offer's body until the embedder answers or the tab goes away. Bounded, so an
    /// embedder that ignores offers cannot accumulate temp files without limit; the oldest
    /// offer is evicted first. Dropping a `Spool` stops its writing and deletes its file.
    fn remember_offer(&mut self, info: PendingDownload, body: crate::net::Spool, post: bool) {
        const MAX_PENDING: usize = 8;
        self.pending_offers.push_back(PendingOffer { info, body, post });
        while self.pending_offers.len() > MAX_PENDING {
            self.pending_offers.pop_front();
        }
        self.publish_pending_downloads();
    }

    fn take_offer(&mut self, offer: DownloadOfferId) -> Option<PendingOffer> {
        let idx = self.pending_offers.iter().position(|p| p.info.offer == offer)?;
        let taken = self.pending_offers.remove(idx);
        self.publish_pending_downloads();
        taken
    }

    /// Mirror the pending offers onto the sink so a shell that missed a
    /// `DownloadRequested` can still find them.
    /// The bounds on a download spooled for this tab, from the settings as they are now.
    fn download_spool_limits(&self) -> crate::net::SpoolLimits {
        let config = &self.zone_context.config_store;
        crate::net::SpoolLimits {
            per_download: config.get_uint("net.download.max_spool_bytes") as u64,
            total: config.get_uint("net.download.max_total_spool_bytes") as u64,
            budget: Arc::clone(&self.zone_context.engine_context.download_spool),
        }
    }

    fn publish_pending_downloads(&self) {
        self.sink
            .set_pending_downloads(self.pending_offers.iter().map(|p| p.info.clone()).collect());
    }

    /// Remember how to stop download `id`, forgetting downloads that have ended meanwhile.
    fn track_download(
        &mut self,
        id: crate::engine::events::DownloadId,
        cancel: tokio_util::sync::CancellationToken,
        task: tokio::task::JoinHandle<()>,
    ) {
        self.downloads.retain(|_, (_, task)| !task.is_finished());
        self.downloads.insert(id, (cancel, task));
    }

    /// Stop download `id`; it ends with `DownloadCancelled`. One that has ended, or is being
    /// placed, is left alone.
    fn cancel_download(&mut self, id: crate::engine::events::DownloadId) {
        if let Some((cancel, _)) = self.downloads.remove(&id) {
            cancel.cancel();
        }
    }

    /// Load a spooled download offer as the page. The override for a misclassified
    /// response; see [`TabCommand::RenderDownload`].
    fn render_download(&mut self, offer: DownloadOfferId) {
        let Some(PendingOffer { info, body, post }) = self.take_offer(offer) else {
            self.send_event(EngineEvent::Navigation {
                tab_id: self.tab_id,
                event: NavigationEvent::Failed {
                    nav_id: None,
                    url: self.current_url.clone().unwrap_or_else(about_blank),
                    error: LoadError::Content {
                        message: format!("download offer {} is no longer pending", offer.0),
                    },
                },
            });
            return;
        };
        self.begin_local_load(HtmlSource::Spooled(body), info.url);
        // The load just started is the response's own: it keeps the request's method.
        if let Some(active) = self.active_nav.as_mut() {
            active.post = post;
        }
    }

    /// Fetch `url` for the embedder's source view and answer with [`EngineEvent::SourceFetched`].
    ///
    /// Only http(s), `file:` and `data:` URLs. The request is the one the user's own
    /// navigation to it would make (same headers, cookies, cache and reach, see
    /// [`RequestReference::Source`]), buffered, and over http(s) held to
    /// `net.document.max_bytes`: a larger body is an error rather than a cut-off source.
    /// `reload` picks the cache mode as [`TabCommand::Reload`] does. Nothing about the tab
    /// changes: no navigation is announced or committed.
    fn fetch_source(&mut self, url: String, token: crate::engine::events::SourceToken, reload: Option<bool>) {
        let tab_id = self.tab_id;
        let event_tx = self.zone_context.event_tx.clone();
        let answer = move |result| {
            let _ = event_tx.send(EngineEvent::SourceFetched { tab_id, token, result });
        };
        let Ok(url) = Url::parse(&url) else {
            return answer(Err(format!("invalid URL: {url}")));
        };
        // What a source view can show. The engine's own protocols answer with pages they
        // build, which have no source of their own to show.
        if !matches!(url.scheme(), "http" | "https" | "file" | "data") {
            return answer(Err(format!("no source to show for a {}: address", url.scheme())));
        }

        let mut headers = HeaderMap::new();
        if let Some(langs) = &self.services.accept_language {
            if let Ok(val) = langs.parse() {
                headers.insert(http::header::ACCEPT_LANGUAGE, val);
            }
        }
        if let Ok(val) = ResourceKind::Document.accept_header().parse() {
            headers.insert(http::header::ACCEPT, val);
        }

        let req_id = RequestId::new();
        REF_REGISTRY.register_request(req_id, ResourceKind::Document, Initiator::Navigation);
        // Its own key, not the embedder's token: two fetches in flight under one token
        // would share a routing entry, and the first to finish would take it from the other.
        static NEXT_SOURCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let reference = RequestReference::Source(NEXT_SOURCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        self.zone_context
            .request_reference_map
            .write()
            .insert(reference, self.tab_id);
        let max_bytes = self.zone_context.config_store.get_uint("net.document.max_bytes");
        let req = FetchRequest::builder(Method::GET, url)
            .with_reference(REF_REGISTRY.to_net(reference))
            .with_req_id(req_id)
            .with_headers(headers)
            .with_priority(Priority::High)
            .with_kind(ResourceKind::Document.to_net())
            .with_initiator(Initiator::Navigation.to_net())
            .with_streaming(false)
            .with_auto_decode(true)
            .with_max_bytes(max_bytes)
            .with_cache_mode(match reload {
                None => CacheMode::Default,
                Some(false) => CacheMode::NoCache,
                Some(true) => CacheMode::Reload,
            });
        let req = navigation(req, None, self.referrer_policy).build();

        let zone_id = self.zone_id;
        let io_tx = self.zone_context.io_tx.clone();
        let reference_map = self.zone_context.request_reference_map.clone();
        let tab_identities = self.zone_context.tab_identities.clone();
        spawn_named("tab-fetch-source", async move {
            // Each fetch has its own reference, so what is kept under it would only pile up.
            let _cleanup = scopeguard(move || {
                reference_map.write().remove(&reference);
                tab_identities.forget_document(tab_id, reference);
            });
            let result = match submit_to_io(zone_id, Some(tab_id), req, io_tx, None).await {
                Ok((_handle, rx)) => match rx.await {
                    Ok(FetchResult::Buffered { meta, body }) => Ok(SourceBody {
                        status: meta.status,
                        body,
                    }),
                    Ok(FetchResult::Stream { .. }) => Err("the response was streamed, not buffered".into()),
                    Ok(FetchResult::Error(e)) => Err(e.to_string()),
                    Err(_) => Err("fetch channel closed".into()),
                },
                Err(e) => Err(format!("submit failed: {e}")),
            };
            answer(result);
        });
    }

    /// Save a download to `target_path`: an accepted offer's spooled body (moved into place
    /// once it is all written), or `url` fetched through the zone fetcher and streamed to the
    /// file (save-link-as), with progress/finished/failed events carrying `id`. Either runs on
    /// its own task, stopped by [`TabCommand::CancelDownload`] but not by tab shutdown (a
    /// deliberate v1 simplification).
    fn start_download(
        &mut self,
        id: crate::engine::events::DownloadId,
        url: String,
        target_path: std::path::PathBuf,
        offer: Option<DownloadOfferId>,
    ) {
        let Ok(url) = Url::parse(&url) else {
            self.send_event(EngineEvent::DownloadFailed {
                tab_id: self.tab_id,
                id,
                error: format!("invalid URL: {url}"),
            });
            return;
        };

        if let Some(offer) = offer {
            let Some(PendingOffer { info, body, .. }) = self.take_offer(offer) else {
                // Never fall back to a fetch: the body the shell accepted is gone.
                self.send_event(EngineEvent::DownloadFailed {
                    tab_id: self.tab_id,
                    id,
                    error: format!("download offer {} is no longer pending", offer.0),
                });
                return;
            };
            // The body may still be arriving: report its progress until it is all on disk, then
            // place it. Placement is a rename at best and a full copy across filesystems at
            // worst (temp dir vs. download dir is the common case), so it must not run on the
            // worker: that would stall every command and frame tick for the tab.
            let tab_id = self.tab_id;
            let event_tx = self.zone_context.event_tx.clone();
            let total_bytes = info.total_bytes;
            let cancel = tokio_util::sync::CancellationToken::new();
            let cancelled = cancel.clone();
            let task = spawn_named("tab-download-place", async move {
                // Cancellable until the body is all written: dropping the spool stops the
                // writing and removes its temp file. Placement, once begun, finishes.
                let written = tokio::select! {
                    written = async {
                        report_spool_progress(&body, |received_bytes| {
                            let _ = event_tx.send(EngineEvent::DownloadProgress {
                                tab_id,
                                id,
                                received_bytes,
                                total_bytes,
                            });
                        })
                        .await;
                        body.finish().await
                    } => written,
                    _ = cancelled.cancelled() => {
                        let _ = event_tx.send(EngineEvent::DownloadCancelled { tab_id, id });
                        return;
                    }
                };
                let body = match written {
                    Ok(body) => body,
                    Err(e) => {
                        let _ = event_tx.send(EngineEvent::DownloadFailed {
                            tab_id,
                            id,
                            error: format!("{e:#}"),
                        });
                        return;
                    }
                };
                let dest = target_path.clone();
                // The bytes stay counted until the file has left the temp directory.
                let (body, lease) = body.into_parts();
                let placed = tokio::task::spawn_blocking(move || {
                    let placed = place_spooled_download(body, &dest);
                    drop(lease);
                    placed
                })
                .await;
                let event = match placed {
                    Ok(Ok(received_bytes)) => EngineEvent::DownloadFinished {
                        tab_id,
                        id,
                        path: target_path,
                        received_bytes,
                    },
                    Ok(Err(e)) => EngineEvent::DownloadFailed {
                        tab_id,
                        id,
                        error: format!("{e:#}"),
                    },
                    Err(e) => EngineEvent::DownloadFailed {
                        tab_id,
                        id,
                        error: format!("placing the download failed: {e}"),
                    },
                };
                let _ = event_tx.send(event);
            });
            self.track_download(id, cancel, task);
            return;
        }

        // Save-link-as: no captured body, fetch it now. The file loader serves any
        // download, so the rule a link gets is applied here: a file only from a file
        // page. The embedder's menu works from a hit test that already filters, but
        // this command takes whatever URL it is handed.
        if url.scheme() == "file" && !self.current_url.as_ref().is_some_and(|u| u.scheme() == "file") {
            self.send_event(EngineEvent::DownloadFailed {
                tab_id: self.tab_id,
                id,
                error: "a file: URL is saved only from a file: page".into(),
            });
            return;
        }
        let req_id = RequestId::new();
        REF_REGISTRY.register_request(req_id, ResourceKind::Other, Initiator::Other);
        // A Download reference routes the transport's per-chunk progress to the shell as
        // DownloadProgress events while the (buffered) fetch is still receiving.
        let reference = RequestReference::Download(id.0);
        self.zone_context
            .request_reference_map
            .write()
            .insert(reference, self.tab_id);
        let req = FetchRequest::builder(Method::GET, url.clone())
            .with_req_id(req_id)
            .with_reference(REF_REGISTRY.to_net(reference))
            .with_priority(Priority::Low)
            .with_kind(ResourceKind::Other.to_net())
            .with_initiator(Initiator::Other.to_net())
            // Streamed to the file as it arrives, so a download is not held to the cap on a
            // buffered body, nor to a deadline for the whole of it: a large one takes as long
            // as it takes, and the idle timeout still ends one that stalls.
            .with_streaming(true)
            .without_total_body_timeout()
            .with_auto_decode(true)
            .build();

        let tab_id = self.tab_id;
        let zone_id = self.zone_id;
        let io_tx = self.zone_context.io_tx.clone();
        let event_tx = self.zone_context.event_tx.clone();
        let reference_map = self.zone_context.request_reference_map.clone();
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancelled = cancel.clone();
        let fetch_cancel = cancel.child_token();
        let cancel_tx = self.zone_context.event_tx.clone();
        let partial = target_path.clone();
        // Set once the target is this download's file. A cancel before then (while the
        // request is submitted, or waiting for headers) leaves whatever was at the path.
        let created = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let wrote = created.clone();
        let task = spawn_named("tab-download", async move {
            tokio::select! {
                // First: a cancel also ends the stream with an error, which is no failed download.
                biased;
                // The fetch is cancelled with it; what was written so far goes.
                _ = cancelled.cancelled() => {
                    if created.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = tokio::fs::remove_file(&partial).await;
                    }
                    let _ = cancel_tx.send(EngineEvent::DownloadCancelled { tab_id, id });
                }
                _ = async move {
                    // Remove the routing entry however the download ends.
                    let _cleanup = scopeguard(move || {
                        reference_map.write().remove(&reference);
                    });

                    let fail = |error: String| {
                        let _ = event_tx.send(EngineEvent::DownloadFailed { tab_id, id, error });
                    };

                    let result = match submit_to_io(zone_id, Some(tab_id), req, io_tx, Some(fetch_cancel)).await {
                        Ok((_handle, rx)) => match rx.await {
                            Ok(result) => result,
                            Err(_) => return fail("fetch channel closed".into()),
                        },
                        Err(e) => return fail(format!("submit failed: {e}")),
                    };

                    match result {
                        FetchResult::Stream { meta, peek_buf, shared } => {
                            if meta.status != 200 {
                                return fail(format!("HTTP {} {}", meta.status, meta.status_text));
                            }
                            if let Err(e) = stream_to_file(
                                id,
                                tab_id,
                                &event_tx,
                                meta.content_length,
                                peek_buf,
                                shared,
                                &target_path,
                                &wrote,
                            )
                            .await
                            {
                                fail(e.to_string());
                            }
                        }
                        FetchResult::Buffered { meta, body } => {
                            if meta.status != 200 {
                                return fail(format!("HTTP {} {}", meta.status, meta.status_text));
                            }
                            // Buffered mode: the body is complete, so progress is a single report
                            // (keeps the shell's event sequence uniform with a streaming future).
                            let _ = event_tx.send(EngineEvent::DownloadProgress {
                                tab_id,
                                id,
                                received_bytes: body.len() as u64,
                                total_bytes: Some(body.len() as u64),
                            });
                            wrote.store(true, std::sync::atomic::Ordering::Relaxed);
                            if let Err(e) = tokio::fs::write(&target_path, &body).await {
                                return fail(format!("write {}: {e}", target_path.display()));
                            }
                            let _ = event_tx.send(EngineEvent::DownloadFinished {
                                tab_id,
                                id,
                                path: target_path,
                                received_bytes: body.len() as u64,
                            });
                        }
                        FetchResult::Error(e) => fail(e.to_string()),
                    }
                } => {}
            }
        });
        self.track_download(id, cancel, task);
    }

    /// Tell the shell where keyboard focus went (e.g. to drive IME/on-screen keyboards).
    fn emit_focus_changed(&self) {
        self.send_event(EngineEvent::FocusChanged {
            tab_id: self.tab_id,
            focused: self.context.focused_node().is_some(),
            editable: self.context.focused_editable(),
        });
    }

    /// Scroll the page by a CSS-px delta - shared by wheel scrolling and keyboard
    /// scrolling. Uses the zero-copy TileCache fast path when only the offset changed.
    fn scroll_page_by(&mut self, delta_x: f32, delta_y: f32, precise: bool) -> ControlFlow {
        // When page height is known, clamp to the real maximum so worker and context
        // stay in sync. When the page hasn't rendered yet, allow free scrolling (the
        // context will clamp to the actual page height on its own).
        let max_y = {
            let ph = self.context.page_height();
            if ph > 0.0 {
                (ph - self.context.viewport().height as f64).max(0.0)
            } else {
                f64::MAX
            }
        };
        // The same for sideways: a page no wider than the viewport does not scroll sideways at
        // all. Unclamped, a touch swipe that drifts sideways slid the page off into blank space.
        let max_x = {
            let pw = self.context.page_width();
            if pw > 0.0 {
                (pw - self.context.viewport().width as f64).max(0.0)
            } else {
                f64::MAX
            }
        };

        match self
            .scroll
            .scroll_by(delta_x as f64, delta_y as f64, max_x, max_y, precise)
        {
            // Instant behavior: apply the new offset now and keep the immediate-submit fast
            // path (avoids up to 1/fps of latency per scroll event).
            Some((x, y)) => {
                // A precise delta may have cut a wheel animation short; the next one must not
                // start from that animation's stale timestamp.
                self.scroll_anim_last = None;
                let moved = x != self.scroll_x || y != self.scroll_y;
                self.scroll_x = x;
                self.scroll_y = y;

                // GPU tile compositing has no CPU fast path, but its composite is a handful of
                // blits: run it now rather than on the next tick. A host sends one scroll per
                // frame it draws, so the page then moves once per frame, in step with the
                // screen. Waiting for the tick, a timer of its own, made the page move on some
                // frames and not others -- a fling on a 90 Hz phone visibly stuttered.
                //
                // It also takes the exact offset rather than the whole CSS pixel: the compositor
                // rounds to device pixels itself, and at 3x a whole CSS pixel is a 3-pixel jump,
                // which is how the slow end of a fling looked.
                if self.zone_context.render_backend.gpu_tile_compositing() {
                    let (ex, ey) = self.scroll.position();
                    if (ex, ey) != self.context.scroll_xy() {
                        self.context.set_scroll(ex, ey);
                        self.runtime.dirty = true;
                        self.runtime.render_now = true;
                    }
                    return ControlFlow::Continue;
                }
                self.context.set_scroll(x as f64, y as f64);

                // GPU-tile-compositing backends skip this CPU TileCache fast path (their
                // tiles have no CPU pixels); they re-composite on the next tick.
                if self.zone_context.render_backend.raster_strategy() != RasterStrategy::None
                    && !self.zone_context.render_backend.gpu_tile_compositing()
                {
                    // Same scale guard as the render path: cached tiles rasterized at another
                    // scale are the wrong size for this frame.
                    self.context.set_display_scale(self.display_scale());
                    if let Some(handle) = self.context.take_scroll_handle() {
                        self.runtime.committed_scene_epoch = self.context.scene_epoch();
                        self.submit_frame(handle);
                        return ControlFlow::Continue;
                    }
                }

                // TileCache not ready yet; fall back to the timer path. Only mark dirty if
                // the integer offset actually moved (sub-pixel deltas are no-ops).
                if moved {
                    self.runtime.dirty = true;
                }
            }
            // Animated behavior: tick_draw advances the ease toward the new target. Request
            // an immediate tick so the first frame lands without waiting up to 1/fps.
            None => {
                self.runtime.render_now = true;
            }
        }
        ControlFlow::Continue
    }

    fn handle_tab_command(&mut self, cmd: TabCommand) -> ControlFlow {
        match cmd {
            TabCommand::CloseTab => ControlFlow::Break,
            TabCommand::SetTitle { title } => {
                self.title = title;
                self.publish_tab_state();
                ControlFlow::Continue
            }
            TabCommand::Navigate { url } => {
                self.navigate_to(&url, CacheMode::Default, HistoryIntent::Push);
                ControlFlow::Continue
            }
            TabCommand::LoadHtml {
                html,
                base_url,
                failed_nav_id,
            } => {
                self.load_html(html, base_url, failed_nav_id);
                ControlFlow::Continue
            }
            TabCommand::Reload { ignore_cache } => {
                self.make_waiting_navigations();
                // The shown page when an entry holds it. Else the entry's address: a restored
                // history whose load failed left no page, or the page from before it, which
                // none of its entries holds.
                let entry_url = || self.history.current_entry().map(|e| e.url.clone());
                let url = match self.document_entry {
                    Some(_) => self.current_url.clone().or_else(entry_url),
                    None => entry_url().or_else(|| self.current_url.clone()),
                }
                .map(String::from)
                .unwrap_or_else(|| "about:blank".to_string());
                // Fetch's "reload" goes to the server without validators; a plain reload
                // revalidates ("no-cache"), as other browsers do.
                let cache_mode = if ignore_cache {
                    CacheMode::Reload
                } else {
                    CacheMode::NoCache
                };
                self.navigate_to(url.as_str(), cache_mode, HistoryIntent::Reload);
                ControlFlow::Continue
            }
            TabCommand::SetCacheDisabled { disabled } => {
                self.announce_cache_disabled(disabled);
                ControlFlow::Continue
            }
            TabCommand::SetMediaOverrides { overrides } => {
                self.context.set_media_overrides(overrides);
                self.runtime.dirty = true;
                ControlFlow::Continue
            }
            TabCommand::GoBack => {
                self.make_waiting_navigations();
                self.save_scroll();
                if let Some(entry) = self.history.go_back() {
                    self.traverse_history(entry);
                }
                ControlFlow::Continue
            }
            TabCommand::GoForward { entry } => {
                self.make_waiting_navigations();
                self.save_scroll();
                if let Some(entry) = self.history.go_forward(entry) {
                    self.traverse_history(entry);
                }
                ControlFlow::Continue
            }
            TabCommand::RestoreHistory { history } => {
                self.make_waiting_navigations();
                self.restore_history(history);
                ControlFlow::Continue
            }
            TabCommand::GoToHistoryEntry { entry } => {
                self.make_waiting_navigations();
                if Some(entry) != self.history.current() {
                    self.save_scroll();
                    if let Some(entry) = self.history.go_to(entry) {
                        self.traverse_history(entry);
                    }
                }
                ControlFlow::Continue
            }
            TabCommand::StartDownload {
                id,
                url,
                target_path,
                offer,
            } => {
                self.start_download(id, url, target_path, offer);
                ControlFlow::Continue
            }
            TabCommand::FetchSource { url, token, reload } => {
                self.fetch_source(url, token, reload);
                ControlFlow::Continue
            }
            #[cfg(test)]
            TabCommand::CrashForTest => panic!("deliberate test crash"),
            #[cfg(test)]
            TabCommand::CrashDocumentForTest => {
                self.context.crash_page_for_test();
                ControlFlow::Continue
            }
            #[cfg(test)]
            TabCommand::NoteThreadsForTest { document, script } => {
                self.context.note_page_thread_for_test(document);
                if let Some(thread) = &self.script {
                    let _ = thread.run_task(Box::new(move |_| crate::engine::script::test_gate::note_thread(script)));
                }
                ControlFlow::Continue
            }
            #[cfg(test)]
            TabCommand::HoldDocumentThreadForTest(gate) => {
                if self.context.page_on_thread() {
                    self.context.hold_page_for_test(gate);
                } else if let Some(thread) = &self.script {
                    let _ = thread.run_task(Box::new(move |_| {
                        crate::engine::script::test_gate::pass(&format!("gate:{gate}"))
                    }));
                }
                ControlFlow::Continue
            }
            #[cfg(test)]
            TabCommand::EndDocumentThreadForTest => {
                if let Some(thread) = &self.script {
                    let _ = thread.run_task(Box::new(|_| panic!("a script that panics")));
                }
                ControlFlow::Continue
            }
            TabCommand::QueryHitTest { x, y, token } => {
                let (x, y) = self.layout_point(x, y);
                let hit = self.context.hit_test(x as f64, y as f64, self.current_url.as_ref());
                self.send_event(EngineEvent::HitTestResult {
                    tab_id: self.tab_id,
                    token,
                    hit,
                });
                ControlFlow::Continue
            }
            TabCommand::SetViewport {
                x: _,
                y: _,
                width,
                height,
            } => {
                self.set_viewport(Viewport::new(0, 0, width, height));
                self.runtime.dirty = true;
                ControlFlow::Continue
            }
            TabCommand::SetDisplayScale { scale } => {
                self.display_scale = (scale.is_finite() && scale > 0.0).then_some(scale);
                // Now, not at the next frame: the page sees the scale as its device pixel ratio.
                self.context.set_display_scale(self.display_scale());
                self.runtime.dirty = true;
                ControlFlow::Continue
            }
            TabCommand::SetDevicePixelRatio { dpr } => {
                self.context.set_device_pixel_ratio(dpr);
                self.runtime.dirty = true;
                ControlFlow::Continue
            }
            TabCommand::PinchZoom {
                focus_x,
                focus_y,
                factor,
            } => {
                let from = (self.scroll_x, self.scroll_y);
                let before = (self.scroll.target(), self.visual.offset());
                self.pinch_zoom(focus_x, focus_y, factor);
                // a pinch that moved the view is the user's scroll, as a wheel's
                if (self.scroll.target(), self.visual.offset()) != before {
                    self.make_waiting_navigations_unscrolled(from);
                }
                ControlFlow::Continue
            }
            TabCommand::MouseScroll {
                delta_x,
                delta_y,
                precise,
            } => {
                // Screen px to page px: a zoomed-in page moves less under the same swipe.
                let scale = self.visual.scale() as f32;
                let (delta_x, delta_y) = (delta_x / scale, delta_y / scale);
                // A resident renderer holding the pointer (an open dropdown) takes the wheel.
                if self.page_capture && self.remote_input_available() {
                    if let Some((px, py)) = self.context.pointer() {
                        if self
                            .forward_input(InputEvent::Wheel {
                                x: px,
                                y: py,
                                delta_y: delta_y as f64,
                            })
                            .is_some()
                        {
                            self.runtime.dirty = true;
                            return ControlFlow::Continue;
                        }
                    }
                }
                // An open dropdown, or a scrolling textarea, under the pointer takes the wheel.
                let wheel = PageWheel {
                    delta_x,
                    delta_y,
                    precise,
                };
                if let Some((px, py)) = self.context.pointer() {
                    // taken or not, it comes back with the reply
                    if self.context.page_wheel(px, py, wheel).is_some() {
                        return ControlFlow::Continue;
                    }
                }
                let from = (self.scroll_x, self.scroll_y);
                let before = (self.scroll.target(), self.visual.offset());
                let flow = self.wheel_scrolls_page(wheel);
                if (self.scroll.target(), self.visual.offset()) != before {
                    self.make_waiting_navigations_unscrolled(from);
                }
                flow
            }
            TabCommand::MouseMove { x, y } => {
                let (x, y) = self.layout_point(x, y);
                // Process the hit-test immediately so hover doesn't wait for the next tick.
                let (visual_dirty, url_changed, link_url) = self.context.update_hover(x as f64, y as f64);
                if url_changed {
                    self.send_event(EngineEvent::HoverUrl {
                        tab_id: self.tab_id,
                        url: link_url,
                    });
                }
                // The page gets the move where its gestures and popups live, and answers with the
                // cursor: a document here always, a resident renderer while it holds the pointer.
                let to_page = self.page_capture || !self.remote_input_available();
                match to_page.then(|| {
                    self.forward_input(InputEvent::PointerMove {
                        x: x as f64,
                        y: y as f64,
                    })
                }) {
                    Some(Some(InputTaken::Renderer)) => self.runtime.dirty = true,
                    // the move and the hover's repaint are noted with their replies
                    Some(Some(InputTaken::Posted)) => {}
                    _ => {
                        let cursor = self.context.cursor_at(x as f64, y as f64);
                        self.report_cursor(cursor);
                        if visual_dirty {
                            self.runtime.dirty = true;
                            self.runtime.render_now = !self.context.is_resizing();
                        }
                    }
                }
                ControlFlow::Continue
            }
            TabCommand::MouseDown { x, y, button } => {
                let (x, y) = self.layout_point(x, y);
                if matches!(button, crate::events::MouseButton::Left) {
                    // The page takes the press where its DOM is, every press: focus and blur, a
                    // link under the pointer, activation, and what they ask for come back as
                    // effects judged here.
                    match self.forward_input(InputEvent::PointerDown {
                        x: x as f64,
                        y: y as f64,
                        button,
                    }) {
                        // what it changed comes with its pass or its reply
                        Some(_) => {}
                        // No document anywhere to focus; a renderer that keeps nothing between
                        // renders gave the hover its link.
                        None => {
                            if let Some((href, policy)) = self.context.hover_link() {
                                if let Some(url) = self.page_link_target(&href) {
                                    self.follow_link(url.to_string(), policy);
                                }
                                return ControlFlow::Continue;
                            }
                        }
                    }
                }
                self.runtime.dirty = true;
                ControlFlow::Continue
            }
            TabCommand::KeyDown { key, modifiers, .. } => self.handle_key_down(&key, modifiers),
            TabCommand::TextInput { text } => {
                self.forward_input(InputEvent::Text { text });
                self.runtime.dirty = true;
                ControlFlow::Continue
            }
            TabCommand::PickerChanged { value } => {
                if self.forward_input(InputEvent::PickerChanged { value }) == Some(InputTaken::Renderer) {
                    self.runtime.dirty = true;
                }
                ControlFlow::Continue
            }
            TabCommand::PickerClosed => {
                self.forward_input(InputEvent::PickerClosed);
                ControlFlow::Continue
            }
            TabCommand::SetScroll { x, y } => {
                // The shell put the page here, so the offset is the shown page's again, also at
                // the top where a failed load's reset left it, and also while a load runs: if it
                // fails, the page left up is where the shell put it.
                self.scroll_reset = false;
                self.make_waiting_navigations_unscrolled((self.scroll_x, self.scroll_y));
                self.apply_scroll(x, y);
                ControlFlow::Continue
            }
            TabCommand::MouseUp { x, y, button } => {
                let (x, y) = self.layout_point(x, y);
                // Ends a gesture where the page is; it answers with the capture released.
                self.forward_input(InputEvent::PointerUp {
                    x: x as f64,
                    y: y as f64,
                    button,
                });
                self.runtime.dirty = true;
                ControlFlow::Continue
            }
            // for the page's `keyup` listeners, which may change it; a resident renderer runs
            // no scripts, so it is not sent there
            TabCommand::KeyUp { key, modifiers, .. } if !self.remote_input_available() => {
                self.forward_input(InputEvent::KeyUp {
                    key,
                    modifiers: modifiers.bits(),
                });
                self.runtime.dirty = true;
                ControlFlow::Continue
            }
            TabCommand::KeyUp { .. } => {
                self.runtime.dirty = true;
                ControlFlow::Continue
            }
            TabCommand::ResumeDrawing { fps: wanted_fps } => {
                self.runtime.drawing_enabled = true;
                self.runtime.fps = wanted_fps.max(1) as u32;
                let period = Duration::from_secs_f64(1.0 / (self.runtime.fps as f64));
                self.runtime.interval = tokio::time::interval(period);
                self.runtime
                    .interval
                    .set_missed_tick_behavior(MissedTickBehavior::Delay);
                self.runtime.dirty = true;
                ControlFlow::Continue
            }
            TabCommand::SuspendDrawing => {
                self.runtime.drawing_enabled = false;
                ControlFlow::Continue
            }
            TabCommand::CancelNavigation => {
                // Also when the load failed already, waiting for the DNS fallback answer: an
                // allow does not start it again.
                self.clear_dns_wait();
                if let Some(load) = self.load.take() {
                    log::warn!("Cancelling in-flight load for tab {:?}", self.tab_id);
                    load.cancel.cancel();
                }
                ControlFlow::Continue
            }
            TabCommand::RenderDownload { offer } => {
                self.render_download(offer);
                ControlFlow::Continue
            }
            TabCommand::CancelDownload { id } => {
                self.cancel_download(id);
                ControlFlow::Continue
            }
            TabCommand::ExecuteScript { source } => {
                self.execute_script(source);
                ControlFlow::Continue
            }
            #[cfg(feature = "unstable-api")]
            _ => {
                log::warn!("Tab {:?} received unhandled command: {:?}", self.tab_id, cmd);
                ControlFlow::Continue
            }
        }
    }

    /// Whether this tab's pages may run JavaScript: the zone allows it and the engine-wide
    /// setting does.
    fn javascript_enabled(&self) -> bool {
        self.services.javascript_enabled && self.zone_context.config_store.get_bool("scripting.javascript_enabled")
    }

    /// `TabCommand::ExecuteScript`. The script runs on the page's script thread, in turn with
    /// the other commands to the page; its result goes out as an event when it has one, without
    /// holding up the tab.
    fn execute_script(&mut self, source: String) {
        use crate::engine::script;

        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        if self.document_in_renderer && self.javascript_enabled() && cfg!(feature = "js") {
            self.execute_script_in_renderer(source);
            return;
        }

        let thread = match self.script_thread() {
            Ok(thread) => thread,
            Err(e) => {
                self.send_event(script_error_event(self.tab_id, e));
                return;
            }
        };

        let url = self.script_origin();
        let limit = self.script_time_limit();
        if self.context.page_on_thread() {
            self.context.execute_script(source, url, limit);
            self.page_scripts_due += 1;
            return;
        }

        // a tab that shows no document yet: nothing to lend the script
        let origin = ScriptOrigin {
            url,
            line: 0,
            element: None,
            muted_errors: false,
        };
        let (finished, done) = oneshot::channel();
        let replies = self.local_script_replies.clone();
        let sent_to = self.script_page;
        // Queued here, not in the task below: scripts run in the order their commands came.
        // The script thread hands its answers over in that order, and the worker sends
        // them out: it is the one that knows whether the page is still there.
        let queued = thread.submit(
            source,
            origin,
            Box::new(move |result| {
                let _ = replies.send((sent_to, result.map(script::to_json)));
                let _ = finished.send(());
            }),
        );
        match queued {
            Ok(id) => {
                tokio::spawn(async move { thread.watch(id, limit, done).await });
            }
            Err(e) => self.send_event(script_error_event(self.tab_id, e)),
        }
    }

    /// Answer the scripts the document half has not, now that its page is replaced: nobody waits
    /// for them to end.
    fn give_up_page_scripts(&mut self) {
        for _ in 0..std::mem::take(&mut self.page_scripts_due) {
            self.send_event(script_event(self.tab_id, Err(page_replaced())));
        }
    }

    /// `execute_script` for a document that lives in a renderer process: the script runs
    /// there, and what it reports comes back through `remote_script_replies`.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn execute_script_in_renderer(&mut self, source: String) {
        // The renderer loads a document for its first frame. A script does not wait for
        // one: drawing may be suspended. Nor does a page the renderer let go of come back
        // without a frame.
        self.context.reload_lost_remote_page();
        if !self.context.remote_page_ready() {
            self.context.rebuild_pipeline_cache_if_needed();
        }
        // what the page's own scripts said comes before the answer to this one
        self.publish_remote_script_reports();

        let seq = self.remote_script_next;
        self.remote_script_next += 1;
        let max_run_ms = self.script_time_limit().as_millis().min(u128::from(u64::MAX)) as u64;
        let replies = self.remote_script_replies.clone();
        let queued = self.context.remote_execute_script(
            source,
            max_run_ms,
            Box::new(move |epoch, result| {
                let _ = replies.send((seq, epoch, result));
            }),
        );
        if let Err(why) = queued {
            let epoch = self.context.remote_epoch();
            self.on_remote_script_reply((seq, epoch, Err(why)));
        }
    }

    /// Pass on what the document's scripts reported while its renderer loaded it.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn publish_remote_script_reports(&mut self) {
        for report in self.context.take_remote_script_reports() {
            self.publish_script_report(report);
        }
    }

    /// Pass on what a script in a renderer reported: a console line on the console stream,
    /// an error or a value as an event. The report is the renderer's claim and is passed on
    /// as data; a result that is not JSON is an error.
    fn publish_script_report(&self, report: crate::fork_server::protocol::ScriptReport) {
        use crate::fork_server::protocol::ScriptReport;

        let tab_id = self.tab_id;
        let event = match report {
            ScriptReport::Console { level, text, origin } => {
                let level = level.into();
                crate::engine::script::log_console(level, &text);
                let line = ConsoleMessage {
                    tab_id,
                    level,
                    text,
                    origin,
                };
                let _ = self.zone_context.engine_context.console_tx.send(line);
                return;
            }
            ScriptReport::Error { message, line, column } => EngineEvent::JavaScriptError {
                tab_id,
                message,
                line,
                column,
            },
            ScriptReport::Result { json } => match serde_json::from_str(&json) {
                Ok(result) => EngineEvent::ScriptResult { tab_id, result },
                Err(e) => EngineEvent::JavaScriptError {
                    tab_id,
                    message: format!("the renderer answered with a value that is not JSON: {e}"),
                    line: 0,
                    column: 0,
                },
            },
        };
        self.send_event(event);
    }

    /// A script sent to the renderer has its answer. Answers go out in the order the
    /// scripts were sent; one for a page that is gone goes out as an error.
    fn on_remote_script_reply(&mut self, (seq, epoch, result): RemoteScriptReply) {
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        let current = self.context.remote_epoch();
        #[cfg(not(all(feature = "process-isolation", target_os = "linux")))]
        let current = epoch;

        self.remote_script_done.insert(seq, (epoch, result));
        for result in take_ready(&mut self.remote_script_done, &mut self.remote_script_published, current) {
            match result {
                Ok(reports) => {
                    for report in reports {
                        self.publish_script_report(report);
                    }
                }
                Err(why) => {
                    let error = crate::engine::script::unavailable(&why);
                    self.send_event(script_error_event(self.tab_id, error));
                }
            }
        }
    }

    /// The limits a renderer process runs this tab's scripts under, `None` when it runs
    /// none.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn remote_script_settings(&self) -> Option<crate::fork_server::protocol::ScriptSettings> {
        (cfg!(feature = "js") && self.javascript_enabled()).then(|| crate::fork_server::protocol::ScriptSettings {
            max_run_ms: self.zone_context.config_store.get_uint("scripting.max_run_ms") as u64,
            heap_limit_bytes: self.zone_context.config_store.get_uint("scripting.heap_limit_bytes") as u64,
        })
    }

    /// What scripts of the current document are named after: its URL.
    fn script_origin(&self) -> String {
        self.current_url
            .as_ref()
            .map_or_else(|| "about:blank".to_owned(), Url::to_string)
    }

    /// The script thread of the current document, started when there is none yet.
    fn script_thread(&mut self) -> Result<Arc<crate::engine::script::ScriptThread>, ScriptError> {
        use crate::engine::script;

        if !self.javascript_enabled() {
            return Err(script::unavailable("JavaScript is disabled"));
        }
        if self.document_in_renderer {
            // with an engine, `execute_script` has sent it to the renderer
            return Err(script::unavailable(
                "this build has no JavaScript engine (cargo feature `js`)",
            ));
        }
        if let Some(thread) = &self.script {
            return Ok(Arc::clone(thread));
        }

        let thread = self.new_script_thread();
        self.script = Some(Arc::clone(&thread));

        Ok(thread)
    }

    /// A script thread for a document, with its console wired to this tab.
    fn new_script_thread(&self) -> Arc<crate::engine::script::ScriptThread> {
        use crate::engine::script;

        let limits = script::ScriptLimits {
            heap_bytes: self.zone_context.config_store.get_uint("scripting.heap_limit_bytes"),
            single_threaded: false,
        };
        // Only the user agent is read, so the DNS settings are left at their default rather than
        // read from the system files.
        let user_agent =
            crate::net::FetcherSettings::with_dns(&self.zone_context.config_store, gosub_dns::DnsConfig::default())
                .user_agent;
        let navigator = script::Navigator::new(user_agent, self.services.accept_language.as_deref());
        let tab_id = self.tab_id;
        let console_tx = self.zone_context.engine_context.console_tx.clone();
        // the thread keeps this at the URL of the script that is running
        let origin = Arc::new(parking_lot::Mutex::new(String::new()));
        let running = Arc::clone(&origin);
        let console: script::ConsoleSink = Arc::new(move |level, text| {
            script::log_console(level, &text);
            #[cfg(all(test, feature = "js"))]
            let gate = text.clone();
            let _ = console_tx.send(ConsoleMessage {
                tab_id,
                level,
                text,
                origin: running.lock().clone(),
            });
            #[cfg(all(test, feature = "js"))]
            script::test_gate::pass(&gate);
        });

        #[cfg(feature = "js")]
        let storage = Some(script::page_storage(
            Arc::clone(&self.services.storage),
            self.services.partition_policy,
            self.zone_id,
            self.tab_id,
        ));
        #[cfg(not(feature = "js"))]
        let storage = None;

        // what the page's scripts ask of the tab comes back with the thread they ran on, so the
        // asks of a page that is gone are told apart
        let ran_on = Arc::new(std::sync::OnceLock::<std::sync::Weak<script::ScriptThread>>::new());
        let from = Arc::clone(&ran_on);
        let asks = self.script_asks.clone();
        let navigate: script::NavigationSink = Arc::new(move |navigation| {
            if let Some(thread) = from.get() {
                let _ = asks.send((thread.clone(), navigation));
            }
        });

        let thread = Arc::new(script::ScriptThread::new(
            Box::new(move || script::page_host::<C>(limits, &navigator, console, storage, Some(navigate))),
            crate::engine::page_lender::<C>(),
            origin,
        ));
        let _ = ran_on.set(Arc::downgrade(&thread));
        thread
    }

    /// Where the document `nav_id` loads is parsed, and its scripts run if they do. The thread
    /// behind it becomes the tab's when the navigation commits, and goes with the document.
    fn document_scripts(&mut self, nav_id: NavigationId) -> Arc<dyn crate::html::ScriptHostSource> {
        use crate::engine::script;

        self.pending_script = None;
        let thread = self.new_script_thread();
        self.pending_script = Some((nav_id, Arc::clone(&thread)));

        let tab_id = self.tab_id;
        let event_tx = self.zone_context.event_tx.clone();
        Arc::new(script::DocumentScripts {
            thread,
            scripts_run: cfg!(feature = "js") && self.javascript_enabled(),
            limit: self.script_time_limit(),
            on_error: Arc::new(move |error| {
                let _ = event_tx.send(script_error_event(tab_id, error.clone()));
            }),
        })
    }

    fn script_time_limit(&self) -> Duration {
        Duration::from_millis(self.zone_context.config_store.get_uint("scripting.max_run_ms") as u64)
    }

    /// Hand a finished frame to the zone's compositor sink and ring the wakeup.
    ///
    /// The sink is the data channel (it holds the pixels); [`EngineEvent::Redraw`] is only
    /// the wakeup. Shells present by asking the sink for the tab's current frame.
    ///
    /// Every render path ends here, so this is where `page.first_paint` is marked.
    fn submit_frame(&mut self, handle: ExternalHandle) {
        self.zone_context.compositor.submit_frame(self.tab_id, handle);
        self.send_event(EngineEvent::Redraw { tab_id: self.tab_id });
        if self.first_paint_due {
            self.first_paint_due = false;
            if let Some(scope) = self.timing_scope {
                gosub_shared::timing::mark_in(scope, gosub_shared::timing::Timing::PageFirstPaint, None);
            }
        }
    }

    /// Republish the tab's externally-readable state (URL, title, back/forward availability)
    /// so [`TabHandle`](crate::tab::TabHandle) accessors answer without replaying events.
    fn publish_tab_state(&self) {
        self.sink.set_url(self.current_url.clone());
        self.sink.set_title(self.title.clone());
        self.sink.set_history(&self.history);
        self.sink
            .set_history_flags(self.history.can_go_back(), self.history.can_go_forward());
    }

    /// Send an engine event upwards to the UA
    fn send_event(&self, evt: EngineEvent) {
        match self.zone_context.event_tx.send(evt.clone()) {
            Ok(_) => {}
            Err(e) => {
                log::error!("Error sending event: {}: {:?}", e, evt);
            }
        }
    }

    /// Take a saved session history and load the entry it shows. A navigation still running
    /// ends as cancelled; the page shown so far is in none of the new entries.
    fn restore_history(&mut self, history: History) {
        let (history, target) = history.restored();
        // The failure the old history ended on is not started again, also when nothing in the
        // new one loads.
        self.clear_dns_wait();
        if let Some((nav_id, url)) = self.active_nav.as_ref().filter(|_| self.is_loading).map(|a| {
            a.cancel.cancel();
            (a.nav_id, a.url.clone())
        }) {
            gosub_shared::subresource::clear_scope(nav_id.as_scope());
            self.end_navigation_in_place(nav_id, url, "a restored history replaced it");
        }
        self.history = history;
        // The page still shown is in none of the new entries; its visual viewport stays
        // saved for it.
        self.document_entry = None;
        // The offset published last is the old history's, under an id the new one reuses.
        self.sink.set_scroll(None);
        self.emit_history_changed();
        match target {
            Some(entry) => self.traverse_history(entry),
            // Nothing in it can be shown: the restore ends here, so a shell that showed the tab
            // loading stops.
            None => self.send_event(EngineEvent::Navigation {
                tab_id: self.tab_id,
                event: NavigationEvent::Cancelled {
                    nav_id: NavigationId::new(),
                    url: about_blank(),
                    reason: crate::engine::events::CancelReason::Custom(
                        "nothing in the restored history can be shown".into(),
                    ),
                },
            }),
        }
    }

    /// Load the history entry the cursor was just moved to (back/forward/jump). The entry's URL
    /// is refetched; its saved scroll offset is restored once the load commits.
    fn traverse_history(&mut self, entry: HistoryEntryId) {
        let Some(url) = self.history.entry(entry).map(|e| e.url.to_string()) else {
            return;
        };
        self.navigate_to(url, CacheMode::Default, HistoryIntent::Traverse(entry));
        // The cursor moved even though the load is still in flight: tell the shell now so
        // back/forward buttons track the traversal, not the eventual load.
        self.emit_history_changed();
    }

    /// Whether this tab's input goes to a resident renderer's retained page.
    fn remote_input_available(&self) -> bool {
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        {
            self.context.remote_input_available()
        }
        #[cfg(not(all(feature = "process-isolation", target_os = "linux")))]
        {
            false
        }
    }

    /// A wheel turn nothing on the page took scrolls it. Zoomed in, the visual viewport moves
    /// first; the layout viewport scrolls only with what is left once it reaches its edge.
    fn wheel_scrolls_page(&mut self, wheel: PageWheel) -> ControlFlow {
        let offset = self.visual.offset();
        let (delta_x, delta_y) = self.visual.pan(wheel.delta_x as f64, wheel.delta_y as f64);
        if self.visual.offset() != offset {
            self.report_visual_viewport();
            self.runtime.dirty = true;
            self.runtime.render_now = true;
        }
        self.scroll_page_by(delta_x as f32, delta_y as f32, wheel.precise)
    }

    /// Apply what the document half on its thread answered, and act on what that asked of the
    /// tab.
    fn act_on_page_replies(&mut self) {
        loop {
            let due = self.context.page_replies_due();
            if due {
                let through = self
                    .waiting_navigations
                    .front()
                    .map_or(u64::MAX, |waiting| waiting.after);
                if let Err(gone) = self.context.apply_page_replies_through(through) {
                    log::error!("Tab {:?}: the document thread is gone: {}", self.tab_id, gone.0);
                    self.document_gone = Some(gone.0);
                }
            }
            self.acting_on_replies = true;
            let notes = self.context.take_page_notes();
            if notes.focus_moved {
                self.emit_focus_changed();
                self.runtime.dirty = true;
            }
            self.runtime.dirty |= notes.dirty;
            self.runtime.render_now |= notes.render_now;
            if notes.scroll_moved {
                // the document half clamped a scroll to a page shorter than the frame drawn;
                // a wheel answered with it scrolls on from there
                let (x, y) = self.context.scroll_xy();
                self.scroll_x = x.round() as i32;
                self.scroll_y = y.round() as i32;
                self.scroll.reset(x, y);
                self.scroll_anim_last = None;
                self.runtime.dirty = true;
            }
            for result in notes.scripts {
                self.page_scripts_due = self.page_scripts_due.saturating_sub(1);
                self.send_event(script_event(self.tab_id, result));
            }
            for wheel in notes.wheel {
                let _ = self.wheel_scrolls_page(wheel);
            }
            if notes.diagnostics {
                self.send_due_diagnostics();
            }
            // input answered here has had its effects acted on already
            if due {
                self.apply_input_effects();
            }
            self.acting_on_replies = false;
            let mut landed = false;
            while self
                .waiting_navigations
                .front()
                .is_some_and(|waiting| self.context.page_answered() >= waiting.after)
            {
                if let Some(waiting) = self.waiting_navigations.pop_front() {
                    self.make_waiting_navigation(waiting);
                    landed = true;
                }
            }
            // the answers after the one that landed are acted on in turn
            if !landed || !self.context.page_replies_due() || self.document_gone.is_some() {
                break;
            }
        }
    }

    /// Make a navigation that waited for the answers before it, now that they were acted on:
    /// in their order, so it does not wait again.
    fn make_waiting_navigation(&mut self, waiting: WaitingNavigation) {
        let acting = std::mem::replace(&mut self.acting_on_replies, true);
        self.navigate_request(
            waiting.url.to_string(),
            waiting.method,
            waiting.body,
            waiting.history,
            waiting.initiator.as_ref(),
            waiting.referrer_policy,
            waiting.cache_mode,
        );
        self.acting_on_replies = acting;
    }

    /// A command that reads the URL or history, or moves in it, comes after the fragment
    /// navigations still waiting for the document thread's answers: they are made now, as they
    /// would have been before it here.
    fn make_waiting_navigations(&mut self) {
        // What the thread answered already, the frame a fragment's target is looked up in
        // among it, is acted on first: here it would have been before the command came.
        if !self.waiting_navigations.is_empty() {
            self.act_on_page_replies();
        }
        self.make_all_waiting_navigations();
    }

    fn make_all_waiting_navigations(&mut self) {
        for navigation in std::mem::take(&mut self.waiting_navigations) {
            self.make_waiting_navigation(navigation);
        }
    }

    /// The user scrolled at the tab, from `from`: the fragment navigations still waiting for
    /// the document thread's answers are made now, without their scroll, so the user's wins.
    fn make_waiting_navigations_unscrolled(&mut self, from: (i32, i32)) {
        if self.waiting_navigations.is_empty() {
            return;
        }
        self.unscrolled = Some(from);
        self.make_all_waiting_navigations();
        self.unscrolled = None;
    }

    /// Send one input event to the page, where its DOM is, and act on what it asked for so far.
    /// `None` when nothing holds the page, so the caller handles what it can itself.
    fn forward_input(&mut self, event: InputEvent) -> Option<InputTaken> {
        let taken = self.context.input(event)?;
        self.apply_input_effects();
        Some(taken)
    }

    /// Act on what the page's input asked for, each judged first (see
    /// [`remote_effects`](crate::engine::tab::remote_effects)).
    fn apply_input_effects(&mut self) {
        use crate::engine::tab::remote_effects::{action_for, Action};
        let viewport = (
            self.context.viewport().width as f64,
            self.context.viewport().height as f64,
        );
        let from_renderer = self.remote_input_available();
        for (provenance, effect) in self.context.take_input_effects() {
            match action_for(
                effect,
                provenance,
                self.current_url.as_ref(),
                from_renderer.then_some(viewport),
            ) {
                Ok(Action::Focus { focused, editable }) => {
                    self.page_focus = focused.then_some(editable);
                    self.send_event(EngineEvent::FocusChanged {
                        tab_id: self.tab_id,
                        focused,
                        editable,
                    });
                }
                Ok(Action::Cursor(cursor)) => self.report_cursor(cursor),
                Ok(Action::Navigate {
                    url,
                    method,
                    body,
                    referrer_policy,
                }) => {
                    let initiator = self.current_url.clone();
                    self.navigate_request(
                        url.to_string(),
                        method,
                        body.map(form_request_body),
                        HistoryIntent::Push,
                        initiator.as_ref(),
                        referrer_policy,
                        CacheMode::Default,
                    );
                }
                Ok(Action::Picker {
                    kind,
                    bounds,
                    value,
                    min,
                    max,
                    step,
                }) => self.send_event(EngineEvent::PickerRequested {
                    tab_id: self.tab_id,
                    kind,
                    x: bounds.x as f32,
                    y: bounds.y as f32,
                    width: bounds.width as f32,
                    height: bounds.height as f32,
                    value,
                    min,
                    max,
                    step,
                }),
                Ok(Action::Invalid {
                    bounds,
                    anchor,
                    message,
                }) => {
                    let bounds =
                        gosub_render_pipeline::common::geo::Rect::new(bounds.x, bounds.y, bounds.width, bounds.height);
                    self.report_invalid(bounds, anchor, message);
                }
                Ok(Action::ClipboardWrite(text)) => self.send_event(EngineEvent::ClipboardWrite {
                    tab_id: self.tab_id,
                    text,
                }),
                Ok(Action::PasteRequested) => self.send_event(EngineEvent::PasteRequested { tab_id: self.tab_id }),
                Ok(Action::Capture(pointer)) => self.page_capture = pointer,
                Ok(Action::ScrollKey(key)) => {
                    let _ = self.scroll_by_key(key);
                }
                // A page parsed here asking for what it may not reach is a refused link of its own;
                // a renderer asking for it is one gone wrong.
                Err(why) if from_renderer => log::warn!("the renderer asked for {why}; ignored"),
                Err(why) => log::debug!("the page asked for {why}; not done"),
            }
        }
    }

    /// Tell the embedder why a submit stopped: `bounds` is the control's border box in its
    /// layer's px, `layer` how that layer moves with the scroll. A control that is not wholly on
    /// screen is brought to the middle of it first, as other browsers do: zoomed in, the visual
    /// viewport moves first and the layout viewport with what is left, as a pan does. A fixed
    /// control belongs to the layout viewport, so only the visual one moves for it. The box sent
    /// is in layout-viewport px, inside the part on screen.
    fn report_invalid(
        &mut self,
        bounds: gosub_render_pipeline::common::geo::Rect,
        layer: gosub_interface::render::backend::TileAnchor,
        message: String,
    ) {
        use gosub_interface::render::backend::{anchored_tile_pos, TileAnchor};
        // Where it is drawn now decides whether it is on screen: a sticky control can be in
        // view far from its spot in the flow. A fixed one is never scrolled to, only panned to when zoomed in.
        let (x, y) = anchored_tile_pos(bounds.x, bounds.y, self.scroll_x as f64, self.scroll_y as f64, layer);
        let (ox, oy) = self.visual.offset();
        let (vw, vh) = self.visual.size();
        let shown = |at: f64, size: f64, start: f64, view: f64| at >= start && at + size <= start + view;
        let to_middle = |at: f64, size: f64, start: f64, view: f64| {
            if shown(at, size, start, view) {
                0.0
            } else {
                at + size / 2.0 - (start + view / 2.0)
            }
        };
        let on_screen = shown(x, bounds.width, ox, vw) && shown(y, bounds.height, oy, vh);
        if !on_screen {
            let (dx, dy) = (to_middle(x, bounds.width, ox, vw), to_middle(y, bounds.height, oy, vh));
            let (dx, dy) = self.visual.pan(dx, dy);
            if self.visual.offset() != (ox, oy) {
                self.report_visual_viewport();
                self.runtime.dirty = true;
                self.runtime.render_now = true;
            }
            let target = (
                (self.scroll_x as f64 + dx).round() as i32,
                (self.scroll_y as f64 + dy).round() as i32,
            );
            if layer != TileAnchor::Fixed && target != (self.scroll_x, self.scroll_y) {
                self.apply_scroll(target.0, target.1);
            }
        }
        let (x, y) = anchored_tile_pos(bounds.x, bounds.y, self.scroll_x as f64, self.scroll_y as f64, layer);
        let (ox, oy) = self.visual.offset();
        let left = x.clamp(ox, ox + vw);
        let top = y.clamp(oy, oy + vh);
        let right = (x + bounds.width).clamp(left, ox + vw);
        let bottom = (y + bounds.height).clamp(top, oy + vh);
        self.send_event(EngineEvent::FormInvalid {
            tab_id: self.tab_id,
            x: left as f32,
            y: top as f32,
            width: (right - left) as f32,
            height: (bottom - top) as f32,
            message,
        });
    }

    /// Emit `CursorChanged` if the shape differs from the last one reported.
    fn report_cursor(&mut self, cursor: CursorShape) {
        if cursor != self.reported_cursor {
            self.reported_cursor = cursor;
            self.send_event(EngineEvent::CursorChanged {
                tab_id: self.tab_id,
                cursor,
            });
        }
    }

    /// Broadcast the current history snapshot to the embedder.
    fn emit_history_changed(&self) {
        self.publish_tab_state();
        self.send_event(EngineEvent::Navigation {
            tab_id: self.tab_id,
            event: NavigationEvent::HistoryChanged {
                history: self.history.snapshot(),
            },
        });
    }

    /// Whether `url` differs from the loaded document's URL only in its fragment - a
    /// "navigate to a fragment" per HTML, which must not refetch the document.
    fn is_same_document(&self, url: &Url) -> bool {
        // A stand-in is the shell's page, not the document at its URL.
        match (&self.current_url, self.is_loading || self.stand_in) {
            (Some(cur), false) => {
                let mut a = cur.clone();
                let mut b = url.clone();
                a.set_fragment(None);
                b.set_fragment(None);
                a == b
            }
            _ => false,
        }
    }

    /// Same-document (fragment) navigation: no fetch. Updates the current URL, records
    /// history like a real navigation would (fresh navigations push, traversals just moved
    /// the cursor), scrolls to the indicated part, and reports the navigation as finished so
    /// the shell updates its address bar.
    ///
    /// `key` is the state key the page's realm gave a new entry (`location.hash`); one the tab
    /// makes, for a fragment the user followed, has [`TAB_STATE_KEYS`] set.
    fn navigate_same_document(&mut self, url: Url, history: HistoryIntent, key: Option<u64>) {
        let nav_id = NavigationId::new();
        self.send_event(EngineEvent::Navigation {
            tab_id: self.tab_id,
            event: NavigationEvent::Started {
                nav_id,
                url: url.clone(),
            },
        });

        match history {
            HistoryIntent::Push => {
                match self.unscrolled {
                    Some((x, y)) => {
                        if let Some(entry) = self.document_entry.filter(|_| self.scroll_settled()) {
                            self.history.set_entry_scroll(entry, x, y);
                        }
                    }
                    None => self.save_scroll(),
                }
                // The new entry holds the same document, so the answer to a POST still.
                let post = self
                    .document_entry
                    .and_then(|e| self.history.entry(e))
                    .is_some_and(|e| e.post);
                let entry = self.history.push_within(
                    self.script_page,
                    MAX_DOCUMENT_ENTRIES,
                    url.clone(),
                    Some(self.title.clone()),
                );
                if let Some(entry) = entry {
                    self.history.set_post(entry, post);
                    let key = key.unwrap_or(TAB_STATE_KEYS | entry.0 as u64);
                    self.history.set_document(entry, Some(self.script_page), Some(key));
                }
            }
            HistoryIntent::Replace => self.history.replace_current_url(url.clone()),
            HistoryIntent::Reload | HistoryIntent::Traverse(_) | HistoryIntent::StandIn => {}
        }
        self.document_entry = self.history.current();
        self.scroll_reset = false;
        let before = self.current_url.replace(url.clone());
        if let Some(before) = before {
            let state = match history {
                // a key of the shown document's realm only: one made by an earlier document of
                // the entry names another state here
                HistoryIntent::Traverse(entry) => match self.history.entry(entry) {
                    Some(e) if e.document == Some(self.script_page) => e.state,
                    _ => Some(NOT_THIS_DOCUMENTS),
                },
                // the new entry's, which the realm counts; the replaced one keeps its own, so
                // the realm stays where it is
                HistoryIntent::Push | HistoryIntent::Replace => self.history.current_entry().and_then(|e| e.state),
                _ => None,
            };
            self.context
                .same_document_navigated(before.to_string(), url.to_string(), state);
        }

        // Layout already exists, so the target can be scrolled to right away. A traversal to
        // an entry restores its saved offset instead (the user may have scrolled after
        // arriving at the fragment).
        let target = match history {
            HistoryIntent::Traverse(entry) => self.history.entry(entry).map(|e| e.scroll),
            // the user scrolled at the tab since it was asked for
            _ if self.unscrolled.is_some() => None,
            _ => url
                .fragment()
                .and_then(|f| self.context.fragment_target_y(f))
                .map(|y| (0, y.round() as i32)),
        };
        if let Some((x, y)) = target {
            self.apply_scroll(x, y);
        }

        self.publish_tab_state();
        self.send_event(EngineEvent::Navigation {
            tab_id: self.tab_id,
            event: NavigationEvent::Finished { nav_id, url },
        });
        self.emit_history_changed();
    }

    /// Whether `entry` is one of the shown document's own (see `HistoryEntry::document`).
    fn shows_document_of(&self, entry: HistoryEntryId) -> bool {
        !self.is_loading
            && !self.stand_in
            && self
                .history
                .entry(entry)
                .is_some_and(|e| e.document == Some(self.script_page))
    }

    /// What a page's scripts asked of the tab: carried out for the current document, kept
    /// for the one a navigation is loading, dropped for a page that is gone.
    fn on_script_ask(&mut self, (from, navigation): ScriptAsk) {
        let ran_on =
            |thread: &Arc<crate::engine::script::ScriptThread>| std::ptr::eq(from.as_ptr(), Arc::as_ptr(thread));
        if self.script.as_ref().is_some_and(ran_on) {
            self.script_navigate(navigation);
        } else if self.pending_script.as_ref().is_some_and(|(_, thread)| ran_on(thread)) {
            self.waiting_script_asks.push((from, navigation));
        }
    }

    /// `history.pushState` / `replaceState` (HTML 7.4.3, "URL and history update steps"): an
    /// entry of the shown document, without a load or an event, and the address shows it. A
    /// push past [`MAX_DOCUMENT_ENTRIES`] drops the document's oldest entry.
    /// `history.go`: a traversal as the back and forward buttons make, or a reload for 0.
    fn script_navigate(&mut self, navigation: ScriptNavigation) {
        let (url, state, push) = match navigation {
            ScriptNavigation::Push { url, state } => (url, state, true),
            ScriptNavigation::Replace { url, state } => (url, state, false),
            ScriptNavigation::Traverse(0) => {
                let _ = self.handle_tab_command(TabCommand::Reload { ignore_cache: false });
                return;
            }
            ScriptNavigation::Traverse(delta) => {
                self.traverse_by(delta);
                return;
            }
            ScriptNavigation::Fragment { url, push } => {
                let intent = if push.is_some() {
                    HistoryIntent::Push
                } else {
                    HistoryIntent::Replace
                };
                match Url::parse(&url) {
                    // the realm made its entry already: it does not wait behind the others
                    Ok(url) if self.is_same_document(&url) => {
                        // a failure the page moved on from is not started again
                        self.clear_dns_wait();
                        self.navigate_same_document(url, intent, push);
                    }
                    _ if !self.page_may_navigate_to(&url) => {}
                    _ => {
                        let initiator = self.current_url.clone();
                        self.navigate_request(
                            url,
                            Method::GET,
                            None,
                            intent,
                            initiator.as_ref(),
                            None,
                            CacheMode::Default,
                        );
                    }
                }
                return;
            }
            ScriptNavigation::Submit { form, submitter } => {
                self.context.submit_form(form, submitter);
                self.apply_input_effects();
                return;
            }
            ScriptNavigation::Navigate {
                url,
                replace,
                referrer_policy,
            } => {
                if !self.page_may_navigate_to(&url) {
                    return;
                }
                let intent = if replace {
                    HistoryIntent::Replace
                } else {
                    HistoryIntent::Push
                };
                let initiator = self.current_url.clone();
                // the clicked link's policy, as a pointer click on it has
                let referrer_policy = referrer_policy.as_deref().and_then(crate::html::policy_token);
                self.navigate_request(
                    url,
                    Method::GET,
                    None,
                    intent,
                    initiator.as_ref(),
                    referrer_policy,
                    CacheMode::Default,
                );
                return;
            }
        };
        // The realm checked the URL may be rewritten to ("can have its URL rewritten"); the
        // entry must still be the shown document's, which a traversal on its way has left.
        let Some(entry) = self.document_entry.filter(|&e| Some(e) == self.history.current()) else {
            return;
        };
        let Ok(url) = Url::parse(&url) else {
            return;
        };
        if self.is_loading || self.stand_in {
            return;
        }
        if push {
            self.save_scroll();
            let post = self.history.entry(entry).is_some_and(|e| e.post);
            if let Some(new) = self.history.push_within(
                self.script_page,
                MAX_DOCUMENT_ENTRIES,
                url.clone(),
                Some(self.title.clone()),
            ) {
                self.history.set_post(new, post);
                self.history.set_document(new, Some(self.script_page), Some(state));
                self.document_entry = Some(new);
            }
        } else {
            self.history.replace_current_url(url.clone());
            self.history.set_document(entry, Some(self.script_page), Some(state));
        }
        self.current_url = Some(url);
        self.emit_history_changed();
    }

    /// Whether a script of the shown page may take the tab to `url`: as a link may (see
    /// [`crate::engine::tab::page_may_navigate`]).
    fn page_may_navigate_to(&self, url: &str) -> bool {
        let allowed = match (self.current_url.as_ref(), Url::parse(url)) {
            (Some(current), Ok(to)) => crate::engine::tab::page_may_navigate(current, &to),
            _ => false,
        };
        if !allowed {
            log::debug!("script navigation to {url} not followed: scheme not allowed from a page");
        }
        allowed
    }

    /// `delta` entries back (negative) or forward, as that many presses of the buttons; nothing
    /// when there are not that many.
    fn traverse_by(&mut self, delta: i32) {
        self.make_waiting_navigations();
        self.save_scroll();
        let before = self.history.clone();
        let mut target = None;
        for _ in 0..delta.unsigned_abs() {
            target = if delta < 0 {
                self.history.go_back()
            } else {
                self.history.go_forward(None)
            };
            if target.is_none() {
                self.history = before;
                return;
            }
        }
        if let Some(entry) = target {
            self.traverse_history(entry);
        }
    }

    /// Set the scroll offset immediately (clamped by the context) and re-render.
    fn apply_scroll(&mut self, x: i32, y: i32) {
        self.context.set_scroll(x as f64, y as f64);
        self.follow_context_scroll();
        self.runtime.dirty = true;
        self.runtime.render_now = true;
    }

    /// A relayout that made the page shorter pulled the context's offset back onto it: take
    /// that offset, and draw again, since the window there may still have to be asked for.
    fn follow_clamped_scroll(&mut self) {
        if self.context.take_scroll_clamped() {
            self.follow_context_scroll();
            self.runtime.dirty = true;
        }
    }

    /// Take the context's scroll offset as this worker's, and stop any scroll animation.
    fn follow_context_scroll(&mut self) {
        let (cx, cy) = self.context.scroll_xy();
        self.scroll_x = cx.round() as i32;
        self.scroll_y = cy.round() as i32;
        self.scroll.reset(cx, cy);
        self.scroll_anim_last = None;
    }

    /// Navigate to a new URL, cancelling any in-flight navigation. `history` says what the
    /// navigation does to session history once it commits.
    fn navigate_to(&mut self, url: impl Into<String>, cache_mode: CacheMode, history: HistoryIntent) {
        self.navigate_request(url, Method::GET, None, history, None, None, cache_mode);
    }

    /// Follow a link the loaded document offered: the document is the navigation's
    /// initiator, unlike a URL the user typed. `referrer_policy` is the link's own, if it
    /// asks for one.
    fn follow_link(&mut self, url: String, referrer_policy: Option<gosub_sonar::ReferrerPolicy>) {
        let initiator = self.current_url.clone();
        self.navigate_request(
            url,
            Method::GET,
            None,
            HistoryIntent::Push,
            initiator.as_ref(),
            referrer_policy,
            CacheMode::Default,
        );
    }

    /// Navigate with an explicit method and optional body (form POSTs), cancelling any
    /// in-flight navigation. `initiator` is the document that started it - a link or a
    /// form - and `None` for the user's own navigations (address bar, reload, history).
    /// `referrer_policy` is the one the link or form asks for (`rel="noreferrer"`,
    /// `referrerpolicy`), else the document's applies.
    #[allow(clippy::too_many_arguments)]
    fn navigate_request(
        &mut self,
        url: impl Into<String>,
        method: Method,
        body: Option<RequestBody>,
        history: HistoryIntent,
        initiator: Option<&Url>,
        referrer_policy: Option<gosub_sonar::ReferrerPolicy>,
        cache_mode: CacheMode,
    ) {
        self.navigate_request_with(url, method, body, history, initiator, referrer_policy, cache_mode, None);
    }

    /// `navigate_request`. `kept_reach` is set when this starts a failed navigation again: how
    /// far that one might reach. The URL is then fetched even when only its fragment differs
    /// from the document shown.
    #[allow(clippy::too_many_arguments)]
    fn navigate_request_with(
        &mut self,
        url: impl Into<String>,
        method: Method,
        body: Option<RequestBody>,
        history: HistoryIntent,
        initiator: Option<&Url>,
        referrer_policy: Option<gosub_sonar::ReferrerPolicy>,
        cache_mode: CacheMode,
        kept_reach: Option<AddressSpace>,
    ) {
        let url = match self.parse_url(url.into()) {
            Ok(u) => u,
            Err(_) => return,
        };
        let asked = history;
        // A navigation asked for at a command comes after those still waiting: they are made
        // first, so what follows reads the URL and history they leave. One to a fragment of
        // this document waits behind them instead.
        let waits_too = kept_reach.is_none()
            && matches!(history, HistoryIntent::Push | HistoryIntent::Replace)
            && url.fragment().is_some()
            && self.is_same_document(&url);
        if !self.acting_on_replies && !waits_too {
            self.make_waiting_navigations();
        }
        self.clear_dns_wait();

        // To the document's own URL, by the user or a page of the same origin, the navigation
        // takes the current entry's place (HTML's navigate: "replace"). Only while the cursor
        // is on that document's entry: a traversal that failed left it on another one, which
        // the load would overwrite.
        let history = match history {
            HistoryIntent::Push
                if !self.is_loading
                    && self.current_url.as_ref() == Some(&url)
                    && self.history.current_entry().is_some_and(|e| e.url == url)
                    && initiator.is_none_or(|from| same_origin(from, &url)) =>
            {
                HistoryIntent::Replace
            }
            history => history,
        };
        // A fragment-only change of the loaded document does not refetch it. Reloads always
        // refetch (that is what reload means). A fresh navigation stays in the document only
        // to a URL with a fragment, as HTML's "navigate to a fragment" says: the document's
        // own URL without one loads it again. A traversal between two entries of the same
        // document never refetches.
        let same_document = kept_reach.is_none()
            && match history {
                HistoryIntent::Reload => false,
                HistoryIntent::Push | HistoryIntent::Replace => url.fragment().is_some() && self.is_same_document(&url),
                // Only within the document an entry holds: none of a restored history's entries
                // holds the page from before it, though it may be at the same address. An entry the
                // document made of itself (`history.pushState`) may differ in more than the fragment.
                HistoryIntent::Traverse(entry) => {
                    self.document_entry.is_some() && (self.is_same_document(&url) || self.shows_document_of(entry))
                }
                HistoryIntent::StandIn => false,
            };
        if same_document {
            // The document half on its thread still owes answers to what was asked of it before
            // (a key's scroll, a link followed by the keyboard): the navigation comes after
            // them, as it does here (`act_on_page_replies`). A traversal is the user's and does
            // not wait.
            if !matches!(history, HistoryIntent::Traverse(_))
                && self.context.page_on_thread()
                && !self.acting_on_replies
                && self.context.page_replies_due()
            {
                self.waiting_navigations.push_back(WaitingNavigation {
                    after: self.context.page_seq(),
                    url,
                    method,
                    body,
                    history: asked,
                    initiator: initiator.cloned(),
                    referrer_policy,
                    cache_mode,
                });
                return;
            }
            self.navigate_same_document(url, history, None);
            return;
        }
        if self.acting_on_replies {
            // An answer asked for this one: those waiting were asked for after it, and are
            // made right after it, as they would be here.
            for waiting in &mut self.waiting_navigations {
                waiting.after = 0;
            }
        }

        // Leaving the current entry: remember where the user was so back/forward can restore
        // it. (Traversals already saved it before moving the cursor - see `traverse_history`.)
        if !matches!(history, HistoryIntent::Traverse(_)) {
            self.save_scroll();
            // A shell saving the session mid-load reads it from there.
            self.publish_tab_state();
        }
        self.pending_scroll = None;
        self.reset_scroll_for_navigation();
        // Cancel any previous running navigation in this tab
        self.cancel_current_nav();

        // gosub:// and about: pages are served by the engine's page registry, never fetched.
        if InternalPages::handles(&url) {
            let (tile_count, tile_bytes) = self.context.tile_stats();
            let tab_view = TabView {
                history: self.history.snapshot(),
                render_backend: self.zone_context.render_backend.name(),
                stats: crate::engine::internal_pages::TabStats {
                    viewport_width: self.desired_viewport.width,
                    viewport_height: self.desired_viewport.height,
                    scroll_x: self.scroll_x as f64,
                    scroll_y: self.scroll_y as f64,
                    page_height: self.context.page_height(),
                    tile_count,
                    tile_bytes,
                    scene_epoch: self.context.scene_epoch(),
                    raster_scale: self.context.raster_scale(),
                },
            };
            // A page sees the form a document POSTed to it, and which document that was, so
            // gosub://config can tell its own forms from anyone else's.
            let form = (method == Method::POST)
                .then(|| body.as_ref().and_then(internal_page_form))
                .flatten();
            let page = self.zone_context.internal_pages.resolve_from(
                &url,
                &self.zone_context.config_store,
                &tab_view,
                initiator,
                form.as_deref(),
            );
            self.load_html_document(page.html, url, history);
            return;
        }

        if let Err(e) = self.bind_storage_for(url.clone()) {
            self.send_event(EngineEvent::Navigation {
                tab_id: self.tab_id,
                event: NavigationEvent::Failed {
                    nav_id: None,
                    url: url.clone(),
                    error: LoadError::Io {
                        message: format!("{e:#}"),
                    },
                },
            });
            return;
        }

        let nav_id = NavigationId::new();

        // Start this navigation's clock. Every page.* mark is measured from here, so it
        // must be stamped before any work, not when the document arrives.
        let scope = gosub_shared::timing::ScopeId(nav_id.0);
        gosub_shared::timing::begin_scope(scope);
        self.timing_scope = Some(scope);
        self.first_paint_due = false;
        self.diagnostics_due = None;

        let parent_cancel = CancellationToken::new();
        self.active_nav = Some(ActiveNav {
            nav_id,
            cancel: parent_cancel.clone(),
            url: url.clone(),
            history,
            post: method == Method::POST,
            error_page: false,
            start: NavStart {
                initiator: initiator.cloned(),
                // Resolved now: by the time it starts again another document may be shown.
                referrer_policy: Some(referrer_policy.unwrap_or(self.referrer_policy)),
                cache_mode,
            },
        });
        self.sink.security.begin(nav_id);

        {
            let mut guard = self.zone_context.request_reference_map.write();
            guard.insert(RequestReference::Navigation(nav_id), self.tab_id);
        }

        self.sink.set_nav(nav_id);
        self.pending_url = Some(url.clone());
        self.is_loading = true;
        self.is_error = false;
        self.state = TabState::Loading;
        self.runtime.dirty = true;

        self.send_event(EngineEvent::Navigation {
            tab_id: self.tab_id,
            event: NavigationEvent::Started {
                nav_id,
                url: url.clone(),
            },
        });

        // This tab is now loading `url`, so requests it makes are attributed to
        // that document. Announced before submitting, so the navigation request
        // itself is already attributed. Cookies are attached I/O-side from here on -
        // see `net::tab_identity`. Its own hops are judged against who started it.
        self.announce_top_level(&url);
        self.announce_navigation(nav_id, initiator, kept_reach);

        let mut fetch_headers = HeaderMap::new();
        if let Some(langs) = &self.services.accept_language {
            if let Ok(val) = langs.parse() {
                fetch_headers.insert(http::header::ACCEPT_LANGUAGE, val);
            }
        }
        if let Ok(val) = ResourceKind::Document.accept_header().parse() {
            fetch_headers.insert(http::header::ACCEPT, val);
        }

        let req_id = RequestId::new();
        REF_REGISTRY.register_request(req_id, ResourceKind::Document, Initiator::Navigation);
        let mut req = FetchRequest::builder(method, url.clone())
            .with_reference(REF_REGISTRY.to_net(RequestReference::Navigation(nav_id)))
            .with_req_id(req_id)
            .with_headers(fetch_headers)
            .with_priority(Priority::High)
            .with_kind(ResourceKind::Document.to_net())
            .with_initiator(Initiator::Navigation.to_net())
            // Streamed, so a download is spooled to disk instead of held to the fetcher's cap
            // on a buffered body. A parser that subscribes late still gets the whole body:
            // the shared body replays its start to every subscriber.
            .with_streaming(true)
            // A navigation can turn out to be a download, which takes as long as it takes;
            // the idle timeout still ends a body that stalls.
            .without_total_body_timeout()
            .with_auto_decode(true)
            .with_cache_mode(cache_mode);
        req = navigation(req, initiator, referrer_policy.unwrap_or(self.referrer_policy));
        if let Some(body) = body {
            req = req.with_body(body);
        }
        let req = req.build();

        let (tx_done, rx_done) = oneshot::channel::<NavigationResult<C>>();

        let tab_id = self.tab_id;
        let zone_id = self.zone_id;
        let io_tx = self.zone_context.io_tx.clone();
        let event_tx = self.zone_context.event_tx.clone();
        let accept_language = self.services.accept_language.clone();
        let max_document_bytes = self.zone_context.config_store.get_uint("net.document.max_bytes");
        let download_spool = self.download_spool_limits();
        let font_system = self.zone_context.font_system.clone();
        // The source goes to the tab's renderer process when it has one, which parses it
        // there; this process keeps no document for it.
        let to_renderer = self.remote_render_available();
        let scripting = self.javascript_enabled();
        // for the document about to be loaded, not the one this tab shows
        let media_environment = gosub_css3::media_query::MediaEnvironment {
            scripting,
            ..self.context.media_environment()
        };
        let scripts = Some(self.document_scripts(nav_id));
        // the size of an image a script asks about is read where layout decodes it
        let image_decoder = crate::engine::context::image_decoder_from(&self.zone_context.config_store);

        let span = tracing::info_span!(
            "tab_nav",
            tab_id=%tab_id,
            nav_id=%nav_id.0,
            scheme=%url.scheme(),
            host=%url.host_str().unwrap_or(""),
            path=%url.path(),
        );

        let parent_cancel_clone = parent_cancel.clone();

        // Spawn the actual fetcher into a separate task
        spawn_named("tab-fetcher", async move {
            let _enter = span.enter();

            let submit = submit_to_io(
                zone_id,
                Some(tab_id),
                req.clone(),
                io_tx.clone(),
                Some(parent_cancel_clone.clone()),
            )
            .await;

            let (handle, rx) = match submit {
                Ok(ok) => ok,
                Err(_) => {
                    let _ = tx_done.send(NavigationResult::Err {
                        nav_id,
                        error: NavigationError::NetworkError("I/O channel closed".into()),
                    });
                    return;
                }
            };

            let fetch_result: FetchResult = tokio::select! {
                _ = parent_cancel_clone.cancelled() => {
                    handle.cancel.cancel();
                    let _ = tx_done.send(NavigationResult::Err {
                        nav_id,
                        error: NavigationError::Cancelled("Response channel closed".into())
                    });
                    return;
                }
                r = rx => match r {
                    Ok(r) => r,
                    Err(_) => {
                        let _ = tx_done.send(NavigationResult::Err {
                            nav_id,
                            error: NavigationError::Cancelled("Response channel closed".into())
                        });
                        return;
                    }
                }
            };

            let ua_policy = UaPolicy {
                enable_sniffing: false,
                enable_sniffing_navigation_upgrade: false,
                enable_pdf_viewer: false,
                allow_download_without_user_activation: false,
            };

            let mut hooks = ResourcePipelines::<C>::new(
                zone_id,
                tab_id,
                io_tx.clone(),
                accept_language.clone(),
                max_document_bytes,
                download_spool.clone(),
                font_system.clone(),
                media_environment,
                to_renderer,
                scripting,
                scripts,
                image_decoder.clone(),
            );

            // The URL a source-only document lands on: the response's, after redirects.
            let document_final_url = fetch_result
                .meta()
                .map(|meta| meta.final_url.clone())
                .unwrap_or_else(about_blank);
            let outcome = route_response_for(
                RequestDestination::Document,
                handle,
                req.clone(),
                fetch_result.clone(),
                &ua_policy,
                &mut hooks,
            )
            .await;

            match outcome {
                Ok(RoutedOutcome::MainDocument {
                    doc,
                    source,
                    referrer_policy,
                }) => {
                    use gosub_interface::document::Document as _;
                    let final_url = doc
                        .as_ref()
                        .and_then(|doc| doc.url())
                        .unwrap_or_else(|| document_final_url.clone());
                    let title = doc.as_ref().and_then(|doc| crate::html::document_title(doc));
                    let _ = tx_done.send(NavigationResult::Ok {
                        nav_id,
                        final_url,
                        title,
                        doc,
                        source,
                        referrer_policy,
                        deferred_fonts: hooks.html.take_deferred_fonts(),
                    });
                }
                Ok(RoutedOutcome::DownloadOffer { meta, spool }) => {
                    let _ = tx_done.send(NavigationResult::Download {
                        nav_id,
                        meta: *meta,
                        spool,
                    });
                }
                Ok(RoutedOutcome::NoContent) => {
                    let _ = tx_done.send(NavigationResult::NoContent {
                        nav_id,
                        url: document_final_url,
                    });
                }
                Ok(RoutedOutcome::ViewerRendered(_doc)) => {
                    log::warn!("Tab[{:?}] viewer rendering not supported yet", tab_id);
                    let _ = tx_done.send(NavigationResult::Err {
                        nav_id,
                        error: NavigationError::Other(anyhow!("Viewer rendering not supported yet")),
                    });
                }
                // Subresource outcomes need no main-frame navigation handling.
                Ok(RoutedOutcome::CssLoaded(_) | RoutedOutcome::ScriptExecuted(_) | RoutedOutcome::FontLoaded(_)) => {
                    log::trace!("Tab[{:?}] subresource outcome; nothing to do for navigation", tab_id);
                }
                Ok(RoutedOutcome::Blocked(reason)) => {
                    log::debug!("Tab[{:?}] RoutedOutcome::Blocked", tab_id);

                    let final_url = match fetch_result.meta() {
                        Some(meta) => meta.final_url.clone(),
                        None => url.clone(),
                    };

                    _ = event_tx.send(EngineEvent::Navigation {
                        tab_id,
                        event: NavigationEvent::Failed {
                            nav_id: Some(nav_id),
                            url: final_url.clone(),
                            error: LoadError::Blocked { reason },
                        },
                    });
                }
                Err(e) => {
                    // The router wraps a `NetError` in `anyhow` on the fetch-failure path;
                    // recover it so the classification (blocked, timeout, cancelled, I/O)
                    // survives instead of becoming a message string.
                    let error = match e.downcast_ref::<NetError>() {
                        Some(net) => NavigationError::Net(net.clone()),
                        None => NavigationError::NetworkError(format!("Routing error: {e:#}")),
                    };
                    let _ = tx_done.send(NavigationResult::Err { nav_id, error });
                }
            }
        });

        self.load = Some(NavJoin {
            cancel: parent_cancel.clone(),
            rx: Some(rx_done),
        });
    }

    /// Load caller-supplied HTML into the tab, bypassing the network. The document is
    /// parsed through the regular HTML pipeline (so subresources like stylesheets and
    /// images are still discovered and fetched, resolved against `base_url`) and
    /// completes through the same navigation path as `navigate_to`.
    /// `TabCommand::LoadHtml`: caller-supplied HTML as a fresh navigation to `base_url`.
    /// HTML at the address of the failed load the tab shows is the shell's page for that
    /// failure: the tab's security state stays the failure's, as nothing came over the network.
    /// The page for a navigation that was started again since is not shown.
    fn load_html(&mut self, html: String, base_url: String, failed_nav_id: Option<NavigationId>) {
        let url = match self.parse_url(base_url) {
            Ok(u) => u,
            Err(_) => return,
        };
        if failed_nav_id.is_some_and(|id| self.dns_wait.started_again.contains(&id)) {
            log::debug!(
                "tab {:?}: the page for a navigation that was started again is not shown",
                self.tab_id
            );
            return;
        }
        let error_page = self.sink.security.shows_failure_at(&url);
        self.begin_local_load(HtmlSource::Text(html), url);
        if let Some(active) = self.active_nav.as_mut() {
            active.error_page = error_page;
        }
    }

    /// Starts `nav_id`, which failed waiting for the DNS fallback answer, again now that the user
    /// allowed it. A newer navigation that failed since is left alone: it waits for its own answer.
    fn retry_after_dns_fallback(&mut self, nav_id: NavigationId) {
        let Some(retry) = self.dns_wait.retry.take_if(|retry| retry.nav_id == nav_id) else {
            return;
        };
        // The shell's page for the failure took an entry of its own at the address: the
        // navigation takes its place rather than adding another.
        let shown_at = |url: &Url| {
            self.current_url.as_ref() == Some(url) && self.history.current_entry().is_some_and(|e| e.url == *url)
        };
        let history = match retry.history {
            HistoryIntent::Push if shown_at(&retry.url) => HistoryIntent::Replace,
            history => history,
        };
        self.dns_wait.started_again.insert(nav_id);
        // Fetched again whatever its fragment: the document shown is not the one it asked for.
        self.navigate_request_with(
            retry.url,
            Method::GET,
            None,
            history,
            retry.start.initiator.as_ref(),
            retry.start.referrer_policy,
            retry.start.cache_mode,
            Some(retry.reach),
        );
    }

    /// A navigation that failed waiting for the DNS fallback answer is not started again when the
    /// user allows it.
    fn clear_dns_wait(&mut self) {
        self.zone_context.engine_context.dns_fallback.forget(self.tab_id);
        self.dns_wait.retry = None;
    }

    /// A fresh navigation to locally supplied HTML (LoadHtml, or a rendered download offer).
    /// Right after a load of the current entry failed, HTML at that entry's address is the
    /// shell's page for the failure: it stands in for the entry instead of adding one.
    fn begin_local_load(&mut self, source: HtmlSource, url: Url) {
        self.make_waiting_navigations();
        // The shell's page for the failure keeps it: the allow still starts the failed
        // navigation again.
        if !self.sink.security.shows_failure_at(&url) {
            self.clear_dns_wait();
        }
        let intent = if self.is_error && self.history.current_entry().is_some_and(|e| e.url == url) {
            HistoryIntent::StandIn
        } else {
            HistoryIntent::Push
        };
        self.save_scroll();
        self.publish_tab_state();
        self.pending_scroll = None;
        self.reset_scroll_for_navigation();
        self.cancel_current_nav();
        self.load_document_source(source, url, intent, false);
    }

    /// Whether the scroll offset is the shown page's own: not while a navigation runs, a
    /// saved offset waits for layout (it reads 0 then, and the entry already holds the right
    /// one), or a stand-in is shown. Nor after a failed or stopped load until the user
    /// scrolls: the load reset the offset for the page it was bringing, so the old page left
    /// up keeps its offset as it was when the load started.
    fn scroll_settled(&self) -> bool {
        !self.is_loading && !self.scroll_reset && !self.stand_in && self.pending_scroll.is_none()
    }

    /// Remember where the user was on the page shown, on that page's entry. The cursor is not
    /// always there: a traversal or restore that failed left it on another entry.
    fn save_scroll(&mut self) {
        if let Some(entry) = self.document_entry.filter(|_| self.scroll_settled()) {
            self.history.set_entry_scroll(entry, self.scroll_x, self.scroll_y);
        }
    }

    /// Reset scroll state at the start of a navigation.
    fn reset_scroll_for_navigation(&mut self) {
        self.scroll_x = 0;
        self.scroll_y = 0;
        self.scroll_reset = true;
        self.scroll.reset(0.0, 0.0);
        self.scroll_anim_last = None;
        self.context.reset_scroll();
        // A new page starts unzoomed. The page's own zoom is kept for a navigation that ends
        // without one; a navigation that replaces one still loading finds it already kept.
        self.document_visual.get_or_insert(self.visual);
        self.visual.reset();
        self.report_visual_viewport();
    }

    /// Tell the I/O side which document this tab's requests now belong to. Queued
    /// behind the fetches already submitted, so those keep the document they were
    /// made for; set directly only when the I/O side is gone and nothing is queued.
    fn announce_top_level(&self, url: &Url) {
        let announced = self.zone_context.io_tx.send(IoCommand::SetTopLevel {
            tab_id: self.tab_id,
            url: url.clone(),
        });
        if announced.is_err() {
            self.zone_context.tab_identities.set_top_level(self.tab_id, url.clone());
        }
    }

    /// Tell the I/O side who started network navigation `nav_id` (`None`: the
    /// user), in the same queue as its request, like
    /// [`announce_top_level`](Self::announce_top_level). `reach` is that of the failed
    /// navigation it starts again, if it does.
    fn announce_navigation(&self, nav_id: NavigationId, initiator: Option<&Url>, reach: Option<AddressSpace>) {
        let announced = self.zone_context.io_tx.send(IoCommand::StartNavigation {
            tab_id: self.tab_id,
            nav_id,
            initiator: initiator.cloned(),
            reach,
        });
        if announced.is_err() {
            let identities = &self.zone_context.tab_identities;
            identities.start_navigation(self.tab_id, nav_id, initiator.cloned());
            if let Some(reach) = reach {
                identities.keep_reach(self.tab_id, nav_id, reach);
            }
        }
    }

    /// Tell the I/O side the tab now shows the document `nav_id` produced, in
    /// the same queue as its fetches, like [`announce_top_level`](Self::announce_top_level).
    fn announce_commit(&self, nav_id: NavigationId) {
        let announced = self.zone_context.io_tx.send(IoCommand::CommitDocument {
            tab_id: self.tab_id,
            nav_id,
        });
        if announced.is_err() {
            self.zone_context.tab_identities.commit_navigation(self.tab_id, nav_id);
        }
    }

    /// Tell the I/O side the tab's requests skip the HTTP cache from here on, or use it
    /// again, in the same queue as its fetches, like
    /// [`announce_top_level`](Self::announce_top_level): a fetch already sent keeps the cache
    /// it was sent with.
    fn announce_cache_disabled(&self, disabled: bool) {
        let announced = self.zone_context.io_tx.send(IoCommand::SetCacheDisabled {
            tab_id: self.tab_id,
            disabled,
        });
        if announced.is_err() {
            self.zone_context
                .tab_identities
                .set_cache_disabled(self.tab_id, disabled);
        }
    }

    /// An internal page, as the engine's page registry served it.
    fn load_html_document(&mut self, html: String, url: Url, history: HistoryIntent) {
        self.load_document_source(HtmlSource::Text(html), url, history, true);
    }

    /// Parse `html` as the document for `url` without touching the network, with `history`
    /// deciding what the commit does to session history. Shared by `LoadHtml` (a push, or a
    /// stand-in for an entry whose load failed) and `gosub://` internal pages (push, reload or
    /// traversal like any navigation). The caller has already reset scroll and cancelled the
    /// previous navigation.
    ///
    /// `internal` is for a page the engine's registry served: it is parsed and rendered here.
    /// Anything else goes to the tab's renderer process when it has one, whatever its URL:
    /// `LoadHtml` content is the embedder's page, also at an `about:` address.
    fn load_document_source(&mut self, source: HtmlSource, url: Url, history: HistoryIntent, internal: bool) {
        if let Err(e) = self.bind_storage_for(url.clone()) {
            self.send_event(EngineEvent::Navigation {
                tab_id: self.tab_id,
                event: NavigationEvent::Failed {
                    nav_id: None,
                    url: url.clone(),
                    error: LoadError::Io {
                        message: format!("{e:#}"),
                    },
                },
            });
            return;
        }

        let nav_id = NavigationId::new();

        // Start this navigation's clock. Every page.* mark is measured from here, so it
        // must be stamped before any work, not when the document arrives.
        let scope = gosub_shared::timing::ScopeId(nav_id.0);
        gosub_shared::timing::begin_scope(scope);
        self.timing_scope = Some(scope);
        self.first_paint_due = false;
        self.diagnostics_due = None;

        let parent_cancel = CancellationToken::new();
        // Its subresources are this document's, not whatever the tab showed before:
        // the same announcement a network navigation makes.
        self.announce_top_level(&url);

        self.active_nav = Some(ActiveNav {
            nav_id,
            cancel: parent_cancel.clone(),
            url: url.clone(),
            history,
            post: false,
            error_page: false,
            start: NavStart {
                initiator: None,
                referrer_policy: None,
                cache_mode: CacheMode::Default,
            },
        });
        self.sink.security.begin(nav_id);

        {
            let mut guard = self.zone_context.request_reference_map.write();
            guard.insert(RequestReference::Navigation(nav_id), self.tab_id);
        }

        self.sink.set_nav(nav_id);
        self.pending_url = Some(url.clone());
        self.is_loading = true;
        self.is_error = false;
        self.state = TabState::Loading;
        self.runtime.dirty = true;

        self.send_event(EngineEvent::Navigation {
            tab_id: self.tab_id,
            event: NavigationEvent::Started {
                nav_id,
                url: url.clone(),
            },
        });

        // Synthetic request/response pair so the HTML pipeline can attribute the parse
        // and its discovered subresources to this navigation.
        let req_id = RequestId::new();
        REF_REGISTRY.register_request(req_id, ResourceKind::Document, Initiator::Navigation);
        let req = FetchRequest::builder(Method::GET, url.clone())
            .with_reference(REF_REGISTRY.to_net(RequestReference::Navigation(nav_id)))
            .with_req_id(req_id)
            .with_priority(Priority::High)
            .with_kind(ResourceKind::Document.to_net())
            .with_initiator(Initiator::Navigation.to_net())
            .with_streaming(false)
            .with_auto_decode(false)
            .build();

        let (tx_done, rx_done) = oneshot::channel::<NavigationResult<C>>();

        let tab_id = self.tab_id;
        let zone_id = self.zone_id;
        let io_tx = self.zone_context.io_tx.clone();
        let accept_language = self.services.accept_language.clone();
        let max_document_bytes = self.zone_context.config_store.get_uint("net.document.max_bytes");
        let download_spool = self.download_spool_limits();
        let font_system = self.zone_context.font_system.clone();
        // The source goes to a renderer process, which parses it there; this process keeps no
        // document for it.
        let to_renderer = self.remote_render_available() && !internal;
        let scripting = self.javascript_enabled();
        let media_environment = gosub_css3::media_query::MediaEnvironment {
            scripting,
            ..self.context.media_environment()
        };
        let scripts = Some(self.document_scripts(nav_id));
        // the size of an image a script asks about is read where layout decodes it
        let image_decoder = crate::engine::context::image_decoder_from(&self.zone_context.config_store);
        let span = tracing::info_span!(
            "tab_load_html",
            tab_id=%tab_id,
            nav_id=%nav_id.0,
            base_url=%url,
        );

        // The pipeline cancels the handle token after parsing to reap subresource
        // children, so give it a child of the navigation token: CancelNavigation still
        // aborts the parse, but the pipeline's post-parse cancel doesn't kill the
        // navigation token itself.
        let handle = FetchHandle {
            req_id,
            cancel: parent_cancel.child_token(),
        };
        spawn_named("tab-load-html", async move {
            let _enter = span.enter();

            // A spooled body is read here, off the worker, and capped like a fetched document.
            let html = match source {
                HtmlSource::Text(html) => html,
                HtmlSource::Spooled(spool) => {
                    use tokio::io::AsyncReadExt;
                    // The body may still be arriving. A navigation cancelled meanwhile drops
                    // the spool, which stops the transfer: nothing else could, as a rendered
                    // offer has no download id to cancel it by.
                    let finished = tokio::select! {
                        finished = spool.finish() => finished,
                        _ = handle.cancel.cancelled() => {
                            let _ = tx_done.send(NavigationResult::Err {
                                nav_id,
                                error: NavigationError::Cancelled("navigation cancelled".into()),
                            });
                            return;
                        }
                    };
                    let path = match finished {
                        Ok(path) => path,
                        Err(e) => {
                            let _ = tx_done.send(NavigationResult::Err {
                                nav_id,
                                error: NavigationError::NetworkError(format!("{e:#}")),
                            });
                            return;
                        }
                    };
                    let read = async {
                        let file = tokio::fs::File::open(&path).await?;
                        let mut bytes = Vec::new();
                        file.take(max_document_bytes as u64).read_to_end(&mut bytes).await?;
                        Ok::<_, std::io::Error>(bytes)
                    };
                    match read.await {
                        // Unknown encoding; the parser's own sniffing would be better.
                        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                        Err(e) => {
                            let _ = tx_done.send(NavigationResult::Err {
                                nav_id,
                                error: NavigationError::Io(e),
                            });
                            return;
                        }
                    }
                }
            };
            let meta = {
                let mut meta = FetchResultMeta::synthetic(url.clone());
                meta.content_length = Some(html.len() as u64);
                meta.content_type = Some("text/html".into());
                meta.has_body = true;
                meta
            };

            let mut hooks = ResourcePipelines::<C>::new(
                zone_id,
                tab_id,
                io_tx.clone(),
                accept_language.clone(),
                max_document_bytes,
                download_spool.clone(),
                font_system.clone(),
                media_environment,
                to_renderer,
                scripting,
                scripts,
                image_decoder.clone(),
            );

            match hooks.html.parse_bytes(req, handle, meta, html.as_bytes()).await {
                Ok(parsed) => {
                    use gosub_interface::document::Document as _;
                    let (doc, source, referrer_policy) = parsed.into_parts();
                    let doc = doc.map(Arc::new);
                    let final_url = doc.as_ref().and_then(|doc| doc.url()).unwrap_or(url);
                    let title = doc.as_ref().and_then(|doc| crate::html::document_title(doc));
                    let _ = tx_done.send(NavigationResult::Ok {
                        nav_id,
                        final_url,
                        title,
                        doc,
                        source,
                        referrer_policy,
                        deferred_fonts: hooks.html.take_deferred_fonts(),
                    });
                }
                Err(e) => {
                    let _ = tx_done.send(NavigationResult::Err {
                        nav_id,
                        error: NavigationError::Other(anyhow!("Failed to parse HTML: {e}")),
                    });
                }
            }
        });

        self.load = Some(NavJoin {
            cancel: parent_cancel.clone(),
            rx: Some(rx_done),
        });
    }

    /// Title and icon of a document the renderer process parsed, once its
    /// first render reports them.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn apply_remote_document_meta(&mut self) {
        let Some((title, favicon)) = self.context.take_remote_document_meta() else {
            return;
        };
        if let Some(title) = title {
            // The history entry was committed before anything was parsed, so it
            // learns its title here - also when the tab's title does not change
            // (the last page may have had the same one) - and the embedder gets
            // the snapshot that has it. The document's entry, not the cursor's:
            // a traversal moves the cursor before its own load commits. A stand-in's title is
            // the tab's alone: its entry keeps its own.
            let untitled = self.document_entry.filter(|_| !self.stand_in).filter(|id| {
                self.history
                    .entry(*id)
                    .is_some_and(|e| e.title.as_deref() != Some(title.as_str()))
            });
            if let Some(id) = untitled {
                self.history.set_entry_title(id, Some(title.clone()));
                // The visit was counted at the commit; only its title is new.
                if let (Some(places), Some(url)) = (&self.services.places, &self.current_url) {
                    if crate::net::protocols::is_network_place(url) {
                        places.set_visit_title(url.as_str(), &title);
                    }
                }
                self.emit_history_changed();
            }
            if title != self.title {
                self.title = title.clone();
                self.send_event(EngineEvent::TitleChanged {
                    tab_id: self.tab_id,
                    title,
                });
            }
        }
        // Every full remote render reports the icon again; only a new one is fetched.
        if let Some(icon) = favicon.and_then(|f| Url::parse(&f).ok()) {
            if self.remote_favicon.as_ref() != Some(&icon) {
                self.remote_favicon = Some(icon.clone());
                let cancel = self.active_nav.as_ref().map(|a| a.cancel.clone()).unwrap_or_default();
                self.fetch_favicon(icon, &cancel);
            }
        }
    }

    /// Send the committed navigation's [`NavigationEvent::Diagnostics`] once there is a full
    /// frame behind it: styles are computed then, and so is the cascade's check of the values
    /// of every rule the page uses. Out of process, the renderer's report may land a frame
    /// after its tiles, so this keeps trying until it has.
    fn send_due_diagnostics(&mut self) {
        let Some(nav_id) = self.diagnostics_due else {
            return;
        };
        if let Some(diagnostics) = self.context.page_diagnostics() {
            self.diagnostics_due = None;
            self.send_event(EngineEvent::Navigation {
                tab_id: self.tab_id,
                event: NavigationEvent::Diagnostics { nav_id, diagnostics },
            });
        }
    }

    /// Do a draw tick. This will be called based on the FPS that is requested
    #[allow(unreachable_code)] // cfg-conditional tile-cache returns make the display-list path unreachable for some feature combos
    async fn tick_draw(&mut self) -> anyhow::Result<()> {
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        self.apply_remote_document_meta();
        // Deferred scroll for a freshly committed document (history restore or URL fragment),
        // once it has laid out: page height and element positions are only known then. The
        // first dirty tick after `set_document` runs layout; this applies on the tick after
        // that and re-renders at the new offset.
        if self.pending_scroll.is_some() && self.context.page_height() > 0.0 {
            let target = match self.pending_scroll.take() {
                Some(PendingScroll::Offset(x, y)) => Some((x, y)),
                Some(PendingScroll::Fragment(f)) => self.context.fragment_target_y(&f).map(|y| (0, y.round() as i32)),
                None => None,
            };
            if let Some((x, y)) = target {
                self.apply_scroll(x, y);
            }
        }
        // Update the rendering flushes the autofocus candidates of a document that has laid
        // out (HTML); the first that can take focus does.
        self.context.flush_autofocus();

        // What the document half on its thread answered meanwhile. This tick renders what it
        // asks for: a render now is not owed after it. Before the smooth scroll steps, so a
        // wheel turn that came back starts its animation in this tick.
        let render_now = self.runtime.render_now;
        self.act_on_page_replies();
        self.runtime.render_now = render_now;

        // Advance an in-flight smooth scroll: ease the engine scroll one step toward its target and
        // keep the frame loop alive (mark dirty) until it settles exactly on the target. Dormant
        // unless the scroll behavior is animated - `Instant` applies moves synchronously in the
        // MouseScroll handler, so `animating()` stays false there.
        if self.scroll.animating() {
            let now = std::time::Instant::now();
            let dt = self
                .scroll_anim_last
                .map(|t| now.duration_since(t).as_secs_f64())
                .unwrap_or(1.0 / self.runtime.fps.max(1) as f64);
            self.scroll_anim_last = Some(now);
            if let Some((x, y)) = self.scroll.tick(dt) {
                if x != self.scroll_x || y != self.scroll_y {
                    self.scroll_x = x;
                    self.scroll_y = y;
                    self.context.set_scroll(x as f64, y as f64);
                    self.runtime.dirty = true;
                }
            }
            if !self.scroll.animating() {
                self.scroll_anim_last = None;
            }
        }

        // A background media fetch (e.g. an image that started downloading during layout) landing
        // must wake the render loop even when nothing else changed, so the now-available image is
        // laid out and painted. This marks the render dirty under the hood.
        if self.context.poll_media_completed() {
            self.runtime.dirty = true;
        }
        // Likewise a web font kept back under an `@media` condition that holds by the time its
        // fetch lands: the page is laid out again in it, and the reply notes it.
        self.context.poll_deferred_fonts();

        // Out-of-process work landing - an image the renderer went without, a
        // scroll or hover pass, a renderer that died - must wake the loop too.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        {
            if let Some(pool) = self.zone_context.engine_context.renderer_pool.get() {
                pool.sweep_dead();
            }
            if self.context.poll_remote_passes() {
                self.runtime.dirty = true;
            }
            // Before the effects: an invalid control is placed at the offset the frame shows.
            self.follow_clamped_scroll();
            self.apply_input_effects();
            self.publish_remote_script_reports();
        }
        // A zoom that has held still is drawn again, sharp at its scale.
        if self.pinch_at.is_some_and(|at| at.elapsed() >= PINCH_SETTLE) {
            self.pinch_at = None;
            self.runtime.dirty = true;
        }

        // Skip rendering when nothing has changed to avoid burning CPU at the tick rate.
        if !self.runtime.dirty {
            return Ok(());
        }
        self.runtime.dirty = false;

        let render_backend = self.zone_context.render_backend.clone();

        // Install the tab's rasterizer once (replaces the former per-backend cfg selection and
        // the Vello-specific wgpu_resources extraction).
        if !self.context.has_rasterizer() {
            if let Some((rasterizer, strategy)) = self.tile_rasterizer() {
                self.context.set_rasterizer(rasterizer, strategy);
            }
        }

        // TileCache path - used by CPU-compositing rasterizing backends (Cairo, Skia).
        //
        // These backends don't need the display-list render pipeline: tiles are rasterized
        // during stages 1-6 and the host composites them directly. A scroll-only fast path
        // skips stages 1-6 when only the offset changed.
        //
        // Backends that composite to a GPU texture (Vello) still rasterize tiles, but fall
        // through to the display-list path below so the backend draws those tiles into a GPU
        // texture and the host presents a `WgpuTextureId` instead of compositing CPU tiles.
        //
        // Tiles are rasterized at the tab's raster scale, the size they are shown at.
        let remote_render = self.context.remote_render_active();
        if remote_render
            || (self.context.raster_strategy() != RasterStrategy::None && !render_backend.renders_to_gpu_texture())
        {
            let frame_started = std::time::Instant::now();

            // A host that sets no scale of its own can change the process-wide default behind
            // our back, which invalidates every cached tile's pixel size. Do this before the
            // scroll fast path, which would otherwise hand back old tiles stamped with the new
            // scale.
            self.context.set_display_scale(self.display_scale());

            // Scroll-only fast path: tiles are still valid, only the offset changed.
            if let Some(handle) = self.context.take_scroll_handle() {
                self.runtime.committed_scene_epoch = self.context.scene_epoch();
                self.submit_frame(handle);
                self.report_frame("scroll", frame_started);
                // A renderer process's report can land after its first frame, on a tick that
                // only scrolls.
                self.send_due_diagnostics();
                return Ok(());
            }

            // Full render: rebuild stages 1-6 only (no display list), then submit TileCache.
            self.apply_viewport();
            self.context.rebuild_pipeline_cache_if_needed();
            // what the document's scripts said while the renderer loaded it
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            self.publish_remote_script_reports();
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            if let Some(error) = self.context.take_remote_failure() {
                let site = self
                    .current_url
                    .as_ref()
                    .map(crate::fork_server::site::site_of)
                    .unwrap_or_default();
                self.send_event(EngineEvent::RendererCrashed {
                    zone_id: self.zone_id,
                    site,
                    tabs: vec![self.tab_id],
                    error,
                });
            }
            let scene_epoch = self.context.scene_epoch();
            if let Some(handle) = self.context.tile_cache_handle() {
                self.runtime.committed_scene_epoch = scene_epoch;
                self.submit_frame(handle);
            }
            self.sink.inc_frame();
            self.report_frame("rebuild", frame_started);
            self.send_due_diagnostics();
            return Ok(());
        }

        // GPU scene path - backends that composite to a GPU texture (Vello).
        //
        // Skips tiling/rasterization/compositing: the engine builds one viewport-level paint
        // command list (stages 1–3 + paint), and the backend renders it into a GPU texture.
        // The host then presents the resulting `WgpuTextureId`. Scroll re-renders with a new
        // translate (no rebuild); only content/hover/size changes rebuild the command list.
        if render_backend.renders_to_gpu_texture() {
            // The viewport is CSS pixels, the texture is physical ones. Sizing the texture in
            // CSS pixels leaves the host to upscale it, which reads as blurry text rather than
            // as the scaling bug it is. The backend scales its scene to match (or, on the GPU
            // tile path, rasterizes its tiles at this scale), so the page is re-rendered at
            // this resolution instead of stretched.
            //
            // Sized from the layout viewport, which is set first, at the tab's raster scale: with
            // mobile viewport handling the layout is wider than the screen, and the raster scale
            // takes the fit in, so the texture holds the pixels the screen shows.
            // Composited GPU tiles are the exception: their frame is the screen at the display
            // scale, showing the visual viewport, so a zoomed-in page is drawn sharp and the
            // embedder shows it pixel for pixel.
            self.apply_viewport();
            // Tiles and scenes are drawn at the tab's scale; page zoom (or a move to another
            // display) changes it under resident tiles, which would be stretched.
            self.context.set_display_scale(self.display_scale());
            let surface_size = if render_backend.gpu_tile_compositing() {
                let scale = self.display_scale();
                let px = |v: u32| ((f64::from(v) * scale).round() as u32).max(1);
                SurfaceSize {
                    width: px(self.desired_viewport.width),
                    height: px(self.desired_viewport.height),
                }
            } else {
                let scale = self.context.raster_scale();
                let px = |v: u32| ((f64::from(v) * scale).round() as u32).max(1);
                let viewport = self.context.viewport();
                SurfaceSize {
                    width: px(viewport.width),
                    height: px(viewport.height),
                }
            };

            let surface_recreated = self.ensure_surface_tracked(render_backend.clone(), surface_size)?;

            // Consolidated tile path (opt-in): rather than the one-shot whole-viewport scene, run
            // the SAME shared tile pipeline the CPU backends use (stages 1-6 → cached tiles). The
            // backend's rasterizer renders each tile into a GPU texture instead of CPU memory, and
            // `composite_tiles` blits the resident tiles into the surface. Same pipeline, only the
            // tile storage + compositor differ between CPU and GPU backends.
            if render_backend.gpu_tile_compositing() {
                {
                    // If `pipeline.rasterize` shows up here during a pure scroll, the page is being
                    // re-rasterized (it should not be - scroll only re-composites cached tiles).
                    let _t = gosub_shared::timing_guard!(gosub_shared::timing::Timing::GpuTileRebuild);
                    self.context.rebuild_pipeline_cache_if_needed();
                }
                let scene_epoch = self.context.scene_epoch();
                let view = self.composite_view();
                let zoom_changed = {
                    let _t = gosub_shared::timing_guard!(gosub_shared::timing::Timing::GpuZoomTiles);
                    self.context.update_zoom_tiles(&view, self.pinch_at.is_none())
                };
                if !surface_recreated
                    && !zoom_changed
                    && scene_epoch == self.runtime.committed_scene_epoch
                    && self.committed_view == Some(view)
                {
                    // This page is on screen already; a renderer process's report can land on
                    // a later tick that presents nothing.
                    self.send_due_diagnostics();
                    return Ok(());
                }
                if let Some(ref mut surf) = self.surface {
                    let _t = gosub_shared::timing_guard!(gosub_shared::timing::Timing::GpuTileComposite);
                    let tiles = self.context.placed_gpu_tiles(&view);
                    let page_height = self.context.page_height() as f32;
                    match render_backend.composite_tiles(surf.as_mut(), &tiles, &view, page_height) {
                        Ok(()) => match render_backend.external_handle(surf.as_mut()) {
                            Ok(handle) => {
                                self.runtime.committed_scene_epoch = scene_epoch;
                                self.committed_view = Some(view);
                                self.submit_frame(handle);
                                // After the frame, so the report follows the page it is about.
                                self.send_due_diagnostics();
                            }
                            Err(e) => log::warn!("[tick_draw] gpu-tile external_handle error: {e}"),
                        },
                        Err(e) => log::warn!("[tick_draw] composite_tiles error: {e}"),
                    }
                }
                self.sink.inc_frame();
                return Ok(());
            }

            self.context.rebuild_scene_cache_if_needed();

            let scene_epoch = self.context.scene_epoch();
            if !surface_recreated && scene_epoch == self.runtime.committed_scene_epoch {
                // This page is on screen already; a renderer process's report can land on a
                // later tick that presents nothing.
                self.send_due_diagnostics();
                return Ok(());
            }

            if let Some(ref mut surf) = self.surface {
                render_backend.render(&mut self.context, surf.as_mut())?;
                match render_backend.external_handle(surf.as_mut()) {
                    Ok(handle) => {
                        self.runtime.committed_scene_epoch = scene_epoch;
                        self.submit_frame(handle);
                        // After the frame, so the report follows the page it is about.
                        self.send_due_diagnostics();
                    }
                    Err(e) => log::warn!("[tick_draw] gpu external_handle error: {e}"),
                }
            }
            self.sink.inc_frame();
            return Ok(());
        }

        // Display-list render path: reached only by the null backend (no rasterizer).

        // Ensure we have a surface of the right size to draw on.
        // Track whether the surface was recreated (meaning pixels are blank and must be re-rendered).
        // Propagate the current viewport so the pipeline lays out at the right dimensions, and
        // size the surface from the layout viewport that makes.
        self.apply_viewport();
        let surface_recreated =
            self.ensure_surface_tracked(render_backend.clone(), self.context.viewport().as_size())?;
        // Rebuild the render list if anything has changed
        self.context.rebuild_render_list_if_needed();

        // Skip the expensive render+copy when neither the scene nor the surface changed.
        let scene_epoch = self.context.scene_epoch();
        if !surface_recreated && scene_epoch == self.runtime.committed_scene_epoch {
            return Ok(());
        }

        log::debug!(
            "[tick_draw] tab={:?} vp={}x{} render_items={} epoch={}",
            self.tab_id,
            self.context.viewport().width,
            self.context.viewport().height,
            self.context.render_list().items.len(),
            scene_epoch,
        );

        // Begin the render process
        let render_start = std::time::Instant::now();
        if let Some(ref mut surf) = self.surface {
            render_backend.render(&mut self.context, surf.as_mut())?;
            match render_backend.external_handle(surf.as_mut()) {
                Ok(handle) => {
                    log::debug!(
                        "[tick_draw] submitting handle: {}",
                        match &handle {
                            gosub_render_pipeline::render::backend::ExternalHandle::NullHandle {
                                width,
                                height,
                                ..
                            } => format!("NullHandle({}x{})", width, height),
                            gosub_render_pipeline::render::backend::ExternalHandle::CpuPixelsOwned {
                                width,
                                height,
                                stride,
                                pixels,
                                ..
                            } => format!(
                                "CpuPixelsOwned({}x{} stride={} bytes={})",
                                width,
                                height,
                                stride,
                                pixels.len()
                            ),
                            _ => "Other".to_string(),
                        }
                    );
                    self.runtime.committed_scene_epoch = scene_epoch;
                    self.submit_frame(handle);
                }
                Err(e) => {
                    log::warn!("[tick_draw] external_handle error: {e}");
                }
            }
        }
        let render_ms = render_start.elapsed().as_millis();

        self.sink.inc_frame();
        self.send_due_diagnostics();

        let now = std::time::Instant::now();
        let elapsed = now - self.runtime.last_tick_draw;
        self.runtime.last_tick_draw = now;

        // Convert to FPS
        if elapsed.as_secs_f32() > 0.0 {
            let fps = 1.0 / elapsed.as_secs_f32();
            self.sink.set_fps(fps);
            log::debug!("[render] frame {}ms  ({:.1} fps)", render_ms, fps);
        };

        Ok(())
    }

    /// Set a new viewport and schedule a re-render by transitioning to [`TabState::PendingRendering`].
    ///
    /// Zero-sized viewports are ignored rather than applied: they are never a state worth
    /// rendering (a minimized or not-yet-allocated host window reports one), and applying one
    /// would drop the whole tile cache and re-layout the page at `MAX_CONTENT`. Keeping the last
    /// good viewport means the tab still holds a valid frame when the host comes back.
    pub fn set_viewport(&mut self, vp: Viewport) {
        if vp.width == 0 || vp.height == 0 {
            log::debug!("[render] ignoring zero-sized viewport {vp:?} for tab {:?}", self.tab_id);
            return;
        }
        // Already at the viewport we want, then we can skip
        if vp == self.desired_viewport {
            return;
        }
        self.desired_viewport = vp;
        self.state = TabState::PendingRendering(self.desired_viewport);
        self.runtime.dirty = true;
    }

    /// Lay the page out for the screen the embedder asked for, and tell the embedder when that
    /// gives a layout viewport of another size or scale than it was last told about.
    fn apply_viewport(&mut self) {
        self.context.set_viewport(self.desired_viewport);
        let page = self.context.page_scale();
        let (width, height) = (self.desired_viewport.width, self.desired_viewport.height);
        if !self.visual.shows(width, height, &page) {
            // Another screen or another layout viewport: start over unzoomed. The embedder
            // learns that from `PageScaleChanged` when the layout viewport changed; when only
            // the screen did, from a visual viewport report if it had been told of a zoom.
            self.visual = VisualViewport::new(width, height, page);
            if page
                != self
                    .reported_page_scale
                    .unwrap_or_else(|| PageScale::identity(width, height))
            {
                self.reported_visual = None;
            } else {
                self.report_visual_viewport();
            }
        }
        let last = self
            .reported_page_scale
            .unwrap_or_else(|| PageScale::identity(self.desired_viewport.width, self.desired_viewport.height));
        if page == last {
            return;
        }
        self.reported_page_scale = Some(page);
        self.send_event(EngineEvent::PageScaleChanged {
            tab_id: self.tab_id,
            layout_width: page.layout_width,
            layout_height: page.layout_height,
            scale: page.scale,
            min_scale: page.min_scale,
            max_scale: page.max_scale,
            user_scalable: page.user_scalable,
        });
    }

    /// A screen point from the embedder as a layout-viewport point, the coordinates the page's
    /// hit testing, hover and focus take.
    fn layout_point(&self, x: f32, y: f32) -> (f32, f32) {
        let (x, y) = self.visual.layout_point(x as f64, y as f64);
        (x as f32, y as f32)
    }

    /// One step of a pinch: zoom about a screen point, scrolling the layout viewport only as far
    /// as the visual one cannot reach.
    fn pinch_zoom(&mut self, focus_x: f32, focus_y: f32, factor: f32) {
        // Elsewhere the frame is the layout viewport as a whole, which the embedder scales; a
        // desktop page is shown at the size it is laid out at, and so is one a renderer
        // process lays out.
        if !self.zone_context.render_backend.gpu_tile_compositing() || !self.context.mobile_layout() {
            return;
        }
        let vp = self.context.viewport();
        let max_scroll = (
            (self.context.page_width() - vp.width as f64).max(0.0),
            (self.context.page_height() - vp.height as f64).max(0.0),
        );
        let scroll = self.context.scroll_xy();
        let Some(new_scroll) = self
            .visual
            .pinch((focus_x as f64, focus_y as f64), factor as f64, scroll, max_scroll)
        else {
            return;
        };
        self.sync_scroll_scale();
        if new_scroll != scroll {
            self.context.set_scroll(new_scroll.0, new_scroll.1);
            let (x, y) = self.context.scroll_xy();
            // Where the layout viewport did not go all the way (a move too small to show, or
            // past the end of the page), the visual viewport makes up the rest, or the point
            // under the fingers would wander off a little with every step.
            self.visual.pan(new_scroll.0 - x, new_scroll.1 - y);
            self.scroll_x = x.round() as i32;
            self.scroll_y = y.round() as i32;
            self.scroll.reset(x, y);
            self.scroll_anim_last = None;
        }
        self.report_visual_viewport();
        self.pinch_at = Some(std::time::Instant::now());
        self.runtime.dirty = true;
        self.runtime.render_now = true;
    }

    /// Tell the context how finely the page is drawn, for it to tell which scrolls show.
    fn sync_scroll_scale(&mut self) {
        let scale = self.composite_view().scale;
        self.context.set_scroll_scale(scale);
    }

    /// Tell the embedder where the visual viewport is, when that changed since it was last told.
    fn report_visual_viewport(&mut self) {
        self.sync_scroll_scale();
        let (offset_x, offset_y) = self.visual.offset();
        let now = (self.visual.scale(), offset_x, offset_y);
        if self.reported_visual == Some(now) || (self.reported_visual.is_none() && self.visual.unzoomed()) {
            return;
        }
        self.reported_visual = Some(now);
        let (width, height) = self.visual.size();
        self.send_event(EngineEvent::VisualViewportChanged {
            tab_id: self.tab_id,
            scale: now.0,
            offset_x,
            offset_y,
            width,
            height,
        });
    }

    /// The view a GPU tile composite shows: the visual viewport, drawn at the display scale.
    fn composite_view(&self) -> CompositeView {
        CompositeView {
            scroll: self.context.scroll_xy(),
            origin: self.visual.offset(),
            size: self.visual.size(),
            scale: self.visual.scale() * self.display_scale(),
        }
    }

    /// Device px per screen CSS px the tab is shown at: the embedder's display scale, page zoom
    /// included, else the backend's device pixel ratio.
    fn display_scale(&self) -> f64 {
        let scale = self.display_scale.map_or_else(
            || f64::from(self.zone_context.render_backend.device_pixel_ratio()),
            f64::from,
        );
        gosub_render_pipeline::render::display_scale(scale)
    }

    /// Bind local+session storage handles into the underlying browsing context.
    /// Call this after creating the tab or when the zone’s storage changes.
    pub fn bind_storage(&mut self, storage: StorageHandles) {
        self.context.bind_storage(storage.local, storage.session);
    }

    /// Ensure the tab has a surface of the given size, creating it if necessary.
    /// Returns `true` when the surface was (re)created, meaning previously rendered
    /// pixels are gone and a full re-render is required even when the scene epoch
    /// hasn't changed.
    fn ensure_surface_tracked(
        &mut self,
        backend: Arc<dyn RenderBackend + Send + Sync>,
        size: SurfaceSize,
    ) -> anyhow::Result<bool> {
        if let Some(ref surf) = self.surface {
            if surf.size() == size {
                return Ok(false);
            }
        }
        self.surface = Some(backend.create_surface(size, self.present_mode)?);
        Ok(true)
    }

    /// Cancel the current navigation (if any)
    fn cancel_current_nav(&mut self) {
        if let Some(active) = self.active_nav.take() {
            log::warn!(
                "Cancelling active navigation for tab {:?} nav {:?}",
                self.tab_id,
                active.nav_id
            );
            active.cancel.cancel();
            self.sink.security.abandon(active.nav_id);
            // Whatever that navigation preloaded is now for a page nobody will see. Its own
            // entries only: the hand-off is process-wide, and every other tab's preloads are
            // in there too.
            gosub_shared::subresource::clear_scope(active.nav_id.as_scope());
        }
    }

    /// Convert the URL string into an actual URL
    fn parse_url(&self, url: impl Into<String>) -> anyhow::Result<Url> {
        let unvalidated_url = url.into();

        match Url::parse(&unvalidated_url) {
            Ok(u) => Ok(u),
            Err(e) => {
                log::error!("Tab[{:?}]: Cannot parse URL: {}", self.tab_id, e);

                self.send_event(EngineEvent::Navigation {
                    tab_id: self.tab_id,
                    event: NavigationEvent::FailedUrl {
                        nav_id: None,
                        url: unvalidated_url.to_string(),
                        error: LoadError::InvalidUrl { message: e.to_string() },
                    },
                });

                Err(NetError::Other(Arc::new(anyhow!("Cannot parse URL: {}", e))).into())
            }
        }
    }

    // Prepare storage for the URL
    fn bind_storage_for(&mut self, url: Url) -> anyhow::Result<()> {
        match self.prepare_storage_for(&url) {
            Ok(_) => Ok(()),
            Err(e) => {
                log::error!("Tab[{:?}]: Cannot prepare storage for URL {}: {}", self.tab_id, url, e);

                self.send_event(EngineEvent::Navigation {
                    tab_id: self.tab_id,
                    event: NavigationEvent::Failed {
                        nav_id: None,
                        url: url.clone(),
                        error: LoadError::Io {
                            message: format!("{e:#}"),
                        },
                    },
                });

                Err(NetError::Other(Arc::new(anyhow!(
                    "Cannot bind storage for URL {}: {}",
                    self.tab_id,
                    url
                )))
                .into())
            }
        }
    }

    fn prepare_storage_for(&mut self, url: &Url) -> anyhow::Result<()> {
        let pk = compute_partition_key(url, self.services.partition_policy);
        let origin = url.origin().clone();

        let local = self
            .services
            .storage
            .local_for(self.zone_id, &pk, &origin)
            .context("cannot get local storage for tab")?;

        let session = self
            .services
            .storage
            .session_for(self.zone_id, self.tab_id, &pk, &origin)
            .context("cannot get session storage for tab")?;

        self.bind_storage(StorageHandles { local, session });
        Ok(())
    }
}

enum ControlFlow {
    Continue,
    Break,
}

impl ControlFlow {
    fn is_break(&self) -> bool {
        matches!(self, ControlFlow::Break)
    }
}

/// `req` as a navigation `initiator` started: a document's link or form, or `None` for the
/// user's own (address bar, reload, history).
///
/// Every navigation is mode `navigate`, destination `document`: that is what `Sec-Fetch-Mode`
/// and `-Dest` say, and a navigation is never CORS-checked, where the default no-cors mode
/// would turn a response from another origin opaque once the request carries an origin.
///
/// One a document started carries its origin, which the fetcher sends as `Origin` on a POST
/// and judges `Sec-Fetch-Site` by (Fetch, "append a request `Origin` header"; HTML, form
/// submission and "navigate", whose request origin is the source document's), and the
/// document as referrer under `policy`, the document's referrer policy. Mixed-content blocking is off for it: it governs a document's
/// subresources, and a top-level navigation is never mixed content (Mixed Content, "Should
/// fetching request be blocked as mixed content?", step 1) - without this an https page's
/// form to an http site would be refused the moment it carries an origin.
fn navigation(
    req: crate::net::types::FetchRequestBuilder,
    initiator: Option<&Url>,
    policy: gosub_sonar::ReferrerPolicy,
) -> crate::net::types::FetchRequestBuilder {
    let req = req
        .with_mode(gosub_sonar::RequestMode::Navigate)
        .with_destination(gosub_sonar::RequestDestination::Document);
    let Some(document) = initiator else {
        return req;
    };
    req.with_origin(document.origin())
        .with_referrer(document.clone())
        .with_referrer_policy(policy)
        .with_mixed_content(gosub_sonar::MixedContentPolicy::Allow)
}

/// Whether a page at `from` is of `url`'s origin. A URL without a tuple origin (gemini, file,
/// data) gets a fresh opaque origin from every `origin()` call, equal to nothing; its own
/// document is still the same origin as itself, and that is the page linking to its own URL.
fn same_origin(from: &Url, url: &Url) -> bool {
    from == url || from.origin() == url.origin()
}

/// Takes what is pending for `nav_id`. What is pending for another navigation stays: a
/// result that was overtaken must not take the newer document's script thread away.
fn adopt_pending<T>(pending: &mut Option<(NavigationId, T)>, nav_id: NavigationId) -> Option<T> {
    if pending.as_ref().is_some_and(|(id, _)| *id == nav_id) {
        pending.take().map(|(_, value)| value)
    } else {
        None
    }
}

/// Answers of scripts sent to the renderer that wait for an earlier one, by the order
/// the scripts were sent in, each with the context's epoch when its script was sent.
type RemoteScriptsDone<T> = std::collections::BTreeMap<u64, (u64, Result<T, String>)>;

/// The answers that are next in line, starting at `published`. One for a page that is
/// gone is an error. That is decided here, with the epoch as it is now: an answer may
/// have waited for an earlier one while its page was replaced.
fn take_ready<T>(done: &mut RemoteScriptsDone<T>, published: &mut u64, current: u64) -> Vec<Result<T, String>> {
    let mut ready = Vec::new();
    while let Some((epoch, result)) = done.remove(published) {
        *published += 1;
        ready.push(if epoch == current {
            result
        } else {
            Err("the page was replaced while the script ran".to_owned())
        });
    }

    ready
}

/// A script's answer from the script thread: the page it was sent to, and its value.
type LocalScriptReply = (u64, Result<serde_json::Value, ScriptError>);

/// What a page's scripts asked of the tab, and the thread they ran on.
type ScriptAsk = (std::sync::Weak<crate::engine::script::ScriptThread>, ScriptNavigation);

/// The event for the answer of a script that ran here. As a renderer's answer: one for a
/// page that is gone is an error.
fn local_script_event(
    tab_id: TabId,
    sent_to: u64,
    page: u64,
    result: Result<serde_json::Value, ScriptError>,
) -> EngineEvent {
    script_event(tab_id, if sent_to == page { result } else { Err(page_replaced()) })
}

fn page_replaced() -> ScriptError {
    crate::engine::script::unavailable("the page was replaced while the script ran")
}

fn script_event(tab_id: TabId, result: Result<serde_json::Value, ScriptError>) -> EngineEvent {
    match result {
        Ok(result) => EngineEvent::ScriptResult { tab_id, result },
        Err(e) => script_error_event(tab_id, e),
    }
}

/// A script's answer from the renderer: the order it was sent in, the context's epoch
/// then, and what it reported or why it did not run.
type RemoteScriptReply = (
    u64,
    u64,
    Result<Vec<crate::fork_server::protocol::ScriptReport>, String>,
);

fn script_error_event(tab_id: TabId, error: ScriptError) -> EngineEvent {
    EngineEvent::JavaScriptError {
        tab_id,
        message: error.message,
        line: error.line,
        column: error.column,
    }
}

/// A form's POST body as a request body. A multipart one gets its boundary here: random, so a
/// page cannot make a value that ends its part early.
/// The entries of a urlencoded form body, for an internal page. Other bodies (multipart)
/// give `None`: no internal page asks for one.
fn internal_page_form(body: &RequestBody) -> Option<Vec<(String, String)>> {
    let urlencoded = body
        .content_type
        .as_deref()
        .is_some_and(|t| t.starts_with("application/x-www-form-urlencoded"));
    if !urlencoded {
        return None;
    }
    Some(url::form_urlencoded::parse(body.as_bytes()?).into_owned().collect())
}

fn form_request_body(body: crate::engine::form::FormBody) -> RequestBody {
    use crate::engine::form::FormBody;
    match body {
        FormBody::UrlEncoded(body) => RequestBody::form(body),
        FormBody::Multipart(entries) => {
            let boundary = crate::engine::form::boundary();
            let mut request = RequestBody::bytes(crate::engine::form::multipart_body(&entries, &boundary));
            request.content_type = Some(format!("multipart/form-data; boundary={boundary}"));
            request
        }
    }
}

#[cfg(test)]
mod tests {
    /// A multipart body gets a fresh boundary each time, named in its Content-Type, and is
    /// encoded with it; urlencoded stays as it was.
    #[test]
    fn a_multipart_body_is_sent_with_its_boundary() {
        use super::{form_request_body, RequestBody};
        use crate::engine::form::{multipart_body, FormBody};
        let entries = vec![("a".to_string(), "1".to_string())];
        let boundary = |body: &RequestBody| {
            body.content_type
                .as_deref()
                .and_then(|t| t.strip_prefix("multipart/form-data; boundary="))
                .map(str::to_string)
                .unwrap_or_else(|| panic!("content type {:?}", body.content_type))
        };
        let first = form_request_body(FormBody::Multipart(entries.clone()));
        let second = form_request_body(FormBody::Multipart(entries.clone()));
        let (b1, b2) = (boundary(&first), boundary(&second));
        assert_ne!(b1, b2);
        assert!(
            b1.len() >= 30 && b1.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "{b1}"
        );
        assert_eq!(
            first.as_bytes().map(|b| b.to_vec()),
            Some(multipart_body(&entries, &b1))
        );
        let plain = form_request_body(FormBody::UrlEncoded("a=1".into()));
        assert_eq!(plain.content_type.as_deref(), Some("application/x-www-form-urlencoded"));
    }

    /// The engine and the realm count a document's history alike and agree on the key of an
    /// entry another document made; with `js` the realm's constants are there to compare.
    #[cfg(feature = "js")]
    #[test]
    fn the_history_constants_are_the_realms() {
        assert_eq!(super::MAX_DOCUMENT_ENTRIES, gosub_js_api::history::MAX_ENTRIES);
        assert_eq!(super::NOT_THIS_DOCUMENTS, gosub_js_api::history::NOT_THIS_DOCUMENTS);
    }

    /// The failure of a cancelled navigation can be on its way when the cancel comes in.
    #[test]
    fn a_cancelled_navigation_or_a_post_may_not_start_again() {
        let nav = |post| super::ActiveNav {
            nav_id: super::NavigationId::new(),
            cancel: super::CancellationToken::new(),
            url: super::about_blank(),
            history: super::HistoryIntent::Push,
            post,
            error_page: false,
            start: super::NavStart {
                initiator: None,
                referrer_policy: None,
                cache_mode: super::CacheMode::Default,
            },
        };
        let get = nav(false);
        assert!(get.may_start_again(get.nav_id));
        assert!(!get.may_start_again(super::NavigationId::new()));
        get.cancel.cancel();
        assert!(!get.may_start_again(get.nav_id));
        let post = nav(true);
        assert!(!post.may_start_again(post.nav_id));
    }

    #[test]
    fn an_overtaken_navigation_leaves_the_pending_script_thread() {
        let (older, newer) = (super::NavigationId::new(), super::NavigationId::new());
        let mut pending = Some((newer, "thread"));

        assert_eq!(super::adopt_pending(&mut pending, older), None);
        assert_eq!(pending, Some((newer, "thread")));
        assert_eq!(super::adopt_pending(&mut pending, newer), Some("thread"));
        assert_eq!(pending, None);
    }

    #[test]
    fn an_answer_that_waited_while_its_page_was_replaced_is_an_error() {
        let mut done = super::RemoteScriptsDone::<&str>::new();
        let mut published = 0;

        // the second script's answer comes first and waits for the first one's
        done.insert(1, (7, Ok("second")));
        assert!(super::take_ready(&mut done, &mut published, 7).is_empty());

        // which comes when the page has been replaced: neither is about this page
        done.insert(0, (7, Ok("first")));
        let ready = super::take_ready(&mut done, &mut published, 8);
        assert_eq!(ready.len(), 2);
        assert!(ready.iter().all(Result::is_err), "{ready:?}");
        assert_eq!(published, 2);

        // on the page they were sent to, answers go out as they are, in order
        done.insert(3, (8, Ok("fourth")));
        done.insert(2, (8, Ok("third")));
        assert_eq!(
            super::take_ready(&mut done, &mut published, 8),
            vec![Ok("third"), Ok("fourth")]
        );
    }

    #[test]
    fn a_local_answer_for_a_page_that_was_replaced_is_an_error() {
        use crate::engine::events::EngineEvent;
        let tab_id = crate::engine::tab::TabId::new();
        let answer = || Ok(serde_json::json!(7));

        let event = super::local_script_event(tab_id, 3, 3, answer());
        assert!(
            matches!(&event, EngineEvent::ScriptResult { result, .. } if *result == serde_json::json!(7)),
            "{event:?}"
        );
        // the page was replaced between the script's end and the answer going out
        let event = super::local_script_event(tab_id, 3, 4, answer());
        assert!(matches!(event, EngineEvent::JavaScriptError { .. }), "{event:?}");
    }

    mod same_origin {
        use super::super::same_origin;
        use url::Url;

        fn url(s: &str) -> Url {
            Url::parse(s).unwrap()
        }

        #[test]
        fn a_gemini_page_is_the_same_origin_as_itself() {
            let page = url("gemini://h.test/page");
            assert!(page.origin() != page.origin(), "opaque origins equal nothing");
            assert!(same_origin(&page, &page));
            assert!(!same_origin(&url("gemini://h.test/other"), &page));
        }

        #[test]
        fn tuple_origins_compare_by_scheme_host_and_port() {
            assert!(same_origin(&url("https://h.test/a"), &url("https://h.test/b")));
            assert!(!same_origin(&url("https://other.test/a"), &url("https://h.test/a")));
            assert!(!same_origin(&url("http://h.test/a"), &url("https://h.test/a")));
        }
    }

    /// A link or form carries its document as the navigation's initiator; the user's own
    /// navigation carries nobody.
    mod navigation_initiator {
        use super::super::navigation;
        use crate::net::types::FetchRequest;
        use gosub_sonar::{MixedContentPolicy, ReferrerPolicy};
        use url::Url;

        #[test]
        fn a_form_post_carries_its_documents_origin_and_referrer() {
            let doc = Url::parse("https://site.test/page").unwrap();
            let target = Url::parse("http://other.test/submit").unwrap();
            let req = navigation(
                FetchRequest::builder(http::Method::POST, target),
                Some(&doc),
                ReferrerPolicy::Origin,
            )
            .build();
            assert_eq!(req.origin, Some(doc.origin()));
            assert_eq!(req.referrer, Some(doc));
            assert_eq!(req.referrer_policy, ReferrerPolicy::Origin);
            // An https page's form to an http site is a navigation, not mixed content.
            assert_eq!(req.mixed_content, Some(MixedContentPolicy::Allow));
        }

        #[test]
        fn the_users_own_navigation_has_no_initiator() {
            let target = Url::parse("https://site.test/").unwrap();
            let req = navigation(
                FetchRequest::builder(http::Method::GET, target),
                None,
                ReferrerPolicy::default(),
            )
            .build();
            assert_eq!((req.origin, req.referrer, req.mixed_content), (None, None, None));
            assert_eq!(req.mode, gosub_sonar::RequestMode::Navigate);
        }

        /// End to end: a cross-origin form POST sends its document's `Origin` and comes back
        /// readable, where a no-cors request with an origin would come back opaque.
        #[tokio::test]
        async fn a_cross_origin_form_post_sends_origin_and_reads_the_response() {
            use cow_utils::CowUtils;
            use std::sync::Arc;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let seen = Arc::new(parking_lot::Mutex::new(String::new()));
            let seen_srv = seen.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                *seen_srv.lock() = String::from_utf8_lossy(&buf[..n]).cow_to_ascii_lowercase().into_owned();
                let body = "<html><body>posted</body></html>";
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body.as_bytes()).await;
            });

            let config = gosub_sonar::FetcherConfig {
                proxy: gosub_sonar::ProxyConfig::Disabled,
                ..gosub_sonar::FetcherConfig::default()
            };
            let fetcher = Arc::new(gosub_sonar::Fetcher::new(config, Arc::new(gosub_sonar::NullContext)).unwrap());
            let shutdown = tokio_util::sync::CancellationToken::new();
            tokio::spawn(fetcher.clone().run(shutdown.clone()));

            let doc = Url::parse("http://site.test/form").unwrap();
            let target = Url::parse(&format!("http://127.0.0.1:{port}/submit")).unwrap();
            let req = navigation(
                FetchRequest::builder(http::Method::POST, target),
                Some(&doc),
                ReferrerPolicy::default(),
            )
            .with_body(crate::net::types::RequestBody::form("a=1"))
            .build();
            let result = fetcher.fetch(req).await;
            shutdown.cancel();

            let request = seen.lock().clone();
            assert!(request.contains("\r\norigin: http://site.test\r\n"), "{request}");
            assert!(request.contains("\r\nsec-fetch-mode: navigate\r\n"), "{request}");
            assert!(request.contains("\r\nsec-fetch-site: cross-site\r\n"), "{request}");
            match result {
                gosub_sonar::FetchResult::Buffered { meta, body } => {
                    assert_eq!(meta.status, 200);
                    assert_eq!(&body[..], b"<html><body>posted</body></html>");
                }
                other => panic!("not a readable response: {other:?}"),
            }
        }

        /// A document without a tuple origin (a `file:` page) still initiates: its origin is
        /// opaque, which the fetcher sends as `Origin: null`.
        #[test]
        fn a_file_document_initiates_with_an_opaque_origin() {
            let doc = Url::parse("file:///home/user/form.html").unwrap();
            let target = Url::parse("https://site.test/submit").unwrap();
            let req = navigation(
                FetchRequest::builder(http::Method::POST, target),
                Some(&doc),
                ReferrerPolicy::default(),
            )
            .build();
            assert!(matches!(req.origin, Some(url::Origin::Opaque(_))));
        }
    }

    /// Accepting an offer places the already-fetched body; it never re-requests the URL.
    mod spooled_downloads {
        use super::super::place_spooled_download;
        use std::io::Write;

        fn spooled(contents: &[u8]) -> tempfile::TempPath {
            let mut f = tempfile::NamedTempFile::new().unwrap();
            f.write_all(contents).unwrap();
            f.flush().unwrap();
            f.into_temp_path()
        }

        #[test]
        fn places_the_body_and_reports_its_size() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("file.bin");
            let src = spooled(b"downloaded bytes");
            let src_path = src.to_path_buf();

            let n = place_spooled_download(src, &target).unwrap();

            assert_eq!(n, 16);
            assert_eq!(std::fs::read(&target).unwrap(), b"downloaded bytes");
            assert!(!src_path.exists(), "spooled file should not be left behind");
        }

        #[test]
        fn creates_missing_parent_directories() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("nested/deeper/file.bin");
            place_spooled_download(spooled(b"x"), &target).unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"x");
        }

        #[test]
        fn overwrites_an_existing_target() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("file.bin");
            std::fs::write(&target, b"stale contents").unwrap();
            place_spooled_download(spooled(b"new"), &target).unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"new");
        }

        /// The offer holds a `TempPath`, so an offer the embedder never accepts must not
        /// leave its body in the temp directory.
        #[test]
        fn unaccepted_offer_deletes_its_spooled_body() {
            let src = spooled(b"never accepted");
            let path = src.to_path_buf();
            assert!(path.exists());
            drop(src);
            assert!(!path.exists());
        }
    }

    use crate::net::SharedBody;
    use bytes::Bytes;
    use futures_util::TryStreamExt;

    /// `about_blank()` keeps an `unwrap`, so the claim that it cannot fail is checked rather
    /// than asserted in a comment.
    #[test]
    fn about_blank_parses() {
        assert_eq!(super::about_blank().as_str(), "about:blank");
    }

    mod favicon_url {
        use crate::html::DefaultRenderConfig;
        use url::Url;

        fn resolve(html: &str, base: &str) -> Option<String> {
            let doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            let base = Url::parse(base).unwrap();
            crate::html::favicon_url::<DefaultRenderConfig>(&doc, &base).map(|u| u.to_string())
        }

        #[test]
        fn link_rel_icon_wins_and_resolves_relative() {
            let html = r#"<html><head><link rel="icon" href="img/fav.png"></head><body></body></html>"#;
            assert_eq!(
                resolve(html, "https://example.com/dir/page.html").as_deref(),
                Some("https://example.com/dir/img/fav.png")
            );
        }

        /// A `rel` token whose 16th byte falls inside a multi-byte character is
        /// not an icon, and must not panic the tab working that out.
        #[test]
        fn a_multibyte_rel_token_is_no_icon_and_no_panic() {
            let html = r#"<html><head><link rel="apple-touch-icoé" href="/a.png"></head></html>"#;
            assert_eq!(
                resolve(html, "https://example.com/").as_deref(),
                Some("https://example.com/favicon.ico")
            );
        }

        #[test]
        fn shortcut_icon_and_apple_touch_icon_count() {
            let html = r#"<html><head><link rel="Shortcut Icon" href="/a.ico"></head></html>"#;
            assert_eq!(
                resolve(html, "https://example.com/").as_deref(),
                Some("https://example.com/a.ico")
            );
            let html = r#"<html><head><link rel="apple-touch-icon" href="/t.png"></head></html>"#;
            assert_eq!(
                resolve(html, "https://example.com/").as_deref(),
                Some("https://example.com/t.png")
            );
        }

        #[test]
        fn stylesheet_links_are_ignored_and_fallback_is_well_known() {
            let html = r#"<html><head><link rel="stylesheet" href="/s.css"></head></html>"#;
            assert_eq!(
                resolve(html, "https://example.com/deep/path").as_deref(),
                Some("https://example.com/favicon.ico")
            );
        }

        #[test]
        fn no_fallback_for_non_http_documents() {
            assert_eq!(resolve("<html></html>", "gosub://home"), None);
        }
    }

    #[tokio::test]
    async fn shared_body_streamreader_eof() {
        use std::io;
        use tokio::io::AsyncReadExt;
        use tokio_util::io::StreamReader;

        let sb = SharedBody::new(16);

        // Consumer
        let mut reader = StreamReader::new(sb.subscribe_stream().map_err(io::Error::other));

        // Producer
        sb.push(Bytes::from_static(&[0u8; 8192]));
        sb.push(Bytes::from_static(&[0u8; 8192]));
        sb.push(Bytes::from_static(&[0u8; 8192]));
        sb.push(Bytes::from_static(&[0u8; 8192]));
        sb.push(Bytes::from_static(&[0u8; 1948]));
        sb.finish();

        // Drain all
        let mut total = 0usize;
        let mut buf = [0u8; 4096];
        loop {
            let n = reader.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            total += n;
        }
        assert_eq!(total, 4 * 8192 + 1948);
    }
}
