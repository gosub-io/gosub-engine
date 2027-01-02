//! The engine's message vocabulary: commands flowing in ([`TabCommand`], [`EngineCommand`])
//! and events flowing out ([`EngineEvent`]), plus the input types they carry.
//!
//! Variants the engine declares but does not yet emit or handle sit behind the non-default
//! `unstable-api` feature; see the crate docs. The event enums are `#[non_exhaustive]` for
//! that reason: the variant set an embedder sees depends on features, so matches need a `_` arm.

#[cfg(feature = "unstable-api")]
use crate::cookies::Cookie;
use crate::engine::errors::LoadError;
use crate::engine::types::{NavigationId, RequestId};
use crate::net::detail::{
    AuthChallenge, AuthTarget, CacheOutcome, ConnectionPeer, HttpVersion, RequestChange, UpgradeReason,
};
use crate::net::req_ref_tracker::RequestReference;
#[cfg(feature = "unstable-api")]
use crate::net::types::Priority;
use crate::net::types::{FetchHandle, FetchRequest, FetchResult, Initiator, ResourceKind};
use crate::storage::event::StorageScope;
use crate::tab::history::{History, HistoryEntryId, HistorySnapshot};
use crate::tab::TabId;
use crate::zone::ZoneId;
use crate::EngineError;
use bitflags::bitflags;
#[cfg(feature = "unstable-api")]
use gosub_render_pipeline::render::Viewport;
use serde::{Deserialize, Serialize};
use std::fmt::{Debug, Display, Formatter};
use std::time::Duration;
use tokio::sync::oneshot;
use url::Url;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

/// The mouse cursor the page wants shown at the pointer's position. The engine reports it
/// (see [`EngineEvent::CursorChanged`]); the shell maps it to the native cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CursorShape {
    /// The platform's ordinary arrow.
    #[default]
    Default,
    /// Hand: over a link (or anything else the page marks clickable).
    Pointer,
    /// I-beam: over selectable text or an editable field.
    Text,
    /// Diagonal resize arrows: over a textarea's resize grip.
    Resize,
}

/// Correlates a [`TabCommand::QueryHitTest`] with its [`EngineEvent::HitTestResult`]. Chosen
/// by the embedder; the engine echoes it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HitTestToken(pub u64);

/// Correlates a [`TabCommand::FetchSource`] with its [`EngineEvent::SourceFetched`]. Chosen by
/// the embedder; the engine echoes it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceToken(pub u64);

/// What a [`TabCommand::FetchSource`] got back: the status and the decoded body of the final
/// response, whatever the status.
#[derive(Debug, Clone)]
pub struct SourceBody {
    pub status: u16,
    pub body: bytes::Bytes,
}

/// Identifies one download across its progress/finished/failed events. Minted by the
/// embedder when it starts the download (like [`HitTestToken`]); the engine echoes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DownloadId(pub u64);

/// Identifies one pending download offer. Minted by the engine when it emits
/// [`EngineEvent::DownloadRequested`]; the shell passes it back to accept
/// ([`TabCommand::StartDownload`]) or override ([`TabCommand::RenderDownload`]) that offer.
/// Unique per tab, so two offers for the same URL never collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DownloadOfferId(pub u64);

/// A download offer the tab is still holding the body for. Read via
/// [`TabHandle::pending_downloads`](crate::tab::TabHandle::pending_downloads), which is the
/// recovery path when a [`DownloadRequested`](EngineEvent::DownloadRequested) was lost to a
/// lagging receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDownload {
    pub offer: DownloadOfferId,
    pub url: Url,
    /// From `Content-Disposition` when present, else the URL's last path segment.
    pub suggested_filename: String,
    pub content_type: Option<String>,
    pub total_bytes: Option<u64>,
}

/// What is under a point of the page - the input for a shell's native context menu.
/// Fields are independent: a linked image yields both `link_url` and `image_url`. URLs are
/// absolute (resolved against the document URL). Selection and editable-field details grow
/// here as the engine gains focus/selection state (M1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HitTestResponse {
    /// Nearest enclosing `<a href>`, when the page could navigate there itself: the
    /// web, or another file from a `file:` page. A link the page may not follow is
    /// `None`, so a menu built from this cannot open or save it.
    pub link_url: Option<String>,
    /// `<img src>` at the point (or enclosing the point), under the same rule as
    /// `link_url`.
    pub image_url: Option<String>,
    /// Content of the text node at the point, trimmed (`None` when the point is not on text).
    pub text: Option<String>,
    /// The point is inside a text-editable control (input, textarea, contenteditable).
    pub is_editable: bool,
    /// The current text selection, when the point lies within it. Always `None` until text
    /// selection lands in the engine.
    pub selection: Option<String>,
}

impl Display for MouseButton {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            MouseButton::Left => write!(f, "Left"),
            MouseButton::Middle => write!(f, "Middle"),
            MouseButton::Right => write!(f, "Right"),
        }
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Modifiers: u8 {
        const SHIFT   = 0b0001;
        const CONTROL = 0b0010;
        const ALT     = 0b0100;
        const META    = 0b1000;
    }
}

impl Display for Modifiers {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut parts = Vec::new();

        if self.contains(Modifiers::SHIFT) {
            parts.push("Shift");
        }
        if self.contains(Modifiers::CONTROL) {
            parts.push("Control");
        }
        if self.contains(Modifiers::ALT) {
            parts.push("Alt");
        }
        if self.contains(Modifiers::META) {
            parts.push("Meta");
        }

        if parts.is_empty() {
            write!(f, "None")
        } else {
            write!(f, "{}", parts.join("+"))
        }
    }
}

// Commands sent to the IO / network layer. Engine-internal plumbing: embedders never
// construct one, and the types it carries are the network layer's, not the API's.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum IoCommand {
    Fetch {
        zone_id: ZoneId,
        tab_id: Option<TabId>,
        req: FetchRequest,
        handle: FetchHandle,
        reply_tx: oneshot::Sender<FetchResult>,
    },
    /// A network navigation is starting, by `initiator`'s link or form, or the
    /// user's own when `None`. Sent before its request, through the same queue,
    /// so its hops are judged against who started it (see
    /// `TabIdentity::cookie_context`). `reach` is set for one that starts a failed
    /// navigation again: how far that one might reach.
    StartNavigation {
        tab_id: TabId,
        nav_id: crate::engine::types::NavigationId,
        initiator: Option<url::Url>,
        reach: Option<crate::net::ssrf::AddressSpace>,
    },
    /// The tab now shows `url`: requests it makes from here on belong to that
    /// document. Sent through the same queue as the tab's fetches, so a request
    /// queued before a navigation keeps the old document's cookie context and one
    /// queued after it gets the new one - the registry is only ever read in that
    /// order (see `net::tab_identity`).
    SetTopLevel { tab_id: TabId, url: url::Url },
    /// The tab now shows the document navigation `nav_id` produced: the loads
    /// it makes for that document are judged by where that navigation's
    /// response came from (see `TabIdentity::document_space`). Sent before the
    /// document is handed to a renderer, so its first load is already judged so.
    CommitDocument {
        tab_id: TabId,
        nav_id: crate::engine::types::NavigationId,
    },
    /// The tab's requests from here on skip the HTTP cache, or use it again (see
    /// [`TabCommand::SetCacheDisabled`]). Through the same queue as its fetches, so a request
    /// sent after the command is held to it.
    SetCacheDisabled { tab_id: TabId, disabled: bool },
    /// A zone was created: how its lookups are cached. Sent before any of its fetches, through
    /// the same queue.
    RegisterZone {
        zone_id: ZoneId,
        dns_cache: crate::zone::DnsCache,
    },
    /// Ask IO to shut down a specific zone; replies when fully stopped.
    ShutdownZone {
        zone_id: ZoneId,
        reply_tx: oneshot::Sender<()>,
    },
    /// Run the escape audit in the network process, when there is one.
    #[cfg(feature = "process-isolation")]
    AuditNet {
        reply_tx: oneshot::Sender<Option<gosub_sandbox::audit::AuditReport>>,
    },
    /// The network process's pid, when there is one (tools and tests).
    #[cfg(feature = "process-isolation")]
    NetPid { reply_tx: oneshot::Sender<Option<u32>> },
    /// A `dns.*` setting changed: read the DNS configuration again before the next request.
    DnsSettingsChanged,
    /// A system file the DNS configuration read changed: read it again shortly after, as a
    /// file is often written in more than one go.
    DnsFilesChanged,
    /// Drop the resolver's cached answers, here and in the network process; replies when done.
    ClearDnsCache { reply_tx: oneshot::Sender<()> },
    /// The embedder started or stopped answering the DNS fallback question: read the DNS
    /// configuration again; replies when it is in use, here and in the network process.
    DnsPromptChanged { reply_tx: oneshot::Sender<()> },
}

/// Which picker an input opens; the `type` attribute, for the six types the engine does not
/// edit as text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PickerKind {
    Color,
    Date,
    Time,
    DateTimeLocal,
    Month,
    Week,
}

impl PickerKind {
    /// From the `type` attribute (any case). `None` for the types that edit as text.
    pub fn from_input_type(ty: &str) -> Option<Self> {
        [
            ("color", Self::Color),
            ("date", Self::Date),
            ("time", Self::Time),
            ("datetime-local", Self::DateTimeLocal),
            ("month", Self::Month),
            ("week", Self::Week),
        ]
        .into_iter()
        .find(|(name, _)| ty.eq_ignore_ascii_case(name))
        .map(|(_, kind)| kind)
    }
}

/// Commands that can be sent to a specific tab
#[derive(Clone, Debug, PartialEq)]
pub enum TabCommand {
    // ****************************************
    // ** Navigation / lifecycle
    /// Navigate to specific URL
    Navigate {
        url: String,
    },
    /// Load caller-supplied HTML directly into the tab, bypassing the network.
    /// `base_url` becomes the document URL and is used to resolve relative subresources.
    /// HTML at the URL of the failed navigation the tab shows (the `url` of its
    /// `NavigationEvent::Failed`) is taken as the shell's error page: the tab's security state
    /// stays that failure's, and no `SecurityChanged` is sent for it.
    LoadHtml {
        html: String,
        base_url: String,
        /// For the shell's error page: the `nav_id` of the [`NavigationEvent::Failed`] it is
        /// for. The page is not shown if that navigation was started again since, as it is
        /// when the user allows the DNS fallback. `None` for any other HTML, which is always
        /// shown: an error page sent without the id cancels the load that was started again.
        failed_nav_id: Option<NavigationId>,
    },
    /// Reload current URL (with or without cache)
    Reload {
        ignore_cache: bool,
    },
    /// The developer tools' "Disable cache": while set, every request the tab makes skips the
    /// HTTP cache, as [`Self::Reload`] with `ignore_cache` does for the page alone. Nothing is
    /// read from the cache and nothing is revalidated; responses are still stored, as in other
    /// browsers. Holds across navigations until cleared or the tab closes. Off for a new tab.
    SetCacheDisabled {
        disabled: bool,
    },
    /// The developer tools' media emulation: what the tab's `@media` queries, `light-dark()`
    /// and engine-drawn controls answer to, field by field instead of the user's settings. It
    /// replaces the overrides sent before; `MediaOverrides::default()` clears them. The page
    /// is styled again at once, in process or in its renderer process. Holds across
    /// navigations until cleared or the tab closes. None for a new tab.
    SetMediaOverrides {
        overrides: crate::tab::MediaOverrides,
    },
    /// Cancel the current navigation
    CancelNavigation,
    /// Session history: go to the previous entry (nearest navigable ancestor). No-op at the root.
    GoBack,
    /// Session history: go to a forward entry - `entry` must be one of the current entry's
    /// forward children (see [`NavigationEvent::HistoryChanged`]); `None` takes the preferred
    /// (most recently visited) one. No-op when there is no forward entry.
    GoForward {
        entry: Option<HistoryEntryId>,
    },
    /// Session history: jump to any entry in the tab's history tree.
    GoToHistoryEntry {
        entry: HistoryEntryId,
    },
    /// Replace the tab's session history with `history` (one a shell saved from
    /// [`TabHandle::history`](crate::tab::TabHandle::history)) and load its current entry at
    /// the scroll offset it was left at. The answer to a POST cannot be loaded again, its body
    /// being gone: such entries stay in the tree but back and forward pass them by, and a
    /// history whose current entry is one opens on the nearest page before it, or on nothing
    /// when there is none.
    RestoreHistory {
        history: History,
    },
    /// Save a download to `target_path`. Progress arrives as `Download*` events carrying
    /// the same `id`.
    ///
    /// With `offer` set, this accepts an [`EngineEvent::DownloadRequested`]: the body captured
    /// during the navigation is placed, and `url` is never requested again - a second request
    /// would be wrong when the navigation was a POST or the URL is single-use. Such a
    /// download reports [`DownloadProgress`](EngineEvent::DownloadProgress) while its body
    /// is still arriving, and finishes once it is placed. An `offer` that is no longer
    /// pending fails with [`DownloadFailed`](EngineEvent::DownloadFailed) rather than
    /// silently fetching.
    ///
    /// With `offer: None` (save-link-as), `url` is fetched through the zone's fetcher,
    /// cookies and UA applying, and does report progress.
    StartDownload {
        id: DownloadId,
        url: String,
        target_path: std::path::PathBuf,
        offer: Option<DownloadOfferId>,
    },
    /// Load a pending [`EngineEvent::DownloadRequested`] offer as the page instead of saving
    /// it - the override for a response the engine misclassified (an HTML page served as
    /// `application/octet-stream`, or with `Content-Disposition: attachment`). The spooled
    /// body is parsed as HTML with the offer's URL as the document URL, bounded by
    /// `net.document.max_bytes`. An offer that is no longer pending fails the navigation
    /// with [`LoadError::Content`].
    RenderDownload {
        offer: DownloadOfferId,
    },
    /// Stop download `id`, started with [`TabCommand::StartDownload`]: its transfer stops,
    /// what was written of it is removed, and it ends with
    /// [`DownloadCancelled`](EngineEvent::DownloadCancelled). A download that has already
    /// ended, or is being moved into place, is left to finish.
    CancelDownload {
        id: DownloadId,
    },
    /// Ask what is at viewport point `(x, y)` (CSS px), e.g. on right-click, to build a native
    /// context menu. Answered with [`EngineEvent::HitTestResult`] carrying the same `token`.
    QueryHitTest {
        x: f32,
        y: f32,
        token: HitTestToken,
    },
    /// Fetch `url` for the embedder to show as source (`view-source:`), with the zone's cookies
    /// and cache. An http(s), `file:` or `data:` URL is fetched as the user's own navigation to
    /// it would be, but nothing is committed: the tab keeps its page, history and title. Any
    /// other scheme is refused.
    /// Answered with [`EngineEvent::SourceFetched`] carrying the same `token`, which needs to be
    /// unique per tab only.
    FetchSource {
        url: String,
        token: SourceToken,
        /// `None` for a first look, which a fresh cached copy may answer. `Some(ignore_cache)`
        /// for a reload, as [`TabCommand::Reload`]: revalidated with the server, or with
        /// `ignore_cache` fetched again without validators.
        reload: Option<bool>,
    },
    /// Test-only: panic the tab worker, to exercise crash containment. Not compiled into
    /// release builds.
    #[cfg(test)]
    CrashForTest,
    /// Test-only: panic a call into the document, where the document is, naming the thread.
    #[cfg(test)]
    CrashDocumentForTest,
    /// Test-only: end the document's thread outside a call into the document, as a script that
    /// panics there does.
    #[cfg(test)]
    EndDocumentThreadForTest,
    /// Test-only: note the thread the document half runs on under `document`, and the tab's
    /// script thread under `script` (`script::test_gate::thread_of`).
    #[cfg(test)]
    NoteThreadsForTest {
        document: &'static str,
        script: &'static str,
    },
    /// Test-only: hold the document's thread at this gate (`script::test_gate`) until the test
    /// opens it; with a call whose answer the tab waits for when the document half is there.
    #[cfg(test)]
    HoldDocumentThreadForTest(&'static str),
    CloseTab,

    // ****************************************
    // ** Rendering control
    /// Resume sending draw events to the tab's event channel, capped at `fps`.
    ResumeDrawing {
        fps: u16,
    },
    SuspendDrawing,
    SetViewport {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    /// Device pixels per screen CSS px the tab is shown at: the display scale times the page zoom
    /// (at 150% on a 1x screen, 1.5). The tab rasterizes its tiles at this scale, so the
    /// embedder draws them pixel for pixel, and the page sees it as its device pixel ratio
    /// unless [`TabCommand::SetDevicePixelRatio`] says otherwise. A page laid out wider than the
    /// screen ([`EngineEvent::PageScaleChanged`]) is drawn at this times the scale that fits it.
    /// What tiles are drawn at is held to 0.25..4; past that the embedder scales them. A tab
    /// that composites GPU tiles makes its frame the screen's size at this scale. Until it is
    /// set, the device pixel ratio stands in for it.
    SetDisplayScale {
        scale: f32,
    },
    /// The developer tools' device pixel ratio emulation: the ratio the page sees instead of
    /// the tab's scale ([`TabCommand::SetDisplayScale`]), in `resolution` media queries,
    /// `srcset` and `<picture>` source choice and the `hairline` border width. Only what the
    /// page sees: tiles are still drawn at the tab's scale. `None` goes back to the tab's
    /// scale; so does a ratio that is not finite or not
    /// above 0. The page is styled again at once, in process or in its renderer process. Holds
    /// across navigations until cleared or the tab closes. None for a new tab.
    SetDevicePixelRatio {
        dpr: Option<f32>,
    },
    /// Zoom the page by `factor` about the screen point (`focus_x`, `focus_y`), screen CSS px:
    /// one step of a pinch, the factor being how much the fingers' distance changed since the
    /// last one. The page point under the focus stays under it. Clamped to the zoom range the
    /// page allows; ignored where it allows none (`user-scalable=no`), without mobile viewport
    /// handling, and on backends that do not composite GPU tiles. Answered with
    /// [`EngineEvent::VisualViewportChanged`].
    PinchZoom {
        focus_x: f32,
        focus_y: f32,
        factor: f32,
    },
    /// Set the tab's scroll offset to an absolute position in CSS px, clamped to the page.
    /// Use this when the shell owns the scroll position (smooth scrolling, a scrollbar drag,
    /// a restored session) and needs to tell the engine where it is - as opposed to
    /// [`Self::MouseScroll`], which hands the engine a delta and lets it animate. Applying it
    /// cancels any scroll animation in flight. See the scroll-ownership section in the crate
    /// docs.
    SetScroll {
        x: i32,
        y: i32,
    },

    // ****************************************
    // ** Tab properties
    SetTitle {
        title: String,
    },

    // ****************************************
    // ** User input
    MouseMove {
        x: f32,
        y: f32,
    },
    MouseDown {
        x: f32,
        y: f32,
        button: MouseButton,
    },
    MouseUp {
        x: f32,
        y: f32,
        button: MouseButton,
    },
    /// A wheel/trackpad delta in CSS px. The engine owns the resulting position and may
    /// animate toward it (see the zone's scroll behaviour); use [`Self::SetScroll`] to
    /// assert an absolute offset instead.
    MouseScroll {
        delta_x: f32,
        delta_y: f32,
        /// The deltas come from a device that already reports smooth, pixel-exact motion (a
        /// trackpad, a precision mouse). They are applied at once: easing them as well would
        /// leave the page trailing the fingers. Wheel notches send `false` and are animated.
        precise: bool,
    },
    KeyDown {
        key: String,
        code: String,
        modifiers: Modifiers,
    },
    KeyUp {
        key: String,
        code: String,
        modifiers: Modifiers,
    },
    /// Committed text for the focused control: IME output, or the clipboard contents in answer
    /// to [`EngineEvent::PasteRequested`]. This is the only text-input path - there is no
    /// per-character command.
    TextInput {
        text: String,
    },
    /// The shell's picker moved: apply `value` to the input that asked for it (see
    /// [`EngineEvent::PickerRequested`]). The value is sanitised the way the HTML spec
    /// sanitises the control's value: a colour in any CSS notation (`#663399`,
    /// `rebeccapurple`, `rgb(102 51 153)`) lands as `#rrggbb` and an unparsable one as
    /// `#000000`; a date, time, `datetime-local`, month or week must be a valid string of
    /// that kind (`2026-09-15`, `10:35`, `2026-09-15T10:35`, `2026-09`, `2026-W38`) and
    /// anything else clears the control. Sent on every change while the picker is open, so
    /// the control previews live; a cancel is a `PickerChanged` back to the original value.
    PickerChanged {
        value: String,
    },
    /// The shell's picker closed. Later `PickerChanged`s are dropped until the next request.
    PickerClosed,

    // ****************************************
    // ** Session / zone state
    #[cfg(feature = "unstable-api")]
    /// Not yet handled (logged and dropped); behind `unstable-api`.
    SetCookie {
        cookie: Cookie,
    },
    #[cfg(feature = "unstable-api")]
    /// Not yet handled (logged and dropped); behind `unstable-api`.
    ClearCookies,
    #[cfg(feature = "unstable-api")]
    /// @TODO: local / session??
    /// Not yet handled (logged and dropped); behind `unstable-api`.
    SetStorageItem {
        key: String,
        value: String,
    },
    #[cfg(feature = "unstable-api")]
    /// Not yet handled (logged and dropped); behind `unstable-api`.
    RemoveStorageItem {
        key: String,
    },
    #[cfg(feature = "unstable-api")]
    /// Not yet handled (logged and dropped); behind `unstable-api`.
    ClearStorage,

    // ****************************************
    // ** Media / scripting
    /// Run JavaScript in the tab's page. Answered with [`EngineEvent::ScriptResult`] or
    /// [`EngineEvent::JavaScriptError`]. Scripts of a tab run one after the other, in the
    /// global scope of its current document.
    ///
    /// Fails with a `JavaScriptError` when the build has no `js` feature or JavaScript is
    /// disabled. A page in a renderer process runs it there.
    ExecuteScript {
        source: String,
    },
    #[cfg(feature = "unstable-api")]
    /// Not yet handled (logged and dropped); behind `unstable-api`.
    PlayMedia {
        element_id: u64,
    },
    #[cfg(feature = "unstable-api")]
    /// Not yet handled (logged and dropped); behind `unstable-api`.
    PauseMedia {
        element_id: u64,
    },

    // ****************************************
    // ** Debug / devtools
    #[cfg(feature = "unstable-api")]
    /// Not yet handled (logged and dropped); behind `unstable-api`.
    DumpDomTree,
}

/// Engine-internal: the run loop's inbox. Embedders use [`GosubEngine::shutdown`](crate::GosubEngine::shutdown).
#[derive(Debug)]
pub(crate) enum EngineCommand {
    Shutdown {
        reply: oneshot::Sender<anyhow::Result<(), EngineError>>,
    },
}

/// Navigation events. These are the "top" events that will trigger load and resource events. All
/// events triggered in this navigation will have the same navigation id.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum NavigationEvent {
    Started {
        nav_id: NavigationId,
        url: Url,
    },
    /// A new document will replace the current one.
    ///
    /// Declared but never emitted: the engine has no separate commit point yet - a load
    /// goes straight from `Started` to `Finished`.
    /// Behind `unstable-api`.
    #[cfg(feature = "unstable-api")]
    Committed {
        nav_id: NavigationId,
        url: Url,
    },
    Finished {
        nav_id: NavigationId,
        url: Url,
    },
    Failed {
        nav_id: Option<NavigationId>,
        url: Url,
        error: LoadError,
    },
    /// Load progress of the main document, throttled.
    Progress {
        nav_id: NavigationId,
        received_bytes: u64,
        expected_length: Option<u64>,
        elapsed: Duration,
    },
    /// The URL string could not be parsed (as opposed to [`Self::Failed`], where the fetch failed)
    FailedUrl {
        nav_id: Option<NavigationId>,
        url: String,
        error: LoadError,
    },
    Cancelled {
        nav_id: NavigationId,
        url: Url,
        reason: CancelReason,
    },
    /// What the engine could not use from the page: its HTML parse errors and the CSS its own
    /// stylesheets said that was dropped. Sent once per navigation, after a rendered frame, when
    /// styles have been computed and the report is ready: usually right after the first frame,
    /// but a renderer process's report can arrive a frame or more later. See [`PageDiagnostics`](crate::engine::diagnostics::PageDiagnostics).
    Diagnostics {
        nav_id: NavigationId,
        diagnostics: crate::engine::diagnostics::PageDiagnostics,
    },
    /// The tab's session history changed (entry added, back/forward moved, title learned).
    /// Carries the full snapshot so shells can update back/forward buttons and menus without
    /// querying. Emitted after the corresponding `Finished`.
    HistoryChanged {
        history: HistorySnapshot,
    },
}

/// One [`ResourceEvent`], tagged with the tab it belongs to.
///
/// Delivered on its own opt-in stream, not the main event bus - see
/// [`subscribe_resource_events`](crate::GosubEngine::subscribe_resource_events).
#[derive(Debug, Clone)]
pub struct ResourceUpdate {
    /// The tab whose load produced this event.
    pub tab_id: TabId,
    /// What happened.
    pub event: ResourceEvent,
}

/// A line a script in a tab's page wrote to its console.
///
/// Delivered on its own stream, not the main event bus - see
/// [`subscribe_console_events`](crate::GosubEngine::subscribe_console_events).
#[derive(Debug, Clone)]
pub struct ConsoleMessage {
    /// The tab whose page wrote the line.
    pub tab_id: TabId,
    /// Which `console` method wrote it.
    pub level: gosub_interface::script::ConsoleLevel,
    /// The arguments, stringified and joined with spaces.
    pub text: String,
    /// The URL of the script that wrote the line: the document's for an inline script and for
    /// [`TabCommand::ExecuteScript`].
    pub origin: String,
}

/// Events triggered by load resources for a main document. Note that resources can trigger other
/// resources. @TODO: how do we see this?
///
/// Every variant carries the `request_id` of the load (@TODO: what if it contains multiple
/// redirects?) and its `reference` - what the resource belongs to (navigation id, document id,
/// background task id etc.).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ResourceEvent {
    /// Declared but never emitted: requests currently go straight to `Started`.
    /// Behind `unstable-api`.
    #[cfg(feature = "unstable-api")]
    Queued {
        request_id: RequestId,
        reference: RequestReference,
        url: String,
        kind: ResourceKind,
        initiator: Initiator,
        priority: Priority,
    },
    Started {
        request_id: RequestId,
        reference: RequestReference,
        url: String,
        kind: ResourceKind,
        initiator: Initiator,
    },
    /// The request shares a fetch another request for the same resource already started, and
    /// sends nothing of its own. Comes right after its `Started`. Of the fetch it gets
    /// `Progress`, `SecurityUpgraded`, the end, and a refusal or TLS failure as its `Failed`;
    /// everything else the fetch reports (`RequestSent`, `Headers`, `Cache`, connection
    /// timings, redirects) goes to the request that started it.
    Joined {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// The request that started the fetch, whose row has its `RequestSent` and `Headers`.
        /// It may be another tab's: identical requests from tabs can share a fetch. `None`
        /// when that is no engine request still in flight: one that has already ended
        /// (cancelled while the fetch went on), or a background revalidation, which only ever
        /// joins another one.
        leader: Option<RequestId>,
    },
    /// Resource responded by a redirection to another resource (will trigger a new "Started")
    Redirected {
        request_id: RequestId,
        reference: RequestReference,
        from: String,
        to: String,
        /// Status code for redirection (3xx)
        status: u16,
    },
    Progress {
        request_id: RequestId,
        reference: RequestReference,
        received_bytes: u64,
        /// Expected length (based on content-length for instance)
        expected_length: Option<u64>,
        /// Time since start of the resource fetch
        elapsed: Duration,
    },
    Finished {
        request_id: RequestId,
        reference: RequestReference,
        url: Url,
        received_bytes: u64,
        /// Time spend from connection open to complete fetch of the resource
        elapsed: Option<Duration>,
    },
    Failed {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// URL that failed
        url: String,
        /// Why it failed, classified; `Display` gives the message to show
        error: LoadError,
    },
    Cancelled {
        request_id: RequestId,
        reference: RequestReference,
        url: String,
        reason: CancelReason,
    },
    /// The request line and headers this hop actually sent. One per hop, so a redirect
    /// chain reports each leg.
    RequestSent {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// Target of this hop
        url: String,
        /// HTTP method
        method: String,
        /// Headers the net stack set, as name/value pairs
        headers: Vec<(String, String)>,
    },
    /// How long name resolution took for this request's connection.
    ///
    /// Only for a request that opened a connection: one served by a pooled connection
    /// resolves nothing and reports nothing, which is itself worth seeing.
    DnsResolved {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// Host that was looked up
        host: String,
        /// How long resolution took, in microseconds
        elapsed_us: u64,
    },
    /// How long establishing the connection took, resolution included.
    ///
    /// The span *encloses* [`ResourceEvent::DnsResolved`] rather than following it, because
    /// resolution happens inside the connector this times.
    Connected {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// How long the connection took to establish, in microseconds
        elapsed_us: u64,
    },
    /// The first bytes of the response body, capped at the net stack's peek window.
    ///
    /// Only emitted while body capture is switched on -- see
    /// [`crate::net::emitter::set_capture_body_previews`]. Off by default, because copying a
    /// few kilobytes per request is wasted on every page nobody is inspecting.
    BodyPreview {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// URL the body belongs to
        url: String,
        /// The bytes, exactly as received: not decoded, not necessarily UTF-8
        body: Vec<u8>,
        /// Whether the body continued past the preview
        truncated: bool,
    },
    Headers {
        request_id: RequestId,
        reference: RequestReference,
        url: String,
        status: u16,
        content_length: Option<u64>,
        content_type: Option<String>,
        headers: Vec<(String, String)>,
    },
    /// The HTTP connection a response came over: right after each `Headers` of an `http(s)`
    /// response, so a redirect chain reports each leg. None for a cache hit, for `file:`,
    /// `data:` and the schemes the engine fetches itself (gopher, finger, gemini), nor on
    /// `wasm32`.
    ///
    /// Whether the connection was new or reused is not a field: a new one normally reports
    /// `Connected` before this response's `Headers`, but a CORS preflight's connection is
    /// reported there too, and a connect that finished can still lose the request to a pooled
    /// connection that became free.
    ResponseConnection {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// URL the response came from
        url: String,
        /// HTTP version the response was read with
        version: HttpVersion,
        /// The host, the proxy, or unknown
        peer: ConnectionPeer,
    },
    /// What the HTTP cache did with a hop. A [`CacheOutcome::Hit`] means no request went out:
    /// no `RequestSent` or `Headers` follow it for that hop.
    Cache {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// The hop's URL
        url: String,
        /// What the cache did
        outcome: CacheOutcome,
    },
    /// A hop was answered with `401` or `407`. Once per challenged response, whether or not
    /// credentials were found to answer it.
    AuthRequired {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// The challenged hop
        url: String,
        /// The origin server or a proxy
        target: AuthTarget,
        /// The challenges offered; empty when the header was missing or could not be read
        challenges: Vec<AuthChallenge>,
        /// Whether the hop is re-sent with credentials. `false` means the `401`/`407` is the
        /// response.
        retried: bool,
    },
    /// A hop was rewritten from `http` to `https` before it was sent.
    SecurityUpgraded {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// The URL as asked for
        from: String,
        /// The URL that is sent
        to: String,
        /// Why
        reason: UpgradeReason,
    },
    /// A policy changed a hop instead of refusing it. One event per change, before the hop's
    /// `RequestSent`.
    RequestModified {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// The hop's URL
        url: String,
        /// What changed
        change: RequestChange,
    },
    /// The attempt that just failed will be made again after `delay`. A new `Started` follows.
    Retrying {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// The URL being retried
        url: String,
        /// Which retry this is, from 1
        attempt: u32,
        /// How long until it is sent
        delay: Duration,
        /// Why the previous attempt failed
        reason: String,
    },
    /// A CORS preflight `OPTIONS` is being sent for this hop. Not sent when a cached grant
    /// covers the hop.
    CorsPreflight {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// The hop's URL
        url: String,
    },
    /// The preflight's response arrived, whether or not it then allowed the request; a refusal
    /// follows as `Failed` with a CORS reason. Nothing is sent when the preflight itself failed.
    CorsPreflightDone {
        /// Request this belongs to
        request_id: RequestId,
        /// What initiated it
        reference: RequestReference,
        /// The hop's URL
        url: String,
        /// How long the preflight took
        elapsed: Duration,
    },
}

/// Reasons for cancelling a load request
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum CancelReason {
    /// user navigated away
    NewNavigation,
    TabClosed,
    /// user/UA cancelled
    ExplicitCancel,
    Timeout,
    Custom(String),
}

impl Display for CancelReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            CancelReason::NewNavigation => write!(f, "Cancelling Navigation"),
            CancelReason::TabClosed => write!(f, "Cancelling tab closed"),
            CancelReason::ExplicitCancel => write!(f, "Cancelling explicit cancel"),
            CancelReason::Timeout => write!(f, "Cancelling timeout"),
            CancelReason::Custom(msg) => write!(f, "{}", msg),
        }
    }
}

/// Engine events
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum EngineEvent {
    // ****************************************
    // ** Engine lifecycle
    EngineStarted,
    #[cfg(feature = "unstable-api")]
    /// Not yet emitted; behind `unstable-api`.
    BackendChanged {
        old: String,
        new: String,
    },
    #[cfg(feature = "unstable-api")]
    /// Not yet emitted; behind `unstable-api`.
    Warning {
        message: String,
    },
    #[cfg(feature = "unstable-api")]
    /// Not yet emitted; behind `unstable-api`.
    EngineShutdown {
        reason: String,
    },

    // ****************************************
    // ** Zone lifecycle
    ZoneCreated {
        zone_id: ZoneId,
    },
    ZoneClosed {
        zone_id: ZoneId,
    },

    // ****************************************
    // ** Rendering
    /// A new frame for this tab has been handed to the compositor sink. This is the
    /// wakeup, not the frame: the pixels went to
    /// [`CompositorSink::submit_frame`](gosub_render_pipeline::render::backend::CompositorSink::submit_frame),
    /// and the shell should ask its sink for the tab's current frame and present it.
    Redraw {
        tab_id: TabId,
    },
    #[cfg(feature = "unstable-api")]
    /// Frame has been completed (@TODO: do we need this?)
    /// Not yet emitted; behind `unstable-api`.
    FrameComplete {
        tab_id: TabId,
        frame_id: u64,
    },

    // ****************************************
    // ** Tab state
    /// Hovered link URL changed (None = no link under cursor)
    HoverUrl {
        tab_id: TabId,
        url: Option<String>,
    },
    /// The cursor shape for what is under the pointer changed (emitted on change only, after
    /// pointer moves, presses and releases; resets to `Default` on navigation).
    CursorChanged {
        tab_id: TabId,
        cursor: CursorShape,
    },
    /// Keyboard focus moved to another element (or cleared). `editable` says whether the
    /// newly focused element accepts text input - the shell's cue for IME/OSK behaviour.
    FocusChanged {
        tab_id: TabId,
        /// `true` while an element is focused; `false` after a blur.
        focused: bool,
        editable: bool,
    },
    /// Answer to [`TabCommand::QueryHitTest`].
    HitTestResult {
        tab_id: TabId,
        token: HitTestToken,
        hit: HitTestResponse,
    },
    /// Answer to [`TabCommand::FetchSource`]. `Err` when nothing came back: an invalid URL, a
    /// refused or failed request, or an http(s) body over `net.document.max_bytes`.
    SourceFetched {
        tab_id: TabId,
        token: SourceToken,
        result: Result<SourceBody, String>,
    },
    /// A navigation turned out to be a download (binary content or an attachment). The
    /// navigation itself was cancelled (the page stays); the shell decides what to do and
    /// answers with [`TabCommand::StartDownload`] or [`TabCommand::RenderDownload`] carrying
    /// `offer` - or ignores it.
    ///
    /// Sent at the response headers: the body is still arriving, and is being spooled to a
    /// temp file behind the offer, so accepting is a local move rather than a second request.
    /// An accepted offer reports [`DownloadProgress`](Self::DownloadProgress) while the rest
    /// arrives, then [`DownloadFinished`](Self::DownloadFinished) once it is in place, or
    /// [`DownloadFailed`](Self::DownloadFailed) if the body could not be had. Ignoring the
    /// event does not release the file: the tab keeps an offer, and keeps writing its body,
    /// until it is accepted or rendered, evicted by newer offers (eight are kept per tab,
    /// oldest out first), or the tab closes; `net.download.max_spool_bytes` bounds what it
    /// writes. This event travels the bounded control bus; a receiver that lagged can list
    /// what is still pending with
    /// [`TabHandle::pending_downloads`](crate::tab::TabHandle::pending_downloads).
    DownloadRequested {
        tab_id: TabId,
        offer: DownloadOfferId,
        url: Url,
        /// From `Content-Disposition` when present, else the URL's last path segment.
        suggested_filename: String,
        content_type: Option<String>,
        total_bytes: Option<u64>,
    },
    /// Bytes are on disk for a [`TabCommand::StartDownload`]: a download the engine fetches
    /// (save-link-as), or an accepted offer, which reports what of its body is written at
    /// least once before [`DownloadFinished`](Self::DownloadFinished).
    DownloadProgress {
        tab_id: TabId,
        id: DownloadId,
        received_bytes: u64,
        total_bytes: Option<u64>,
    },
    /// The download completed and the file is fully written.
    DownloadFinished {
        tab_id: TabId,
        id: DownloadId,
        path: std::path::PathBuf,
        received_bytes: u64,
    },
    /// The download failed; a partial file may remain at the target path.
    DownloadFailed {
        tab_id: TabId,
        id: DownloadId,
        error: String,
    },
    /// The download stopped at [`TabCommand::CancelDownload`]; nothing of it is left on disk.
    DownloadCancelled {
        tab_id: TabId,
        id: DownloadId,
    },
    /// The page copied/cut `text` (Ctrl+C / Ctrl+X in a text control): put it on the clipboard.
    ClipboardWrite {
        tab_id: TabId,
        text: String,
    },
    /// The page wants to paste (Ctrl+V): read the clipboard and send it as
    /// [`TabCommand::TextInput`].
    PasteRequested {
        tab_id: TabId,
    },
    /// The user activated an input that opens a picker - `type=color`, `date`, `time`,
    /// `datetime-local`, `month` or `week` - by clicking it, or with Enter/Space while it is
    /// focused. The engine draws no picker of its own: the shell opens the platform's over
    /// the control's border box (`x`, `y`, `width`, `height`, in viewport CSS px - the same
    /// space mouse coordinates arrive in) and answers with [`TabCommand::PickerChanged`] as
    /// the choice moves and [`TabCommand::PickerClosed`] when it is done. `value` is the
    /// input's current value, sanitised (`#rrggbb`, or the ISO form of the date kinds, or
    /// empty); `min`, `max` and `step` are the attributes as written, for the shell to grey
    /// out what the control would refuse.
    PickerRequested {
        tab_id: TabId,
        kind: PickerKind,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        value: String,
        min: Option<String>,
        max: Option<String>,
        step: Option<String>,
    },
    /// A form submit was stopped because a control fails its constraints (`required`,
    /// `pattern`, `min`, ...). The control has the focus; the shell shows `message` in a
    /// bubble at the part of its border box that is on screen (`x`, `y`, `width`, `height`,
    /// layout-viewport CSS px, as for [`EngineEvent::PickerRequested`]), not the whole box.
    /// Nothing is navigated.
    ///
    /// Not sent for every stopped submit: when no invalid control is rendered and visible
    /// (`display: none`, `visibility: hidden`), the submit stops all the same, with no event
    /// and no focus change (Chrome logs it to the console).
    FormInvalid {
        tab_id: TabId,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        message: String,
    },
    /// The document's title was learned or changed: `<title>` parsed in-process, or a
    /// renderer process reported one.
    TitleChanged {
        tab_id: TabId,
        title: String,
    },
    /// The tab's security state changed: a navigation ended, or the document's subresource
    /// summary moved (at most every 250 ms). Read it with
    /// [`TabHandle::security`](crate::tab::TabHandle::security).
    SecurityChanged {
        tab_id: TabId,
    },
    /// The page's icon was fetched: raw image bytes (ICO/PNG/SVG… as served) of the first
    /// `<link rel="icon">` (or `shortcut icon` / `apple-touch-icon`) with an `href`, else
    /// `/favicon.ico`. Emitted once per committed navigation when the fetch succeeds; a
    /// navigation without a reachable icon emits nothing (the shell keeps its placeholder).
    FavIconChanged {
        tab_id: TabId,
        favicon: Vec<u8>,
    },
    /// The tab's layout viewport stopped matching the screen the embedder set, or changed again
    /// after that: mobile viewport handling (`useragent.viewport.mobile`) lays a page out at the
    /// width its viewport `<meta>` asks for, or 980px, and the embedder shows it at `scale`.
    ///
    /// Pointer and touch positions and scroll deltas stay screen CSS px: the tab maps them into
    /// the page itself, through the visual viewport. The embedder draws the frame scaled into its
    /// screen rect; it covers the layout viewport, or the screen on backends that composite GPU
    /// tiles. Its device pixel ratio should follow the scale too, or the tab rasterizes far more
    /// pixels than the screen shows.
    PageScaleChanged {
        tab_id: TabId,
        /// The layout viewport, in CSS px.
        layout_width: u32,
        layout_height: u32,
        /// Screen CSS px per layout CSS px.
        scale: f64,
        /// The zoom range the page allows, and whether it allows the user to zoom at all.
        min_scale: f64,
        max_scale: f64,
        user_scalable: bool,
    },
    /// The visual viewport moved or changed size: the part of the layout viewport on screen,
    /// after a [`TabCommand::PinchZoom`], a pan while zoomed in, or a navigation that undid the
    /// zoom. Nothing is sent before the first zoom, and a [`Self::PageScaleChanged`] starts over:
    /// the visual viewport is then the whole layout viewport at that event's scale.
    ///
    /// A position the tab reports in layout-viewport CSS px (a picker's box) is on screen at
    /// `(x - offset_x) * scale`, `(y - offset_y) * scale`.
    VisualViewportChanged {
        tab_id: TabId,
        /// Screen CSS px per page CSS px.
        scale: f64,
        /// The visual viewport's top-left inside the layout viewport, page CSS px.
        offset_x: f64,
        offset_y: f64,
        /// Its size, page CSS px.
        width: f64,
        height: f64,
    },
    #[cfg(feature = "unstable-api")]
    /// Declared but never emitted; emission arrives with the pending mac-app patches.
    /// Behind `unstable-api`.
    LocationChanged {
        tab_id: TabId,
        url: String,
    },
    #[cfg(feature = "unstable-api")]
    /// Not yet emitted; behind `unstable-api`.
    TabResized {
        tab_id: TabId,
        viewport: Viewport,
    },

    // ****************************************
    // ** Navigation

    // Navigation events (for main document)
    Navigation {
        tab_id: TabId,
        event: NavigationEvent,
    },

    // /// Redirect occurred
    // Redirect { tab_id: TabId, from: String, to: String },

    // ********************************************
    // ** Networking
    #[cfg(feature = "unstable-api")]
    /// Not yet emitted; behind `unstable-api`.
    ConnectionEstablished {
        tab_id: TabId,
        url: String,
    },
    /// `dns.remote.fallback` is `ask` and the DoH or DoT server cannot be used: may the
    /// system's resolver look names up instead, unencrypted? Answer with
    /// [`GosubEngine::answer_dns_fallback`](crate::GosubEngine::answer_dns_fallback). Sent only
    /// after [`GosubEngine::set_dns_fallback_prompt`](crate::GosubEngine::set_dns_fallback_prompt),
    /// once per outage, one question at a time: lookups fail with a pending error until the
    /// answer, and an allow starts each navigation that failed that way again. A question the
    /// resolver stops waiting for (the server is back, the DNS settings changed) is not taken
    /// back by an event; the next one is sent when it comes. For the engine, not for one tab.
    DnsFallbackAsked(crate::net::dns_fallback::DnsFallbackQuestion),

    // ****************************************
    // ** Tab lifecycle
    TabCreated {
        tab_id: TabId,
        zone_id: ZoneId,
    },
    TabClosed {
        tab_id: TabId,
        zone_id: ZoneId,
    },

    // ** Tab

    // ** Session / zone state
    #[cfg(feature = "unstable-api")]
    /// Not yet emitted; behind `unstable-api`.
    CookieAdded {
        tab_id: TabId,
        cookie: Cookie,
    },
    StorageChanged {
        tab_id: Option<TabId>,
        zone: Option<ZoneId>,
        key: String,
        value: Option<String>,
        scope: StorageScope,
        origin: url::Origin,
    },

    // ****************************************
    // ** Media / scripting
    #[cfg(feature = "unstable-api")]
    /// Not yet emitted; behind `unstable-api`.
    MediaStarted {
        tab_id: TabId,
        element_id: u64,
    },
    #[cfg(feature = "unstable-api")]
    /// Not yet emitted; behind `unstable-api`.
    MediaPaused {
        tab_id: TabId,
        element_id: u64,
    },
    /// What a [`TabCommand::ExecuteScript`] evaluated to. An object or array comes as its
    /// JSON; what JSON cannot say (undefined, a function, NaN) is null.
    ScriptResult {
        tab_id: TabId,
        result: serde_json::Value,
    },

    // ****************************************
    // ** Errors / diagnostics
    #[cfg(feature = "unstable-api")]
    /// Not yet emitted; behind `unstable-api`.
    NetworkError {
        tab_id: TabId,
        url: Url,
        message: String,
    },
    /// A [`TabCommand::ExecuteScript`] that did not run to its end: it threw, did not
    /// compile, was terminated, or there was nothing to run it. `line` and `column` are
    /// 1-based, and 0 when there is no position.
    JavaScriptError {
        tab_id: TabId,
        message: String,
        line: u32,
        column: u32,
    },
    /// The tab's worker task panicked. The tab is dead: its handle's commands will fail
    /// from now on, and no further events arrive for it. The shell should show a
    /// "tab crashed" page and offer reload-by-recreating the tab. `error` is the panic
    /// message (best effort).
    TabCrashed {
        tab_id: TabId,
        zone_id: ZoneId,
        error: String,
    },
    /// A renderer process died (or could not be started). `tabs` are the
    /// tabs it hosted; the engine replaces the process on their next render,
    /// so most recover on their own - an embedder may still want to show
    /// something meanwhile. When `tabs` has one entry and the error names
    /// the fork server, that tab could not be rendered at all: page content
    /// is never rendered in-process once isolation is on.
    RendererCrashed {
        zone_id: ZoneId,
        /// The (scheme + eTLD+1) site the process served.
        site: String,
        tabs: Vec<TabId>,
        error: String,
    },
    // Uncategorized / generic
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mousebutton_display() {
        assert_eq!(MouseButton::Left.to_string(), "Left");
        assert_eq!(MouseButton::Middle.to_string(), "Middle");
        assert_eq!(MouseButton::Right.to_string(), "Right");
    }

    #[test]
    fn modifiers_display_empty_is_none() {
        let m = Modifiers::empty();
        assert_eq!(m.to_string(), "None");
        assert!(!m.contains(Modifiers::SHIFT));
        assert!(!m.contains(Modifiers::CONTROL));
        assert!(!m.contains(Modifiers::ALT));
        assert!(!m.contains(Modifiers::META));
    }

    #[test]
    fn modifiers_display_single() {
        assert_eq!(Modifiers::SHIFT.to_string(), "Shift");
        assert_eq!(Modifiers::CONTROL.to_string(), "Control");
        assert_eq!(Modifiers::ALT.to_string(), "Alt");
        assert_eq!(Modifiers::META.to_string(), "Meta");
    }

    #[test]
    fn modifiers_display_combo_in_order() {
        // Order should follow the push order in Display (Shift, Control, Alt, Meta)
        let all = Modifiers::SHIFT | Modifiers::CONTROL | Modifiers::ALT | Modifiers::META;
        assert_eq!(all.to_string(), "Shift+Control+Alt+Meta");

        let some = Modifiers::SHIFT | Modifiers::ALT;
        assert_eq!(some.to_string(), "Shift+Alt");
    }

    #[test]
    fn modifiers_bit_ops() {
        let mut m = Modifiers::empty();
        m.insert(Modifiers::SHIFT | Modifiers::CONTROL);
        assert!(m.contains(Modifiers::SHIFT));
        assert!(m.contains(Modifiers::CONTROL));
        assert!(!m.contains(Modifiers::ALT));
        assert!(!m.contains(Modifiers::META));

        m.remove(Modifiers::SHIFT);
        assert!(!m.contains(Modifiers::SHIFT));
        assert!(m.contains(Modifiers::CONTROL));

        // No stray bits set
        let all = Modifiers::SHIFT | Modifiers::CONTROL | Modifiers::ALT | Modifiers::META;
        assert_eq!(m.bits() & !all.bits(), 0);
    }

    #[test]
    fn tabcommand_keydown_with_modifiers() {
        let mods = Modifiers::SHIFT | Modifiers::CONTROL;
        let e = TabCommand::KeyDown {
            key: "A".into(),
            code: "KeyA".into(),
            modifiers: mods,
        };

        match e {
            TabCommand::KeyDown { key, code, modifiers } => {
                assert_eq!(key, "A");
                assert_eq!(code, "KeyA");
                assert!(modifiers.contains(Modifiers::SHIFT));
                assert!(modifiers.contains(Modifiers::CONTROL));
                assert_eq!(modifiers.to_string(), "Shift+Control");
            }
            _ => panic!("Unexpected variant"),
        }
    }
}
