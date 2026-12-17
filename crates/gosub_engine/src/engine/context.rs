//! [`BrowsingContext`]: the runtime state for a single tab's document and rendering -
//! the parsed DOM, viewport, dirty-flag tracking, storage handles, and the pipeline
//! caches (tiles, render list, GPU scene) built from them.
//!
//! Loading itself lives in the tab worker; the worker hands a parsed document to the
//! context via `set_document`, after which the context rebuilds whichever render
//! representation the active backend consumes.

use crate::engine::damage::{Damage, DamageLevel};
use crate::engine::events::{CursorShape, HitTestResponse};
pub use crate::engine::form::Submission;
use crate::engine::input::{self, InputHost, PageInput};
pub use crate::engine::input::{InvalidReport, PickerRequest};

/// How long a landed image waits for the next before the page re-renders.
#[cfg(all(feature = "process-isolation", target_os = "linux"))]
const REMOTE_MEDIA_SETTLE: std::time::Duration = std::time::Duration::from_millis(150);
use crate::engine::storage::{StorageArea, StorageHandles};
use crate::engine::viewport_meta::{PageScale, ViewportMeta};
use crate::html::{is_text_input, EngineDocument};
use gosub_config::{Config, HasConfig};
use gosub_render_pipeline::rasterizer::{
    collect_placed_gpu_tiles, cpu_cached_tiles, rasterize_parallel, rasterize_sequential, BakedTile, RasterStrategy,
    Rasterable, TilePixelCache,
};
use gosub_render_pipeline::render::{Color, DisplayItem, RenderContext, RenderList, Viewport};
use gosub_render_pipeline::tile_budget::TileBudget;
use std::sync::Arc;

use crate::html::RenderConfiguration;
use gosub_css3::media_query::{ColorScheme, Contrast, ForcedColors, MediaEnvironment, MediaType, ReducedMotion};
use gosub_interface::css3::{CssSystem, HoverFingerprints};
use gosub_interface::document::Document as _;
use gosub_interface::interaction::{InteractionSnapshot, InteractionState};
use gosub_interface::node::NodeType;
use gosub_render_pipeline::common::browser_state::{BrowserState, WireframeState};
use gosub_render_pipeline::common::document::pipeline_doc::{GosubDocumentAdapter, PipelineDocument};
// The form tests reach it through `super::*`; hit testing itself moved to `input`.
#[cfg(test)]
use gosub_render_pipeline::common::document::pipeline_doc::pseudo_owner;
use gosub_render_pipeline::common::geo::{Dimension as PipelineDimension, Rect as PipelineRect};
use gosub_render_pipeline::common::media::MediaStore;
use gosub_render_pipeline::common::texture::TilePixels;
use gosub_render_pipeline::layering::layer::{LayerId, LayerList};
use gosub_render_pipeline::layouter::taffy::TaffyLayouter;
use gosub_render_pipeline::layouter::{CanLayout, LayoutElementId, LayoutTree};
use gosub_render_pipeline::painter::{PaintScene, Painter};
use gosub_render_pipeline::render::backend::{
    anchored_tile_pos, tile_device_px, CachedTile, CompositeView, ExternalHandle, PlacedGpuTile,
};
use gosub_render_pipeline::rendertree_builder::RenderTree;
use gosub_render_pipeline::tile_budget::{defer_tiles_outside_window, window_band};
use gosub_render_pipeline::tiler::TileBand;
use gosub_render_pipeline::tiler::{TileList, TileState};
use gosub_shared::node::NodeId;
use gosub_shared::{timing_start, timing_stop};
use std::any::Any;
use url::Url;

#[cfg(test)]
// Same waiver as `mod tests` at the bottom of this file: `clippy.toml` exempts the other panics in
// tests, but there is no `allow-unreachable-in-tests` to match.
#[allow(clippy::unreachable)]
mod forms_tests;
#[cfg(test)]
#[allow(clippy::unreachable)]
mod webfont_tests;
mod zoom_tiles;

/// GPU-scene cache: the layer list (for hit-testing) plus the whole-page paint command list
/// (for the backend to render). The GPU equivalent of [`PipelineCache`] - it skips tiling,
/// rasterization, and tile compositing.
struct SceneCache {
    layer_list: Arc<LayerList>,
    scene: PaintScene,
}

/// True if `node_id` could be affected by a `:hover` rule, per the [`HoverFingerprints`]
/// computed by the CSS system. Uses only [`Document`] trait methods so it stays generic.
fn hover_matches<C: RenderConfiguration>(fp: &HoverFingerprints, doc: &EngineDocument<C>, node_id: NodeId) -> bool {
    if fp.has_universal {
        return true;
    }
    if let Some(tag) = doc.tag_name(node_id) {
        if fp.types.contains(tag) {
            return true;
        }
    }
    for cls in &fp.classes {
        if doc.has_class(node_id, cls) {
            return true;
        }
    }
    if !fp.ids.is_empty() {
        if let Some(id_attr) = doc.attribute(node_id, "id") {
            if fp.ids.contains(id_attr) {
                return true;
            }
        }
    }
    false
}

/// Cached output of stages 1–6 for the whole page. Re-used on every scroll tick.
struct PipelineCache {
    tiles: Vec<BakedTile>,
    page_height: f64,
    /// The root box's width, which bounds horizontal scrolling. Kept here rather than read
    /// from `layer_list`, which a page rendered out of process does not have.
    page_width: f64,
    /// Pre-built CachedTile list (Arc-shared pixel data) for zero-copy scroll handles.
    cached_tiles: Arc<Vec<CachedTile>>,
    /// Layer list retained for hit-testing (hover).
    /// `None` for a page rendered out-of-process: the layer list is a
    /// process-local structure. Such a page carries `hit_regions` instead,
    /// which answers hit testing; only hover *repaint* still needs the layer
    /// list (it re-paints tiles), so that stays local-only.
    layer_list: Option<Arc<LayerList>>,
    /// Hit-test geometry for a remotely rendered page, in hit-test order.
    /// Empty for local renders, which hit-test through `layer_list`.
    hit_regions: Vec<crate::fork_server::protocol::HitRegion>,
    /// Where a remotely rendered page's `#fragment` targets are. Empty for
    /// local renders, which find them through `layer_list`.
    fragment_targets: Vec<crate::fork_server::protocol::FragmentTarget>,
    /// The tile grid stages 4-6 ran against. Its geometry depends only on the layer list and
    /// the tile size, so the raster-window extension resets the per-tile state and reuses it
    /// rather than tiling the page again; every other path replaces it. `None` for a page
    /// rendered out-of-process, which has no local layer list to tile.
    tile_list: Option<TileList>,
    /// Rasterized tile data keyed by (page_x, page_y, layer_id, content_hash).
    /// Passed to the next render so unchanged tiles skip rasterization.
    /// Value is (physical_width, physical_height, pixel_data).
    tile_pixel_cache: TilePixelCache,
    /// Device px per CSS px the tiles were drawn at. The tab's scale until it changes: then a
    /// page drawn here is dropped, and a page a renderer retains is kept and composited at this
    /// scale until the renderer's answer for the new one replaces it.
    scale: f64,
}

/// The layouter and the layout tree it produced, kept across frames.
///
/// About half of layout time goes into *building* the taffy tree rather than computing with it
/// (36 ms of 74 ms on a Wikipedia article), and a viewport resize changes none of its inputs:
/// same nodes, same styles - percentages and `auto` reach taffy unresolved, and a sheet using
/// `vw`/`vh` forces a restyle instead (see `style_environment_fingerprint`) - and the same
/// intrinsic sizes. So a resize re-runs taffy over the tree that is already there.
///
/// Dropped whenever the tree itself must be rebuilt: a restyle, a new document, or an image
/// whose intrinsic size arrives after the tree was generated.
struct RetainedLayout {
    layouter: TaffyLayouter,
    layout_tree: Arc<LayoutTree>,
}

/// BrowsingContext dedicated to a specific tab
///
/// A BrowsingContext is a single instance of the engine that deals with a specific tab. Each tab
/// has one BrowsingContext. These contexts though can use shared processes or threads, but not
/// from other contexts, only from the main engine.
pub struct BrowsingContext<C: RenderConfiguration = crate::html::DefaultRenderConfig> {
    /// Parsed DOM document
    document: Option<Arc<EngineDocument<C>>>,
    /// Storage handles for local and session storage
    storage: Option<StorageHandles>,

    // Rendering commands to paint the tab onto a surface
    render_list: RenderList,
    /// What changed since the last frame and how much of the pipeline that invalidates.
    /// Replaces the former cluster of whole-document dirty booleans; see [`Damage`].
    damage: Damage,
    /// Viewport size (width/height only - scroll offset lives in scroll_x/y). This is the
    /// layout viewport: what the page is laid out in, scrolled by and hit-tested against, in
    /// CSS px. It is `device_viewport` unless mobile viewport handling makes it something else.
    viewport: Viewport,
    /// The screen the embedder renders this tab into, in its CSS px (see
    /// [`set_viewport`](Self::set_viewport)).
    device_viewport: Viewport,
    /// The current document's viewport `<meta>`, read when the document was installed.
    viewport_meta: Option<ViewportMeta>,
    /// How `viewport` was made from `device_viewport`, and at what scale it is shown.
    page_scale: PageScale,
    /// Epoch of the scene, used to determine if the scene has changed
    scene_epoch: u64,
    /// Navigation the pipeline's timings are attributed to, so one tab's numbers do not
    /// land in another's. Set when a navigation's document arrives; `None` before the
    /// first document, where samples stay unattributed rather than being misfiled.
    timing_scope: Option<gosub_shared::timing::ScopeId>,

    /// Current scroll offset in CSS pixels.
    scroll_x: f64,
    scroll_y: f64,
    /// True when only the scroll offset changed (no full re-layout needed).
    scroll_dirty: bool,
    /// True when the scroll moved far enough that the raster window must be extended.
    /// Cheaper than a content rebuild: extending re-uses the cached layout.
    raster_dirty: bool,
    /// A relayout made the page shorter than the scroll offset reached, and the offset was
    /// pulled back onto it. Taken by the worker, which keeps its own copy of the offset.
    scroll_clamped: bool,

    /// Device px per screen CSS px the tab is shown at, page zoom included
    /// ([`Self::set_display_scale`]), or `None` before the tab first set one; the process-wide
    /// default stands in until then.
    display_scale: Option<f64>,

    /// What this tab's media environment answers instead of the user's settings
    /// ([`TabCommand::SetMediaOverrides`](crate::events::TabCommand::SetMediaOverrides)).
    media_overrides: crate::tab::MediaOverrides,
    /// The device pixel ratio the page sees instead of the host's
    /// ([`TabCommand::SetDevicePixelRatio`](crate::events::TabCommand::SetDevicePixelRatio)).
    /// Finite and above 0; raster keeps the host's.
    dpr_override: Option<f32>,

    /// Counts the passes that laid the page out anew, so tiles painted from an older layout can
    /// tell they are out of date. A repaint drops only the zoom tiles under its damage, and a
    /// raster-window extension paints nothing new.
    content_generation: u64,
    /// See [`Self::set_scroll_scale`].
    scroll_scale: f64,
    /// Tiles at the scale a zoomed-in page is shown at, when that is sharper than the page's own.
    zoom_tiles: Option<zoom_tiles::ZoomTiles>,

    /// Cached rasterized tiles for the full page. Valid until content damage is recorded.
    pipeline_cache: Option<PipelineCache>,
    /// GPU-scene cache (paint commands + layer list) for GPU backends. Mutually exclusive in
    /// practice with `pipeline_cache`: a tab uses one path or the other per its backend.
    scene_cache: Option<SceneCache>,
    /// The DOM node currently under the pointer (for :hover matching).
    hover_leaf: Option<NodeId>,
    /// The layout element currently under the pointer, used for bounding-box pre-check.
    hover_layout_element: Option<LayoutElementId>,
    /// Cached :hover fingerprints for the current document; rebuilt on document change.
    hover_fingerprints: Option<HoverFingerprints>,
    /// The document adapter, and with it the per-node computed-style cache, kept alive across
    /// rebuilds. Rebuilding it per frame threw every cached style away, so a resize restyled
    /// the whole document even when nothing about the cascade had changed. Cleared only when
    /// the document itself changes.
    document_adapter: Option<Arc<GosubDocumentAdapter<C>>>,
    /// What the user did to the document: focus, hover, typed values, toggles, picks, the open
    /// dropdown. Belongs to the document, so it goes with it.
    interaction: InteractionState,
    /// Layout state reused across frames; see [`RetainedLayout`].
    retained_layout: Option<RetainedLayout>,
    /// The style environment the currently cached computed styles were produced under
    /// (see `CssSystem::style_environment_fingerprint`). A resize that leaves this unchanged
    /// needs layout but no restyle. `None` before the first frame.
    style_fingerprint: Option<u64>,
    /// The current document's web fonts that were fetched but not registered, their media
    /// conditions not holding when it loaded. Registered by `build_layer_list` as they come to.
    deferred_fonts: crate::engine::resource_pipeline::webfonts::DeferredFonts,
    /// True when the last hover chain contained a fingerprint-sensitive node.
    hover_chain_sensitive: bool,
    /// The href of the link currently under the pointer, if any.
    pub hover_link_url: Option<String>,
    /// The referrer policy that link asks for (see [`crate::html::link_referrer_policy`]);
    /// `None` leaves the document's.
    pub hover_link_policy: Option<gosub_sonar::ReferrerPolicy>,
    /// Cursor shape for what is under the pointer, derived from the hovered node's ancestry.
    hover_cursor: CursorShape,
    /// The last point hit-tested: the point, the scroll it was tested against, and the scene
    /// it was tested in. Asking again with all of those the same can only produce the answer
    /// already held.
    ///
    /// The scene is part of it because the geometry is what a hit test reads. A new document
    /// or a re-layout under a pointer that has not moved answers the same question
    /// differently, and without the epoch the cached answer -- hover styling, cursor shape,
    /// link URL -- would stand until the reader moved the mouse.
    hover_probe: Option<(f64, f64, f64, f64, u64)>,
    /// Last pointer position in viewport px (for wheel routing).
    pointer: Option<(f64, f64)>,
    /// Gestures in progress and what the last one asked of the embedder; see [`PageInput`].
    input: PageInput,
    /// The document's autofocus candidates and whether they were processed; see
    /// [`Autofocus`](crate::engine::focus::Autofocus).
    autofocus: crate::engine::focus::Autofocus,
    /// Font system for caret placement when the rasterizer doesn't share one (tests, null
    /// backend): the same default the layouter falls back to, so measurements agree.
    fallback_font_system: std::sync::OnceLock<Arc<parking_lot::Mutex<dyn gosub_interface::font_system::FontSystem>>>,

    /// The active backend's per-tile rasterizer and how to drive it. Built once by the tab
    /// worker from the engine's `RenderBackend` (replacing the former per-backend cfg cascade).
    rasterizer: Option<Box<dyn Rasterable + Send + Sync>>,
    raster_strategy: RasterStrategy,

    /// Media store shared between the layout and rasterization stages. The layouter loads
    /// images/SVGs into it by id; the rasterizer resolves the same ids back. It persists
    /// across renders so paint-only repaints (e.g. hover) still find previously loaded media.
    media_store: std::sync::Arc<MediaStore>,

    /// Where the media store asks for bytes. Held here as well so each navigation can tell
    /// it which document its requests belong to. `None` until the tab wires it up.
    media_source: Option<std::sync::Arc<crate::engine::media_source::EngineMediaSource>>,

    /// Per-engine settings store (cloned from the zone/engine). Read settings or subscribe to
    /// changes via [`HasConfig::config`].
    config_store: Config,

    /// LRU bookkeeping + eviction for the tile caches, bounded by the
    /// `renderer.tile.cache_budget_bytes` setting.
    tile_budget: TileBudget,
    /// The loader subresources go through - kept beside the media store (which
    /// also holds it) because an out-of-process render needs it directly: the
    /// broker answers the remote renderer's resource requests with it.
    #[cfg_attr(not(all(feature = "process-isolation", target_os = "linux")), allow(dead_code))]
    loader: std::sync::Arc<dyn crate::net::resource_loader::ResourceLoader>,
    /// The source text of the current document, kept when a renderer process
    /// will re-parse it there. `None` when rendering in-process.
    document_source: Option<std::sync::Arc<str>>,
    /// The current document's URL, whether or not this process parsed it.
    document_url: Option<Url>,
    /// The current document's referrer policy: how much of `document_url` its
    /// requests send as `Referer`.
    document_referrer_policy: gosub_sonar::ReferrerPolicy,
    /// The navigation that committed the current document, if one did.
    document_navigation: Option<crate::engine::types::NavigationId>,
    /// Title and icon URL the renderer reported for the current document,
    /// not yet handed to the tab.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_document_meta: Option<(Option<String>, Option<String>)>,
    /// The diagnostics the renderer reported for the current document's latest full pass.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_diagnostics: Option<crate::engine::diagnostics::PageDiagnostics>,
    /// Tiles from the last remote render, keyed by content hash; offered to the
    /// next render so unchanged tiles are neither rasterized nor shipped again.
    /// Remote counterpart of `tile_pixel_cache`.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_tile_memory: crate::fork_server::client::TileMemory,
    /// How this tab renders out-of-process, installed by the tab worker when
    /// `security.renderer_process` is on: through the engine's fork server
    /// (`Full`-tier font systems) or via a fresh exec'd renderer per render
    /// (`FontPathsReadable`).
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_renderer: Option<RemoteRenderer>,

    /// The tab this context renders for, as a display string - sent with each
    /// remote render so the renderer process can name itself after the tab in
    /// `ps`/`pstree`. Empty until a remote renderer is installed.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_tab: String,
    /// Counts the documents this tab has shown, for the renderer: a new one there loads its
    /// images afresh, as [`MediaStore::begin_document`] has them here.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_document: u64,
    /// The remote page's layers back to front, from its last summary: what
    /// orders tiles gathered over several passes for the compositor.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_layer_order: Vec<u64>,
    /// An incremental exchange (scroll, hover) running on its own thread, so
    /// frames keep compositing the tiles already held; merged by
    /// [`Self::poll_remote_passes`].
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_inflight: Option<InflightPass>,
    /// Which page a remote pass is for. Bumped before anything replaces
    /// the page (a new document, a remote navigation) or lets the renderer
    /// go (the tab closing), and shared with pass threads: one started for
    /// an older value must not touch the pool or the renderer, and its result
    /// is dropped rather than merged into the new page.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// The hover changed while a pass was in flight; re-raise it once done.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_hover_pending: bool,
    /// The viewport changed size while a pass was in flight: the latest size
    /// only, laid out once the pass lands. A drag produces many sizes; the
    /// renderer sees the ones it has time for.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_resize_pending: Option<(f64, f64)>,
    /// Input that arrived while a pass was in flight, each with the scroll
    /// offset it was measured against, in order. Pointer moves and wheel
    /// notches coalesce; nothing else does. A keystroke is never dropped.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_input_queue: std::collections::VecDeque<(crate::fork_server::protocol::InputEvent, (f64, f64))>,
    /// What input passes asked of the broker, with what produced each, for
    /// the tab worker to judge and act on.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_effects: Vec<(InputProvenance, crate::fork_server::protocol::Effect)>,
    /// The limits the renderer runs this tab's scripts under; `None` when it runs none.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_scripts: Option<crate::fork_server::protocol::ScriptSettings>,
    /// What the document's scripts reported while a renderer loaded it, for the tab
    /// worker to pass on.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_script_reports: Vec<crate::fork_server::protocol::ScriptReport>,
    /// Whether a renderer has loaded the current document: before that there is nothing
    /// to run a script in.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_page_ready: bool,
    /// Set by a script that found the renderer had let go of the page, to the
    /// `remote_epoch` it ran under plus one (0: none): that page is loaded again before
    /// the next script.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_page_lost: Arc<std::sync::atomic::AtomicU64>,
    /// The thread that sends this tab's scripts to its renderer, one after the other;
    /// started with the first script.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_script_queue: Option<std::sync::mpsc::Sender<RemoteScriptJob>>,
    /// Why the last out-of-process render could not happen at all - page
    /// content is never rendered in-process instead; the tab worker takes
    /// this and tells the embedder.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_failure: Option<String>,
    /// Images fetched for the resident renderer in the background; a render
    /// proceeds without them and runs again when they land.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_media: std::sync::Arc<crate::fork_server::client::RemoteMediaCache>,
    /// When the first image of the current batch landed; the re-render waits
    /// a little for the rest, so a page of photographs costs a few renders,
    /// not one per photograph.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    remote_media_landed: Option<std::time::Instant>,
}

/// A scroll or hover exchange the tab is waiting on.
#[cfg(all(feature = "process-isolation", target_os = "linux"))]
struct InflightPass {
    what: PassKind,
    generation: u64,
    /// The scroll position `(x, y)` the pass was asked for: what its window covers.
    scroll: (f64, f64),
    /// The height of the viewport the page is laid out in for this pass. A resize that comes
    /// meanwhile changes the tab's viewport, not the layout the pass answers with.
    viewport_height: f64,
    /// Device px per CSS px the renderer draws this pass's tiles at: the tab's scale for a
    /// resize, which carries it, else the scale of the tiles the tab holds.
    scale: f64,
    page_url: String,
    rx: std::sync::mpsc::Receiver<(
        anyhow::Result<crate::fork_server::client::RenderedPage>,
        std::time::Duration,
    )>,
}

/// The two ways a tab's renders leave this process - which one applies is the
/// configured font system's confinement tier, decided statically.
#[cfg(all(feature = "process-isolation", target_os = "linux"))]
pub enum RemoteRenderer {
    /// A resident renderer from the engine's pool, one per (zone, site),
    /// forked from the warmed fork server (tier `Full`).
    Resident {
        pool: std::sync::Arc<crate::fork_server::pool::RendererPool>,
        zone: crate::zone::ZoneId,
        tab: crate::tab::TabId,
    },
    /// Fork a throwaway renderer per render from the engine's warmed fork
    /// server (tier `Full`, no pool).
    ForkServer(std::sync::Arc<parking_lot::Mutex<crate::fork_server::client::ForkServer>>),
    /// Spawn a throwaway exec'd renderer per render (tier `FontPathsReadable`:
    /// warming buys nothing when font files stay reachable, and the stack may
    /// not even be constructible in a fork server).
    ExecPerRender,
}

impl<C: RenderConfiguration> BrowsingContext<C> {
    /// A context whose out-of-process renderer gets no resources at all, which is all the
    /// tests need; the tab worker builds its context [`with_loader`](Self::with_loader).
    #[cfg(test)]
    pub(crate) fn new(config_store: Config) -> BrowsingContext<C> {
        Self::with_loader(
            config_store,
            std::sync::Arc::new(crate::net::resource_loader::NoResourceLoader),
        )
    }

    /// Creates a new runtime browsing context, sharing the given per-engine settings store.
    /// An out-of-process renderer's resource requests are answered through `loader`.
    pub(crate) fn with_loader(
        config_store: Config,
        loader: std::sync::Arc<dyn crate::net::resource_loader::ResourceLoader>,
    ) -> BrowsingContext<C> {
        // Raster decoding is the single most dangerous thing done with untrusted
        // bytes, so where the setting allows it happens in a throwaway process.
        // Read here rather than passed in: it is a property of how the engine was
        // configured, not of this tab.
        let decoder = image_decoder_from(&config_store);
        Self {
            document: None,
            storage: None,
            render_list: RenderList::new(),
            damage: Damage::none(),
            viewport: Viewport::default(),
            device_viewport: Viewport::default(),
            viewport_meta: None,
            page_scale: PageScale::identity(Viewport::default().width, Viewport::default().height),
            scene_epoch: 0,
            timing_scope: None,
            scroll_x: 0.0,
            scroll_y: 0.0,
            scroll_dirty: false,
            scroll_clamped: false,
            raster_dirty: false,
            display_scale: None,
            media_overrides: crate::tab::MediaOverrides::default(),
            dpr_override: None,
            content_generation: 0,
            scroll_scale: 1.0,
            zoom_tiles: None,
            pipeline_cache: None,
            scene_cache: None,
            hover_leaf: None,
            hover_layout_element: None,
            hover_fingerprints: None,
            document_adapter: None,
            interaction: InteractionState::default(),
            retained_layout: None,
            style_fingerprint: None,
            deferred_fonts: Default::default(),
            hover_chain_sensitive: false,
            hover_link_url: None,
            hover_link_policy: None,
            hover_cursor: CursorShape::Default,
            hover_probe: None,
            pointer: None,
            input: PageInput::default(),
            autofocus: Default::default(),
            fallback_font_system: std::sync::OnceLock::new(),
            rasterizer: None,
            raster_strategy: RasterStrategy::None,
            media_store: std::sync::Arc::new(MediaStore::with_decoder(decoder)),
            media_source: None,
            config_store,
            tile_budget: TileBudget::new(),
            loader,
            document_source: None,
            document_url: None,
            document_referrer_policy: gosub_sonar::ReferrerPolicy::default(),
            document_navigation: None,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_document_meta: None,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_diagnostics: None,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_tile_memory: Default::default(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_renderer: None,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_tab: String::new(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_document: 0,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_layer_order: Vec::new(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_inflight: None,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_epoch: Default::default(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_hover_pending: false,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_resize_pending: None,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_input_queue: std::collections::VecDeque::new(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_effects: Vec::new(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_scripts: None,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_script_reports: Vec::new(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_page_ready: false,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_page_lost: Default::default(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_script_queue: None,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_failure: None,
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_media: Default::default(),
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            remote_media_landed: None,
        }
    }

    /// Route this tab's full renders out-of-process. Installed once by the
    /// tab worker; see [`Self::remote_render_active`] for when it engages.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn set_remote_renderer(&mut self, renderer: RemoteRenderer, tab: String) {
        self.remote_renderer = Some(renderer);
        self.remote_tab = tab;
    }

    /// This tab is closing: let go of whatever renderer process hosts it.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn release_remote_renderer(&mut self) {
        if let Some(RemoteRenderer::Resident { pool, tab, .. }) = self.remote_renderer.take() {
            // Before the release: a pass thread still on its way to the pool
            // must find its page gone (see `RendererPool::renderer_for_live`).
            self.supersede_remote_passes();
            pool.release(tab);
        }
    }

    /// Whether this tab renders in a renderer process at all: a remote mode
    /// was installed for it (none for a backend that presents a GPU texture,
    /// or a font system that cannot be confined).
    #[allow(clippy::needless_return)] // the cfg arms need explicit returns
    pub fn has_remote_renderer(&self) -> bool {
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        {
            return self.remote_renderer.is_some();
        }
        #[cfg(not(all(feature = "process-isolation", target_os = "linux")))]
        {
            return false;
        }
    }

    /// Whether full renders go out-of-process: a remote renderer is installed
    /// *and* the current document's source is available to send it.
    #[allow(clippy::needless_return)] // the cfg arms need explicit returns
    pub fn remote_render_active(&self) -> bool {
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        {
            return self.remote_renderer.is_some() && self.document_source.is_some();
        }
        #[cfg(not(all(feature = "process-isolation", target_os = "linux")))]
        {
            return false;
        }
    }

    /// True once the active backend's rasterizer has been installed (see [`Self::set_rasterizer`]).
    pub fn has_rasterizer(&self) -> bool {
        self.rasterizer.is_some()
    }

    /// Installs the active backend's per-tile rasterizer and raster strategy. Called once by the
    /// tab worker from `RenderBackend::create_rasterizer` / `raster_strategy`.
    /// Tell the media source which navigation its requests belong to.
    ///
    /// The URL and the document's referrer `policy` decide the `Referer`, the URL whether a
    /// `file://` image may be loaded at all; the reference is what makes the request visible,
    /// since the fetcher attaches a null observer to a request it cannot place. Called when a
    /// navigation commits, before the document is installed, so the first layout's requests
    /// already carry it.
    pub fn set_media_navigation(
        &self,
        url: Option<Url>,
        policy: gosub_sonar::ReferrerPolicy,
        reference: crate::net::req_ref_tracker::RequestReference,
    ) {
        if let Some(source) = &self.media_source {
            source.set_document(url, policy, reference);
        }
    }

    /// Wire the media store to the zone's fetcher. Without this the store has nowhere to ask
    /// for bytes, so a page renders with placeholders and nothing is fetched.
    pub fn set_media_source(&mut self, source: std::sync::Arc<crate::engine::media_source::EngineMediaSource>) {
        self.media_store.set_source(source.clone());
        self.media_source = Some(source);
    }

    pub fn set_rasterizer(&mut self, rasterizer: Box<dyn Rasterable + Send + Sync>, strategy: RasterStrategy) {
        self.rasterizer = Some(rasterizer);
        self.raster_strategy = strategy;
    }

    /// Binds the storage handles to the browsing context (@TODO: Why not via the ::new()?).
    pub fn bind_storage(&mut self, local: Arc<dyn StorageArea>, session: Arc<dyn StorageArea>) {
        self.storage = Some(StorageHandles { local, session });
    }
    pub fn local_storage(&self) -> Option<Arc<dyn StorageArea>> {
        self.storage.as_ref().map(|s| s.local.clone())
    }
    pub fn session_storage(&self) -> Option<Arc<dyn StorageArea>> {
        self.storage.as_ref().map(|s| s.session.clone())
    }

    /// `source` is the text the document was parsed from, kept when an
    /// out-of-process renderer will need to re-parse it.
    /// Say on the firehose why a full render is about to happen.
    fn note_invalidate(&self, reason: &str) {
        if !crate::telemetry::enabled() {
            return;
        }
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        let tab = self.remote_tab.as_str();
        #[cfg(not(all(feature = "process-isolation", target_os = "linux")))]
        let tab = "";
        crate::telemetry::emit("tab.invalidate", serde_json::json!({ "tab": tab, "reason": reason }));
    }

    pub fn set_document(&mut self, doc: Arc<EngineDocument<C>>, source: Option<std::sync::Arc<str>>) {
        let url = {
            use gosub_interface::document::Document as _;
            doc.url()
        };
        self.replace_document(Some(doc), url, source);
    }

    /// A document this process did not parse: the renderer process will, from
    /// `source`. Nothing here holds a DOM for it.
    pub fn set_document_source(&mut self, url: Url, source: std::sync::Arc<str>) {
        self.replace_document(None, Some(url), Some(source));
    }

    /// Hand over the web fonts the document's load kept back (see
    /// [`DeferredFonts`](crate::engine::resource_pipeline::webfonts::DeferredFonts)), still
    /// being fetched. Follows `set_document`, which drops the last document's. The first frame
    /// registers the ones that apply then, under the viewport the page is really laid out at,
    /// and [`Self::poll_deferred_fonts`] the ones that land after.
    pub fn set_deferred_fonts(&mut self, fonts: crate::engine::resource_pipeline::webfonts::DeferredFonts) {
        self.deferred_fonts = fonts;
    }

    /// A kept-back web font landing must wake the render loop if it applies already: the first
    /// frame, or a resize, found it still on its way. Whether one did, and the page is to be
    /// laid out again in it. The page went out in a fallback face meanwhile, as it would have
    /// for any font slower than the document.
    pub fn poll_deferred_fonts(&mut self) -> bool {
        if !self.deferred_fonts.take_landed() {
            return false;
        }
        install_media_environment(self.media_environment());
        self.register_deferred_fonts()
    }

    /// Register the deferred web fonts that apply under the environment installed on this
    /// thread. A face that does changes which font text is set in, so the layout tree and the
    /// styles are built again rather than reused. Whether one did.
    fn register_deferred_fonts(&mut self) -> bool {
        if self.deferred_fonts.is_empty() {
            return false;
        }
        let (Some(doc), Some(base_url)) = (self.document.clone(), self.document_url.clone()) else {
            return false;
        };
        let registered = self
            .deferred_fonts
            .register_applicable_where_loaded::<C>(&doc, &base_url);
        if registered {
            self.note_invalidate("webfont");
            self.damage.rebuild();
        }
        registered
    }

    pub fn document_url(&self) -> Option<&Url> {
        self.document_url.as_ref()
    }

    /// Set the current document's referrer policy. Installing a document resets it to the
    /// default, so this follows `set_document` or `set_document_source`.
    pub fn set_document_referrer_policy(&mut self, policy: gosub_sonar::ReferrerPolicy) {
        self.document_referrer_policy = policy;
    }

    /// The current document's referrer policy.
    pub fn document_referrer_policy(&self) -> gosub_sonar::ReferrerPolicy {
        self.document_referrer_policy
    }

    /// Set the navigation that committed the current document. Installing a document clears
    /// it, so this follows `set_document` or `set_document_source`.
    pub fn set_document_navigation(&mut self, nav: crate::engine::types::NavigationId) {
        self.document_navigation = Some(nav);
    }

    /// The navigation that committed the current document.
    pub fn document_navigation(&self) -> Option<crate::engine::types::NavigationId> {
        self.document_navigation
    }

    /// Title and icon URL the renderer reported since the last call.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn take_remote_document_meta(&mut self) -> Option<(Option<String>, Option<String>)> {
        self.remote_document_meta.take()
    }

    /// The current document's HTML parse errors and dropped CSS: gathered from the document
    /// when it is laid out here, or as the renderer reported them. `None` until a renderer
    /// has reported, or when there is no document.
    pub fn page_diagnostics(&self) -> Option<crate::engine::diagnostics::PageDiagnostics> {
        if let Some(doc) = &self.document {
            return Some(crate::engine::diagnostics::gather::<C>(doc));
        }
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        if let Some(diagnostics) = &self.remote_diagnostics {
            return Some(diagnostics.clone());
        }
        None
    }

    fn replace_document(
        &mut self,
        doc: Option<Arc<EngineDocument<C>>>,
        url: Option<Url>,
        source: Option<std::sync::Arc<str>>,
    ) {
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        {
            self.supersede_remote_passes();
            self.remote_document = self.remote_document.wrapping_add(1);
            self.remote_media.clear();
            self.remote_document_meta = None;
            self.remote_diagnostics = None;
            // Input queued for the page that is going would land on the next.
            self.remote_input_queue.clear();
            self.remote_effects.clear();
            // and its scripts' output
            self.remote_script_reports.clear();
            self.remote_page_ready = false;
            self.remote_page_lost.store(0, std::sync::atomic::Ordering::Release);
        }
        // Nothing the last document loaded answers for this one: whether a URL loads at all is
        // the document's call.
        self.media_store.begin_document();
        self.note_invalidate("document");
        self.document = doc;
        self.autofocus = Default::default();
        self.damage.rebuild();
        // The new document may ask for another layout width. Its first layout is still ahead, and
        // everything that depends on the size is rebuilt for it anyway, so the size is set here
        // rather than through `set_viewport`. Without mobile viewport handling the tag is never
        // read, and the document is not walked for it.
        self.viewport_meta = self
            .document
            .as_deref()
            .filter(|_| self.mobile_viewport())
            .and_then(crate::html::viewport_meta_content::<C>)
            .map(|content| ViewportMeta::parse(&content));
        self.page_scale = self.resolve_page_scale();
        self.viewport.width = self.page_scale.layout_width;
        self.viewport.height = self.page_scale.layout_height;
        self.document_url = url;
        self.document_referrer_policy = gosub_sonar::ReferrerPolicy::default();
        self.document_navigation = None;
        self.document_source = source;
        self.pipeline_cache = None;
        self.scene_cache = None;
        self.tile_budget.reset();
        self.raster_dirty = false;
        self.hover_leaf = None;
        self.hover_layout_element = None;
        self.hover_fingerprints = None;
        self.document_adapter = None;
        self.interaction = InteractionState::default();
        self.retained_layout = None;
        self.style_fingerprint = None;
        self.deferred_fonts = Default::default();
        self.hover_chain_sensitive = false;
        self.hover_link_url = None;
        self.hover_link_policy = None;
        self.hover_cursor = CursorShape::Default;
        self.input.end_drag();
        // Node ids belong to the document that is gone; an answer for the old picker must not
        // land on whatever node the new document gave the same id to.
        self.input.forget_picker();
        // So would a stopped submit's report, read after the switch.
        let _ = self.input.take_invalid_report();
    }

    /// Show the tab at `scale` device px per screen CSS px from now on, page zoom included; one
    /// that is not a finite number above 0 counts as 1. The page sees it as its device pixel
    /// ratio, unless the tab overrides that, and its tiles are drawn at
    /// [`raster_scale`](Self::raster_scale).
    ///
    /// Must run before the scroll fast path, which returns cached tiles without consulting the
    /// viewport at all.
    pub fn set_display_scale(&mut self, scale: f64) {
        let scale = gosub_render_pipeline::render::display_scale(scale);
        if self.display_scale == Some(scale) {
            return;
        }
        // Until now the tab was drawn at the default, which may be this scale already.
        let drawn_at = self.raster_scale();
        let seen = self.media_environment().device_pixel_ratio;
        self.display_scale = Some(scale);
        let relaid_remotely = self.drop_tiles_drawn_at_another_scale(drawn_at);
        // A renderer laying the page out again at the new scale styles it under the new ratio
        // too.
        if !relaid_remotely && self.media_environment().device_pixel_ratio != seen {
            self.restyle_for_media();
        }
    }

    /// Device px per screen CSS px the tab is shown at ([`Self::set_display_scale`]).
    fn display_scale(&self) -> f64 {
        self.display_scale
            .unwrap_or_else(gosub_render_pipeline::render::default_raster_scale)
    }

    /// Device px per layout CSS px the tab's tiles are drawn at: the display scale, times the
    /// scale a page laid out wider than the screen is shown at to fit it
    /// ([`page_scale`](Self::page_scale)), so the tiles hold the pixels the screen shows and no
    /// more. Held to [`MIN_RASTER_SCALE`](gosub_render_pipeline::render::MIN_RASTER_SCALE)..[`MAX_RASTER_SCALE`](gosub_render_pipeline::render::MAX_RASTER_SCALE).
    pub fn raster_scale(&self) -> f64 {
        gosub_render_pipeline::render::raster_scale(self.display_scale() * self.page_scale.scale)
    }

    /// Tile pixel data is sized in device pixels, so a new raster scale makes every cached tile
    /// the wrong size for the frame about to be composited: drop them when the tiles were
    /// `drawn_at` another. Without this the cached tiles are handed out stamped with the *new*
    /// scale while still holding pixels rasterized at the old one, and the host places them by a
    /// size they do not have - leaving part of the viewport unpainted.
    ///
    /// A page a resident renderer retains keeps its tiles, composited at the scale they were
    /// drawn at, and the renderer lays it out again at the new one: the page stays as the user
    /// left it, where building it again would run its scripts again and lose what was typed.
    /// True when that is what happened.
    fn drop_tiles_drawn_at_another_scale(&mut self, drawn_at: f64) -> bool {
        if self.raster_scale() == drawn_at {
            return false;
        }
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        if self.try_remote_resize() {
            self.note_invalidate("scale");
            return true;
        }
        self.pipeline_cache = None;
        self.scene_cache = None;
        self.content_generation = self.content_generation.wrapping_add(1);
        // A renderer's tile hashes say nothing about the scale, so the pixels it would
        // answer `TileUnchanged` for were rasterized at the old one.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        self.remote_tile_memory.replace_with(std::iter::empty());
        self.tile_budget.reset();
        self.invalidate_render();
        self.raster_dirty = false;
        false
    }

    /// Update the layout viewport's SIZE. Only triggers a full re-layout when width or height
    /// changes. Scroll offset is managed separately via `set_scroll`.
    fn set_layout_viewport(&mut self, vp: Viewport) {
        if self.viewport.width == vp.width && self.viewport.height == vp.height {
            return;
        }
        self.viewport.width = vp.width;
        self.viewport.height = vp.height;
        // A page a resident renderer retains is laid out again there, off
        // the tab thread, while this tab keeps compositing the tiles it
        // holds; nothing here is thrown away.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        if self.try_remote_resize() {
            self.note_invalidate("viewport");
            return;
        }
        self.damage.escalate(self.viewport_change_level());
        self.note_invalidate("viewport");
        self.pipeline_cache = None;
        self.scene_cache = None;
        self.tile_budget.reset();
        self.raster_dirty = false;
    }

    /// Set the screen the embedder renders into, in CSS px, and lay the page out in the viewport
    /// made from it: the same size, or with mobile viewport handling
    /// (`useragent.viewport.mobile`) the width the document's viewport `<meta>` asks for, scaled
    /// to fit. [`page_scale`](Self::page_scale) says which, and [`viewport`](Self::viewport)
    /// is the result.
    pub fn set_viewport(&mut self, screen: Viewport) {
        let screen_moved = (self.device_viewport.width, self.device_viewport.height) != (screen.width, screen.height);
        self.device_viewport.width = screen.width;
        self.device_viewport.height = screen.height;
        let drawn_at = self.raster_scale();
        self.page_scale = self.resolve_page_scale();
        let mut layout = screen;
        layout.width = self.page_scale.layout_width;
        layout.height = self.page_scale.layout_height;
        let layout_kept = (self.viewport.width, self.viewport.height) == (layout.width, layout.height);
        self.set_layout_viewport(layout);

        // `device-width` follows the screen even where the layout viewport stays the same size: a
        // screen of the same shape at another size gives the same 980px layout, and can still
        // flip a `(device-width: ...)` query. Boxes do not move, so only a restyle is owed, and
        // only when the cascade would come out differently.
        if screen_moved && layout_kept && self.document.is_some() && self.viewport_change_level() == DamageLevel::Style
        {
            self.damage.escalate(DamageLevel::Style);
            self.note_invalidate("viewport");
            self.pipeline_cache = None;
            self.scene_cache = None;
            self.tile_budget.reset();
            self.raster_dirty = false;
        }
        // A layout viewport of the same size can be shown at another scale (a screen of the same
        // shape at another size), and the tiles kept above are then drawn at the wrong one. A new
        // size was laid out again at the new scale already.
        if layout_kept {
            self.drop_tiles_drawn_at_another_scale(drawn_at);
        }
    }

    /// Answer `@media`, `light-dark()` and the engine-drawn controls with `overrides` over the
    /// user's settings from now on, and style the page again under them. A page a resident
    /// renderer retains is styled again there, as for a resize at the size it has.
    pub fn set_media_overrides(&mut self, overrides: crate::tab::MediaOverrides) {
        if self.media_overrides == overrides {
            return;
        }
        self.media_overrides = overrides;
        self.restyle_for_media();
    }

    /// Let the page see `dpr` as its device pixel ratio from now on instead of the tab's display
    /// scale, and style it again under it. `None`, or a ratio that is not finite or not above 0,
    /// goes back to the display scale. Tiles are still drawn at the raster scale.
    pub fn set_device_pixel_ratio(&mut self, dpr: Option<f32>) {
        let dpr = dpr.filter(|dpr| dpr.is_finite() && *dpr > 0.0);
        if self.dpr_override == dpr {
            return;
        }
        self.dpr_override = dpr;
        self.restyle_for_media();
    }

    /// Style the page again under the tab's media environment, which just changed. A page a
    /// resident renderer retains is styled again there, as for a resize at the size it has.
    fn restyle_for_media(&mut self) {
        if self.document.is_none() && self.document_source.is_none() {
            return;
        }
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        if self.try_remote_resize() {
            self.note_invalidate("media");
            return;
        }
        // A restyle whatever the fingerprint says: it does not see `light-dark()`.
        self.damage.escalate(DamageLevel::Style);
        self.note_invalidate("media");
        self.pipeline_cache = None;
        self.scene_cache = None;
        self.tile_budget.reset();
        self.raster_dirty = false;
    }

    /// The layout viewport for the current screen and document.
    ///
    /// Only a document parsed here has its `<meta>` read; a page a renderer process lays out
    /// keeps the screen's size until that process reports the tag. No mobile embedder runs
    /// renderer processes today (Android has none).
    fn resolve_page_scale(&self) -> PageScale {
        let (width, height) = (self.device_viewport.width, self.device_viewport.height);
        if self.document.is_none() || !self.mobile_viewport() {
            return PageScale::identity(width, height);
        }
        PageScale::resolve(width, height, self.viewport_meta.as_ref())
    }

    /// Whether the embedder asked for mobile viewport handling (`useragent.viewport.mobile`).
    fn mobile_viewport(&self) -> bool {
        self.config_store.get_bool("useragent.viewport.mobile")
    }

    /// Whether the layout viewport came from the page's viewport `<meta>`, and so may be zoomed
    /// into: mobile viewport handling, on a document parsed here.
    pub(crate) fn mobile_layout(&self) -> bool {
        self.document.is_some() && self.mobile_viewport()
    }

    /// How the layout viewport was made from the screen, and the scale the embedder shows it at.
    pub fn page_scale(&self) -> PageScale {
        self.page_scale
    }

    /// Update the scroll offset without triggering a full re-layout.
    /// The next composite will shift tiles by (x, y).
    pub fn set_scroll(&mut self, x: f64, y: f64) {
        let x = x.max(0.0);
        let max_y = self
            .active_page_height()
            .map(|ph| (ph - self.viewport.height as f64).max(0.0))
            .unwrap_or(f64::MAX);
        let y = y.max(0.0).min(max_y);
        // A move that leaves the page on the same device pixel is no visible change. Callers
        // on most paths pass whole CSS pixels; the GPU tile path passes exact offsets, and moves
        // in device-pixel steps. Compared as rendered positions, not as a distance: a move of
        // less than a device pixel can still cross a rounding boundary. Zoomed in, a device
        // pixel is a smaller part of a CSS one.
        let dpr = self.raster_scale().max(self.scroll_scale);
        let device = |v: f64| (v * dpr).round();
        if device(self.scroll_x) == device(x) && device(self.scroll_y) == device(y) {
            return;
        }
        self.scroll_x = x;
        self.scroll_y = y;
        self.scroll_dirty = true;
        // Compositing cannot conjure up tiles that were never rastered or were evicted, so ask
        // for a window extension rather than a full (re-laying-out) render.
        if self.tile_budget.needs_rerender(self.page_view(), self.page_size()) {
            self.raster_dirty = true;
        }
    }

    /// Pull the scroll offset back onto a page laid out `page_height` tall, as `set_scroll`
    /// would have clamped it: a relayout can make the page shorter than the offset, and the
    /// window rastered there then holds nothing. An offset that still fits is kept. True when
    /// the offset moved.
    fn clamp_scroll_to(&mut self, page_height: f64) -> bool {
        self.clamp_scroll_within(page_height, self.viewport.height as f64)
    }

    /// `clamp_scroll_to` for a page laid out in a viewport `viewport_height` tall, which a
    /// resize may have left behind since.
    fn clamp_scroll_within(&mut self, page_height: f64, viewport_height: f64) -> bool {
        let max_y = (page_height - viewport_height).max(0.0);
        if self.scroll_y <= max_y {
            return false;
        }
        self.scroll_y = max_y;
        self.scroll_clamped = true;
        true
    }

    /// Whether a relayout moved the scroll offset since the last call: see `clamp_scroll_to`.
    pub fn take_scroll_clamped(&mut self) -> bool {
        std::mem::take(&mut self.scroll_clamped)
    }

    /// The viewport in page space, at the current scroll position.
    fn page_view(&self) -> PipelineRect {
        self.view_at(self.scroll_x, self.scroll_y)
    }

    /// The viewport in page space, scrolled to `(x, y)`.
    fn view_at(&self, x: f64, y: f64) -> PipelineRect {
        PipelineRect::new(x, y, self.viewport.width as f64, self.viewport.height as f64)
    }

    fn page_size(&self) -> PipelineDimension {
        PipelineDimension::new(self.page_width(), self.active_page_height().unwrap_or(0.0))
    }

    /// How many device pixels a CSS pixel of the page is drawn over, when that is more than the
    /// raster scale: a zoomed-in page shows a scroll the raster scale would round away.
    pub fn set_scroll_scale(&mut self, scale: f64) {
        self.scroll_scale = if scale.is_finite() { scale } else { 1.0 };
    }

    /// Reset scroll to the top (called on navigation).
    pub fn reset_scroll(&mut self) {
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
    }

    #[inline]
    pub fn viewport(&self) -> &Viewport {
        &self.viewport
    }

    /// The device description that `@media` conditions - and viewport-relative units - resolve
    /// against for this tab. Rebuilt per style pass rather than cached, so a settings change
    /// takes effect on the next render without any invalidation plumbing.
    ///
    /// `width`/`height` are the layout viewport. `device-width`/`device-height` are the surface
    /// the embedder renders into: the engine is never told the size of the screen itself, which
    /// makes the legacy `device-*` features behave like their modern counterparts on a desktop,
    /// the right answer for a maximised window and a harmless one otherwise. With mobile viewport
    /// handling the two differ, as on a phone: a page laid out at 980px still sees the screen's
    /// 360 as its `device-width`.
    ///
    /// The user's preferences come from the settings, with the tab's
    /// [`MediaOverrides`](crate::tab::MediaOverrides) over them.
    pub(crate) fn media_environment(&self) -> MediaEnvironment {
        let overrides = self.media_overrides;
        let color_scheme = overrides.color_scheme.unwrap_or_else(|| {
            match self.config_store.get_string("renderer.prefers_color_scheme").as_str() {
                "dark" => ColorScheme::Dark,
                _ => ColorScheme::Light,
            }
        });
        let reduced_motion = overrides.reduced_motion.unwrap_or_else(|| {
            if self.config_store.get_bool("renderer.prefers_reduced_motion") {
                ReducedMotion::Reduce
            } else {
                ReducedMotion::NoPreference
            }
        });
        // The tab's override, else the scale the tab is shown at, page zoom included, as
        // browsers report a zoomed page's `devicePixelRatio`. Not the fit of a page laid out
        // wider than the screen, which is left out as pinch zoom is.
        let dpr = self.dpr_override.unwrap_or(self.display_scale() as f32);

        let forced_colors = overrides.forced_colors.unwrap_or(ForcedColors::None);
        // With forced colors, `prefers-contrast` must match more, less or custom (Media
        // Queries 5, 12.4); a palette nothing says more about is custom.
        let contrast = match (overrides.contrast.unwrap_or(Contrast::NoPreference), forced_colors) {
            (Contrast::NoPreference, ForcedColors::Active) => Contrast::Custom,
            (contrast, _) => contrast,
        };

        MediaEnvironment {
            width: self.viewport.width as f32,
            height: self.viewport.height as f32,
            device_width: self.device_viewport.width as f32,
            device_height: self.device_viewport.height as f32,
            device_pixel_ratio: dpr,
            media_type: overrides.media_type.unwrap_or(MediaType::Screen),
            color_scheme,
            reduced_motion,
            contrast,
            forced_colors,
            // the document's own flag, not the tab's setting now: it is what the parser went by
            scripting: self.document.as_ref().is_some_and(|doc| doc.scripting_enabled()),
        }
    }

    #[inline]
    /// Attribute this context's pipeline timings to `scope` (one navigation).
    pub(crate) fn set_timing_scope(&mut self, scope: Option<gosub_shared::timing::ScopeId>) {
        self.timing_scope = scope;
    }

    pub fn scene_epoch(&self) -> u64 {
        self.scene_epoch
    }

    /// Force a full rebuild on the next frame. Embedders use this when something outside the
    /// engine's knowledge changed; internal callers should record the narrowest [`Damage`] they
    /// can instead.
    pub fn invalidate_render(&mut self) {
        self.damage.rebuild();
    }

    /// The damage a viewport resize causes.
    ///
    /// Boxes always move, so layout is the floor. Styles only go stale when the resize changes
    /// what the cascade would produce - a `@media` condition flipping, or viewport-relative
    /// units resolving differently - which [`Self::style_environment_fingerprint`] detects.
    fn viewport_change_level(&self) -> DamageLevel {
        match (self.style_environment_fingerprint(), self.style_fingerprint) {
            // Same environment: no `@media` condition flipped and no sheet reads the viewport,
            // so every cached computed style is still correct. Nothing that feeds the layout
            // tree changed either - percentages and `auto` reach taffy unresolved - so the tree
            // itself stands and only its geometry has to be recomputed.
            (Some(new), Some(old)) if new == old => DamageLevel::Geometry,
            _ => DamageLevel::Style,
        }
    }

    /// Hash the style-relevant environment for the *current* viewport.
    ///
    /// Installs that environment on the way, because the fingerprint has to be read under the
    /// one the next frame will use; `pipeline_build_cache` installs the same value again
    /// before it computes anything.
    fn style_environment_fingerprint(&self) -> Option<u64> {
        let doc = self.document.as_ref()?;
        install_media_environment(self.media_environment());
        <C::CssSystem as CssSystem>::style_environment_fingerprint(doc.stylesheets())
    }

    /// Poll whether a background media fetch (e.g. an image download started during layout) has
    /// completed since the last call. When it has, the cached layout is stale, so mark the render
    /// dirty and report `true` so the caller can also wake its own draw loop. The completion flag
    /// is consumed (cleared) by this call.
    pub fn poll_media_completed(&mut self) -> bool {
        if self.media_store.take_completed() {
            self.note_invalidate("media");
            // The image's intrinsic size may only now be known, so boxes can move - but no
            // selector's answer changed, so cached styles stay valid.
            self.damage.escalate(DamageLevel::Layout);
            // Cached tile pixels must go too. A tile's key hashes the media id and box, not
            // whether the media had loaded, so a tile rasterized before an image with a fixed
            // size arrived keeps its key afterwards and would be reused without the image.
            if let Some(cache) = self.pipeline_cache.as_mut() {
                cache.tile_pixel_cache.clear();
            }
            true
        } else {
            false
        }
    }

    /// The adapter this frame's render tree is built from, with its style cache invalidated to
    /// exactly the extent the accumulated damage calls for.
    ///
    /// The adapter carries the per-node computed-style cache, so it is kept across frames: it
    /// used to be rebuilt on every pass, which threw every cached style away and made a resize
    /// restyle the whole document even when nothing about the cascade had changed. A new
    /// document drops it (see [`Self::set_document`]).
    fn prepare_adapter(&mut self) -> Option<Arc<GosubDocumentAdapter<C>>> {
        let adapter = match &self.document_adapter {
            Some(adapter) => Arc::clone(adapter),
            None => {
                let doc = self.document.as_ref()?;
                let adapter = Arc::new(GosubDocumentAdapter::<C>::new(Arc::clone(doc)));
                adapter.set_interaction(InteractionSnapshot::new::<C>(&self.interaction, doc));
                self.document_adapter = Some(Arc::clone(&adapter));
                adapter
            }
        };

        Some(adapter)
    }

    /// Hand the adapter the interaction state as it is now, read against the tree as it is now:
    /// what this pass styles and paints with. Entries for deleted nodes are dropped here.
    /// Every pass goes through here first: [`Self::refresh_pipeline_cache`] for the tiles
    /// (full, raster window, paint-only) and [`Self::rebuild_scene_cache_if_needed`] for the
    /// GPU scene.
    fn sync_interaction(&mut self) {
        let Some(doc) = &self.document else {
            return;
        };
        self.interaction.prune::<C>(doc);
        if let Some(adapter) = &self.document_adapter {
            adapter.set_interaction(InteractionSnapshot::new::<C>(&self.interaction, doc));
        }
    }

    /// Drop exactly as much of the cached computed styles as the accumulated damage requires.
    ///
    /// Runs on *every* frame that rebuilds, including the geometry-only path. That path does not
    /// re-read styles for layout - it reuses the taffy tree - but painting still reads them, so
    /// a `:hover` change landing in the same frame as a resize would otherwise repaint from a
    /// stale cache.
    fn invalidate_damaged_styles(&mut self) {
        let Some(adapter) = self.document_adapter.as_ref() else {
            return;
        };
        if self.damage.level().needs_restyle() {
            // The cascade would answer differently now, so nothing cached survives.
            adapter.clear_style_cache();
        } else {
            // Only what the damage names needs re-evaluating; everything else keeps its styles.
            adapter.invalidate_style_for_nodes(self.damage.nodes());
        }
    }

    /// Stages 1-3: produce this frame's layer list, and the page height that falls out of it.
    ///
    /// Two paths. When the damage is only [`DamageLevel::Geometry`] and a layout tree is
    /// retained, taffy is re-run over that tree - skipping the render-tree build and the tree
    /// construction inside layout, which together are the larger half of the pipeline. Anything
    /// stronger rebuilds from the document.
    fn build_layer_list(&mut self, media_env: MediaEnvironment) -> Option<(Arc<LayerList>, f64)> {
        // Install the environment that `@media` conditions and viewport-relative CSS units
        // (vw/vh/vmin/vmax, incl. inside clamp()) resolve against. Must precede parse(), which
        // computes styles for display:none filtering.
        install_media_environment(media_env);
        // Before anything is measured: a web font whose condition now holds is set in from here.
        let _ = self.register_deferred_fonts();
        self.invalidate_damaged_styles();

        let vp_dim = if self.viewport.width > 0 && self.viewport.height > 0 {
            Some(PipelineDimension::new(
                self.viewport.width as f64,
                self.viewport.height as f64,
            ))
        } else {
            None
        };

        if !self.damage.level().needs_layout_tree() {
            if let Some(retained) = self.retained_layout.as_mut() {
                let ts2 = timing_start!(gosub_shared::timing::Timing::PipelineLayout);
                // Free while nothing else holds the tree, which is why the caller drops the
                // previous frame's caches first: they are what would otherwise share it.
                let tree = Arc::make_mut(&mut retained.layout_tree);
                retained.layouter.relayout(tree, vp_dim);
                timing_stop!(ts2);

                let layout_tree = Arc::clone(&retained.layout_tree);
                let page_height = layout_tree.root_dimension.height;
                let ts3 = timing_start!(gosub_shared::timing::Timing::PipelineLayering);
                let layer_list = Arc::new(LayerList::new(layout_tree));
                timing_stop!(ts3);
                return Some((layer_list, page_height));
            }
        }

        let adapter = self.prepare_adapter()?;

        // Stage 1: render tree
        let ts1 = timing_start!(gosub_shared::timing::Timing::PipelineRenderTree);
        let mut render_tree = RenderTree::new(adapter);
        if let Err(e) = render_tree.parse() {
            // The layouter tolerates a tree without a root; the frame degrades to empty.
            log::error!("Failed to build render tree: {e}");
        }
        timing_stop!(ts1);

        // Stage 2: layout
        let ts2 = timing_start!(gosub_shared::timing::Timing::PipelineLayout);
        // Share the rasterizer's font system so layout and rendering measure/draw against the
        // same font collection (and it's created once, not per layout pass). Backends without a
        // FontSystem (null, Cairo/Pango) fall back to the layouter's own instance.
        let mut layouter = match self.rasterizer.as_deref().and_then(|r| r.font_system()) {
            Some(font_system) => TaffyLayouter::with_font_system(font_system),
            None => TaffyLayouter::new(),
        };
        // Share the persistent media store so resources loaded during layout are visible to the
        // rasterizer (which resolves them by id). Otherwise every image renders as a placeholder.
        layouter.set_media_store(Arc::clone(&self.media_store));
        let layout_tree = Arc::new(layouter.layout(render_tree, vp_dim, 1.0));
        timing_stop!(ts2);

        let page_height = layout_tree.root_dimension.height;
        self.retained_layout = Some(RetainedLayout {
            layouter,
            layout_tree: Arc::clone(&layout_tree),
        });

        // Stage 3: layering
        let ts3 = timing_start!(gosub_shared::timing::Timing::PipelineLayering);
        let layer_list = Arc::new(LayerList::new(layout_tree));
        timing_stop!(ts3);
        Some((layer_list, page_height))
    }

    /// Full pipeline rebuild (stages 1–6): re-tiles and re-rasterizes the whole page,
    /// carrying over the previous tile-pixel cache, then clears the content dirty flags.
    /// Shared by [`Self::rebuild_pipeline_cache_if_needed`] and
    /// [`Self::rebuild_render_list_if_needed`].
    fn rebuild_full_pipeline(&mut self) {
        self.content_generation = self.content_generation.wrapping_add(1);
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        if self.remote_render_active() {
            let rendered_at = (self.scroll_x, self.scroll_y);
            match self.try_remote_pipeline() {
                Ok(()) => {
                    // Every tile is live again; an earlier in-process render may have evicted some.
                    // Remote pages are otherwise unbudgeted: their pixels are shared with the
                    // tile memory that makes re-renders incremental, so evicting here frees nothing.
                    self.tile_budget.note_full_raster();
                    self.raster_dirty = false;
                    self.damage = Damage::none();
                    // A resident renderer rasterized only the window around the
                    // viewport; scrolling past it asks for more (`try_remote_scroll`).
                    // A page that came back shorter than the offset it was rendered
                    // at moves the offset onto it, and the window there is asked for.
                    // A one-shot renderer drew the whole page.
                    let resident = matches!(self.remote_renderer, Some(RemoteRenderer::Resident { .. }));
                    if self.active_page_height().is_some_and(|h| self.clamp_scroll_to(h)) && resident {
                        self.note_pass_window(rendered_at);
                    } else {
                        self.note_rastered_window();
                    }
                    return;
                }
                // Isolation is on: page content does not get to run in this
                // process just because the process meant for it is gone. The
                // tab shows nothing until a render succeeds again; the worker
                // reports the failure. Internal pages are the engine's own and
                // may still render here.
                Err(error) if !self.is_internal_page() => {
                    log::error!("out-of-process render failed ({error}); not rendering this page in-process");
                    self.pipeline_cache = None;
                    self.remote_failure = Some(error);
                    self.raster_dirty = false;
                    self.damage = Damage::none();
                    return;
                }
                Err(error) => {
                    log::warn!("out-of-process render of an internal page failed ({error}); rendering it in-process");
                }
            }
        }
        // `pipeline_build_cache` is synchronous - no await can move this work to another
        // thread mid-flight - so a thread-local scope attributes every span it records,
        // including the rasterizer's (whose timers run on this thread, outside its rayon
        // par_iter), to the navigation that owns the document.
        let _scope = self.timing_scope.map(gosub_shared::timing::enter_scope);

        let media_env = self.media_environment();

        // Drop the previous frame's cache before laying out, keeping only its pixels. It holds
        // the other handle on the retained layout tree, and a geometry-only pass has to be the
        // sole owner or `Arc::make_mut` copies the whole tree instead of reusing it.
        let prev_tile_cache = self
            .pipeline_cache
            .take()
            .map(|mut c| std::mem::take(&mut c.tile_pixel_cache))
            .unwrap_or_default();

        if let Some((layer_list, page_height)) = self.build_layer_list(media_env) {
            // Before the window is chosen: it is rastered around the offset.
            self.clamp_scroll_to(page_height);
            self.pipeline_cache = Some(pipeline_build_cache(
                layer_list,
                page_height,
                &self.viewport,
                (self.scroll_x, self.scroll_y),
                self.rasterizer.as_deref(),
                self.raster_strategy,
                prev_tile_cache,
                self.media_store.clone(),
                self.config_store.get_uint("renderer.tile.size") as f64,
                self.raster_scale(),
            ));
        }
        self.note_rastered_window();
        self.enforce_tile_budget(true);
        self.raster_dirty = false;
        // Everything the damage described has now been redone, and the styles in the cache
        // were computed under this environment.
        self.damage = Damage::none();
        self.style_fingerprint = self.style_environment_fingerprint();
    }

    /// Extend the raster window around the current scroll position, re-using the cached layout.
    /// Falls back to a full rebuild when there is no cache to extend.
    fn extend_raster_window(&mut self) {
        let Some(old_cache) = self.pipeline_cache.take() else {
            self.rebuild_full_pipeline();
            return;
        };
        let PipelineCache {
            layer_list,
            tile_list,
            page_height,
            page_width,
            tile_pixel_cache,
            tiles,
            cached_tiles,
            hit_regions,
            fragment_targets,
            scale,
        } = old_cache;

        // A remotely rendered page has no local layer list to re-tile from.
        // A resident renderer retains the page and extends the window on
        // request; any other remote render already covers the whole page, so
        // there is nothing to extend. Either way the cache goes back first.
        let Some(tile_list) = tile_list else {
            self.pipeline_cache = Some(PipelineCache {
                tiles,
                page_height,
                page_width,
                cached_tiles,
                layer_list,
                hit_regions,
                fragment_targets,
                tile_list: None,
                tile_pixel_cache,
                scale,
            });
            // The window is noted when the pass lands (`poll_remote_passes`).
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            self.try_remote_scroll();
            self.raster_dirty = false;
            return;
        };

        // A zoom tile is painted from the page tiles under it, and a cell can reach past the
        // rows those covered. Once the grid moves, what lies there may have tiles, so the cells
        // over the rows it gained are painted again on the next fill.
        let tiled_before = self.zoom_tiles.is_some().then(|| tile_list.tiled_rows());
        self.pipeline_cache = Some(pipeline_extend_raster(
            tile_list,
            page_height,
            tiles,
            &self.viewport,
            (self.scroll_x, self.scroll_y),
            self.rasterizer.as_deref(),
            self.raster_strategy,
            tile_pixel_cache,
            self.media_store.clone(),
            self.config_store.get_uint("renderer.tile.size") as f64,
            self.raster_scale(),
        ));
        let tiled_after = self.pipeline_cache.as_ref().and_then(|c| c.tile_list.as_ref());
        if let (Some(zoom), Some(before), Some(after)) = (self.zoom_tiles.as_mut(), tiled_before, tiled_after) {
            zoom.forget_gained_rows(&before, &after.tiled_rows());
        }
        self.note_rastered_window();
        // Anything evicted that fell back inside the window has just been rastered again.
        self.tile_budget.note_full_raster();
        self.enforce_tile_budget(false);
        self.raster_dirty = false;
    }

    /// Mark every remote pass started so far as being for an older page:
    /// see `remote_epoch`.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn supersede_remote_passes(&self) {
        self.remote_epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// A remote pass rendered the window around `rendered_at`, where the
    /// viewport was when it was asked for. Record that window, not the one
    /// around the viewport now: it may have moved on while the pass ran, and
    /// then what it moved into still needs rendering. Call after
    /// `note_full_raster`, which the check depends on.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn note_pass_window(&mut self, rendered_at: (f64, f64)) {
        if let Some(cache) = self.pipeline_cache.as_ref() {
            let page = PipelineDimension::new(cache.page_width, cache.page_height);
            self.tile_budget
                .note_rastered_window(self.view_at(rendered_at.0, rendered_at.1), page);
        }
        self.recheck_viewport();
    }

    /// A resize pass rasterized the viewport alone, at the scroll position it
    /// was asked for. Record that band, not the usual window: a scroll would
    /// otherwise walk into rows the renderer never produced. The margin is
    /// asked for only once the drag pauses - while another size waits, the
    /// next resize replaces every tile anyway, and a scroll pass in between
    /// would cost what the tight band saved.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn note_resize_band(&mut self, rendered_at: (f64, f64)) {
        if let Some(cache) = self.pipeline_cache.as_ref() {
            let page = PipelineDimension::new(cache.page_width, cache.page_height);
            self.tile_budget
                .note_rastered_band(self.view_at(rendered_at.0, rendered_at.1), page);
        }
        if self.remote_resize_pending.is_none() {
            self.recheck_viewport();
        }
    }

    /// After a remote pass lands: if the viewport now shows what was never
    /// rastered (or was evicted), ask for the window to be extended.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn recheck_viewport(&mut self) {
        if self.tile_budget.needs_rerender(self.page_view(), self.page_size()) {
            self.raster_dirty = true;
        }
    }

    /// Record the window now rastered, so scrolling can tell when it reaches unbaked content.
    fn note_rastered_window(&self) {
        let Some(cache) = self.pipeline_cache.as_ref() else {
            return;
        };
        let page = PipelineDimension::new(cache.page_width, cache.page_height);
        self.tile_budget.note_rastered_window(self.page_view(), page);
    }

    /// Apply the `renderer.tile.cache_budget_bytes` budget to the current pipeline cache, evicting
    /// LRU tiles outside the raster window. `full_raster` marks that every tile in the window was
    /// just re-rasterized, so previously evicted regions are live again.
    fn enforce_tile_budget(&mut self, full_raster: bool) {
        if full_raster {
            self.tile_budget.note_full_raster();
        }
        let view = self.page_view();
        let Some(cache) = self.pipeline_cache.as_mut() else {
            return;
        };
        let scale = cache.scale;
        let budget = self.config_store.get_uint("renderer.tile.cache_budget_bytes");
        let report = self
            .tile_budget
            .enforce(&mut cache.tiles, &mut cache.tile_pixel_cache, view, budget, scale);
        if report.evicted_tiles > 0 {
            // The compositor tile list must not keep evicted pixels alive; rebuild it.
            cache.cached_tiles = Arc::new(cpu_cached_tiles(&cache.tiles));
        }
    }

    /// Whether the current document is one of the engine's own pages.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub(crate) fn is_internal_page(&self) -> bool {
        self.document_url
            .as_ref()
            .is_some_and(|url| matches!(url.scheme(), "gosub" | "about"))
    }

    /// This tab's loader bound to the document it shows, for one render pass:
    /// every request the pass makes is then judged as that document's, even
    /// one answered after the tab has moved on to loading another.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn loader_for_document(&self) -> Arc<dyn crate::net::resource_loader::ResourceLoader> {
        self.loader
            .for_document(
                self.document_url.as_ref(),
                self.document_referrer_policy,
                self.document_navigation,
            )
            .unwrap_or_else(|| Arc::clone(&self.loader))
    }

    /// The reason the last out-of-process render could not happen, once.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn take_remote_failure(&mut self) -> Option<String> {
        self.remote_failure.take()
    }

    /// Render the current document in a renderer process and adopt the result
    /// as this tab's pipeline cache. A resident renderer that turns out to be
    /// dead is replaced and the render tried once more; the error is what
    /// stopped the last attempt.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn try_remote_pipeline(&mut self) -> Result<(), String> {
        // Before the render takes the renderer: a pass waiting for it must
        // find its page superseded rather than run against the new one.
        self.supersede_remote_passes();
        let (Some(remote), Some(source)) = (&self.remote_renderer, &self.document_source) else {
            return Err("no remote renderer or no document source".into());
        };

        // The document's own URL is the renderer's base for relative
        // subresource URLs; about:blank when it has none.
        let page_url = self
            .document_url
            .as_ref()
            .map(|url| url.to_string())
            .unwrap_or_else(|| "about:blank".to_string());
        let viewport = (self.viewport.width as f64, self.viewport.height as f64);
        let started = std::time::Instant::now();
        // What the in-process pipeline would have found in this process: the
        // document the subresource loads are for, and this tab's media
        // preferences, which the renderer has no settings of its own to read.
        let resources = self.tab_resources();
        // The whole exchange blocks on the renderer's socket (and, relaying its
        // subresource requests, on the I/O runtime). Blocking a runtime worker
        // while holding its scheduler core can trap tasks woken into this
        // worker's unstealable LIFO slot - the brokered loader's reply path
        // among them - so hand the core to another thread for the duration.
        let run = || match remote {
            RemoteRenderer::Resident { pool, zone, tab } => {
                let site = url::Url::parse(&page_url)
                    .map(|u| crate::fork_server::site::site_of(&u))
                    .unwrap_or_else(|_| "about:".to_string());
                let renderer = pool.renderer_for(*zone, &site, *tab)?;
                let mut renderer = renderer.lock();
                renderer.navigate_with(
                    source,
                    &page_url,
                    &self.remote_tab,
                    self.remote_document,
                    viewport,
                    (self.scroll_x, self.scroll_y),
                    &resources,
                    &self.remote_tile_memory,
                    self.hover_leaf.map(|id| id.into()),
                    self.remote_scripts,
                )
            }
            RemoteRenderer::ForkServer(server) => server.lock().render_page(
                source,
                &page_url,
                &self.remote_tab,
                viewport,
                &resources,
                &self.remote_tile_memory,
                self.hover_leaf.map(|id| id.into()),
            ),
            RemoteRenderer::ExecPerRender => crate::render_process::client::render_page(
                source,
                &page_url,
                &self.remote_tab,
                viewport,
                &resources,
                &self.remote_tile_memory,
                self.hover_leaf.map(|id| id.into()),
            ),
        };
        let blocking = |f: &dyn Fn() -> anyhow::Result<crate::fork_server::client::RenderedPage>| {
            match tokio::runtime::Handle::try_current() {
                Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                    tokio::task::block_in_place(f)
                }
                _ => f(),
            }
        };
        let mut result = blocking(&run);
        if let (Err(e), RemoteRenderer::Resident { .. }) = (&result, remote) {
            // The pool replaces a renderer it finds dead on the next request.
            log::warn!("out-of-process render failed ({e}); retrying in a fresh renderer");
            result = blocking(&run);
        }
        match result {
            Ok(page) => {
                report_remote_pass(
                    "remote.navigate",
                    &self.remote_tab,
                    &page_url,
                    self.scroll_y,
                    &page,
                    started.elapsed(),
                );
                // A pass still in flight belongs to the page this replaced
                // (superseded before the render began).
                self.remote_inflight = None;
                self.remote_hover_pending = false;
                self.remote_resize_pending = None;
                self.adopt_remote_page(page, self.raster_scale());
                // the document is in its renderer now, and scripts can be sent to it
                self.remote_page_ready = true;
                self.remote_page_lost.store(0, std::sync::atomic::Ordering::Release);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// Whether, and within what limits, the renderer runs the scripts of the documents
    /// this tab loads from now on.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn set_remote_scripts(&mut self, scripts: Option<crate::fork_server::protocol::ScriptSettings>) {
        self.remote_scripts = scripts;
    }

    /// What the document's scripts reported while a renderer loaded it, once.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn take_remote_script_reports(&mut self) -> Vec<crate::fork_server::protocol::ScriptReport> {
        std::mem::take(&mut self.remote_script_reports)
    }

    /// Whether a renderer has loaded the current document.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn remote_page_ready(&self) -> bool {
        self.remote_page_ready
    }

    /// A script found that the renderer no longer holds this tab's page: mark it for a
    /// full render, which loads it there again. Call before sending the next script.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn reload_lost_remote_page(&mut self) {
        let lost_under = self.remote_page_lost.swap(0, std::sync::atomic::Ordering::AcqRel);
        // a page that has been replaced since is not the one that was lost
        if lost_under == self.remote_epoch().wrapping_add(1) {
            log::warn!("resident renderer has no retained page for this tab; rendering it again");
            self.remote_page_ready = false;
            // Whatever input waited was for that page.
            self.remote_input_queue.clear();
            self.damage.rebuild();
        }
    }

    /// Counts the documents and full renders a renderer was asked for. What a pass or a
    /// script started under an earlier count is about a page that is gone.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn remote_epoch(&self) -> u64 {
        self.remote_epoch.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Run `source` in this tab's document in its resident renderer, for at most
    /// `max_run_ms`. `done` gets [`Self::remote_epoch`] as it was when the script was
    /// queued and what the script reported - console lines, then its value or its error -
    /// or why it did not run; on another thread. Scripts run in the order they are given.
    /// `Err` when the script could not be queued at all; `done` is not called then.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn remote_execute_script(
        &mut self,
        source: String,
        max_run_ms: u64,
        done: RemoteScriptDone,
    ) -> Result<(), String> {
        let (Some(RemoteRenderer::Resident { pool, zone, tab }), Some(page_url)) = (
            &self.remote_renderer,
            self.document_url.as_ref().map(|url| url.to_string()),
        ) else {
            return Err("this tab has no renderer that runs scripts".to_owned());
        };
        if !self.remote_page_ready {
            return Err("the page is not loaded in its renderer".to_owned());
        }
        let (pool, zone, tab) = (Arc::clone(pool), *zone, *tab);
        let epoch = Arc::clone(&self.remote_epoch);
        let started_for = epoch.load(std::sync::atomic::Ordering::Acquire);
        let remote_tab = self.remote_tab.clone();
        let resources = self.tab_resources();
        let lost = Arc::clone(&self.remote_page_lost);
        let job: RemoteScriptJob = Box::new(move || {
            let result = (|| {
                let site = url::Url::parse(&page_url)
                    .map(|u| crate::fork_server::site::site_of(&u))
                    .unwrap_or_else(|_| "about:".to_string());
                let current = || epoch.load(std::sync::atomic::Ordering::Acquire) == started_for;
                let renderer = pool.renderer_for_live(zone, &site, tab, &current)?;
                let mut renderer = renderer.lock();
                // the renderer has loaded another document for this tab since, or is about to
                if !current() {
                    anyhow::bail!("the page was replaced before the script could run");
                }
                let reports = renderer.execute_script(&remote_tab, &source, max_run_ms, &resources);
                // The script did not run. It is not sent again; the next one finds the
                // page loaded.
                if matches!(&reports, Err(e) if e.is::<crate::fork_server::client::PageNotRetained>()) {
                    lost.store(started_for.wrapping_add(1), std::sync::atomic::Ordering::Release);
                }
                reports
            })();
            done(started_for, result.map_err(|e| e.to_string()));
        });

        // One thread per tab, so the scripts reach the renderer in the order they came.
        let job = match &self.remote_script_queue {
            Some(queue) => match queue.send(job) {
                Ok(()) => return Ok(()),
                // the thread is gone; the job comes back for a new one
                Err(std::sync::mpsc::SendError(job)) => job,
            },
            None => job,
        };
        let (queue, jobs) = std::sync::mpsc::channel::<RemoteScriptJob>();
        std::thread::Builder::new()
            .name("gosub-remote-script".into())
            .spawn(move || {
                for job in jobs {
                    job();
                }
            })
            .map_err(|e| format!("could not start the remote script thread: {e}"))?;
        queue
            .send(job)
            .map_err(|_| "the remote script thread ended at once".to_owned())?;
        self.remote_script_queue = Some(queue);
        Ok(())
    }

    /// A whole page from a renderer, its tiles drawn at `scale`, replaces what this tab holds.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn adopt_remote_page(&mut self, page: crate::fork_server::client::RenderedPage, scale: f64) {
        // This page's tiles are exactly what came back: what an
        // earlier page of this tab kept cannot help it.
        self.remote_tile_memory
            .replace_with(page.tiles.into_iter().map(kept_tile));
        self.remote_layer_order = page.summary.layer_order.clone();
        self.remote_document_meta = Some((page.summary.title.clone(), page.summary.favicon.clone()));
        if let Some(diagnostics) = &page.summary.diagnostics {
            self.remote_diagnostics = Some(diagnostics.clone());
        }
        let baked = self.remote_tile_memory.baked_tiles(&self.remote_layer_order);
        let cached_tiles = Arc::new(gosub_render_pipeline::rasterizer::cpu_cached_tiles(&baked));
        self.pipeline_cache = Some(PipelineCache {
            tiles: baked,
            page_height: page.summary.page_height,
            page_width: page.summary.page_width,
            cached_tiles,
            layer_list: None,
            hit_regions: page.hit_regions,
            fragment_targets: page.summary.fragment_targets,
            tile_list: None,
            tile_pixel_cache: Default::default(),
            scale,
        });
        // A whole page's render may say where autofocus put the focus; nothing else a
        // renderer asks for is taken from a pass no input produced.
        let unprompted = InputProvenance {
            pointer: false,
            chord: ClipboardChord::None,
        };
        self.remote_effects.extend(
            page.effects
                .into_iter()
                .filter(|effect| matches!(effect, crate::fork_server::protocol::Effect::Focus { .. }))
                .map(|effect| (unprompted, effect)),
        );
        self.remote_script_reports.extend(page.scripts);
    }

    /// The viewport moved on a page a resident renderer retains: fetch what
    /// came into its raster window and merge it into this tab's tiles.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn try_remote_scroll(&mut self) -> bool {
        self.try_remote_pass(RemotePass::Scroll)
    }

    /// The pointer moved on a page a resident renderer retains: fetch the
    /// tiles it repainted and merge them.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn try_remote_hover(&mut self) -> bool {
        self.try_remote_pass(RemotePass::Hover)
    }

    /// What a render in a renderer process gets from this tab: its subresource
    /// loads, and its media environment, taken here on the tab's thread.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn tab_resources(&self) -> crate::fork_server::client::TabResources {
        crate::fork_server::client::TabResources {
            loader: self.loader_for_document(),
            media: Arc::clone(&self.remote_media),
            prefs: crate::fork_server::protocol::MediaPrefs::of(&self.media_environment()),
            raster_scale: self.raster_scale(),
        }
    }

    /// The viewport of a page a resident renderer retains changed size, or its
    /// media did: have the renderer lay it out again at the current size, under
    /// the tab's current media, and ship what changed.
    /// Sizes that arrive while a pass is in flight keep only the latest.
    /// False when this tab holds no remotely rendered page, so the caller
    /// takes the in-process path.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn try_remote_resize(&mut self) -> bool {
        if !self.remote_input_available() || !self.holds_remote_page() {
            return false;
        }
        let size = (self.viewport.width as f64, self.viewport.height as f64);
        self.try_remote_pass(RemotePass::Resize(size))
    }

    /// Whether what this tab composites came from a renderer: a page it
    /// adopted, which the renderer still has to answer for.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn holds_remote_page(&self) -> bool {
        self.pipeline_cache
            .as_ref()
            .is_some_and(|cache| cache.layer_list.is_none())
    }

    /// Start one incremental exchange with the resident renderer on its own
    /// thread, so this tab keeps compositing what it holds meanwhile; the
    /// result is merged by [`Self::poll_remote_passes`]. One pass at a time:
    /// a hover arriving mid-flight is remembered and issued afterwards, a
    /// scroll is re-checked against the window the pass delivers. False when
    /// this tab has no resident renderer.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn try_remote_pass(&mut self, what: RemotePass) -> bool {
        let Some(RemoteRenderer::Resident { pool, zone, tab }) = &self.remote_renderer else {
            return false;
        };
        if self.remote_inflight.is_some() {
            match what {
                RemotePass::Hover => self.remote_hover_pending = true,
                RemotePass::Input(event, scroll) => self.queue_remote_input(event, scroll),
                RemotePass::Resize(size) => self.remote_resize_pending = Some(size),
                RemotePass::Scroll | RemotePass::Media => {}
            }
            return true;
        }
        let kind = what.kind();
        let Some(page_url) = self.document_url.as_ref().map(|url| url.to_string()) else {
            return false;
        };

        let (pool, zone, tab) = (Arc::clone(pool), *zone, *tab);
        let epoch = Arc::clone(&self.remote_epoch);
        let started_for = epoch.load(std::sync::atomic::Ordering::Acquire);
        let remote_tab = self.remote_tab.clone();
        let resources = self.tab_resources();
        let scroll = match &what {
            // Measured against the viewport the event was sent for, which the
            // page may have scrolled away from since.
            RemotePass::Input(_, scroll) => *scroll,
            _ => (self.scroll_x, self.scroll_y),
        };
        let viewport_height = match &what {
            RemotePass::Resize((_, height)) => *height,
            _ => self.viewport.height as f64,
        };
        let held_scale = self.pipeline_cache.as_ref().map(|cache| cache.scale);
        let scale = match &what {
            RemotePass::Resize(_) => resources.raster_scale,
            _ => held_scale.unwrap_or(resources.raster_scale),
        };
        let hovered = self.hover_leaf.map(|id| id.into());
        let url = page_url.clone();
        // A pass that lays the page out again ships it by content hash against what this
        // tab holds; the other passes never answer `TileUnchanged`, so they look nothing up.
        // Tiles drawn at another scale are never the same tiles, whatever their hash says.
        let known = match &what {
            RemotePass::Input(..) | RemotePass::Resize(_) | RemotePass::Media if held_scale == Some(scale) => {
                self.remote_tile_memory.clone()
            }
            _ => crate::fork_server::client::TileMemory::default(),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        // The matching completion event (`remote.<kind>`, with the renderer's own lap
        // times) is reported when the result is merged; this is the live half.
        if crate::telemetry::enabled() {
            crate::telemetry::emit(
                &format!("{}.start", kind.event_kind()),
                serde_json::json!({ "tab": self.remote_tab, "url": page_url }),
            );
        }
        let spawned = std::thread::Builder::new()
            .name("gosub-remote-pass".into())
            .spawn(move || {
                let started = std::time::Instant::now();
                let result = (|| {
                    let site = url::Url::parse(&url)
                        .map(|u| crate::fork_server::site::site_of(&u))
                        .unwrap_or_else(|_| "about:".to_string());
                    let current = || epoch.load(std::sync::atomic::Ordering::Acquire) == started_for;
                    let renderer = pool.renderer_for_live(zone, &site, tab, &current)?;
                    let mut renderer = renderer.lock();
                    // A navigation that took the renderer first has replaced
                    // the page this pass was for: running it now would render
                    // the wrong one.
                    if !current() {
                        anyhow::bail!("superseded by a newer page");
                    }
                    match what {
                        RemotePass::Scroll => renderer.scroll(&remote_tab, scroll, &resources, &known),
                        RemotePass::Hover => renderer.hover(&remote_tab, hovered, &resources, &known),
                        RemotePass::Input(event, _) => renderer.input(&remote_tab, scroll, event, &resources, &known),
                        RemotePass::Resize(size) => renderer.resize(&remote_tab, size, scroll, &resources, &known),
                        // The page laid out again, not built again: what the user did
                        // on it (focus, typed text) stays.
                        RemotePass::Media => renderer.media_landed(&remote_tab, scroll, &resources, &known),
                    }
                })();
                let _ = tx.send((result, started.elapsed()));
            });
        if let Err(e) = spawned {
            log::warn!("could not start a remote {} pass: {e}", kind.event_kind());
            report_remote_pass_ended(
                kind.event_kind(),
                &self.remote_tab,
                &page_url,
                "spawn_failed",
                Some(&e.to_string()),
            );
            return false;
        }
        self.remote_inflight = Some(InflightPass {
            what: kind,
            generation: started_for,
            scroll,
            viewport_height,
            scale,
            page_url,
            rx,
        });
        true
    }

    /// Take in whatever out-of-process work landed: an image the renderer
    /// went without, a finished scroll or hover pass. Called every tick by
    /// the tab worker (cheap when nothing is pending); true when a frame
    /// should follow.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn poll_remote_passes(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;

        let mut changed = false;
        // An image the renderer went without has arrived: render again, once
        // the ones landing right behind it have had a moment to land too.
        if self.remote_media.take_completed() {
            self.remote_media_landed.get_or_insert_with(std::time::Instant::now);
        }
        if self
            .remote_media_landed
            .is_some_and(|since| since.elapsed() >= REMOTE_MEDIA_SETTLE)
            && self.remote_inflight.is_none()
        {
            self.remote_media_landed = None;
            self.note_invalidate("remote-media");
            // Off the tab thread where a resident renderer allows; the
            // blocking full render is the fallback for the other modes.
            if !self.try_remote_pass(RemotePass::Media) {
                self.damage.rebuild();
            }
            changed = true;
        }

        let Some(inflight) = self.remote_inflight.as_ref() else {
            return changed;
        };
        let (result, exchange) = match inflight.rx.try_recv() {
            Ok(landed) => landed,
            Err(TryRecvError::Empty) => return changed,
            // The thread died without answering: treat it as a failed pass.
            Err(TryRecvError::Disconnected) => (
                Err(anyhow::anyhow!("the remote pass thread ended silently")),
                std::time::Duration::ZERO,
            ),
        };
        let Some(inflight) = self.remote_inflight.take() else {
            return changed;
        };
        let stale = inflight.generation != self.remote_epoch.load(std::sync::atomic::Ordering::Acquire);

        match result {
            Ok(page) if !stale => {
                // The renderer no longer has this page (replaced after a
                // crash, or past its retained-page limit): only a full render
                // gets the tiles back.
                if matches!(
                    inflight.what,
                    PassKind::Scroll | PassKind::Hover | PassKind::Input(_) | PassKind::Resize | PassKind::Media
                ) && page.summary.no_page
                {
                    log::warn!("resident renderer has no retained page for this tab; rendering it again");
                    report_remote_pass_ended(
                        inflight.what.event_kind(),
                        &self.remote_tab,
                        &inflight.page_url,
                        "no_page",
                        None,
                    );
                    // Whatever input waited was for that page.
                    self.remote_input_queue.clear();
                    self.damage.rebuild();
                } else if let PassKind::Input(provenance) = inflight.what {
                    report_remote_pass(
                        inflight.what.event_kind(),
                        &self.remote_tab,
                        &inflight.page_url,
                        inflight.scroll.1,
                        &page,
                        exchange,
                    );
                    let relaid = !page.hit_regions.is_empty();
                    let effects = std::mem::take(&mut self.remote_effects);
                    let mut effects = effects;
                    effects.extend(page.effects.iter().cloned().map(|effect| (provenance, effect)));
                    let (regions, page_height, page_width, fragment_targets) = (
                        page.hit_regions.clone(),
                        page.summary.page_height,
                        page.summary.page_width,
                        page.summary.fragment_targets.clone(),
                    );
                    self.merge_remote_pass(page);
                    if relaid {
                        // The page was laid out again: its geometry is new, and a
                        // frame must follow so hit tests stop answering from the old.
                        if let Some(cache) = self.pipeline_cache.as_mut() {
                            cache.hit_regions = regions;
                            cache.page_height = page_height;
                            cache.page_width = page_width;
                            cache.fragment_targets = fragment_targets;
                        }
                        self.clamp_scroll_within(page_height, inflight.viewport_height);
                        self.recheck_viewport();
                    }
                    self.remote_effects = effects;
                    self.scroll_dirty = true;
                } else if matches!(inflight.what, PassKind::Media | PassKind::Resize) {
                    // A whole page, like a navigate: what came back replaces
                    // this tab's tiles and geometry. Both ship it by content
                    // hash, so most of it is what the tab already held.
                    report_remote_pass(
                        inflight.what.event_kind(),
                        &self.remote_tab,
                        &inflight.page_url,
                        inflight.scroll.1,
                        &page,
                        exchange,
                    );
                    self.adopt_remote_page(page, inflight.scale);
                    // Before the window is noted: its recheck asks for the window at an
                    // offset moved onto a page that came back shorter.
                    // Against the viewport it was laid out in: a size that came meanwhile is laid
                    // out next, and clamps against its own page.
                    if let Some(page_height) = self.active_page_height() {
                        self.clamp_scroll_within(page_height, inflight.viewport_height);
                    }
                    self.tile_budget.note_full_raster();
                    if matches!(inflight.what, PassKind::Resize) {
                        self.note_resize_band(inflight.scroll);
                    } else {
                        self.note_pass_window(inflight.scroll);
                    }
                    self.scroll_dirty = true;
                } else {
                    report_remote_pass(
                        inflight.what.event_kind(),
                        &self.remote_tab,
                        &inflight.page_url,
                        inflight.scroll.1,
                        &page,
                        exchange,
                    );
                    self.merge_remote_pass(page);
                    if matches!(inflight.what, PassKind::Scroll) {
                        // Before the check: a fresh raster makes evicted regions live again.
                        self.tile_budget.note_full_raster();
                        self.note_pass_window(inflight.scroll);
                    } else {
                        // A hover renders no new window, but a scroll that
                        // came while it ran was not issued (one pass at a
                        // time): whether that left the viewport short is
                        // only known now.
                        self.recheck_viewport();
                    }
                    // A frame with the merged tiles, even if the view is still.
                    self.scroll_dirty = true;
                }
            }
            // A result for a page this tab has since left: nothing to merge.
            Ok(_) => report_remote_pass_ended(
                inflight.what.event_kind(),
                &self.remote_tab,
                &inflight.page_url,
                "stale",
                None,
            ),
            Err(e) => {
                log::warn!(
                    "out-of-process {} render failed ({e}); rendering this page again",
                    inflight.what.event_kind()
                );
                report_remote_pass_ended(
                    inflight.what.event_kind(),
                    &self.remote_tab,
                    &inflight.page_url,
                    if stale { "stale" } else { "failed" },
                    Some(&format!("{e:#}")),
                );
                if !stale {
                    self.damage.rebuild();
                }
            }
        }
        // A size that changed meanwhile goes first: input that waited was
        // measured against a viewport the page is about to be laid out for.
        // Then input: a keystroke is the user's, a hover is cosmetic and is
        // re-raised afterwards.
        if self.remote_inflight.is_none() {
            if let Some(size) = self.remote_resize_pending.take() {
                // The size is not dropped with the pass: what could not be
                // laid out there is laid out here.
                if !self.try_remote_pass(RemotePass::Resize(size)) {
                    self.damage.escalate(self.viewport_change_level());
                }
            }
        }
        if self.remote_inflight.is_none() {
            if let Some((event, scroll)) = self.remote_input_queue.pop_front() {
                self.try_remote_pass(RemotePass::Input(event, scroll));
            }
        }
        if self.remote_hover_pending {
            self.remote_hover_pending = false;
            self.damage.escalate(DamageLevel::Paint);
        }
        true
    }

    /// The user acted on a page a resident renderer retains: send the event
    /// there, or queue it behind the pass in flight. False when this tab does
    /// not render through a resident renderer, so the caller handles the
    /// input in-process as before.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn remote_input(&mut self, event: crate::fork_server::protocol::InputEvent) -> bool {
        if !self.remote_input_available() {
            return false;
        }
        self.try_remote_pass(RemotePass::Input(event, (self.scroll_x, self.scroll_y)))
    }

    /// Whether input goes out of process: a resident renderer retains this
    /// tab's page. An exec'd renderer keeps nothing between renders and gets
    /// none.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn remote_input_available(&self) -> bool {
        matches!(self.remote_renderer, Some(RemoteRenderer::Resident { .. })) && self.remote_render_active()
    }

    /// Queue input behind the pass in flight. Consecutive pointer moves keep
    /// only the last and consecutive wheel notches add up: what matters is
    /// where the pointer is and how far the wheel turned, not every step.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn queue_remote_input(&mut self, event: crate::fork_server::protocol::InputEvent, scroll: (f64, f64)) {
        use crate::fork_server::protocol::InputEvent;
        if let Some((last, last_scroll)) = self.remote_input_queue.back_mut() {
            match (last, &event) {
                (InputEvent::PointerMove { x, y }, InputEvent::PointerMove { x: nx, y: ny }) => {
                    (*x, *y) = (*nx, *ny);
                    *last_scroll = scroll;
                    return;
                }
                (
                    InputEvent::Wheel { x, y, delta_y },
                    InputEvent::Wheel {
                        x: nx,
                        y: ny,
                        delta_y: nd,
                    },
                ) => {
                    (*x, *y) = (*nx, *ny);
                    *delta_y += nd;
                    *last_scroll = scroll;
                    return;
                }
                _ => {}
            }
        }
        self.remote_input_queue.push_back((event, scroll));
    }

    /// What input passes asked of the broker since the last call, each with
    /// what produced it. The tab worker judges every one before acting.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub fn take_remote_effects(&mut self) -> Vec<(InputProvenance, crate::fork_server::protocol::Effect)> {
        std::mem::take(&mut self.remote_effects)
    }

    /// Fold one pass's tiles and evictions into this tab's remote tile set.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn merge_remote_pass(&mut self, page: crate::fork_server::client::RenderedPage) {
        self.remote_tile_memory
            .apply_pass(&page.evicted, page.tiles.into_iter().map(kept_tile));
        if !page.summary.layer_order.is_empty() {
            self.remote_layer_order = page.summary.layer_order;
        }
        let baked = self.remote_tile_memory.baked_tiles(&self.remote_layer_order);
        let Some(cache) = self.pipeline_cache.as_mut() else {
            return;
        };
        cache.cached_tiles = Arc::new(gosub_render_pipeline::rasterizer::cpu_cached_tiles(&baked));
        cache.tiles = baked;
    }

    /// Bring the pipeline cache up to date with whatever damage has accumulated.
    ///
    /// Three tiers, cheapest first:
    /// - **Paint** ([`DamageLevel::Paint`]): reuse the cached layout tree and repaint only the
    ///   tiles the damage rects cover, re-evaluating CSS for the damaged nodes alone. `:hover`
    ///   and `:focus` land here.
    /// - **Raster window**: layout and paint both still hold; the scroll just moved far enough
    ///   that more of the page needs rasterizing.
    /// - **Full pipeline** ([`DamageLevel::Layout`] and above): stages 1-6 over the whole page.
    ///
    /// Shared by [`Self::rebuild_pipeline_cache_if_needed`] and
    /// [`Self::rebuild_render_list_if_needed`] so both backends make the same choice.
    fn refresh_pipeline_cache(&mut self) {
        self.sync_interaction();
        // The tiers that paint without styling (a repaint, a window extension) still draw
        // engine controls in the tab's colour scheme, which they read off this thread.
        install_media_environment(self.media_environment());
        let level = self.damage.level();
        if level.needs_geometry() {
            self.rebuild_full_pipeline();
        } else if self.raster_dirty {
            self.extend_raster_window();
        } else if level == DamageLevel::Paint {
            self.repaint_damaged();
        }
    }

    /// Paint-only repaint: reuse the cached layout tree, skip stages 1-2, and touch only the
    /// tiles the damage covers. Falls back to a full rebuild when there is no cache to reuse.
    fn repaint_damaged(&mut self) {
        let Some(old_cache) = self.pipeline_cache.take() else {
            self.rebuild_full_pipeline();
            return;
        };
        // A remotely rendered page has no layer list to repaint from. A resident renderer
        // retains the page and repaints for us; a one-shot one renders again instead (see
        // `update_hover`).
        let Some(layer_list) = old_cache.layer_list.clone() else {
            self.pipeline_cache = Some(old_cache);
            self.damage = Damage::none();
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            self.try_remote_hover();
            return;
        };
        let PipelineCache {
            page_height,
            tile_pixel_cache: prev_tile_cache,
            tiles: prev_baked_tiles,
            ..
        } = old_cache;

        let damage = self.damage.take();
        // The page's tiles are painted again under the damage, and so are the zoom tiles there.
        if let (Some(zoom), Some(rect)) = (self.zoom_tiles.as_mut(), damage.bounding_rect()) {
            zoom.forget(rect);
        }
        self.pipeline_cache = Some(pipeline_repaint_damaged(
            layer_list,
            page_height,
            prev_baked_tiles,
            damage.bounding_rect(),
            damage.nodes(),
            &self.viewport,
            self.rasterizer.as_deref(),
            self.raster_strategy,
            prev_tile_cache,
            self.media_store.clone(),
            self.config_store.get_uint("renderer.tile.size") as f64,
            self.repaint_band(),
            self.raster_scale(),
        ));
        self.enforce_tile_budget(false);
    }

    /// The tiles a paint-only repaint covers: the window around the viewport, stretched over the
    /// rows last rasterized. Scrolling inside those composites what is baked without another
    /// pass, so a damaged tile there that is not repainted would show stale until then. Rows
    /// rasterized away from the window (a jump not yet followed by its pass) are left out: that
    /// pass re-rasters around the viewport, and stretching to them would tile the gap between.
    fn repaint_band(&self) -> TileBand {
        let vp_h = self.viewport.height as f64;
        let band = window_band(self.scroll_y, vp_h);
        match (band, self.tile_budget.rastered_band()) {
            (TileBand::Rows { lo, hi, vp_h }, Some((rlo, rhi))) if rlo < hi && rhi > lo => TileBand::Rows {
                lo: lo.min(rlo),
                hi: hi.max(rhi),
                vp_h,
            },
            (band, _) => band,
        }
    }

    /// Rebuild stages 1-6 (pipeline cache) if content has changed, without building a display
    /// list. Used by TileCache backends (Cairo, Skia, Vello) which composite tiles directly
    /// on the host thread and never consume the render list.
    pub fn rebuild_pipeline_cache_if_needed(&mut self) {
        if self.damage.is_none() && !self.scroll_dirty && !self.raster_dirty {
            return;
        }
        self.refresh_pipeline_cache();
        self.scroll_dirty = false;
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
    }

    /// Build/refresh the device-agnostic render list if needed.
    ///
    /// Content damage goes through [`Self::refresh_pipeline_cache`], which picks the cheapest
    /// tier that covers it; a scroll-only change re-composites the cached tiles at the new
    /// offset with no layout or rasterization work.
    pub fn rebuild_render_list_if_needed(&mut self) {
        if self.damage.is_none() && !self.scroll_dirty && !self.raster_dirty {
            return;
        }

        self.refresh_pipeline_cache();

        let mut rl = RenderList::default();
        rl.items.push(DisplayItem::Clear {
            color: parse_clear_color(&self.config_store.get_string("renderer.clear_color")),
        });
        if let Some(cache) = &self.pipeline_cache {
            pipeline_composite(
                cache,
                self.scroll_x,
                self.scroll_y,
                self.viewport.width as f64,
                self.viewport.height as f64,
                cache.scale,
                &mut rl,
            );
            self.tile_budget.touch_composited(
                &cache.tiles,
                self.scroll_x,
                self.scroll_y,
                self.viewport.width as f64,
                self.viewport.height as f64,
                cache.scale,
            );
        }
        self.render_list = rl;

        self.scroll_dirty = false;
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
    }

    /// GPU-scene path: rebuild the page's paint-command list when content changed.
    ///
    /// Runs stages 1–3 (render tree → layout → layering) and paints every element into one
    /// ordered command list - no tiling, rasterization, or tile compositing. Scroll-only changes
    /// don't rebuild anything (the backend re-renders with a new translate); they just advance the
    /// scene epoch so the worker emits a frame.
    pub fn rebuild_scene_cache_if_needed(&mut self) {
        if self.damage.is_none() && !self.scroll_dirty {
            return;
        }
        // Any content damage rebuilds the whole command list. Paint-level damage could reuse
        // the cached layout the way the tile path does, but a GPU re-paint is cheap and avoids
        // the partial-repaint bookkeeping; revisit if it proves hot.
        if !self.damage.is_none() {
            self.sync_interaction();
            let media_env = self.media_environment();
            // Release the previous scene's handle on the retained layout tree before laying out.
            // It is the other owner, and a geometry-only pass has to be sole owner or
            // `Arc::make_mut` copies the whole tree instead of reusing it - a copy thrown away
            // moments later when the cache below replaces it. `rebuild_full_pipeline` drops its
            // own cache first for the same reason.
            self.scene_cache = None;
            if let Some((layer_list, page_height)) = self.build_layer_list(media_env) {
                self.clamp_scroll_to(page_height);
                self.scene_cache = Some(pipeline_build_scene(
                    layer_list,
                    page_height,
                    &self.viewport,
                    self.rasterizer.as_deref(),
                    self.media_store.clone(),
                    self.raster_scale(),
                ));
            }
            self.damage = Damage::none();
            self.style_fingerprint = self.style_environment_fingerprint();
        }
        self.scroll_dirty = false;
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
    }

    /// The active layer list for hit-testing - from the GPU scene cache or the CPU pipeline cache,
    /// whichever this tab's backend populates.
    fn active_layer_list(&self) -> Option<&Arc<LayerList>> {
        self.scene_cache
            .as_ref()
            .map(|c| &c.layer_list)
            .or_else(|| self.pipeline_cache.as_ref().and_then(|c| c.layer_list.as_ref()))
    }

    /// Page-space top of the element a URL fragment points at, per the HTML "indicated part
    /// of the document": the element whose `id` equals the (percent-decoded) fragment, else
    /// the first `<a name=…>` with that name. An empty fragment or `top` means the top of the
    /// document. `None` when nothing matches or layout has not run yet.
    pub fn fragment_target_y(&self, fragment: &str) -> Option<f64> {
        let decoded = percent_encoding::percent_decode_str(fragment).decode_utf8_lossy();
        if decoded.is_empty() || decoded == "top" {
            return Some(0.0);
        }
        use crate::fork_server::protocol::find_fragment_target;
        let Some(layer_list) = self.active_layer_list() else {
            // A remotely rendered page: no local layout, the renderer's list.
            let targets = &self.pipeline_cache.as_ref()?.fragment_targets;
            return find_fragment_target(targets, &decoded);
        };
        let doc = self.document.as_ref()?;
        find_fragment_target(&crate::html::collect_fragment_targets(layer_list, doc), &decoded)
    }

    /// Tile-cache statistics for diagnostics (`gosub://stats`): `(tile count, CPU pixel
    /// bytes)`. Bytes sum each baked tile's buffer, so shared buffers count once per tile
    /// (an upper bound, cheap to compute).
    pub fn tile_stats(&self) -> (usize, usize) {
        let Some(cache) = self.pipeline_cache.as_ref() else {
            return (0, 0);
        };
        let bytes = cache
            .tiles
            .iter()
            .map(|t| match &t.pixels {
                TilePixels::Cpu(data) => data.len(),
                _ => 0,
            })
            .sum();
        (cache.tiles.len(), bytes)
    }

    /// The active full-page height, from whichever cache this tab populates.
    fn active_page_height(&self) -> Option<f64> {
        self.scene_cache
            .as_ref()
            .map(|c| c.scene.page_height)
            .or_else(|| self.pipeline_cache.as_ref().map(|c| c.page_height))
    }

    /// If only the scroll offset changed (no content/layout change), returns a zero-copy
    /// `ExternalHandle::TileCache` that the host can composite directly, bypassing the Cairo
    /// render pipeline entirely. Returns `None` when a full render is needed.
    ///
    /// Calling this consumes the scroll-dirty flag and advances the scene epoch.
    pub fn take_scroll_handle(&mut self) -> Option<ExternalHandle> {
        // With `raster_dirty` the cached tile list is missing tiles this frame needs, and any
        // content damage means the tiles themselves are wrong.
        if !self.scroll_dirty || !self.damage.is_none() || self.raster_dirty {
            return None;
        }
        let cache = self.pipeline_cache.as_ref()?;
        let handle = ExternalHandle::TileCache {
            viewport_width: self.viewport.width,
            viewport_height: self.viewport.height,
            scale: cache.scale,
            scroll_x: self.scroll_x as f32,
            scroll_y: self.scroll_y as f32,
            page_height: cache.page_height as f32,
            tiles: Arc::clone(&cache.cached_tiles),
        };
        self.tile_budget.touch_composited(
            &cache.tiles,
            self.scroll_x,
            self.scroll_y,
            self.viewport.width as f64,
            self.viewport.height as f64,
            cache.scale,
        );
        self.scroll_dirty = false;
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
        Some(handle)
    }

    /// Returns a `TileCache` handle from the current pipeline cache regardless of dirty flags.
    /// Used by backends (e.g. Skia) that bypass the display-list render pipeline entirely
    /// and composite tiles directly on the host thread.
    pub fn tile_cache_handle(&self) -> Option<ExternalHandle> {
        let cache = self.pipeline_cache.as_ref()?;
        self.tile_budget.touch_composited(
            &cache.tiles,
            self.scroll_x,
            self.scroll_y,
            self.viewport.width as f64,
            self.viewport.height as f64,
            cache.scale,
        );
        Some(ExternalHandle::TileCache {
            viewport_width: self.viewport.width,
            viewport_height: self.viewport.height,
            scale: cache.scale,
            scroll_x: self.scroll_x as f32,
            scroll_y: self.scroll_y as f32,
            page_height: cache.page_height as f32,
            tiles: Arc::clone(&cache.cached_tiles),
        })
    }

    /// Returns the full page height from whichever cache is active (0 if not yet rendered).
    pub fn page_height(&self) -> f64 {
        self.active_page_height().unwrap_or(0.0)
    }

    /// The full page width, the horizontal counterpart of [`Self::page_height`]: the root box's
    /// width from whichever cache is active (0 if not yet rendered). No wider than the
    /// viewport unless the content overflows it.
    pub fn page_width(&self) -> f64 {
        self.scene_cache
            .as_ref()
            .map(|c| c.layer_list.layout_tree.root_dimension.width)
            .or_else(|| self.pipeline_cache.as_ref().map(|c| c.page_width))
            .unwrap_or(0.0)
    }

    /// Placed GPU tiles for the current pipeline cache, in page coordinates. Empty unless the
    /// active backend rasterized GPU-resident tiles. Handed to `RenderBackend::composite_tiles`.
    ///
    /// A layer the zoom tiles cover on screen comes from them instead (see
    /// [`Self::update_zoom_tiles`]).
    pub fn placed_gpu_tiles(&self, view: &CompositeView) -> Vec<PlacedGpuTile> {
        let Some(cache) = self.pipeline_cache.as_ref() else {
            return Vec::new();
        };
        // The size the tiles were cut at, not the setting: that can change before they are
        // drawn again.
        let tile_size = cache.tile_list.as_ref().map_or_else(
            || self.config_store.get_uint("renderer.tile.size") as f64,
            |list| list.default_tile_dimension.width,
        );
        let zoom = self
            .zoom_tiles
            .as_ref()
            .filter(|z| z.generation() == self.content_generation)
            .zip(cache.tile_list.as_ref());
        let Some((zoom, tile_list)) = zoom else {
            return collect_placed_gpu_tiles(&cache.tiles, tile_size);
        };
        // The page's tiles are in layer order already; pick a layer at a time from them.
        let mut by_layer: std::collections::HashMap<u64, Vec<&BakedTile>> = std::collections::HashMap::new();
        for tile in &cache.tiles {
            by_layer.entry(tile.layer_id).or_default().push(tile);
        }
        let mut placed = Vec::with_capacity(cache.tiles.len());
        for &layer in tile_list.layer_list.layer_ids.read().iter() {
            let rect = zoom_tiles::layer_rect(view, tile_list, layer);
            if zoom.covers(layer, rect) {
                placed.extend(zoom.placed(layer, rect, tile_list));
            } else if let Some(tiles) = by_layer.get(&layer.as_u64()) {
                placed.extend(collect_placed_gpu_tiles(tiles.iter().copied(), tile_size));
            }
        }
        placed
    }

    /// Keep tiles at the scale `view` is drawn at, for a page zoomed in past the scale its own
    /// tiles were rasterized at. Returns whether the tiles to composite changed.
    ///
    /// While the scale is still moving (`settled` is false) nothing is rasterized: the tiles
    /// there are, at whatever scale, are drawn stretched until it stops. Then the tiles for the
    /// new scale are made in one go and replace the old ones, so the page sharpens all at once
    /// and never shows a hole. At a scale that holds, panning fills in what comes into view.
    pub fn update_zoom_tiles(&mut self, view: &CompositeView, settled: bool) -> bool {
        let base = self.raster_scale();
        let generation = self.content_generation;
        let tile_list = self.pipeline_cache.as_ref().and_then(|c| c.tile_list.as_ref());
        let (Some(tile_list), Some(rasterizer)) = (tile_list, self.rasterizer.as_deref()) else {
            return self.zoom_tiles.take().is_some();
        };
        if view.scale <= base {
            return self.zoom_tiles.take().is_some();
        }
        // Painted from a pass that is gone: what they show may no longer be on the page.
        let mut changed = false;
        if self.zoom_tiles.as_ref().is_some_and(|z| z.generation() != generation) {
            self.zoom_tiles = None;
            changed = true;
        }
        let current = self.zoom_tiles.as_ref().is_some_and(|z| z.scale() == view.scale);
        if !current && !settled {
            return changed;
        }
        let page = PipelineRect::new(
            0.0,
            0.0,
            tile_list.layer_list.layout_tree.root_dimension.width,
            self.page_height(),
        );
        let state = paint_state(tile_list.layer_list.layer_ids.read().len(), page);
        let media_store = Arc::clone(&self.media_store);
        let mut zoom = match self.zoom_tiles.take() {
            Some(z) if current => z,
            _ => {
                changed = true;
                zoom_tiles::ZoomTiles::new(view.scale, generation)
            }
        };
        // Engine controls are drawn in the tab's colour scheme, read off this thread.
        install_media_environment(self.media_environment());
        changed |= zoom.fill(view, tile_list, rasterizer, &media_store, &state);
        self.zoom_tiles = Some(zoom);
        changed
    }

    /// Current scroll offset in CSS pixels.
    pub fn scroll_xy(&self) -> (f64, f64) {
        (self.scroll_x, self.scroll_y)
    }

    /// Cursor shape for what is under the pointer, as of the last [`Self::update_hover`].
    pub fn hover_cursor(&self) -> CursorShape {
        self.hover_cursor
    }

    /// Record paint damage covering the margin boxes of `elements`, so the repaint touches
    /// every tile they overlap and no others.
    fn record_element_damage(&mut self, elements: impl IntoIterator<Item = Option<LayoutElementId>>) {
        let Some(layer_list) = self.active_layer_list() else {
            return;
        };
        let rects: Vec<PipelineRect> = elements
            .into_iter()
            .flatten()
            .filter_map(|lei| layer_list.layout_tree.get_node_by_id(lei))
            .map(|el| layer_list.to_page(el.id, el.box_model.margin_box))
            .collect();
        for rect in rects {
            self.damage.add_rect(rect);
        }
    }

    /// Describe what is at viewport point `(vp_x, vp_y)` for a context menu: the nearest
    /// enclosing link, an image at the point, editable-ness, and the hit text node's
    /// content. URLs are resolved against `base`. Read-only: does not touch hover state.
    pub fn hit_test(&self, vp_x: f64, vp_y: f64, base: Option<&Url>) -> HitTestResponse {
        let mut out = self.hit_test_unchecked(vp_x, vp_y, base);
        // What the page names goes to the embedder's "open in new tab", "save link as"
        // and "save image as", which act as the user: only what the page could reach
        // itself, so a remote page's `file:///home/u/.ssh/id_ed25519` is offered for
        // nothing.
        let reachable = |url: &String| {
            base.zip(Url::parse(url).ok())
                .is_some_and(|(base, url)| crate::engine::tab::page_may_navigate(base, &url))
        };
        out.link_url = out.link_url.filter(reachable);
        out.image_url = out.image_url.filter(reachable);
        out
    }

    fn hit_test_unchecked(&self, vp_x: f64, vp_y: f64, base: Option<&Url>) -> HitTestResponse {
        let mut out = HitTestResponse::default();
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        if let Some(regions) = self.remote_hit_regions() {
            if let Some(region) = hit_region_at(regions, vp_x, vp_y, self.scroll_x, self.scroll_y) {
                out.link_url = region.link.clone();
                out.image_url = region.image.clone();
                out.is_editable = region.editable;
            }
            return out;
        }
        let (Some(layer_list), Some(doc)) = (self.active_layer_list(), self.document.as_ref()) else {
            return out;
        };
        let Some(lei) = layer_list.find_element_at(vp_x, vp_y, self.scroll_x, self.scroll_y) else {
            return out;
        };
        // The `<img>` candidate is chosen against the thread's environment, which another tab
        // on this thread may have installed since this one styled.
        install_media_environment(self.media_environment());
        let Some(leaf) = layer_list.layout_tree.get_node_by_id(lei).map(|el| el.dom_node_id) else {
            return out;
        };
        let resolve = |raw: &str| {
            base.and_then(|b| b.join(raw).ok())
                .map(|u| u.to_string())
                .unwrap_or_else(|| raw.to_string())
        };

        if doc.node_type(leaf) == NodeType::TextNode {
            out.text = doc
                .text_value(leaf)
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
        }
        let mut id = leaf;
        loop {
            match doc.tag_name(id) {
                Some("a") if out.link_url.is_none() => {
                    if let Some(href) = doc.attribute(id, "href") {
                        out.link_url = Some(resolve(href));
                    }
                }
                Some("img") if out.image_url.is_none() => {
                    // The candidate layout fetched, not necessarily `src`.
                    if let Some(selected) =
                        gosub_render_pipeline::common::media::image_source::select_in_document::<C>(doc, id)
                    {
                        out.image_url = Some(resolve(&selected.url));
                    }
                }
                _ => {}
            }
            if !out.is_editable && is_text_input(doc, id) {
                out.is_editable = true;
            }
            match doc.parent(id) {
                Some(parent) => id = parent,
                None => break,
            }
        }
        out
    }

    /// The font system text measurements use: the rasterizer's, else a shared default.
    fn font_system(&self) -> Arc<parking_lot::Mutex<dyn gosub_interface::font_system::FontSystem>> {
        if let Some(fs) = self.rasterizer.as_ref().and_then(|r| r.font_system()) {
            return fs;
        }
        self.fallback_font_system
            .get_or_init(|| Arc::new(parking_lot::Mutex::new(gosub_fontmanager::ParleyFontSystem::new())))
            .clone()
    }

    /// The input layer, run against this context as its host. Taken out for the call: the
    /// host borrow is the whole context, and the input state is not part of what a host is.
    /// A panic inside leaves the context with a fresh `PageInput`; nothing catches a panic on
    /// the tab worker's thread, so the tab is gone with it either way.
    fn with_input<R>(&mut self, f: impl FnOnce(&mut PageInput, &mut Self) -> R) -> R {
        let mut input = std::mem::take(&mut self.input);
        let out = f(&mut input, self);
        self.input = input;
        out
    }

    /// Whether the focused element is text-editable (input/textarea/contenteditable).
    pub fn focused_editable(&self) -> bool {
        PageInput::focused_editable(self)
    }

    /// The focused element's link target (`<a href>`) and the referrer policy it asks for,
    /// for Enter-to-activate.
    pub fn focused_link(&self) -> Option<(String, Option<gosub_sonar::ReferrerPolicy>)> {
        PageInput::focused_link(self)
    }

    pub fn focused_node(&self) -> Option<NodeId> {
        self.interaction_snapshot().focused_node()
    }

    /// Flush the document's autofocus candidates once it has laid out (HTML, "update the
    /// rendering"), focusing the first that can be. Whether focus moved. A document a renderer
    /// process holds flushes there.
    pub fn flush_autofocus(&mut self) -> bool {
        if !self.autofocus.pending() {
            return false;
        }
        let (Some(doc), Some(ll)) = (self.document.clone(), self.active_layer_list().cloned()) else {
            return false;
        };
        let rendered: std::collections::HashSet<NodeId> =
            ll.layout_tree.arena.values().map(|el| el.dom_node_id).collect();
        let fragment = self.document_url.as_ref().and_then(Url::fragment);
        let focused = self.focused_node();
        let Some(target) = self.autofocus.flush(&doc, focused, Some(&rendered), fragment) else {
            return false;
        };
        // The focusing steps; a text control shows the ring, as a click into it would.
        let visible = crate::engine::focus::click_shows_ring(&doc, target);
        self.set_focus(Some(target), visible)
    }

    /// Move focus to `node` (`None` blurs); `visible` = show the ring. See [`PageInput::set_focus`].
    pub fn set_focus(&mut self, node: Option<NodeId>, visible: bool) -> bool {
        self.with_input(|input, host| input.set_focus(host, node, visible))
    }

    /// Click-to-focus: the nearest focusable element under the point (via `<label>` bindings),
    /// or blur when there is none.
    pub fn focus_at(&mut self, vp_x: f64, vp_y: f64) -> bool {
        self.with_input(|input, host| input.focus_at(host, vp_x, vp_y))
    }

    /// Click activation of what's under the point: picks a dropdown row, opens/closes a
    /// `<select>`, toggles a checkbox / selects a radio. Any click closes an open dropdown.
    pub fn activate_at(&mut self, vp_x: f64, vp_y: f64) -> bool {
        self.with_input(|input, host| input.activate_at(host, vp_x, vp_y))
    }

    /// The picker input activated since the last call, for the tab worker to pass on.
    pub fn take_picker_request(&mut self) -> Option<PickerRequest> {
        self.input.take_picker_request()
    }

    /// The embedder's picker moved to `value`: store it on the input that asked, sanitised for
    /// its kind. False when nothing changed, or no picker is open.
    pub fn set_picker_value(&mut self, value: &str) -> bool {
        self.with_input(|input, host| input.set_picker_value(host, value))
    }

    /// The embedder closed its picker; further answers are ignored until the next request.
    pub fn end_picker(&mut self) {
        self.input.end_picker();
    }

    /// Pointer moved with the button held: follow a slider drag (paint-only) or a textarea
    /// resize (re-layout).
    pub fn drag_move(&mut self, vp_x: f64, vp_y: f64) -> bool {
        self.with_input(|input, host| input.drag_move(host, vp_x, vp_y))
    }

    pub fn end_drag(&mut self) {
        self.input.end_drag();
    }

    pub fn is_resizing(&self) -> bool {
        self.input.is_resizing()
    }

    pub fn pointer(&self) -> Option<(f64, f64)> {
        self.pointer
    }

    /// The submission the last click/Enter asked for, if any (consumed).
    pub fn take_submission(&mut self) -> Option<Submission> {
        self.input.take_submission()
    }

    /// The submit constraint validation stopped since the last call, if any (consumed).
    pub fn take_invalid_report(&mut self) -> Option<InvalidReport> {
        self.input.take_invalid_report()
    }

    /// Key press for the focused control: text editing, or Space toggling a checkbox/radio.
    /// Returns whether the key was consumed. Ctrl/Meta chords are left alone.
    pub fn edit_key(&mut self, key: &str, ctrl_or_meta: bool, alt: bool, shift: bool) -> bool {
        self.with_input(|input, host| input.edit_key(host, key, ctrl_or_meta, alt, shift))
    }

    /// Committed text (IME / `TextInput`) into the focused text control.
    pub fn insert_text(&mut self, text: &str) -> bool {
        self.with_input(|input, host| input.insert_text(host, text))
    }

    /// Tab / Shift+Tab: next/previous element in tab order, wrapping.
    pub fn focus_step(&mut self, backwards: bool) -> bool {
        self.with_input(|input, host| input.focus_step(host, backwards))
    }

    /// Pointer over an open dropdown: light-highlight the row under it (paint-only).
    pub fn popup_hover_at(&mut self, vp_x: f64, vp_y: f64) -> bool {
        PageInput::popup_hover_at(self, vp_x, vp_y)
    }

    /// Mouse wheel over an open dropdown: scroll its list one row per notch (paint-only).
    pub fn popup_scroll(&mut self, vp_x: f64, vp_y: f64, delta_y: f64) -> bool {
        PageInput::popup_scroll(self, vp_x, vp_y, delta_y)
    }

    /// Wheel over a textarea whose rows overflow scrolls it by `delta_y` px (~3 rows per notch
    /// of 120). Returns whether the wheel was consumed.
    pub fn area_scroll(&mut self, vp_x: f64, vp_y: f64, delta_y: f64) -> bool {
        PageInput::area_scroll(self, vp_x, vp_y, delta_y)
    }

    /// Text the page wants on the clipboard (Ctrl+C / Ctrl+X), once.
    pub fn take_clipboard_write(&mut self) -> Option<String> {
        self.input.take_clipboard_write()
    }

    /// Whether the page asked for a paste (Ctrl+V) since the last call; answer with the
    /// clipboard text as `TextInput`.
    pub fn take_paste_request(&mut self) -> bool {
        self.input.take_paste_request()
    }

    /// What the mouse cursor should be at a viewport point; see [`PageInput::cursor_at`].
    pub fn cursor_at(&self, vp_x: f64, vp_y: f64) -> CursorShape {
        self.input.cursor_at(self, vp_x, vp_y)
    }

    /// Hit-test at viewport coordinates `(vp_x, vp_y)` and update hover state.
    ///
    /// Returns `(visual_dirty, url_changed, link_url)`:
    /// - `visual_dirty`: a node with a `:hover` CSS rule entered or left the hover chain → needs repaint.
    /// - `url_changed`: the link URL under the cursor changed → caller should emit a `HoverUrl` event.
    /// - `link_url`: the href of the nearest `<a>` ancestor, if any.
    ///
    /// The cursor shape for the hovered node is derived in the same pass; read it with
    /// [`Self::hover_cursor`].
    pub fn update_hover(&mut self, vp_x: f64, vp_y: f64) -> (bool, bool, Option<String>) {
        let _t_total = gosub_shared::timing_guard!(gosub_shared::timing::Timing::HoverTotal);
        self.pointer = Some((vp_x, vp_y));

        let (scroll_x, scroll_y) = (self.scroll_x, self.scroll_y);

        // The same point as last time cannot hover anything new, and a hit test is not free.
        // Embedders send more of these than one might expect: a windowing system reports
        // motion when the thing under a still pointer changes, so a page that keeps painting
        // keeps asking. Scrolling moves the document under the cursor, so that counts as a
        // move even when the pointer has not.
        let probe = (vp_x, vp_y, scroll_x, scroll_y, self.scene_epoch);
        if self.hover_probe == Some(probe) {
            return (false, false, self.hover_link_url.clone());
        }
        self.hover_probe = Some(probe);

        // A remotely rendered page carries hit-test geometry instead of a layer
        // list; the layout element id is unavailable there, which costs hover
        // repaint, not hit testing (see `PipelineCache::hit_regions`).
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        if let Some(regions) = self.remote_hit_regions() {
            let hit = hit_region_at(regions, vp_x, vp_y, scroll_x, scroll_y).cloned();
            return self.apply_remote_hover(hit.as_ref());
        }

        let (new_leaf, new_lei) = {
            let _t = gosub_shared::timing_guard!(gosub_shared::timing::Timing::HoverHitTest);
            input::hit_at(
                self.active_layer_list().map(Arc::as_ref),
                (scroll_x, scroll_y),
                vp_x,
                vp_y,
            )
        };

        self.apply_hover(new_leaf, new_lei)
    }

    /// Hit-test geometry for a remotely rendered page, when that is how the
    /// current page was produced.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn remote_hit_regions(&self) -> Option<&[crate::fork_server::protocol::HitRegion]> {
        let cache = self.pipeline_cache.as_ref()?;
        (cache.layer_list.is_none() && !cache.hit_regions.is_empty()).then_some(cache.hit_regions.as_slice())
    }

    /// Hover over a remotely rendered page: the region carries what the
    /// renderer resolved (link, cursor); the renderer's own `Hover` pass does
    /// the restyle and repaint, so any change of element is visually dirty.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    fn apply_remote_hover(
        &mut self,
        hit: Option<&crate::fork_server::protocol::HitRegion>,
    ) -> (bool, bool, Option<String>) {
        use crate::fork_server::protocol::HitCursor;
        let new_leaf = hit.map(|r| NodeId::from(r.node_id));
        if new_leaf == self.hover_leaf {
            return (false, false, self.hover_link_url.clone());
        }
        self.hover_leaf = new_leaf;
        self.hover_layout_element = None;
        let link = hit.and_then(|r| r.link.clone());
        self.hover_link_policy = hit.and_then(|r| r.link_referrer_policy).map(Into::into);
        self.hover_cursor = match hit.map(|r| r.cursor) {
            Some(HitCursor::Pointer) => CursorShape::Pointer,
            Some(HitCursor::Text) => CursorShape::Text,
            _ => CursorShape::Default,
        };
        let url_changed = link != self.hover_link_url;
        self.hover_link_url = link.clone();
        // A resident renderer retains the page: paint damage sends it a `Hover`
        // pass (see `repaint_damaged`). A one-shot renderer re-parses per render
        // and skips tiles whose painted content did not change, so a hover
        // re-render stays cheap; anything from Geometry up goes back to it.
        if matches!(self.remote_renderer, Some(RemoteRenderer::Resident { .. })) {
            self.damage.escalate(DamageLevel::Paint);
        } else {
            self.damage.escalate(DamageLevel::Style);
        }
        (true, url_changed, link)
    }

    /// Fold a hit-test result into hover state: ancestor walk for the link and
    /// `:hover` sensitivity, CSS invalidation for the nodes whose hover state
    /// changed, and the repaint decision.
    fn apply_hover(
        &mut self,
        new_leaf: Option<NodeId>,
        new_lei: Option<LayoutElementId>,
    ) -> (bool, bool, Option<String>) {
        // Common case: same element - skip the ancestor walk entirely.
        if new_leaf == self.hover_leaf {
            return (false, false, self.hover_link_url.clone());
        }

        let old_lei = self.hover_layout_element;

        // Collect old and new ancestor chains - only these nodes need CSS cache invalidation.
        // Held locally until it is clear the change is visually significant, since a pointer
        // crossing elements that no `:hover` rule targets must record no damage at all.
        let mut dirty_nodes: Vec<NodeId> = Vec::new();
        if let Some(doc) = &self.document {
            let mut seen = std::collections::HashSet::new();
            for start in [self.hover_leaf, new_leaf].into_iter().flatten() {
                let mut id = start;
                loop {
                    if seen.insert(id) {
                        dirty_nodes.push(id);
                    }
                    match doc.parent(id) {
                        Some(p) => id = p,
                        None => break,
                    }
                }
            }
        }

        self.hover_leaf = new_leaf;
        self.hover_layout_element = new_lei;

        // Build hover fingerprints lazily on first use after a document load.
        let fps = self.hover_fingerprints.get_or_insert_with(|| {
            self.document
                .as_ref()
                .map(|doc| <C::CssSystem as CssSystem>::hover_fingerprints(doc.stylesheets()))
                .unwrap_or_default()
        });

        // Walk the ancestor chain once for both link detection and fingerprint matching.
        // Terminate early once both are found.
        let (link_url, link_policy, new_sensitive) = {
            let mut link: Option<String> = None;
            let mut link_policy = None;
            let mut sensitive = false;
            let mut cursor = CursorShape::Default;

            if let (Some(leaf), Some(doc)) = (new_leaf, self.document.as_ref()) {
                let _t = gosub_shared::timing_guard!(gosub_shared::timing::Timing::HoverAncestorWalk);
                // Text gets the I-beam unless an enclosing link (checked below) claims the
                // pointer hand.
                if doc.node_type(leaf) == NodeType::TextNode {
                    cursor = CursorShape::Text;
                }
                let mut id = leaf;
                loop {
                    if !sensitive && hover_matches(fps, doc, id) {
                        sensitive = true;
                    }
                    if link.is_none() && doc.tag_name(id) == Some("a") {
                        if let Some(href) = doc.attribute(id, "href") {
                            link = Some(href.to_string());
                            link_policy = crate::html::link_referrer_policy(doc, id);
                            cursor = CursorShape::Pointer;
                        }
                    }
                    if cursor != CursorShape::Pointer && is_text_input(doc, id) {
                        cursor = CursorShape::Text;
                    }
                    if sensitive && link.is_some() {
                        break;
                    }
                    match doc.parent(id) {
                        Some(parent) => id = parent,
                        None => break,
                    }
                }
            }
            self.hover_cursor = cursor;
            (link, link_policy, sensitive)
        };

        let url_changed = link_url != self.hover_link_url;
        self.hover_link_url = link_url.clone();
        self.hover_link_policy = link_policy;

        // Only trigger a style recalc + repaint when a hover-sensitive node entered or left
        // the hover chain. If neither the old nor new chain touches a :hover rule, skip it.
        let visual_dirty = self.hover_chain_sensitive || new_sensitive;
        self.hover_chain_sensitive = new_sensitive;

        if visual_dirty {
            {
                let _t = gosub_shared::timing_guard!(gosub_shared::timing::Timing::HoverSetHovered);
                self.interaction.hover_leaf = new_leaf;
            }
            // Hover changes only paint (colour, background, outline): the boxes do not move,
            // so record paint-level damage over the old and new hovered elements and let the
            // pipeline repaint just those tiles - in-process, or in the resident renderer that
            // retains the page. A one-shot remote renderer has nothing to repaint from, so
            // hover there renders again; the renderer skips tiles with unchanged content, so
            // this stays cheap.
            #[cfg(all(feature = "process-isolation", target_os = "linux"))]
            let rerender =
                self.remote_render_active() && !matches!(self.remote_renderer, Some(RemoteRenderer::Resident { .. }));
            #[cfg(not(all(feature = "process-isolation", target_os = "linux")))]
            let rerender = false;
            if rerender {
                self.damage.escalate(DamageLevel::Style);
            } else {
                self.damage.escalate(DamageLevel::Paint);
                self.damage.add_nodes(dirty_nodes);
                self.record_element_damage([old_lei, new_lei]);
            }
        }

        (visual_dirty, url_changed, link_url)
    }

    /// Returns the render list
    #[inline]
    pub fn render_list(&self) -> &RenderList {
        &self.render_list
    }
}

impl<C: RenderConfiguration> HasConfig for BrowsingContext<C> {
    fn config(&self) -> &Config {
        &self.config_store
    }
}

impl<C: RenderConfiguration> InputHost for BrowsingContext<C> {
    type Config = C;

    fn document(&self) -> Option<Arc<EngineDocument<C>>> {
        self.document.clone()
    }

    fn interaction(&self) -> &InteractionState {
        &self.interaction
    }

    fn interaction_mut(&mut self) -> &mut InteractionState {
        &mut self.interaction
    }

    fn layer_list(&self) -> Option<Arc<LayerList>> {
        self.active_layer_list().cloned()
    }

    fn scroll(&self) -> (f64, f64) {
        (self.scroll_x, self.scroll_y)
    }

    fn viewport_height(&self) -> f64 {
        self.viewport.height as f64
    }

    fn font_system(&self) -> Arc<parking_lot::Mutex<dyn gosub_interface::font_system::FontSystem>> {
        BrowsingContext::font_system(self)
    }

    fn hover_has_link(&self) -> bool {
        self.hover_link_url.is_some()
    }

    fn hover_cursor(&self) -> CursorShape {
        self.hover_cursor
    }

    fn repaint_elements(&mut self, elements: &[Option<LayoutElementId>]) {
        self.damage.escalate(DamageLevel::Paint);
        self.record_element_damage(elements.iter().copied());
    }

    fn damage_nodes(&mut self, nodes: &[NodeId]) {
        for &id in nodes {
            self.damage.add_node(id);
        }
    }

    fn relayout(&mut self) {
        self.invalidate_render();
    }
}

/// Parses a `#rrggbb` or `#rrggbbaa` hex color (the `renderer.clear_color` setting) into a
/// [`Color`]. Falls back to opaque white on any malformed input.
fn parse_clear_color(value: &str) -> Color {
    let hex = value.trim().trim_start_matches('#');
    let byte = |i: usize| hex.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok());

    match (byte(0), byte(2), byte(4)) {
        (Some(r), Some(g), Some(b)) => {
            let a = byte(6).unwrap_or(255);
            Color::new(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, a as f32 / 255.0)
        }
        _ => Color::new(1.0, 1.0, 1.0, 1.0),
    }
}

impl<C: RenderConfiguration> RenderContext for BrowsingContext<C> {
    fn viewport(&self) -> &Viewport {
        &self.viewport
    }
    fn render_list(&self) -> &RenderList {
        &self.render_list
    }
    fn paint_scene(&self) -> Option<&dyn Any> {
        self.scene_cache.as_ref().map(|c| &c.scene as &dyn Any)
    }
    fn scroll_offset(&self) -> (f64, f64) {
        (self.scroll_x, self.scroll_y)
    }
    fn raster_scale(&self) -> Option<f64> {
        Some(BrowsingContext::raster_scale(self))
    }
}

/// GPU-scene build: a paint pass over every element in `layer_list`, producing one ordered
/// paint-command list for the whole page. Skips tiling, rasterization, and compositing - the
/// backend renders the commands into a GPU texture.
///
/// Stages 1-3 happen in [`BrowsingContext::build_layer_list`], which is where the retained
/// layout tree lives.
fn pipeline_build_scene(
    layer_list: Arc<LayerList>,
    page_height: f64,
    viewport: &Viewport,
    rasterizer: Option<&(dyn Rasterable + Send + Sync)>,
    media_store: Arc<MediaStore>,
    scale: f64,
) -> SceneCache {
    // The layout width, which the paint rect below is sized against. Stages 1-3 moved to
    // `build_layer_list`, so it comes off the layer list rather than a layout tree built here.
    let page_width = layer_list.layout_tree.root_dimension.width;

    // Stage 5′: paint every element into one ordered list (no tiling). Paint over the full page
    // so scrolling reveals already-painted content without a rebuild.
    let layer_count = layer_list.layer_ids.read().len();
    // Paint across the full tile-grid width, not the viewport width: the grid's column count
    // comes from the LAYOUT width (`root_dimension.width`), so a viewport narrower than the
    // layout (horizontal overflow, or a not-yet-allocated 0-width viewport) would collapse this
    // rect and leave every column but the first unpainted and unrasterized.
    let full_page_rect = PipelineRect::new(0.0, 0.0, page_width.max(viewport.width as f64), page_height.max(1.0));
    let state = BrowserState {
        visible_layer_list: vec![true; layer_count],
        wireframed: WireframeState::None,
        debug_hover: false,
        current_hovered_element: None,
        show_tilegrid: false,
        debug_table_cells: std::env::var("GOSUB_DEBUG_TABLE_CELLS").is_ok(),
        viewport: full_page_rect,
        tile_list: None,
        dpi_scale_factor: 1.0,
    };
    let painter = Painter::new(Arc::clone(&layer_list), rasterizer.and_then(|r| r.font_system())).with_scale(scale);
    let commands = painter.paint_all(&state);

    SceneCache {
        layer_list,
        scene: PaintScene {
            commands,
            media_store,
            page_height,
        },
    }
}

/// Stages 4-6: tile the layer list, paint the dirty tiles, and rasterize them into the tile
/// cache. Stages 1-3 happen in [`BrowsingContext::build_layer_list`].
#[allow(clippy::too_many_arguments)]
fn pipeline_build_cache(
    layer_list: Arc<LayerList>,
    page_height: f64,
    viewport: &Viewport,
    (scroll_x, scroll_y): (f64, f64),
    rasterizer: Option<&(dyn Rasterable + Send + Sync)>,
    strategy: RasterStrategy,
    prev_tile_cache: TilePixelCache,
    media_store: Arc<MediaStore>,
    tile_size: f64,
    scale: f64,
) -> PipelineCache {
    let ts_total = timing_start!(gosub_shared::timing::Timing::PipelineTotal);

    // Stage 4: tiling
    let ts4 = timing_start!(gosub_shared::timing::Timing::PipelineTiling);
    let mut tile_list = TileList::from_arc(layer_list, PipelineDimension::new(tile_size, tile_size)).with_scale(scale);
    let saved_layer_list = Arc::clone(&tile_list.layer_list);
    tile_list.cover(window_band(scroll_y, viewport.height as f64));
    timing_stop!(ts4);

    // Park the rest of the page: stages 5 and 6 below only touch dirty tiles.
    // Scrolling past the window's slack re-rasters around the new position.
    let view = PipelineRect::new(scroll_x, scroll_y, viewport.width as f64, viewport.height as f64);
    defer_tiles_outside_window(&mut tile_list, view);

    let render_height = page_height;
    let ts5 = timing_start!(gosub_shared::timing::Timing::PipelinePainting);
    // Paint across the full tile-grid width, not the viewport width: the grid's column count
    // comes from the LAYOUT width (`root_dimension.width`), so a viewport narrower than the
    // layout (horizontal overflow, or a not-yet-allocated 0-width viewport) would collapse this
    // rect and leave every column but the first unpainted and unrasterized. Stages 1-3 moved
    // to `build_layer_list`, so the width comes off the tile list's layer list, the way the
    // two incremental paint paths below already take it.
    let page_width = tile_list.layer_list.layout_tree.root_dimension.width;
    let full_page_rect = PipelineRect::new(0.0, 0.0, page_width.max(viewport.width as f64), render_height.max(1.0));
    let layer_ids = tile_list.layer_list.layer_ids.read().clone();
    paint_dirty_tiles(&mut tile_list, &layer_ids, full_page_rect, rasterizer, scale);
    timing_stop!(ts5);

    // Stage 6: rasterize tiles using the active backend's rasterizer + strategy (chosen at
    // runtime by the engine's RenderBackend; no per-backend cfg here). Vello stays
    // sequential because all tiles share a Mutex<Renderer>; batching (not parallelism)
    // is the fix there.
    let (baked_tiles, new_tile_cache) = match (strategy, rasterizer) {
        (RasterStrategy::ParallelCached, Some(rasterizer)) => rasterize_parallel(
            rasterizer,
            scale,
            &layer_ids,
            &mut tile_list,
            full_page_rect,
            &media_store,
            &prev_tile_cache,
            gosub_shared::timing::Timing::PipelineRasterize,
        ),
        (RasterStrategy::Sequential, Some(rasterizer)) => rasterize_sequential(
            rasterizer,
            scale,
            &layer_ids,
            &mut tile_list,
            full_page_rect,
            &media_store,
        ),
        _ => (Vec::new(), std::collections::HashMap::new()),
    };

    timing_stop!(ts_total);

    // Pre-build the CachedTile list for zero-copy scroll handles.
    let cached_tiles = Arc::new(cpu_cached_tiles(&baked_tiles));

    PipelineCache {
        tiles: baked_tiles,
        page_height,
        page_width: saved_layer_list.layout_tree.root_dimension.width,
        cached_tiles,
        layer_list: Some(saved_layer_list),
        hit_regions: Vec::new(),
        fragment_targets: Vec::new(),
        tile_list: Some(tile_list),
        tile_pixel_cache: new_tile_cache,
        scale,
    }
}

/// Extend the raster window after a scroll: reuse the cached `LayerList` (so stages 1–2 are
/// skipped) and raster only the tiles that are newly inside the window. This is what keeps
/// scrolling a long page off the layout path.
#[allow(clippy::too_many_arguments)]
fn pipeline_extend_raster(
    mut tile_list: TileList,
    page_height: f64,
    mut prev_baked_tiles: Vec<BakedTile>,
    viewport: &Viewport,
    (scroll_x, scroll_y): (f64, f64),
    rasterizer: Option<&(dyn Rasterable + Send + Sync)>,
    strategy: RasterStrategy,
    mut prev_tile_cache: TilePixelCache,
    media_store: Arc<MediaStore>,
    tile_size: f64,
    scale: f64,
) -> PipelineCache {
    let layer_list = Arc::clone(&tile_list.layer_list);

    // Stage 4: reuse the grid the last pass built, moved to the new window. A scroll moves
    // neither a box nor a layer, and a tile is a pure function of the layer list, the tile size
    // and its cell, so the tiles still inside the window would come out the same - and so does
    // the element index, the outline lookup and R-tree build that was four fifths of tiling a
    // 29 000 px article. Only the rows the window gained are tiled, the rows it left are dropped,
    // and the per-tile state the loop below sets is reset. Anything that can move a box (layout
    // damage, a viewport resize, a DPR change) drops the cache instead, so nothing stale can
    // reach here.
    let ts4 = timing_start!(gosub_shared::timing::Timing::PipelineExtendTiling);
    let dimension = PipelineDimension::new(tile_size, tile_size);
    let band = window_band(scroll_y, viewport.height as f64);
    if tile_list.default_tile_dimension == dimension {
        tile_list.reset_states();
        tile_list.cover(band);
    } else {
        // `renderer.tile.size` changed under us, and the grid is a function of it.
        tile_list = TileList::from_arc(Arc::clone(&layer_list), dimension).with_scale(scale);
        tile_list.cover(band);
        // Everything baked under the old size has to go with it. Both carry-over paths below
        // match on the tile's origin - the baked tiles on `(page_x, page_y, layer_id)`, the
        // pixel cache on that plus a hash of the paint commands - and neither says how big the
        // tile was. A tile at the same origin would be marked `Ready` and handed pixels of the
        // previous size, so the new grid would show the old tiling: gaps where a tile grew,
        // overlap where it shrank, and no repaint to correct either.
        prev_baked_tiles.clear();
        prev_tile_cache = TilePixelCache::new();
    }
    timing_stop!(ts4);

    // Already-baked tiles are carried over; the rest of the window is painted below.
    let mut prev_by_pos: std::collections::HashMap<(u64, u64, u64), BakedTile> = prev_baked_tiles
        .into_iter()
        .map(|t| ((t.page_x.to_bits(), t.page_y.to_bits(), t.layer_id), t))
        .collect();

    let mut clean_baked: Vec<BakedTile> = Vec::with_capacity(prev_by_pos.len());
    for tile in tile_list.arena.values_mut() {
        let key = (tile.rect.x.to_bits(), tile.rect.y.to_bits(), tile.layer_id.as_u64());
        let Some(baked) = prev_by_pos.remove(&key) else {
            continue;
        };
        tile.state = TileState::Ready;
        clean_baked.push(baked);
    }
    // What is left was baked for rows outside the window, which have no tile now. The pixels
    // are still good: keep them until the budget evicts them, so scrolling back composites them
    // instead of rastering again.
    clean_baked.extend(prev_by_pos.into_values());
    let view = PipelineRect::new(scroll_x, scroll_y, viewport.width as f64, viewport.height as f64);
    defer_tiles_outside_window(&mut tile_list, view);

    // Paint across the full tile-grid width, not the viewport width: the grid's column count
    // comes from the LAYOUT width (`root_dimension.width`), so a viewport narrower than the
    // layout (horizontal overflow, or a not-yet-allocated 0-width viewport) would collapse this
    // rect and leave every column but the first unpainted and unrasterized.
    let page_width = tile_list.layer_list.layout_tree.root_dimension.width;
    let full_page_rect = PipelineRect::new(0.0, 0.0, page_width.max(viewport.width as f64), page_height.max(1.0));
    let layer_ids = tile_list.layer_list.layer_ids.read().clone();

    // Stage 5: only the newly in-window tiles are still dirty.
    let ts5 = timing_start!(gosub_shared::timing::Timing::PipelineExtendPainting);
    paint_dirty_tiles(&mut tile_list, &layer_ids, full_page_rect, rasterizer, scale);
    timing_stop!(ts5);

    // Stage 6: the pixel cache makes tiles that were merely evicted cheap to bring back.
    let (baked_tiles, new_tile_cache) = match (strategy, rasterizer) {
        (RasterStrategy::ParallelCached, Some(rasterizer)) => rasterize_parallel(
            rasterizer,
            scale,
            &layer_ids,
            &mut tile_list,
            full_page_rect,
            &media_store,
            &prev_tile_cache,
            gosub_shared::timing::Timing::PipelineExtendRasterize,
        ),
        (RasterStrategy::Sequential, Some(rasterizer)) => rasterize_sequential(
            rasterizer,
            scale,
            &layer_ids,
            &mut tile_list,
            full_page_rect,
            &media_store,
        ),
        _ => (Vec::new(), std::collections::HashMap::new()),
    };

    // Keep carried-over entries: dropping them re-rasters those tiles on the next pass over.
    let mut merged_tile_cache = prev_tile_cache;
    merged_tile_cache.extend(new_tile_cache);

    let by_key: std::collections::HashMap<(u64, u64, u64), BakedTile> = baked_tiles
        .into_iter()
        .chain(clean_baked)
        .map(|t| ((t.page_x.to_bits(), t.page_y.to_bits(), t.layer_id), t))
        .collect();
    let all_baked_tiles = order_baked_tiles_by_layer(&layer_ids, by_key);
    let cached_tiles = Arc::new(cpu_cached_tiles(&all_baked_tiles));

    PipelineCache {
        tiles: all_baked_tiles,
        page_height,
        page_width: layer_list.layout_tree.root_dimension.width,
        cached_tiles,
        layer_list: Some(layer_list),
        hit_regions: Vec::new(),
        fragment_targets: Vec::new(),
        tile_list: Some(tile_list),
        tile_pixel_cache: merged_tile_cache,
        scale,
    }
}

/// The incremental exchanges a resident renderer answers from its retained page.
/// What a script run in a renderer comes back with: the epoch it was queued under, and
/// its reports or why it did not run.
#[cfg(all(feature = "process-isolation", target_os = "linux"))]
pub type RemoteScriptDone =
    Box<dyn FnOnce(u64, Result<Vec<crate::fork_server::protocol::ScriptReport>, String>) + Send>;

#[cfg(all(feature = "process-isolation", target_os = "linux"))]
type RemoteScriptJob = Box<dyn FnOnce() + Send>;

#[cfg(all(feature = "process-isolation", target_os = "linux"))]
#[derive(Clone)]
enum RemotePass {
    Scroll,
    Hover,
    /// Images the renderer went without have arrived: render the page again
    /// off the tab thread, so the next navigation is not queued behind it.
    Media,
    /// The user acted on the retained page, at the scroll offset `(x, y)` the
    /// event's viewport coordinates were measured against.
    Input(crate::fork_server::protocol::InputEvent, (f64, f64)),
    /// The viewport changed size: lay the retained page out again at it.
    Resize((f64, f64)),
}

#[cfg(all(feature = "process-isolation", target_os = "linux"))]
impl RemotePass {
    fn kind(&self) -> PassKind {
        match self {
            RemotePass::Scroll => PassKind::Scroll,
            RemotePass::Hover => PassKind::Hover,
            RemotePass::Media => PassKind::Media,
            RemotePass::Input(event, _) => PassKind::Input(InputProvenance::of(event)),
            RemotePass::Resize(_) => PassKind::Resize,
        }
    }
}

/// What a pass in flight is, as the poll side needs it: the kind, and for an
/// input pass what produced it, which decides which of its effects are
/// believed.
#[cfg(all(feature = "process-isolation", target_os = "linux"))]
#[derive(Clone, Copy)]
enum PassKind {
    Scroll,
    Hover,
    Media,
    Input(InputProvenance),
    Resize,
}

#[cfg(all(feature = "process-isolation", target_os = "linux"))]
impl PassKind {
    fn event_kind(self) -> &'static str {
        match self {
            PassKind::Scroll => "remote.scroll",
            PassKind::Hover => "remote.hover",
            PassKind::Media => "remote.media",
            PassKind::Input(_) => "remote.input",
            PassKind::Resize => "remote.resize",
        }
    }
}

/// The clipboard chord a key press was, if any: what a clipboard effect
/// from its pass may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardChord {
    None,
    Copy,
    Cut,
    Paste,
}

/// What produced an input pass: enough for the tab worker to judge the
/// effects that came back. A cursor is believed from a pointer press or
/// move; a clipboard effect only from the chord that asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputProvenance {
    /// A pointer press or move, at a position the cursor can be for.
    pub pointer: bool,
    pub chord: ClipboardChord,
}

impl InputProvenance {
    pub fn of(event: &crate::fork_server::protocol::InputEvent) -> Self {
        use crate::engine::events::Modifiers;
        use crate::fork_server::protocol::InputEvent;
        match event {
            InputEvent::PointerDown { .. } | InputEvent::PointerMove { .. } => Self {
                pointer: true,
                chord: ClipboardChord::None,
            },
            InputEvent::KeyDown { key, modifiers } => {
                let held = Modifiers::from_bits_truncate(*modifiers);
                let chord = if held.intersects(Modifiers::CONTROL | Modifiers::META) {
                    match key.as_str() {
                        "c" | "C" => ClipboardChord::Copy,
                        "x" | "X" => ClipboardChord::Cut,
                        "v" | "V" => ClipboardChord::Paste,
                        _ => ClipboardChord::None,
                    }
                } else {
                    ClipboardChord::None
                };
                Self { pointer: false, chord }
            }
            _ => Self {
                pointer: false,
                chord: ClipboardChord::None,
            },
        }
    }
}

/// The terminal event for a remote pass that produced nothing to merge: it failed,
/// came back for a page the tab has left (`stale`), found no retained page, or never
/// started. Pairs with the `remote.<kind>.start` reported when the pass launched, so a
/// subscriber showing passes in flight can clear every one it announced; a merged pass
/// ends with `remote.<kind>` (see [`report_remote_pass`]) instead.
#[cfg(all(feature = "process-isolation", target_os = "linux"))]
fn report_remote_pass_ended(kind: &str, tab: &str, url: &str, outcome: &str, error: Option<&str>) {
    if !crate::telemetry::enabled() {
        return;
    }
    crate::telemetry::emit(
        &format!("{kind}.ended"),
        serde_json::json!({ "tab": tab, "url": url, "outcome": outcome, "error": error }),
    );
}

/// One remote render pass, onto the telemetry firehose: the exchange as the
/// broker saw it, plus the stage costs the renderer reported.
#[cfg(all(feature = "process-isolation", target_os = "linux"))]
fn report_remote_pass(
    kind: &str,
    tab: &str,
    url: &str,
    scroll_y: f64,
    page: &crate::fork_server::client::RenderedPage,
    exchange: std::time::Duration,
) {
    use crate::fork_server::client::PageTile;
    if !crate::telemetry::enabled() {
        return;
    }
    let fresh = page
        .tiles
        .iter()
        .filter(|t| matches!(t, PageTile::Fresh { .. }))
        .count();
    let bytes: usize = page
        .tiles
        .iter()
        .map(|t| match t {
            PageTile::Fresh { mapping, .. } => mapping.as_slice().len(),
            PageTile::Reused { .. } => 0,
        })
        .sum();
    let renderer: serde_json::Map<String, serde_json::Value> = page
        .summary
        .timings_us
        .iter()
        .map(|(name, us)| (name.clone(), serde_json::json!(us)))
        .collect();
    crate::telemetry::emit(
        kind,
        serde_json::json!({
            "tab": tab,
            "url": url,
            "scroll_y": scroll_y,
            "exchange_us": exchange.as_micros() as u64,
            "tiles_fresh": fresh,
            "tiles_reused": page.tiles.len() - fresh,
            "tiles_evicted": page.evicted.len(),
            "bytes_shipped": bytes,
            "page_height": page.summary.page_height,
            "painted_tiles": page.summary.painted_tiles,
            "renderer_us": renderer,
        }),
    );
}

/// A received tile as this tab keeps it: fresh pixels are the renderer's
/// mapped pages (zero-copy), reused ones are what was kept before.
#[cfg(all(feature = "process-isolation", target_os = "linux"))]
fn kept_tile(tile: crate::fork_server::client::PageTile) -> (u64, crate::fork_server::client::KeptTile) {
    use crate::fork_server::client::{KeptTile, PageTile};
    match tile {
        PageTile::Fresh { header, mapping } => (
            header.content_hash,
            KeptTile::from_header(&header, bytes::Bytes::from_owner(mapping)),
        ),
        PageTile::Reused { header, kept } => (header.content_hash, kept),
    }
}

#[cfg(all(feature = "process-isolation", target_os = "linux"))]
/// Which node a point lands on, per a remotely rendered page's geometry.
fn hit_region_at(
    regions: &[crate::fork_server::protocol::HitRegion],
    vp_x: f64,
    vp_y: f64,
    scroll_x: f64,
    scroll_y: f64,
) -> Option<&crate::fork_server::protocol::HitRegion> {
    use crate::fork_server::protocol::TileWireAnchor;
    use gosub_render_pipeline::render::backend::StickyConstraint;

    for region in regions {
        let (x, y) = match region.anchor {
            TileWireAnchor::Fixed => (vp_x, vp_y),
            TileWireAnchor::Scroll => (vp_x + scroll_x, vp_y + scroll_y),
            TileWireAnchor::Sticky(s) => {
                let (dx, dy) = StickyConstraint {
                    inset_top: s.inset_top,
                    inset_left: s.inset_left,
                    natural_x: s.natural_x,
                    natural_y: s.natural_y,
                    natural_w: s.natural_w,
                    natural_h: s.natural_h,
                    cage_x: s.cage_x,
                    cage_y: s.cage_y,
                    cage_w: s.cage_w,
                    cage_h: s.cage_h,
                }
                .offset(scroll_x, scroll_y);
                (vp_x + scroll_x - dx, vp_y + scroll_y - dy)
            }
        };
        if x >= region.x && x < region.x + region.width && y >= region.y && y < region.y + region.height {
            return Some(region);
        }
    }
    None
}

/// Paint-only repaint: skip stages 1-2 (render-tree + layout), reuse the cached `LayerList`,
/// and repaint only the tiles that intersect `damage_rect`. Every other tile is carried over
/// from `prev_baked_tiles` unchanged - no CSS re-evaluation, no re-rasterization.
///
/// `dirty_nodes` are the DOM nodes whose cached styles are stale; only those are re-evaluated,
/// so the rest of a repainted tile keeps its cached CSS. Used by `:hover` and `:focus`, and by
/// anything else that changes appearance without moving a box.
///
/// `scale` is the device px per CSS px `prev_baked_tiles` were rasterized at, and the new tiles
/// are: their sizes are in device pixels, the damage in CSS ones.
#[allow(clippy::too_many_arguments)]
fn pipeline_repaint_damaged(
    layer_list: Arc<LayerList>,
    page_height: f64,
    prev_baked_tiles: Vec<BakedTile>,
    damage_rect: Option<PipelineRect>,
    dirty_nodes: &[NodeId],
    viewport: &Viewport,
    rasterizer: Option<&(dyn Rasterable + Send + Sync)>,
    strategy: RasterStrategy,
    prev_tile_cache: TilePixelCache,
    media_store: Arc<MediaStore>,
    tile_size: f64,
    band: TileBand,
    scale: f64,
) -> PipelineCache {
    // Stage 4: tiling — reuse existing LayerList, no layout work. Only `band` gets tiles; damage
    // outside it is dropped below rather than repainted.
    let ts4 = timing_start!(gosub_shared::timing::Timing::PipelineHoverTiling);
    let mut tile_list =
        TileList::from_arc(Arc::clone(&layer_list), PipelineDimension::new(tile_size, tile_size)).with_scale(scale);
    tile_list.cover(band);
    let total_tiles = tile_list.arena.len();
    timing_stop!(ts4);

    // Build a position-keyed lookup of previous baked tiles so non-hover tiles can be
    // carried over without any CSS re-evaluation or rasterization.
    // Key: (page_x bits, page_y bits, layer_id) - deterministic since tile positions don't
    // change. The layer id is essential: overlapping layers (e.g. the base layer and a sticky
    // header) share a page position, and keying by position alone would collapse them into one,
    // dropping the other tile and leaving a blank gap on the next hover repaint.
    let mut prev_by_pos: std::collections::HashMap<(u64, u64, u64), BakedTile> = prev_baked_tiles
        .into_iter()
        .map(|t| ((t.page_x.to_bits(), t.page_y.to_bits(), t.layer_id), t))
        .collect();

    // Full-page paint rect and back-to-front layer order - used both to re-emit carried tiles in
    // order (below / in the early-return) and by stages 5–6 further down.
    // Paint across the full tile-grid width, not the viewport width: the grid's column count
    // comes from the LAYOUT width (`root_dimension.width`), so a viewport narrower than the
    // layout (horizontal overflow, or a not-yet-allocated 0-width viewport) would collapse this
    // rect and leave every column but the first unpainted and unrasterized.
    let page_width = tile_list.layer_list.layout_tree.root_dimension.width;
    let full_page_rect = PipelineRect::new(0.0, 0.0, page_width.max(viewport.width as f64), page_height.max(1.0));
    let layer_ids = tile_list.layer_list.layer_ids.read().clone();

    // Mark tiles that DON'T intersect the hover region as Clean.  For Clean tiles we
    // carry the previous BakedTile forward; for Dirty tiles we re-evaluate CSS only
    // for the elements they contain (targeted invalidation).
    // Drop the stale styles once, up front, rather than once per overlapping tile: the node
    // set is the same every time round the loop, and doing it here means it still happens when
    // the damage bounds nothing paintable (a focused element with no box, say) and the loop
    // below is skipped entirely.
    layer_list
        .layout_tree
        .render_tree
        .doc
        .invalidate_style_for_nodes(dirty_nodes);

    let mut clean_baked: Vec<BakedTile> = Vec::with_capacity(total_tiles);
    if let Some(damage_rect) = damage_rect {
        // Compared in device pixels, where a tile's extent is exact.
        let damaged = |rect| {
            gosub_render_pipeline::render::backend::device_rect_meets(
                rect,
                damage_rect.x,
                damage_rect.y,
                damage_rect.width,
                damage_rect.height,
                scale,
            )
        };
        for tile in tile_list.arena.values_mut() {
            let tile_rect = tile.rect;
            let device = gosub_render_pipeline::render::backend::tile_device_rect(
                tile_rect.x,
                tile_rect.y,
                tile_rect.width,
                tile_rect.height,
                scale,
            );
            if damaged(device) {
                // Leave it Dirty so stages 5-6 repaint it. Everything else in the tile keeps
                // its cached CSS - only the damaged nodes were invalidated, above.
                continue;
            }

            tile.state = TileState::Ready;
            let key = (tile_rect.x.to_bits(), tile_rect.y.to_bits(), tile.layer_id.as_u64());
            if let Some(baked) = prev_by_pos.remove(&key) {
                clean_baked.push(baked);
            }
        }
        // The rest was baked outside the band. Undamaged pixels stay; damaged ones are stale and
        // go. Nothing shows the gap: the band covers every row scrolling can reach without a new
        // pass, and that pass paints whatever has no baked tile.
        clean_baked.extend(prev_by_pos.into_values().filter(|baked| {
            let (x, y) = (tile_device_px(baked.page_x, scale), tile_device_px(baked.page_y, scale));
            !damaged((x as i64, y as i64, baked.width, baked.height))
        }));
    } else {
        // Nothing localised to repaint - carry every previous tile forward, but re-emit in
        // back-to-front layer order (see order_baked_tiles_by_layer): `into_values()` is
        // unordered and would scramble overlapping-layer compositing.
        let all_tiles = order_baked_tiles_by_layer(&layer_ids, prev_by_pos);
        let cached_tiles = Arc::new(cpu_cached_tiles(&all_tiles));
        return PipelineCache {
            tiles: all_tiles,
            page_height,
            page_width: layer_list.layout_tree.root_dimension.width,
            cached_tiles,
            layer_list: Some(layer_list),
            hit_regions: Vec::new(),
            fragment_targets: Vec::new(),
            tile_list: Some(tile_list),
            tile_pixel_cache: prev_tile_cache,
            scale,
        };
    }

    // Stage 5: paint ONLY dirty (hover-affected) tiles. `full_page_rect` and `layer_ids` were
    // computed above (shared with the carry-over ordering).
    let ts5 = timing_start!(gosub_shared::timing::Timing::PipelineHoverPainting);
    paint_dirty_tiles(&mut tile_list, &layer_ids, full_page_rect, rasterizer, scale);
    timing_stop!(ts5);

    // Stage 6 (hover): rasterize the dirty tiles with the active backend's rasterizer + strategy.
    let (baked_tiles, new_tile_cache) = match (strategy, rasterizer) {
        (RasterStrategy::ParallelCached, Some(rasterizer)) => rasterize_parallel(
            rasterizer,
            scale,
            &layer_ids,
            &mut tile_list,
            full_page_rect,
            &media_store,
            &prev_tile_cache,
            gosub_shared::timing::Timing::PipelineHoverRasterize,
        ),
        (RasterStrategy::Sequential, Some(rasterizer)) => rasterize_sequential(
            rasterizer,
            scale,
            &layer_ids,
            &mut tile_list,
            full_page_rect,
            &media_store,
        ),
        _ => (Vec::new(), std::collections::HashMap::new()),
    };

    // Merge newly rasterized hover tiles + carried-over clean tiles, keyed by position+layer, then
    // re-emit in back-to-front layer order so overlapping layers composite correctly (a plain
    // `dirty ++ clean` concat scrambles the order - `clean_baked` came out of a HashMap - which
    // corrupts overlap regions like a sticky header and every scroll frame reusing this cache).
    let by_key: std::collections::HashMap<(u64, u64, u64), BakedTile> = baked_tiles
        .into_iter()
        .chain(clean_baked)
        .map(|t| ((t.page_x.to_bits(), t.page_y.to_bits(), t.layer_id), t))
        .collect();
    let all_baked_tiles = order_baked_tiles_by_layer(&layer_ids, by_key);

    let cached_tiles = Arc::new(cpu_cached_tiles(&all_baked_tiles));

    PipelineCache {
        tiles: all_baked_tiles,
        page_height,
        page_width: layer_list.layout_tree.root_dimension.width,
        cached_tiles,
        layer_list: Some(layer_list),
        hit_regions: Vec::new(),
        fragment_targets: Vec::new(),
        tile_list: Some(tile_list),
        tile_pixel_cache: new_tile_cache,
        scale,
    }
}

/// Style and draw on this thread under `env`, the media environment of the tab about to be
/// styled or drawn: what `@media` and `light-dark()` read, and the scheme engine controls are
/// drawn in.
fn install_media_environment(env: MediaEnvironment) {
    gosub_render_pipeline::common::theme::set_dark(env.color_scheme == ColorScheme::Dark);
    gosub_css3::media_query::set_media_environment(env);
}

/// Stage 5: paint every dirty tile. Callers steer the work through tile state - carried-over
/// (`Ready`) and out-of-window (`Deferred`) tiles are skipped.
fn paint_dirty_tiles(
    tile_list: &mut TileList,
    layer_ids: &[LayerId],
    full_page_rect: PipelineRect,
    rasterizer: Option<&(dyn Rasterable + Send + Sync)>,
    scale: f64,
) {
    let paint_state = paint_state(layer_ids.len(), full_page_rect);
    let painter = Painter::new(tile_list.layer_list.clone(), rasterizer.and_then(|r| r.font_system()))
        .with_shape_cache(Arc::clone(&tile_list.shape_cache))
        .with_scale(scale);

    let mut painted = Vec::new();
    for &layer_id in layer_ids {
        for tile_id in tile_list.get_intersecting_tiles(layer_id, full_page_rect) {
            let Some(tile) = tile_list.get_tile_mut(tile_id) else {
                continue;
            };
            if tile.state != TileState::Dirty {
                continue;
            }
            for tiled_element in &mut tile.elements {
                tiled_element.paint_commands = painter.paint(tiled_element, &paint_state);
            }
            painted.push(tile_id);
        }
    }
    // A grid can outlive its pass (the scroll/extend path reuses one), and then the commands
    // written here have to be released before the next pass paints. Reporting them is what
    // makes that a walk of these tiles instead of the whole page.
    tile_list.note_painted(painted);
}

/// What a tile pass paints with: every layer shown, no debug overlays.
fn paint_state(layer_count: usize, viewport: PipelineRect) -> BrowserState {
    BrowserState {
        visible_layer_list: vec![true; layer_count],
        wireframed: WireframeState::None,
        debug_hover: false,
        current_hovered_element: None,
        show_tilegrid: false,
        debug_table_cells: std::env::var("GOSUB_DEBUG_TABLE_CELLS").is_ok(),
        viewport,
        tile_list: None,
        dpi_scale_factor: 1.0,
    }
}

/// Re-emit baked tiles in strict back-to-front layer order (the same order a full render
/// produces them). The compositor blits tiles in list order with source-over, so overlapping
/// layers (e.g. the base layer and a `position: sticky`/`fixed` header sharing a page position)
/// must stay layer-ordered or a lower tile paints over a higher one. `by_key` maps
/// `(page_x bits, page_y bits, layer_id)` → tile. Ordering does not go through the tile grid:
/// most baked tiles lie outside the band it covers. Within a layer the tiles do not overlap, so
/// row order there only makes the list deterministic. A tile of a layer that is gone is dropped.
fn order_baked_tiles_by_layer(
    layer_ids: &[LayerId],
    by_key: std::collections::HashMap<(u64, u64, u64), BakedTile>,
) -> Vec<BakedTile> {
    let rank: std::collections::HashMap<u64, usize> =
        layer_ids.iter().enumerate().map(|(i, id)| (id.as_u64(), i)).collect();
    let mut ordered: Vec<(usize, BakedTile)> = by_key
        .into_values()
        .filter_map(|tile| rank.get(&tile.layer_id).map(|&r| (r, tile)))
        .collect();
    ordered.sort_by(|(ra, a), (rb, b)| {
        ra.cmp(rb)
            .then(a.page_y.total_cmp(&b.page_y))
            .then(a.page_x.total_cmp(&b.page_x))
    });
    ordered.into_iter().map(|(_, tile)| tile).collect()
}

/// Stage 7: composite visible tiles from the cache into `rl`.
///
/// Selects tiles that intersect `(scroll_x, scroll_y, vp_w, vp_h)` and blits them at
/// screen-relative positions. This is the only work done on every scroll tick. The tiles were
/// rasterized at `scale` device px per CSS px.
fn pipeline_composite(
    cache: &PipelineCache,
    scroll_x: f64,
    scroll_y: f64,
    vp_w: f64,
    vp_h: f64,
    scale: f64,
    rl: &mut RenderList,
) {
    let ts7 = timing_start!(gosub_shared::timing::Timing::PipelineComposite);

    for tile in &cache.tiles {
        // Resolve the tile's position in viewport space (fixed tiles ignore scroll), then cull
        // against the viewport rect [0, vp].
        let (ex, ey) = anchored_tile_pos(tile.page_x, tile.page_y, scroll_x, scroll_y, tile.anchor);
        let (w, h) = (f64::from(tile.width) / scale, f64::from(tile.height) / scale);
        if ex + w <= 0.0 || ey + h <= 0.0 || ex >= vp_w || ey >= vp_h {
            continue;
        }

        // The display-list (null/CPU) compositor only handles CPU pixels; GPU-resident tiles are
        // composited by the backend's `composite_tiles` step instead.
        let TilePixels::Cpu(data) = &tile.pixels else {
            continue;
        };
        rl.items.push(DisplayItem::Blit {
            x: ex as f32,
            y: ey as f32,
            w: tile.width,
            h: tile.height,
            data: data.clone(),
            format: tile.format,
            opacity: tile.opacity,
        });
    }

    timing_stop!(ts7);
}

/// The image decoder this engine should use, if any. A context can be built
/// before the engine starts and resolves the process settings, so the
/// dispatch precondition is checked here too: without it a decoder child is
/// the embedder re-exec'd, per image. Decoding then stays in-process.
#[cfg(feature = "process-isolation")]
fn image_decoder_from(config: &Config) -> Option<std::sync::Arc<dyn gosub_interface::media_decoder::ImageDecoder>> {
    (crate::child_process::was_dispatched() && config.get_bool("security.image_decoder_process"))
        .then(|| std::sync::Arc::new(crate::decoder_process::client::ProcessImageDecoder) as _)
}

#[cfg(not(feature = "process-isolation"))]
fn image_decoder_from(_config: &Config) -> Option<std::sync::Arc<dyn gosub_interface::media_decoder::ImageDecoder>> {
    None
}

#[cfg(test)]
// `clippy.toml` exempts `unwrap`, `expect` and `panic` in tests centrally, but clippy has no
// `allow-unreachable-in-tests` to match, so the one lint that cannot be waived there is waived
// here. Test code asserting an invariant it set up itself is the case those options exist for.
#[allow(clippy::unreachable)]
mod tests {
    use super::parse_clear_color;

    /// A process that never dispatched child roles (this test binary) decodes
    /// in-process even with the decoder setting on: a decoder child would be
    /// this binary re-exec'd.
    #[cfg(feature = "process-isolation")]
    #[test]
    fn an_undispatched_process_gets_no_decoder_child() {
        let config = crate::engine::settings_store::default_config();
        assert!(config.get_bool("security.image_decoder_process"), "on by default");
        assert!(!crate::child_process::was_dispatched());
        assert!(super::image_decoder_from(&config).is_none());
    }

    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    mod remote_passes {
        use super::super::*;
        use crate::engine::settings_store;
        use crate::html::DefaultRenderConfig;

        /// A script that found its page gone has it loaded again - unless the page was
        /// replaced since, and it is another page's turn.
        #[test]
        fn a_lost_page_is_loaded_again_only_while_it_is_the_page() {
            use std::sync::atomic::Ordering;

            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.remote_page_ready = true;

            // nothing was lost
            ctx.reload_lost_remote_page();
            assert!(ctx.remote_page_ready());

            // lost under an epoch that has passed
            let then = ctx.remote_epoch();
            ctx.remote_epoch.fetch_add(1, Ordering::AcqRel);
            ctx.remote_page_lost.store(then.wrapping_add(1), Ordering::Release);
            ctx.reload_lost_remote_page();
            assert!(ctx.remote_page_ready(), "that was another page");

            // lost under the current one, and only acted on once
            ctx.remote_page_lost
                .store(ctx.remote_epoch().wrapping_add(1), Ordering::Release);
            ctx.reload_lost_remote_page();
            assert!(!ctx.remote_page_ready());
            ctx.remote_page_ready = true;
            ctx.reload_lost_remote_page();
            assert!(ctx.remote_page_ready());
        }

        /// A context waiting on `what`, answered with `page`, laid out 600px tall unless `what`
        /// is a resize.
        fn answered(
            what: RemotePass,
            scroll_y: f64,
            page: crate::fork_server::client::RenderedPage,
        ) -> BrowsingContext<DefaultRenderConfig> {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send((Ok(page), std::time::Duration::ZERO)).unwrap();
            let viewport_height = match &what {
                RemotePass::Resize((_, height)) => *height,
                _ => 600.0,
            };
            ctx.remote_inflight = Some(InflightPass {
                what: what.kind(),
                generation: ctx.remote_epoch.load(std::sync::atomic::Ordering::Acquire),
                scroll: (0.0, scroll_y),
                viewport_height,
                scale: 1.0,
                page_url: "https://site.test/".into(),
                rx,
            });
            ctx
        }

        fn empty_page() -> crate::fork_server::client::RenderedPage {
            crate::fork_server::client::RenderedPage {
                summary: Default::default(),
                tiles: Vec::new(),
                hit_regions: Vec::new(),
                evicted: Vec::new(),
                effects: Vec::new(),
                scripts: Vec::new(),
            }
        }

        /// What a renderer that retains no page for the tab answers.
        fn no_page() -> crate::fork_server::client::RenderedPage {
            let mut page = empty_page();
            page.summary.no_page = true;
            page
        }

        /// A scroll that came while a hover pass ran was not issued; when the
        /// hover lands, the viewport that moved past the rastered window
        /// still asks for it.
        #[test]
        fn a_hover_pass_rechecks_a_viewport_that_moved_meanwhile() {
            let tall = || {
                let mut page = empty_page();
                page.summary.page_height = 5000.0;
                page
            };
            let mut ctx = answered(RemotePass::Hover, 0.0, tall());
            // Viewport first: setting it drops the pipeline cache.
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 600,
            });
            ctx.adopt_remote_page(tall(), 1.0);
            ctx.tile_budget.note_rastered_window(
                PipelineRect::new(0.0, 0.0, 400.0, 600.0),
                PipelineDimension::new(400.0, 5000.0),
            );
            ctx.scroll_y = 3000.0;
            ctx.raster_dirty = false;
            ctx.poll_remote_passes();
            assert!(
                ctx.raster_dirty,
                "the viewport moved past the rastered window during the hover"
            );
        }

        /// A page rendered out of process has no local layer list; its width comes from the
        /// renderer's summary, or nothing bounds horizontal scrolling on it.
        #[test]
        fn a_remote_page_reports_its_width() {
            let mut page = empty_page();
            page.summary.page_width = 1200.0;
            let mut ctx = answered(RemotePass::Hover, 0.0, empty_page());
            ctx.adopt_remote_page(page, 1.0);
            assert_eq!(ctx.page_width(), 1200.0);
        }

        /// A pass started for the page a new document replaces is stale the
        /// moment the document is replaced, not only once a render lands:
        /// its media page must not be adopted.
        #[test]
        fn a_new_document_supersedes_a_pass_in_flight() {
            let mut page = empty_page();
            page.summary.page_height = 5000.0;
            let mut ctx = answered(RemotePass::Media, 0.0, page);
            let doc = gosub_html5::html_compile::<DefaultRenderConfig>("<p>the next page</p>");
            ctx.set_document(Arc::new(doc), None);
            ctx.poll_remote_passes();
            assert_ne!(
                ctx.active_page_height(),
                Some(5000.0),
                "the old page's media pass was adopted"
            );
        }

        /// A blank page lays out 0px tall and a hover over it repaints
        /// nothing: an empty answer from a page the renderer does retain,
        /// which must not cost a full render per pointer move.
        #[test]
        fn an_empty_hover_pass_on_a_blank_page_does_not_render_again() {
            let mut ctx = answered(RemotePass::Hover, 0.0, empty_page());
            ctx.poll_remote_passes();
            assert!(
                !matches!(ctx.damage.level(), crate::engine::damage::DamageLevel::Rebuild),
                "{:?}",
                ctx.damage.level()
            );
        }

        /// A media pass rendered the window where the viewport was when it
        /// started; if the viewport moved on meanwhile, the new spot still
        /// needs rendering rather than being taken as rendered.
        #[test]
        fn a_media_pass_records_the_window_it_rendered() {
            let mut page = empty_page();
            page.summary.page_height = 5000.0;
            let mut ctx = answered(RemotePass::Media, 0.0, page);
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 600,
            });
            ctx.scroll_y = 3000.0;
            ctx.raster_dirty = false;
            ctx.poll_remote_passes();
            assert!(ctx.raster_dirty, "the viewport moved past what the pass rendered");
        }

        /// A context at `scroll_y` in a 400x600 viewport on a remote page 5000px tall, waiting
        /// on `what`, answered with a page `page_height` tall.
        fn shrinking(what: RemotePass, scroll_y: f64, page_height: f64) -> BrowsingContext<DefaultRenderConfig> {
            let mut page = empty_page();
            page.summary.page_height = page_height;
            if matches!(what, RemotePass::Input(..)) {
                // An input pass that laid the page out again ships its hit regions.
                page.hit_regions = vec![crate::fork_server::protocol::HitRegion {
                    x: 0.0,
                    y: 0.0,
                    width: 100.0,
                    height: 100.0,
                    node_id: 1,
                    anchor: crate::fork_server::protocol::TileWireAnchor::Scroll,
                    link: None,
                    image: None,
                    cursor: Default::default(),
                    editable: false,
                    link_referrer_policy: None,
                }];
            }
            let mut ctx = answered(what, scroll_y, page);
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 600,
            });
            let mut tall = empty_page();
            tall.summary.page_height = 5000.0;
            ctx.adopt_remote_page(tall, 1.0);
            ctx.scroll_y = scroll_y;
            // What the last pass rendered there.
            ctx.note_rastered_window();
            ctx.raster_dirty = false;
            ctx
        }

        /// A pass that lays the page out again and comes back shorter than the offset moves the
        /// offset onto it, and asks for the window there: the renderer rasterized the window
        /// at the old offset, which holds nothing. An offset that still fits is kept.
        #[test]
        fn a_pass_that_shortens_the_page_pulls_the_offset_onto_it() {
            let input = || {
                RemotePass::Input(
                    crate::fork_server::protocol::InputEvent::PointerMove { x: 0.0, y: 0.0 },
                    (0.0, 3000.0),
                )
            };
            for (what, name) in [
                (RemotePass::Resize((400.0, 600.0)), "resize"),
                (RemotePass::Media, "media"),
                (input(), "input"),
            ] {
                let mut ctx = shrinking(what, 3000.0, 100.0);
                ctx.poll_remote_passes();
                assert_eq!(ctx.active_page_height(), Some(100.0), "{name}");
                assert_eq!(ctx.scroll_xy(), (0.0, 0.0), "{name}");
                assert!(ctx.take_scroll_clamped(), "{name}");
                assert!(
                    ctx.raster_dirty,
                    "{name}: the window at the new offset was not asked for"
                );
            }
            for (what, name) in [
                (RemotePass::Resize((400.0, 600.0)), "resize"),
                (RemotePass::Media, "media"),
                (input(), "input"),
            ] {
                let mut ctx = shrinking(what, 1000.0, 2000.0);
                ctx.poll_remote_passes();
                assert_eq!(ctx.scroll_xy(), (0.0, 1000.0), "{name}");
                assert!(!ctx.take_scroll_clamped(), "{name}");
            }
        }

        /// A pass laid the page out in the 600px viewport it started in; a taller one that came
        /// meanwhile is laid out next. The offset is held against the page the pass answers
        /// with in the viewport it was laid out in, not in the newer one: 5000 fits a 6000px
        /// page under 600px. A page too short for the offset in either still pulls it in.
        #[test]
        fn a_pass_clamps_against_the_viewport_it_was_laid_out_in() {
            let input = || {
                RemotePass::Input(
                    crate::fork_server::protocol::InputEvent::PointerMove { x: 0.0, y: 0.0 },
                    (0.0, 5000.0),
                )
            };
            // What `set_layout_viewport` does with a pass in flight on a resident renderer: the
            // tab's viewport changes now, the size waits for the pass.
            let taller = |ctx: &mut BrowsingContext<DefaultRenderConfig>| {
                ctx.viewport.height = 1200;
                ctx.remote_resize_pending = Some((400.0, 1200.0));
            };
            for (what, name) in [
                (RemotePass::Resize((400.0, 600.0)), "resize"),
                (RemotePass::Media, "media"),
                (input(), "input"),
            ] {
                let mut ctx = shrinking(what, 5000.0, 6000.0);
                taller(&mut ctx);
                ctx.poll_remote_passes();
                assert_eq!(ctx.scroll_xy(), (0.0, 5000.0), "{name}");
                assert!(!ctx.take_scroll_clamped(), "{name}");
            }
            for (what, name) in [
                (RemotePass::Resize((400.0, 600.0)), "resize"),
                (RemotePass::Media, "media"),
                (input(), "input"),
            ] {
                let mut ctx = shrinking(what, 5000.0, 100.0);
                taller(&mut ctx);
                ctx.poll_remote_passes();
                assert_eq!(ctx.scroll_xy(), (0.0, 0.0), "{name}");
                assert!(ctx.take_scroll_clamped(), "{name}");
            }
        }

        /// A resize pass answers with the whole page at its new size, like a
        /// media pass: what came back replaces the tab's geometry.
        #[test]
        fn a_resize_pass_replaces_the_page_geometry() {
            let mut page = empty_page();
            page.summary.page_height = 1899.0;
            let mut ctx = answered(RemotePass::Resize((600.0, 720.0)), 0.0, page);
            ctx.poll_remote_passes();
            assert_eq!(ctx.active_page_height(), Some(1899.0));
            assert!(
                !matches!(ctx.damage.level(), crate::engine::damage::DamageLevel::Rebuild),
                "{:?}",
                ctx.damage.level()
            );
        }

        /// A resize pass rasterizes the viewport alone. Once the drag pauses,
        /// the margin a scroll could reach is asked for.
        #[test]
        fn a_resize_pass_asks_for_the_margin_once_the_drag_pauses() {
            let mut page = empty_page();
            page.summary.page_height = 5000.0;
            let mut ctx = answered(RemotePass::Resize((400.0, 600.0)), 0.0, page);
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 600,
            });
            ctx.raster_dirty = false;
            ctx.poll_remote_passes();
            assert!(ctx.raster_dirty, "the rows below the viewport were never rastered");
        }

        /// While another size waits, the margin is not asked for: the next
        /// resize replaces every tile, and a scroll pass between the two would
        /// cost what the tight band saved.
        #[test]
        fn a_resize_pass_mid_drag_leaves_the_margin_alone() {
            let mut page = empty_page();
            page.summary.page_height = 5000.0;
            let mut ctx = answered(RemotePass::Resize((400.0, 600.0)), 0.0, page);
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 600,
            });
            ctx.remote_resize_pending = Some((380.0, 600.0));
            ctx.raster_dirty = false;
            ctx.poll_remote_passes();
            assert!(!ctx.raster_dirty, "a scroll pass was asked for mid-drag");
        }

        /// A renderer that no longer retains the page cannot lay it out at a
        /// new size: the tab renders the page again.
        #[test]
        fn a_resize_pass_without_a_retained_page_renders_the_page_again() {
            let mut ctx = answered(RemotePass::Resize((600.0, 720.0)), 0.0, no_page());
            ctx.poll_remote_passes();
            assert!(
                matches!(ctx.damage.level(), crate::engine::damage::DamageLevel::Rebuild),
                "{:?}",
                ctx.damage.level()
            );
        }

        /// A size that arrived while a pass ran is laid out once the pass
        /// lands, before any input that waited: that input was measured
        /// against the viewport the page is about to be laid out for.
        #[test]
        fn a_pending_resize_is_issued_once_the_pass_lands() {
            let mut ctx = answered(RemotePass::Hover, 0.0, empty_page());
            ctx.remote_resize_pending = Some((600.0, 720.0));
            ctx.poll_remote_passes();
            // No resident renderer here: the pass cannot start, but it was taken.
            assert!(ctx.remote_resize_pending.is_none());
        }

        /// A renderer that no longer retains the page says so for a hover as
        /// for a scroll: the tab renders the page again.
        #[test]
        fn an_empty_hover_pass_renders_the_page_again() {
            let mut ctx = answered(RemotePass::Hover, 0.0, no_page());
            ctx.poll_remote_passes();
            assert!(
                matches!(ctx.damage.level(), crate::engine::damage::DamageLevel::Rebuild),
                "{:?}",
                ctx.damage.level()
            );
        }

        /// Records the navigation each render pass binds its loader to.
        #[derive(Debug, Default)]
        struct BindingLoader(parking_lot::Mutex<Vec<Option<crate::engine::types::NavigationId>>>);

        impl crate::net::resource_loader::ResourceLoader for BindingLoader {
            fn load(
                &self,
                url: &Url,
                _: crate::net::types::ResourceKind,
            ) -> Result<crate::net::resource_loader::LoadedResource, crate::net::resource_loader::LoadError>
            {
                Err(crate::net::resource_loader::LoadError::UnsupportedUrl(url.to_string()))
            }

            fn for_document(
                &self,
                _: Option<&Url>,
                _: gosub_sonar::ReferrerPolicy,
                navigation: Option<crate::engine::types::NavigationId>,
            ) -> Option<Arc<dyn crate::net::resource_loader::ResourceLoader>> {
                self.0.lock().push(navigation);
                None
            }
        }

        /// A render pass binds its loader to the navigation that committed the page it renders,
        /// and a page installed without one binds none.
        #[test]
        fn a_pass_binds_its_loader_to_the_committing_navigation() {
            let loader = Arc::new(BindingLoader::default());
            let mut ctx: BrowsingContext<DefaultRenderConfig> =
                BrowsingContext::with_loader(settings_store::default_config(), loader.clone());
            let a = crate::engine::types::NavigationId::new();
            ctx.set_document_source(Url::parse("https://a.test/").unwrap(), "<p>a".into());
            ctx.set_document_navigation(a);
            ctx.loader_for_document();
            ctx.set_document_source(Url::parse("https://b.test/").unwrap(), "<p>b".into());
            ctx.loader_for_document();
            assert_eq!(*loader.0.lock(), vec![Some(a), None]);
        }
    }

    mod point_queries {
        use super::super::*;
        use crate::engine::settings_store;
        use crate::html::DefaultRenderConfig;
        use gosub_css3::system::Css3System;

        /// Lays out a page with an `id` target and an `<a name>` target at known offsets and
        /// resolves fragments against it.
        fn context_with_targets() -> BrowsingContext<DefaultRenderConfig> {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            });
            let html = r#"<html><body style="margin:0">
                <div style="height:1000px"></div>
                <h2 id="section-2" style="margin:0;height:20px">Two</h2>
                <div style="height:500px"></div>
                <a name="legacy anchor" style="display:block;height:10px"></a>
                <div style="height:2000px"></div>
            </body></html>"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            ctx
        }

        /// `@media (scripting)` answers for the document the tab shows: the flag its parser
        /// went by, which is what hides or shows its `noscript` elements.
        #[test]
        fn the_scripting_media_feature_follows_the_document() {
            use gosub_shared::byte_stream::{ByteStream, Encoding};

            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            assert!(!ctx.media_environment().scripting, "no document, no scripting");

            for scripting in [true, false] {
                let mut stream = ByteStream::from_str("<html><body><p>page</p></body></html>", Encoding::UTF8);
                let mut doc =
                    gosub_html5::document::builder::DocumentBuilderImpl::new_document::<DefaultRenderConfig>(None);
                let options = gosub_html5::parser::Html5ParserOptions {
                    scripting_enabled: scripting,
                    ..Default::default()
                };
                let _ = gosub_html5::parser::Html5Parser::<DefaultRenderConfig>::parse_document(
                    &mut stream,
                    &mut doc,
                    Some(options),
                );
                ctx.set_document(Arc::new(doc), None);
                assert_eq!(ctx.media_environment().scripting, scripting);
            }
        }

        /// A whole page's render passes on where the renderer's autofocus put the focus, and
        /// nothing else it asks for: no input produced that pass.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        #[test]
        fn a_remote_page_brings_its_autofocus_and_nothing_else() {
            use crate::fork_server::protocol::Effect;
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.adopt_remote_page(
                crate::fork_server::client::RenderedPage {
                    summary: Default::default(),
                    tiles: Vec::new(),
                    hit_regions: Vec::new(),
                    evicted: Default::default(),
                    scripts: Vec::new(),
                    effects: vec![
                        Effect::Navigate {
                            url: "https://elsewhere.test/".into(),
                            post: false,
                            body: None,
                            referrer_policy: None,
                        },
                        Effect::Focus {
                            focused: true,
                            editable: true,
                            bounds: None,
                        },
                        Effect::PasteRequested,
                    ],
                },
                1.0,
            );
            let effects = ctx.take_remote_effects();
            assert!(
                matches!(effects.as_slice(), [(_, Effect::Focus { focused: true, .. })]),
                "{effects:?}"
            );
        }

        /// A remotely rendered page has no local layout; the renderer's target
        /// list (the same collector over the same page) resolves the same way.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        #[test]
        fn a_remote_page_resolves_fragments_from_the_renderers_targets() {
            let mut ctx = context_with_targets();
            let targets = {
                let layer_list = ctx.active_layer_list().expect("laid out");
                let doc = ctx.document.as_ref().expect("document");
                crate::html::collect_fragment_targets(layer_list, doc)
            };
            ctx.adopt_remote_page(
                crate::fork_server::client::RenderedPage {
                    summary: crate::fork_server::protocol::PageSummary {
                        fragment_targets: targets,
                        ..Default::default()
                    },
                    tiles: Vec::new(),
                    hit_regions: Vec::new(),
                    evicted: Default::default(),
                    effects: Vec::new(),
                    scripts: Vec::new(),
                },
                1.0,
            );
            assert!(ctx.active_layer_list().is_none(), "a remote page keeps no layout");

            let y = ctx.fragment_target_y("section-2").expect("id target");
            assert!((y - 1000.0).abs() < 1.0, "expected ~1000, got {y}");
            let y = ctx.fragment_target_y("legacy%20anchor").expect("name target");
            assert!((y - 1520.0).abs() < 1.0, "expected ~1520, got {y}");
            assert_eq!(ctx.fragment_target_y("nope"), None);
        }

        /// A remotely rendered page has no document to hit-test for the cursor;
        /// the renderer's hit regions say what is under the pointer.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        #[test]
        fn a_remote_page_reports_the_cursor_its_hit_regions_name() {
            use crate::engine::events::CursorShape;
            use crate::fork_server::protocol::{HitCursor, HitRegion, TileWireAnchor};
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            });
            let region = |x: f64, cursor: HitCursor, link: Option<&str>| HitRegion {
                x,
                y: 0.0,
                width: 100.0,
                height: 100.0,
                node_id: x as u64 + 1,
                anchor: TileWireAnchor::Scroll,
                link: link.map(str::to_string),
                image: None,
                cursor,
                editable: false,
                link_referrer_policy: None,
            };
            ctx.adopt_remote_page(
                crate::fork_server::client::RenderedPage {
                    summary: Default::default(),
                    tiles: Vec::new(),
                    hit_regions: vec![
                        region(0.0, HitCursor::Pointer, Some("https://example.test/")),
                        region(100.0, HitCursor::Text, None),
                    ],
                    evicted: Default::default(),
                    effects: Vec::new(),
                    scripts: Vec::new(),
                },
                1.0,
            );
            assert!(ctx.document.is_none(), "a remote page keeps no document");

            ctx.update_hover(50.0, 50.0);
            assert_eq!(ctx.cursor_at(50.0, 50.0), CursorShape::Pointer, "over the link");
            ctx.update_hover(150.0, 50.0);
            assert_eq!(ctx.cursor_at(150.0, 50.0), CursorShape::Text, "over the text");
            ctx.update_hover(350.0, 250.0);
            assert_eq!(ctx.cursor_at(350.0, 250.0), CursorShape::Default, "over nothing");
        }

        /// A local page resolves every target: the payload cap is the
        /// renderer's, not the lookup's.
        #[test]
        fn a_local_page_resolves_targets_past_the_remote_cap() {
            let count = crate::fork_server::protocol::MAX_FRAGMENT_TARGETS + 1;
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            });
            let anchors: String = (0..count)
                .map(|i| format!(r#"<a name="t{i}" style="display:block;height:1px"></a>"#))
                .collect();
            let html = format!(r#"<html><body style="margin:0">{anchors}</body></html>"#);
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(&html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();

            let last = format!("t{}", count - 1);
            let y = ctx.fragment_target_y(&last).expect("the last target resolves");
            assert!((y - (count - 1) as f64).abs() < 1.0, "expected ~{}, got {y}", count - 1);
        }

        #[test]
        fn resolves_id_name_and_top() {
            let ctx = context_with_targets();
            // The h2 sits right after the 1000px spacer.
            let y = ctx.fragment_target_y("section-2").expect("id target");
            assert!((y - 1000.0).abs() < 1.0, "expected ~1000, got {y}");
            // `<a name>` fallback, percent-encoded in the URL: 1000 + 20 + 500.
            let y = ctx.fragment_target_y("legacy%20anchor").expect("name target");
            assert!((y - 1520.0).abs() < 1.0, "expected ~1520, got {y}");
            assert_eq!(ctx.fragment_target_y(""), Some(0.0));
            assert_eq!(ctx.fragment_target_y("top"), Some(0.0));
            assert_eq!(ctx.fragment_target_y("nope"), None);
        }

        /// Cursor shape derived from what is under the pointer: hand over links, I-beam over
        /// text and inputs, arrow elsewhere.
        #[test]
        fn hover_cursor_follows_content() {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 400,
            });
            let html = r#"<html><body style="margin:0">
                <div style="height:100px;background:#eee"></div>
                <a href="/x" style="display:block;height:100px">link</a>
                <p style="margin:0;height:100px;font-size:20px">plain text</p>
                <input style="display:block;height:50px;width:200px">
            </body></html>"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();

            // Empty div: arrow.
            ctx.update_hover(10.0, 50.0);
            assert_eq!(ctx.hover_cursor(), CursorShape::Default);
            // Link block (its text or its box): hand.
            ctx.update_hover(10.0, 150.0);
            assert_eq!(ctx.hover_cursor(), CursorShape::Pointer);
            // Text in the paragraph: I-beam.
            ctx.update_hover(10.0, 210.0);
            assert_eq!(ctx.hover_cursor(), CursorShape::Text);
            // Text input: I-beam.
            ctx.update_hover(10.0, 320.0);
            assert_eq!(ctx.hover_cursor(), CursorShape::Text);
        }

        /// Context-menu hit test: link/image/text/editable are independent facts about the
        /// point, URLs come back absolute.
        #[test]
        fn hit_test_describes_point() {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 500,
            });
            let html = r#"<html><body style="margin:0">
                <div style="height:100px;background:#eee"></div>
                <a href="/target"><img src="pic.png" style="display:block;width:100px;height:100px"></a>
                <p style="margin:0;height:100px;font-size:20px">  some words  </p>
                <textarea style="display:block;height:50px;width:200px"></textarea>
            </body></html>"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            let base = Url::parse("https://example.com/dir/page.html").unwrap();

            // Empty area.
            assert_eq!(ctx.hit_test(10.0, 50.0, Some(&base)), HitTestResponse::default());
            // Linked image: both facts, absolute URLs.
            let hit = ctx.hit_test(50.0, 150.0, Some(&base));
            assert_eq!(hit.link_url.as_deref(), Some("https://example.com/target"));
            assert_eq!(hit.image_url.as_deref(), Some("https://example.com/dir/pic.png"));
            assert!(!hit.is_editable);
            // Paragraph text: trimmed content, no link.
            let hit = ctx.hit_test(10.0, 210.0, Some(&base));
            assert_eq!(hit.text.as_deref(), Some("some words"));
            assert_eq!(hit.link_url, None);
            // Textarea: editable.
            let hit = ctx.hit_test(10.0, 320.0, Some(&base));
            assert!(hit.is_editable);
            // No document URL: nothing to judge the link from, so nothing is offered.
            let hit = ctx.hit_test(50.0, 150.0, None);
            assert_eq!(hit.link_url, None);
            assert_eq!(hit.image_url, None);
        }

        /// A context menu acts as the user: a link or image the page could not follow
        /// itself is not offered to "open in new tab", "save link as" or "save image as".
        #[test]
        fn hit_test_offers_only_what_the_page_could_reach() {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 500,
            });
            let html = r#"<html><body style="margin:0">
                <a href="file:///home/u/.ssh/id_ed25519"><img src="file:///etc/passwd" style="display:block;width:100px;height:100px"></a>
                <a href="gosub://settings"><img src="data:image/png;base64,AA" style="display:block;width:100px;height:100px"></a>
            </body></html>"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();

            let remote = Url::parse("https://evil.test/report.html").unwrap();
            for y in [50.0, 150.0] {
                let hit = ctx.hit_test(50.0, y, Some(&remote));
                assert_eq!(hit.link_url, None, "at {y}");
                assert_eq!(hit.image_url, None, "at {y}");
            }

            // The same file link from a file page is one the page could follow.
            let local = Url::parse("file:///home/u/notes.html").unwrap();
            let hit = ctx.hit_test(50.0, 50.0, Some(&local));
            assert_eq!(hit.link_url.as_deref(), Some("file:///home/u/.ssh/id_ed25519"));
            assert_eq!(hit.image_url.as_deref(), Some("file:///etc/passwd"));
        }

        /// Focus model: document-order traversal over focusable elements, wrap-around,
        /// click-to-focus via the nearest focusable ancestor, and `:focus` visibility
        /// through the document.
        #[test]
        fn focus_traversal_and_click_to_focus() {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 500,
            });
            let html = r#"<html><body style="margin:0">
                <a href="/one" style="display:block;height:50px"><span>first</span></a>
                <div style="height:50px">not focusable</div>
                <input style="display:block;height:30px;width:200px">
                <a href="/two" tabindex="-1" style="display:block;height:30px">skipped</a>
                <button style="display:block;height:30px">go</button>
            </body></html>"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();

            // Tab cycles a → input → button → wraps to a. The tabindex=-1 link is skipped.
            assert!(ctx.focus_step(false));
            let a = ctx.focused_node().expect("first focusable");
            assert_eq!(ctx.focused_link().map(|(href, _)| href).as_deref(), Some("/one"));
            assert!(ctx.focus_step(false));
            let input = ctx.focused_node().expect("second");
            assert!(ctx.focused_editable());
            assert!(ctx.focus_step(false));
            let button = ctx.focused_node().expect("third");
            assert!(!ctx.focused_editable());
            assert!(ctx.focus_step(false));
            assert_eq!(ctx.focused_node(), Some(a), "wraps around");
            assert!(ctx.focus_step(true));
            assert_eq!(ctx.focused_node(), Some(button), "shift-tab goes back");
            assert_ne!(a, input);

            // The snapshot agrees (this is what :focus matching reads).
            let ix = ctx.interaction_snapshot();
            assert!(ix.is_focused(button));
            assert!(!ix.is_focused(a));

            // Clicking the <span> inside the link focuses the link (nearest focusable
            // ancestor); clicking the plain div blurs.
            assert!(ctx.focus_at(10.0, 25.0));
            assert_eq!(ctx.focused_node(), Some(a));
            assert!(ctx.focus_at(10.0, 75.0));
            assert_eq!(ctx.focused_node(), None);
        }

        /// Moving focus restyles both controls with the new focus once the next pass runs, as
        /// the out-of-process renderer does (`moving_focus_restyles_both_controls` there).
        #[test]
        fn moving_focus_restyles_both_controls() {
            use gosub_interface::style::Color;
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 500,
            });
            let html = r#"<!DOCTYPE html><style>input:focus { color: rgb(255, 0, 0) }</style>
                <input id="a"><input id="b">"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            let a = doc.node_by_named_id("a").expect("input a");
            let b = doc.node_by_named_id("b").expect("input b");
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            let red = |ctx: &BrowsingContext<DefaultRenderConfig>, id| {
                let adapter = ctx.document_adapter.as_ref().expect("an adapter after a pass");
                adapter.computed_style(id).inherited.color == Color::rgba(255, 0, 0, 255)
            };

            assert!(ctx.set_focus(Some(a), true));
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(red(&ctx, a) && !red(&ctx, b));

            assert!(ctx.set_focus(Some(b), true));
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(!red(&ctx, a) && red(&ctx, b));
        }

        /// Regression: a layer whose elements sit entirely outside the page box (fixed
        /// element pushed far off-screen - a common accessibility/hiding pattern) used to
        /// underflow the tiler's tile-count arithmetic and panic the tab worker.
        #[test]
        fn offscreen_layer_does_not_panic_the_tiler() {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            });
            let html = r#"<html><body style="margin:0">
                <div style="height:200px">content</div>
                <div style="position:fixed;left:5000px;top:8000px;width:50px;height:20px">off right+below</div>
                <div style="position:fixed;left:-9999px;top:10px;width:50px;height:20px">off left</div>
            </body></html>"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(ctx.page_height() > 0.0, "page laid out");
        }

        #[test]
        fn unknown_before_layout() {
            let ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            assert_eq!(ctx.fragment_target_y("section-2"), None);
            // Top-of-document needs no layout.
            assert_eq!(ctx.fragment_target_y(""), Some(0.0));
        }
    }

    mod scroll_after_relayout {
        use super::super::*;
        use crate::engine::settings_store;
        use crate::html::DefaultRenderConfig;
        use crate::tab::{MediaOverrides, MediaType};
        use gosub_css3::system::Css3System;

        const PRINT: MediaOverrides = MediaOverrides {
            media_type: Some(MediaType::Print),
            color_scheme: None,
            reduced_motion: None,
            contrast: None,
            forced_colors: None,
        };

        /// A page `tall` px high on the screen, and `short` px high under the condition `when`.
        fn page(tall: u32, short: u32, when: &str) -> String {
            format!(
                r#"<html><head><style>
                    body {{ margin: 0 }} #block {{ height: {tall}px }}
                    @media {when} {{ #block {{ height: {short}px }} }}
                </style></head><body><div id="block">block</div></body></html>"#
            )
        }

        /// A 800x600 context on `html`, laid out and scrolled to `y`.
        fn scrolled(html: &str, y: f64) -> BrowsingContext<DefaultRenderConfig> {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            });
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            ctx.set_scroll(0.0, y);
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.scroll_xy(), (0.0, y), "scrolled before the relayout");
            assert!(!ctx.take_scroll_clamped());
            ctx
        }

        /// Whether the pipeline holds tiles for the top of the viewport: what the next frame
        /// composites.
        fn tiles_under_view(ctx: &BrowsingContext<DefaultRenderConfig>) -> bool {
            let top = ctx.scroll_xy().1;
            let tile_list = ctx.pipeline_cache.as_ref().and_then(|c| c.tile_list.as_ref());
            tile_list.is_some_and(|tiles| tiles.tiled_rows().values().any(|&(lo, hi)| lo <= top && top < hi))
        }

        /// Printing makes the page shorter than the offset: the offset moves onto the page,
        /// is reported once, and the window is rastered there.
        #[test]
        fn a_media_override_pulls_the_offset_onto_a_shorter_page() {
            let mut ctx = scrolled(&page(5000, 100, "print"), 3000.0);
            ctx.set_media_overrides(PRINT);
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.page_height(), 100.0);
            assert_eq!(ctx.scroll_xy(), (0.0, 0.0));
            assert!(tiles_under_view(&ctx), "no tiles where the viewport is");
            assert!(ctx.take_scroll_clamped());
            assert!(!ctx.take_scroll_clamped(), "reported once");
        }

        /// A page still taller than the viewport keeps its last screenful in view, also when the
        /// viewport grows. An offset the shorter page still reaches is kept, and so is one on a
        /// page that grew.
        #[test]
        fn the_offset_stops_at_the_last_screenful_and_one_that_fits_is_kept() {
            let mut ctx = scrolled(&page(5000, 1000, "print"), 3000.0);
            ctx.set_media_overrides(PRINT);
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.scroll_xy(), (0.0, 400.0));
            assert!(tiles_under_view(&ctx), "no tiles where the viewport is");

            let mut ctx = scrolled(&page(5000, 2000, "print"), 1000.0);
            ctx.set_media_overrides(PRINT);
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.page_height(), 2000.0);
            assert_eq!(ctx.scroll_xy(), (0.0, 1000.0));
            assert!(!ctx.take_scroll_clamped());

            let mut ctx = scrolled(&page(2000, 5000, "print"), 1400.0);
            ctx.set_media_overrides(PRINT);
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.scroll_xy(), (0.0, 1400.0));
            assert!(!ctx.take_scroll_clamped());
            // A taller viewport on the same page moves the last screenful up.
            let mut ctx = scrolled(&page(5000, 5000, "print"), 4400.0);
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 800,
                height: 1000,
            });
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.scroll_xy(), (0.0, 4000.0));
            assert!(tiles_under_view(&ctx), "no tiles where the viewport is");
        }

        /// The same for a `resolution` query flipped by the tab's device pixel ratio. 3 is no
        /// host's ratio in this test binary.
        #[test]
        fn a_device_pixel_ratio_override_pulls_the_offset_onto_a_shorter_page() {
            let mut ctx = scrolled(&page(5000, 100, "(min-resolution: 3dppx)"), 3000.0);
            ctx.set_device_pixel_ratio(Some(3.0));
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.page_height(), 100.0);
            assert_eq!(ctx.scroll_xy(), (0.0, 0.0));
            assert!(tiles_under_view(&ctx), "no tiles where the viewport is");
            assert!(ctx.take_scroll_clamped());
        }

        /// The same for a window made narrower than a `max-width` breakpoint.
        #[test]
        fn a_resize_across_a_breakpoint_pulls_the_offset_onto_a_shorter_page() {
            let mut ctx = scrolled(&page(5000, 100, "(max-width: 500px)"), 3000.0);
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 600,
            });
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.page_height(), 100.0);
            assert_eq!(ctx.scroll_xy(), (0.0, 0.0));
            assert!(tiles_under_view(&ctx), "no tiles where the viewport is");
            assert!(ctx.take_scroll_clamped());
        }

        /// The GPU scene path lays the page out on its own.
        #[test]
        fn the_scene_path_pulls_the_offset_onto_a_shorter_page() {
            let mut ctx = scrolled(&page(5000, 100, "print"), 3000.0);
            ctx.set_media_overrides(PRINT);
            ctx.pipeline_cache = None;
            ctx.rebuild_scene_cache_if_needed();
            assert_eq!(ctx.page_height(), 100.0);
            assert_eq!(ctx.scroll_xy(), (0.0, 0.0));
            assert!(ctx.take_scroll_clamped());
        }
    }

    mod device_pixel_ratio {
        use super::super::*;
        use crate::engine::settings_store;
        use crate::html::DefaultRenderConfig;
        use gosub_css3::system::Css3System;

        // Tests elsewhere in this binary set the host ratio to 1 or 2 for a moment, so the
        // overrides here are 3 and 2.5, which no host ratio in a test matches.

        /// One block per query, 0px tall unless it holds, so the page height adds up which
        /// ones did.
        const PAGE: &str = r#"<html><head><style>
                body { margin: 0 } div { display: block; height: 0 }
                @media (min-resolution: 3dppx) { #three { height: 10px } }
                @media (resolution: 2.5dppx) { #frac { height: 20px } }
                @media (-webkit-min-device-pixel-ratio: 3) { #webkit { height: 40px } }
            </style></head><body><div id="three"></div><div id="frac"></div><div id="webkit"></div></body></html>"#;

        fn context_on(page: &str, dpr: Option<f32>) -> BrowsingContext<DefaultRenderConfig> {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 100,
            });
            ctx.set_device_pixel_ratio(dpr);
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(page);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            ctx
        }

        /// `resolution`, fractional too, and the prefixed form answer the tab's ratio.
        #[test]
        fn resolution_queries_answer_the_tabs_ratio() {
            assert_eq!(context_on(PAGE, Some(3.0)).page_height(), 10.0 + 40.0);
            assert_eq!(context_on(PAGE, Some(2.5)).page_height(), 20.0);
            assert_eq!(context_on(PAGE, None).page_height(), 0.0);
        }

        /// Two tabs on one thread each see their own ratio, and a new ratio, or none, styles a
        /// laid-out page again.
        #[test]
        fn two_tabs_each_see_their_own_ratio() {
            let mut plain = context_on(PAGE, None);
            let mut emulated = context_on(PAGE, Some(3.0));
            assert_eq!(plain.page_height(), 0.0);
            assert_eq!(emulated.page_height(), 50.0);

            plain.set_device_pixel_ratio(Some(2.5));
            emulated.set_device_pixel_ratio(None);
            plain.rebuild_pipeline_cache_if_needed();
            emulated.rebuild_pipeline_cache_if_needed();
            assert_eq!(plain.page_height(), 20.0);
            assert_eq!(emulated.page_height(), 0.0);
        }

        /// A ratio that is not finite or not above 0 goes back to the host's.
        #[test]
        fn an_invalid_ratio_is_the_hosts() {
            for bad in [0.0, -0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut ctx = context_on(PAGE, Some(3.0));
                ctx.set_device_pixel_ratio(Some(bad));
                assert_eq!(ctx.dpr_override, None, "{bad}");
                ctx.rebuild_pipeline_cache_if_needed();
                assert_eq!(ctx.page_height(), 0.0, "{bad}");
                assert_ne!(ctx.media_environment().device_pixel_ratio, 3.0, "{bad}");
            }
        }

        /// The same ratio again owes nothing.
        #[test]
        fn the_same_ratio_again_restyles_nothing() {
            let mut ctx = context_on(PAGE, None);
            ctx.set_device_pixel_ratio(Some(3.0));
            assert_eq!(ctx.damage.level(), DamageLevel::Style);
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.page_height(), 50.0);
            ctx.set_device_pixel_ratio(Some(3.0));
            assert_eq!(ctx.damage.level(), DamageLevel::None);
        }

        /// The `<img>` the hit test reports, which is the one layout fetched.
        fn image_at(page: &str, dpr: Option<f32>) -> Option<String> {
            let ctx = context_on(page, dpr);
            let base = Url::parse("https://example.com/").unwrap();
            ctx.hit_test(10.0, 10.0, Some(&base)).image_url
        }

        /// `srcset` density and width descriptors, and a `<picture>` source on a `resolution`
        /// condition, are chosen for the tab's ratio.
        #[test]
        fn image_sources_are_chosen_for_the_tabs_ratio() {
            const STYLE: &str = "<style>body { margin: 0 } img { display: block; width: 50px; height: 50px }</style>";
            let density = format!(r#"{STYLE}<img srcset="/a.png 1x, /b.png 2x, /c.png 3x">"#);
            assert_eq!(
                image_at(&density, Some(3.0)).as_deref(),
                Some("https://example.com/c.png")
            );
            assert_ne!(image_at(&density, None).as_deref(), Some("https://example.com/c.png"));

            let width = format!(r#"{STYLE}<img sizes="400px" srcset="/s.png 400w, /m.png 800w, /l.png 1200w">"#);
            assert_eq!(
                image_at(&width, Some(3.0)).as_deref(),
                Some("https://example.com/l.png")
            );
            assert_ne!(image_at(&width, None).as_deref(), Some("https://example.com/l.png"));

            let picture = format!(
                r#"{STYLE}<picture><source media="(min-resolution: 3dppx)" srcset="/p.png"><img src="/i.png"></picture>"#
            );
            assert_eq!(
                image_at(&picture, Some(3.0)).as_deref(),
                Some("https://example.com/p.png")
            );
            assert_eq!(image_at(&picture, None).as_deref(), Some("https://example.com/i.png"));
        }

        /// The hit test reports the `<img>` candidate of its own tab after another tab styled on
        /// the thread: for the ratio, and for a `<source media>` under a media override.
        #[test]
        fn the_hit_test_chooses_the_image_under_its_own_tabs_environment() {
            use crate::tab::{MediaOverrides, MediaType};
            const STYLE: &str = "<style>body { margin: 0 } img { display: block; width: 50px; height: 50px }</style>";
            let base = Url::parse("https://example.com/").unwrap();

            let density = format!(r#"{STYLE}<img srcset="/a.png 1x, /b.png 2x, /c.png 3x">"#);
            let emulated = context_on(&density, Some(3.0));
            let _other = context_on(&density, None);
            assert_eq!(
                emulated.hit_test(10.0, 10.0, Some(&base)).image_url.as_deref(),
                Some("https://example.com/c.png")
            );

            let picture =
                format!(r#"{STYLE}<picture><source media="print" srcset="/p.png"><img src="/i.png"></picture>"#);
            let mut printed = context_on(&picture, None);
            printed.set_media_overrides(MediaOverrides {
                media_type: Some(MediaType::Print),
                ..MediaOverrides::default()
            });
            printed.rebuild_pipeline_cache_if_needed();
            let _other = context_on(&picture, None);
            assert_eq!(
                printed.hit_test(10.0, 10.0, Some(&base)).image_url.as_deref(),
                Some("https://example.com/p.png")
            );
        }

        /// A `hairline` border is one device pixel at the ratio the page sees.
        #[test]
        fn a_hairline_is_one_device_pixel_at_the_tabs_ratio() {
            let page = r#"<style>body { margin: 0 } div { height: 0; border-top: hairline solid }</style><div></div>"#;
            let height = context_on(page, Some(2.5)).page_height();
            assert!((height - 0.4).abs() < 1e-3, "{height}");
        }

        /// What a render in a renderer process carries is the ratio the page sees: the tab's
        /// override, and without one the tab's display scale.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        #[test]
        fn a_remote_render_carries_the_tabs_ratio() {
            use crate::fork_server::client::RenderResources as _;
            assert_eq!(
                context_on(PAGE, Some(2.5))
                    .tab_resources()
                    .media_prefs()
                    .device_pixel_ratio,
                Some(2.5)
            );
            let plain = context_on(PAGE, None);
            assert_eq!(
                plain.tab_resources().media_prefs().device_pixel_ratio,
                Some(plain.media_environment().device_pixel_ratio)
            );
        }
    }

    /// A tab draws at its own scale, which need not be a whole number, and the page sees it as
    /// its device pixel ratio.
    mod raster_scale {
        use super::super::*;
        use crate::engine::settings_store;
        use crate::html::DefaultRenderConfig;
        use gosub_css3::system::Css3System;
        use gosub_render_pipeline::common::texture::TextureId;
        use gosub_render_pipeline::common::texture_store::TextureStore;
        use gosub_render_pipeline::render::backend::{tile_device_rect, PixelFormat};
        use gosub_render_pipeline::tiler::Tile;

        /// Sizes each tile as the CPU rasterizers do at the scale it is given, and keeps the scale.
        pub(super) struct Recorder {
            pub(super) scales: Arc<parking_lot::Mutex<Vec<f64>>>,
        }

        impl Rasterable for Recorder {
            fn rasterize(
                &self,
                tile: &Tile,
                scale: f64,
                store: &mut TextureStore,
                _media: &MediaStore,
            ) -> Option<TextureId> {
                self.scales.lock().push(scale);
                let r = tile.rect;
                let (_, _, w, h) = tile_device_rect(r.x, r.y, r.width, r.height, scale);
                let (w, h) = (w as usize, h as usize);
                Some(store.add(w, h, vec![0xFF; w * h * 4], PixelFormat::PreMulArgb32))
            }
        }

        /// One block per query, 0px tall unless it holds.
        const PAGE: &str = r#"<html><head><style>
                body { margin: 0 } div { display: block; height: 0 }
                @media (resolution: 1.5dppx) { #one-and-a-half { height: 10px } }
                @media (min-resolution: 3dppx) { #three { height: 20px } }
                #page { height: 600px; background: #ddd }
            </style></head><body><div id="one-and-a-half"></div><div id="three"></div><div id="page"></div></body></html>"#;

        /// A context on `PAGE` drawn at `scale`, set before the document as a host does when it
        /// opens a zoomed tab.
        fn context_at(scale: f64) -> (BrowsingContext<DefaultRenderConfig>, Arc<parking_lot::Mutex<Vec<f64>>>) {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            let scales = Arc::new(parking_lot::Mutex::new(Vec::new()));
            ctx.set_rasterizer(
                Box::new(Recorder {
                    scales: Arc::clone(&scales),
                }),
                RasterStrategy::ParallelCached,
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            });
            ctx.set_display_scale(scale);
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(PAGE);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            (ctx, scales)
        }

        /// Device px wide of each tile in the first row.
        fn first_row_widths(ctx: &BrowsingContext<DefaultRenderConfig>) -> Vec<u32> {
            let cache = ctx.pipeline_cache.as_ref().expect("rendered");
            let mut row: Vec<_> = cache.tiles.iter().filter(|t| t.page_y == 0.0).collect();
            row.sort_by(|a, b| a.page_x.total_cmp(&b.page_x));
            row.iter().map(|t| t.width).collect()
        }

        #[test]
        fn tiles_are_rasterized_at_the_tabs_scale() {
            let (ctx, scales) = context_at(1.5);
            assert!(!scales.lock().is_empty());
            assert!(scales.lock().iter().all(|&s| s == 1.5), "{:?}", scales.lock());
            // 400 CSS px wide: two tiles of 256 CSS px, 384 device px each.
            assert_eq!(first_row_widths(&ctx), [384, 384]);
            let Some(ExternalHandle::TileCache { scale, .. }) = ctx.tile_cache_handle() else {
                panic!("a tile cache handle");
            };
            assert_eq!(scale, 1.5);
        }

        #[test]
        fn two_tabs_draw_at_their_own_scales() {
            let (one, _) = context_at(1.1);
            let (two, _) = context_at(2.0);
            // At 1.1 the tiles' device edges are 0, 282 and 563.
            assert_eq!(first_row_widths(&one), [282, 281]);
            assert_eq!(first_row_widths(&two), [512, 512]);
        }

        /// A new scale makes every cached tile the wrong size: none is handed out again, and the
        /// next pass draws at the new one. The page's ratio is overridden, so no restyle drops
        /// them instead.
        #[test]
        fn a_new_scale_drops_the_tiles_drawn_at_the_old_one() {
            let (mut ctx, scales) = context_at(1.5);
            ctx.set_device_pixel_ratio(Some(2.5));
            ctx.rebuild_pipeline_cache_if_needed();
            ctx.set_scroll(0.0, 10.0);
            ctx.set_display_scale(2.25);
            assert!(ctx.take_scroll_handle().is_none());
            assert!(ctx.tile_cache_handle().is_none());
            scales.lock().clear();
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(scales.lock().iter().all(|&s| s == 2.25), "{:?}", scales.lock());
            assert_eq!(first_row_widths(&ctx), [576, 576]);
        }

        /// A tab drawn at the default before its host sent a scale drops those tiles when the
        /// first one comes. (Other tests set the default to 1 or 2 for a moment; 3 is neither.)
        /// The page's ratio is overridden, so no restyle drops them instead.
        #[test]
        fn the_first_scale_drops_the_tiles_drawn_at_the_default() {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            let scales = Arc::new(parking_lot::Mutex::new(Vec::new()));
            ctx.set_rasterizer(
                Box::new(Recorder {
                    scales: Arc::clone(&scales),
                }),
                RasterStrategy::ParallelCached,
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            });
            ctx.set_device_pixel_ratio(Some(2.5));
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(PAGE);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(ctx.tile_cache_handle().is_some());

            ctx.set_display_scale(3.0);
            assert!(ctx.tile_cache_handle().is_none());
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(first_row_widths(&ctx), [768, 768]);
        }

        #[test]
        fn the_page_sees_the_scale_as_its_device_pixel_ratio() {
            let (ctx, _) = context_at(1.5);
            assert_eq!(ctx.media_environment().device_pixel_ratio, 1.5);
            assert_eq!(ctx.page_height(), 10.0 + 600.0);

            // Zoomed on: the page is styled again for the new ratio.
            let (mut ctx, _) = context_at(1.0);
            assert_eq!(ctx.page_height(), 600.0);
            ctx.set_display_scale(3.0);
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.page_height(), 20.0 + 600.0);
        }

        /// A tab drawn at 1.5 makes zoom tiles only past 1.5, and draws them at the zoom.
        #[test]
        fn zoom_tiles_start_above_the_tabs_scale() {
            let (mut ctx, scales) = context_at(1.5);
            let view = |scale| CompositeView {
                scroll: (0.0, 0.0),
                origin: (0.0, 0.0),
                size: (200.0, 150.0),
                scale,
            };
            scales.lock().clear();
            assert!(
                !ctx.update_zoom_tiles(&view(1.5), true),
                "the page tiles are drawn at 1.5"
            );
            assert!(scales.lock().is_empty());
            assert!(ctx.update_zoom_tiles(&view(2.25), true), "zoom tiles at 2.25");
            let drawn = scales.lock().clone();
            assert!(!drawn.is_empty() && drawn.iter().all(|s| *s == 2.25), "{drawn:?}");
        }

        /// Sizes each tile as [`Recorder`] does, and keeps the page x of each tile in the first
        /// row.
        struct RowRecorder {
            xs: Arc<parking_lot::Mutex<Vec<f64>>>,
        }

        impl Rasterable for RowRecorder {
            fn rasterize(
                &self,
                tile: &Tile,
                scale: f64,
                store: &mut TextureStore,
                _media: &MediaStore,
            ) -> Option<TextureId> {
                let r = tile.rect;
                if r.y == 0.0 {
                    self.xs.lock().push(r.x);
                }
                let (_, _, w, h) = tile_device_rect(r.x, r.y, r.width, r.height, scale);
                let (w, h) = (w as usize, h as usize);
                Some(store.add(w, h, vec![0xFF; w * h * 4], PixelFormat::PreMulArgb32))
            }
        }

        /// At 1.1 the tile at page x 512 starts at device px 563, CSS 511.82. A link 511.9 px wide
        /// paints into that column, so hovering it repaints that tile too; at 1 its edge is exact
        /// and the tile is left alone.
        #[test]
        fn a_hover_repaints_the_tile_whose_first_column_it_reaches() {
            let repainted = |scale: f64| {
                let mut ctx: BrowsingContext<DefaultRenderConfig> =
                    BrowsingContext::new(settings_store::default_config());
                let xs = Arc::new(parking_lot::Mutex::new(Vec::new()));
                ctx.set_rasterizer(
                    Box::new(RowRecorder { xs: Arc::clone(&xs) }),
                    RasterStrategy::Sequential,
                );
                ctx.set_viewport(Viewport {
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 300,
                });
                ctx.set_display_scale(scale);
                let html = r#"<html><head><style>
                        a:hover { background: red }
                    </style></head><body style="margin:0">
                    <a href="https://example.com" style="display:block;width:511.9px;height:100px">hover</a>
                    </body></html>"#;
                let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
                doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
                ctx.set_document(Arc::new(doc), None);
                ctx.rebuild_pipeline_cache_if_needed();
                xs.lock().clear();
                let _ = ctx.update_hover(50.0, 50.0);
                ctx.rebuild_pipeline_cache_if_needed();
                let mut xs = xs.lock().clone();
                xs.sort_by(f64::total_cmp);
                xs.dedup();
                xs
            };
            assert_eq!(repainted(1.1), vec![0.0, 256.0, 512.0]);
            assert_eq!(repainted(1.0), vec![0.0, 256.0]);
        }

        /// What a renderer process is sent for this tab carries the scale it draws at.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        #[test]
        fn a_renderer_draws_at_the_tabs_scale() {
            use crate::fork_server::client::RenderResources as _;
            let (ctx, _) = context_at(1.5);
            assert_eq!(ctx.tab_resources().raster_scale(), 1.5);
        }

        /// A tab shown at 6 has its tiles drawn at 4, the most they are drawn at, and its page
        /// sees 6 in a renderer process as in this one.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        #[test]
        fn a_renderer_shows_the_page_the_ratio_it_is_shown_at() {
            use crate::fork_server::client::RenderResources as _;
            let (ctx, _) = context_at(6.0);
            let resources = ctx.tab_resources();
            assert_eq!(resources.raster_scale(), 4.0);
            assert_eq!(resources.prefs.device_pixel_ratio, Some(6.0));
            assert_eq!(ctx.media_environment().device_pixel_ratio, 6.0);
        }

        #[test]
        fn a_ratio_override_wins_over_the_scale() {
            let (mut ctx, scales) = context_at(1.5);
            ctx.set_device_pixel_ratio(Some(3.0));
            scales.lock().clear();
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.page_height(), 20.0 + 600.0);
            assert!(
                scales.lock().iter().all(|&s| s == 1.5),
                "still drawn at the tab's scale"
            );
            // A new scale under an override changes nothing the page sees.
            ctx.set_display_scale(2.0);
            assert_eq!(ctx.media_environment().device_pixel_ratio, 3.0);
        }
    }

    mod media_queries {
        use super::super::*;
        use crate::engine::settings_store;
        use crate::html::DefaultRenderConfig;
        use gosub_css3::system::Css3System;

        /// A page whose only content is 100px tall below the breakpoint and 1000px tall above
        /// it, so the laid-out page height reports which branch of the `@media` block won.
        fn context_at_width(width: u32) -> BrowsingContext<DefaultRenderConfig> {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width,
                height: 300,
            });
            let html = r#"<html><head><style>
                    #box { display: block; height: 100px; }
                    @media (min-width: 600px) { #box { height: 1000px; } }
                </style></head>
                <body style="margin:0"><div id="box"></div></body></html>"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            ctx
        }

        /// The context must feed its own viewport into the media environment, so the same
        /// document lays out differently in a narrow and a wide tab.
        #[test]
        fn viewport_width_selects_the_media_branch() {
            let narrow = context_at_width(400);
            assert!(
                (narrow.page_height() - 100.0).abs() < 1.0,
                "below the breakpoint: expected ~100, got {}",
                narrow.page_height()
            );

            let wide = context_at_width(800);
            assert!(
                (wide.page_height() - 1000.0).abs() < 1.0,
                "above the breakpoint: expected ~1000, got {}",
                wide.page_height()
            );
        }

        /// Resizing an existing tab across the breakpoint must re-resolve styles, not just
        /// re-run layout against the cached ones.
        #[test]
        fn resizing_across_the_breakpoint_restyles() {
            let mut ctx = context_at_width(400);
            assert!((ctx.page_height() - 100.0).abs() < 1.0);

            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 800,
                height: 300,
            });
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(
                (ctx.page_height() - 1000.0).abs() < 1.0,
                "after widening: expected ~1000, got {}",
                ctx.page_height()
            );

            // And back again.
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            });
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(
                (ctx.page_height() - 100.0).abs() < 1.0,
                "after narrowing: expected ~100, got {}",
                ctx.page_height()
            );
        }
    }

    /// A tab's media overrides: what its `@media` queries answer instead of the user's settings.
    mod media_overrides {
        use super::super::*;
        use crate::engine::settings_store;
        use crate::html::DefaultRenderConfig;
        use crate::tab::{ColorScheme, Contrast, ForcedColors, MediaOverrides, MediaType, ReducedMotion};
        use gosub_config::settings::Setting;
        use gosub_css3::system::Css3System;

        /// One block per feature, 0px tall unless its query holds, so the page height adds up
        /// which ones did.
        const PAGE: &str = r#"<html><head><style>
                body { margin: 0 } div { display: block; height: 0 }
                @media print { #print { height: 10px } }
                @media (prefers-color-scheme: dark) { #dark { height: 20px } }
                @media (prefers-reduced-motion: reduce) { #motion { height: 40px } }
                @media (prefers-contrast: more) { #contrast { height: 80px } }
                @media (forced-colors: active) { #forced { height: 160px } }
                @media screen { #screen { height: 320px } }
            </style></head><body>
                <div id="print"></div><div id="dark"></div><div id="motion"></div>
                <div id="contrast"></div><div id="forced"></div><div id="screen"></div>
            </body></html>"#;
        const SCREEN: f64 = 320.0;
        const ALL: MediaOverrides = MediaOverrides {
            media_type: Some(MediaType::Print),
            color_scheme: Some(ColorScheme::Dark),
            reduced_motion: Some(ReducedMotion::Reduce),
            contrast: Some(Contrast::More),
            forced_colors: Some(ForcedColors::Active),
        };

        fn context(config: gosub_config::Config, overrides: MediaOverrides) -> BrowsingContext<DefaultRenderConfig> {
            context_on(config, overrides, PAGE)
        }

        fn context_on(
            config: gosub_config::Config,
            overrides: MediaOverrides,
            page: &str,
        ) -> BrowsingContext<DefaultRenderConfig> {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(config);
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 400,
                height: 100,
            });
            ctx.set_media_overrides(overrides);
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(page);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            ctx
        }

        /// Two tabs on one thread style the same page each under its own overrides, and a
        /// change of overrides styles a laid-out page again.
        #[test]
        fn two_tabs_style_the_same_page_each_under_its_own_media() {
            let mut plain = context(settings_store::default_config(), MediaOverrides::default());
            let mut emulated = context(settings_store::default_config(), ALL);
            assert_eq!(plain.page_height(), SCREEN);
            assert_eq!(emulated.page_height(), 10.0 + 20.0 + 40.0 + 80.0 + 160.0);

            plain.set_media_overrides(ALL);
            emulated.set_media_overrides(MediaOverrides::default());
            plain.rebuild_pipeline_cache_if_needed();
            emulated.rebuild_pipeline_cache_if_needed();
            assert_eq!(plain.page_height(), 310.0);
            assert_eq!(emulated.page_height(), SCREEN);
        }

        /// Each override stands alone; the features left `None` follow the settings.
        #[test]
        fn each_override_answers_its_own_feature() {
            let one = |overrides: MediaOverrides| context(settings_store::default_config(), overrides).page_height();
            assert_eq!(
                one(MediaOverrides {
                    media_type: Some(MediaType::Print),
                    ..MediaOverrides::default()
                }),
                10.0,
                "print, and no longer screen"
            );
            assert_eq!(
                one(MediaOverrides {
                    color_scheme: Some(ColorScheme::Dark),
                    ..MediaOverrides::default()
                }),
                SCREEN + 20.0
            );
            assert_eq!(
                one(MediaOverrides {
                    reduced_motion: Some(ReducedMotion::Reduce),
                    ..MediaOverrides::default()
                }),
                SCREEN + 40.0
            );
            assert_eq!(
                one(MediaOverrides {
                    contrast: Some(Contrast::More),
                    ..MediaOverrides::default()
                }),
                SCREEN + 80.0
            );
            assert_eq!(
                one(MediaOverrides {
                    forced_colors: Some(ForcedColors::Active),
                    ..MediaOverrides::default()
                }),
                SCREEN + 160.0
            );
        }

        /// An override wins over the user's setting, and clearing it goes back to the setting.
        #[test]
        fn a_cleared_override_follows_the_settings_again() {
            let config = settings_store::default_config();
            config
                .set("renderer.prefers_color_scheme", Setting::String("dark".into()))
                .expect("dark");
            config
                .set("renderer.prefers_reduced_motion", Setting::Bool(true))
                .expect("reduce");
            let light = MediaOverrides {
                color_scheme: Some(ColorScheme::Light),
                reduced_motion: Some(ReducedMotion::NoPreference),
                ..MediaOverrides::default()
            };
            let mut ctx = context(config, light);
            assert_eq!(ctx.page_height(), SCREEN);
            ctx.set_media_overrides(MediaOverrides::default());
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!(ctx.page_height(), SCREEN + 20.0 + 40.0);
        }

        /// A control whose colour is `light-dark()`: what the cascade and the engine-drawn
        /// controls say about the scheme, where `@media` says nothing.
        const SCHEME_PAGE: &str = r#"<!DOCTYPE html><style>
                #t { color: light-dark(rgb(1, 2, 3), rgb(4, 5, 6)) }
            </style><input id="t">"#;
        const DARK: MediaOverrides = MediaOverrides {
            media_type: None,
            color_scheme: Some(ColorScheme::Dark),
            reduced_motion: None,
            contrast: None,
            forced_colors: None,
        };

        /// The colour `light-dark()` gave `#t`, and whether this thread draws controls dark.
        fn scheme(ctx: &BrowsingContext<DefaultRenderConfig>) -> (gosub_interface::style::Color, bool) {
            let doc = ctx.document.as_ref().expect("a document");
            let t = doc.node_by_named_id("t").expect("#t");
            let adapter = ctx.document_adapter.as_ref().expect("an adapter after a pass");
            (
                adapter.computed_style(t).inherited.color,
                gosub_render_pipeline::common::theme::is_dark(),
            )
        }

        /// Two tabs on one thread each style and draw in their own scheme: after a full pass,
        /// and after a repaint that follows the other tab's pass.
        #[test]
        fn each_tab_styles_and_draws_in_its_own_scheme() {
            use gosub_interface::style::Color;
            let light_colour = Color::rgba(1, 2, 3, 255);
            let dark_colour = Color::rgba(4, 5, 6, 255);

            let mut light = context_on(settings_store::default_config(), MediaOverrides::default(), SCHEME_PAGE);
            assert_eq!(scheme(&light), (light_colour, false));
            let mut dark = context_on(settings_store::default_config(), DARK, SCHEME_PAGE);
            assert_eq!(scheme(&dark), (dark_colour, true));

            // A focus change is a repaint: no layout, the focused control restyled.
            let t = |ctx: &BrowsingContext<DefaultRenderConfig>| {
                ctx.document
                    .as_ref()
                    .and_then(|doc| doc.node_by_named_id("t"))
                    .expect("#t")
            };
            let id = t(&light);
            assert!(light.set_focus(Some(id), true));
            assert_eq!(light.damage.level(), DamageLevel::Paint);
            light.rebuild_pipeline_cache_if_needed();
            assert_eq!(scheme(&light), (light_colour, false), "a repaint of the light tab");
            let id = t(&dark);
            assert!(dark.set_focus(Some(id), true));
            dark.rebuild_pipeline_cache_if_needed();
            assert_eq!(scheme(&dark), (dark_colour, true), "a repaint of the dark tab");

            // Swapped on the laid-out pages.
            light.set_media_overrides(DARK);
            dark.set_media_overrides(MediaOverrides::default());
            light.rebuild_pipeline_cache_if_needed();
            assert_eq!(scheme(&light), (dark_colour, true));
            dark.rebuild_pipeline_cache_if_needed();
            assert_eq!(scheme(&dark), (light_colour, false));
        }

        /// A light override wins over a dark setting for `light-dark()` and the controls too.
        #[test]
        fn a_light_override_draws_light_under_a_dark_setting() {
            let config = settings_store::default_config();
            config
                .set("renderer.prefers_color_scheme", Setting::String("dark".into()))
                .expect("dark");
            let light = MediaOverrides {
                color_scheme: Some(ColorScheme::Light),
                ..MediaOverrides::default()
            };
            let ctx = context_on(config, light, SCHEME_PAGE);
            assert_eq!(scheme(&ctx), (gosub_interface::style::Color::rgba(1, 2, 3, 255), false));
        }

        /// Tiles for a zoomed-in page are painted in the scheme of their own tab, after another
        /// tab drew on the thread.
        #[test]
        fn zoom_tiles_are_drawn_in_the_tabs_scheme() {
            use gosub_render_pipeline::common::texture::{GpuTile, TextureId};
            use gosub_render_pipeline::common::texture_store::TextureStore;
            use gosub_render_pipeline::render::backend::PixelFormat;
            use gosub_render_pipeline::tiler::Tile;

            /// GPU tiles, and whether the thread drew dark when each was made.
            struct SchemeRecorder {
                dark: Arc<parking_lot::Mutex<Vec<bool>>>,
            }
            impl Rasterable for SchemeRecorder {
                fn rasterize(
                    &self,
                    tile: &Tile,
                    scale: f64,
                    store: &mut TextureStore,
                    _media: &MediaStore,
                ) -> Option<TextureId> {
                    let mut dark = self.dark.lock();
                    dark.push(gosub_render_pipeline::common::theme::is_dark());
                    let px = |v: f64| (v * scale).round() as usize;
                    let gpu = GpuTile::untracked(dark.len() as u64);
                    Some(store.add_gpu(px(tile.rect.width), px(tile.rect.height), gpu, PixelFormat::Rgba8))
                }
            }

            let dark = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_rasterizer(
                Box::new(SchemeRecorder {
                    dark: Arc::clone(&dark),
                }),
                RasterStrategy::Sequential,
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 512,
                height: 512,
            });
            ctx.set_media_overrides(DARK);
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(SCHEME_PAGE);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.set_display_scale(1.0);
            ctx.rebuild_pipeline_cache_if_needed();

            // Another tab draws light on this thread meanwhile.
            let _light = context_on(settings_store::default_config(), MediaOverrides::default(), SCHEME_PAGE);
            dark.lock().clear();
            let zoomed = CompositeView {
                scroll: (0.0, 0.0),
                origin: (0.0, 0.0),
                size: (128.0, 128.0),
                scale: 4.0,
            };
            assert!(ctx.update_zoom_tiles(&zoomed, true), "tiles at the zoom");
            let drawn = dark.lock().clone();
            assert!(!drawn.is_empty() && drawn.iter().all(|d| *d), "{drawn:?}");
        }

        /// Forced colors bring `prefers-contrast: custom` with them, unless the overrides say
        /// more or less (Media Queries 5, 12.4).
        #[test]
        fn forced_colors_prefer_a_custom_contrast() {
            let forced = |contrast| {
                let ctx = context(
                    settings_store::default_config(),
                    MediaOverrides {
                        forced_colors: Some(ForcedColors::Active),
                        contrast,
                        ..MediaOverrides::default()
                    },
                );
                ctx.media_environment().contrast
            };
            assert_eq!(forced(None), Contrast::Custom);
            assert_eq!(forced(Some(Contrast::NoPreference)), Contrast::Custom);
            assert_eq!(forced(Some(Contrast::More)), Contrast::More);
            assert_eq!(forced(Some(Contrast::Less)), Contrast::Less);
        }

        /// What a render in a renderer process carries is this tab's environment, overrides
        /// included.
        #[cfg(all(feature = "process-isolation", target_os = "linux"))]
        #[test]
        fn a_remote_render_carries_the_tabs_overrides() {
            use crate::fork_server::client::RenderResources as _;
            use crate::fork_server::protocol::MediaPrefs;
            let ctx = context(settings_store::default_config(), ALL);
            let prefs = ctx.tab_resources().media_prefs();
            assert_eq!(prefs, MediaPrefs::of(&ctx.media_environment()));
            assert_eq!(prefs.media_type, MediaType::Print);
            assert_eq!(prefs.color_scheme, ColorScheme::Dark);
            assert_eq!(prefs.forced_colors, ForcedColors::Active);
            let plain = context(settings_store::default_config(), MediaOverrides::default());
            assert_eq!(
                plain.tab_resources().media_prefs(),
                MediaPrefs {
                    device_pixel_ratio: Some(plain.media_environment().device_pixel_ratio),
                    ..MediaPrefs::default()
                }
            );
        }

        /// A change of overrides restyles even where no `@media` condition flips: `light-dark()`
        /// and the engine-drawn controls read the scheme too.
        #[test]
        fn new_overrides_restyle_the_page() {
            let mut ctx = context(settings_store::default_config(), MediaOverrides::default());
            ctx.set_media_overrides(MediaOverrides {
                contrast: Some(Contrast::Less),
                ..MediaOverrides::default()
            });
            assert_eq!(ctx.damage.level(), DamageLevel::Style);
            ctx.rebuild_pipeline_cache_if_needed();
            // The same overrides again are no change.
            ctx.set_media_overrides(MediaOverrides {
                contrast: Some(Contrast::Less),
                ..MediaOverrides::default()
            });
            assert_eq!(ctx.damage.level(), DamageLevel::None);
        }
    }

    /// Mobile viewport handling: the layout viewport a document's viewport `<meta>` asks for,
    /// on a 360x780 phone screen.
    mod mobile_viewport {
        use super::super::*;
        use crate::engine::settings_store;
        use crate::html::DefaultRenderConfig;
        use gosub_css3::system::Css3System;

        const PHONE: Viewport = Viewport {
            x: 0,
            y: 0,
            width: 360,
            height: 780,
        };

        /// A context on `screen` showing a page with `head` in its `<head>`. The page is one
        /// full-width block, 10px tall, or 20px tall when `(device-width: 360px)` holds, so the
        /// laid-out width says what the layout viewport is and the height what `device-width`
        /// reported.
        fn context(mobile: bool, screen: Viewport, head: &str) -> BrowsingContext<DefaultRenderConfig> {
            let config = settings_store::default_config();
            config
                .set_transient(
                    "useragent.viewport.mobile",
                    gosub_config::settings::Setting::Bool(mobile),
                )
                .expect("the setting is known");
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(config);
            ctx.set_viewport(screen);
            let html = format!(
                r#"<html><head>{head}<style>
                    #box {{ display: block; height: 10px; }}
                    @media (device-width: 360px) {{ #box {{ height: 20px; }} }}
                </style></head>
                <body style="margin:0"><div id="box"></div></body></html>"#
            );
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(&html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            ctx
        }

        /// A page laid out at 980px on a 3x phone 360px wide is shown at 360/980 of its size: its
        /// tiles are drawn at that times 3, the pixels the screen shows. The page still sees the
        /// screen's ratio, 3.
        #[test]
        fn a_page_fitted_to_the_screen_is_drawn_at_the_pixels_it_is_shown_at() {
            let mut ctx = context(true, PHONE, "");
            ctx.set_display_scale(3.0);
            let fit = 360.0 / 980.0;
            assert!((ctx.raster_scale() - 3.0 * fit).abs() < 1e-9, "{}", ctx.raster_scale());
            assert_eq!(ctx.media_environment().device_pixel_ratio, 3.0);
            ctx.rebuild_pipeline_cache_if_needed();
            let Some(ExternalHandle::TileCache { scale, .. }) = ctx.tile_cache_handle() else {
                panic!("a tile cache handle");
            };
            assert!((scale - 3.0 * fit).abs() < 1e-9, "{scale}");

            // A 3x screen at 200% is 6 device px per CSS px, more than tiles are drawn at, but
            // fitted it is 6 * 360/980: in range, and drawn at that. The page sees 6.
            let mut ctx = context(true, PHONE, "");
            ctx.set_display_scale(6.0);
            assert!((ctx.raster_scale() - 6.0 * fit).abs() < 1e-9, "{}", ctx.raster_scale());
            assert_eq!(ctx.media_environment().device_pixel_ratio, 6.0);

            // Unfitted, the tiles are drawn at the display scale.
            let mut ctx = context(false, PHONE, "");
            ctx.set_display_scale(3.0);
            assert_eq!(ctx.raster_scale(), 3.0);
        }

        /// A screen of the same shape twice the size keeps the 980px layout, and shows it at
        /// twice the scale: the tiles drawn at the old one go, though nothing on a page without
        /// `device-width` queries asks for a restyle.
        #[test]
        fn a_page_fitted_to_a_larger_screen_is_drawn_again_at_its_new_scale() {
            let config = settings_store::default_config();
            config
                .set_transient("useragent.viewport.mobile", gosub_config::settings::Setting::Bool(true))
                .expect("the setting is known");
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(config);
            ctx.set_rasterizer(
                Box::new(super::raster_scale::Recorder {
                    scales: Default::default(),
                }),
                RasterStrategy::Sequential,
            );
            ctx.set_viewport(PHONE);
            ctx.set_display_scale(3.0);
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(
                r#"<html><body style="margin:0"><div style="height:10px"></div></body></html>"#,
            );
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            let first_width = |ctx: &BrowsingContext<DefaultRenderConfig>| {
                let Some(ExternalHandle::TileCache { tiles, .. }) = ctx.tile_cache_handle() else {
                    panic!("a tile cache handle");
                };
                tiles
                    .iter()
                    .find(|t| t.page_x == 0.0 && t.page_y == 0.0)
                    .map(|t| t.width)
            };
            let before = first_width(&ctx);
            ctx.set_viewport(Viewport {
                width: 720,
                height: 1560,
                ..PHONE
            });
            assert_eq!(ctx.viewport().width, 980);
            ctx.rebuild_pipeline_cache_if_needed();
            let after = first_width(&ctx);
            // 256 CSS px at 3 * 360/980, then at 6 * 360/980.
            assert_eq!((before, after), (Some(282), Some(564)));
        }

        #[test]
        fn a_page_without_the_tag_is_laid_out_at_980px() {
            let ctx = context(true, PHONE, "");
            assert_eq!((ctx.viewport().width, ctx.viewport().height), (980, 2123));
            assert!(
                (ctx.page_width() - 980.0).abs() < 1.0,
                "page width {}",
                ctx.page_width()
            );
            assert!((ctx.page_scale().scale - 360.0 / 980.0).abs() < 1e-9);
            // `device-width` is still the screen's.
            assert!(
                (ctx.page_height() - 20.0).abs() < 1.0,
                "page height {}",
                ctx.page_height()
            );
        }

        #[test]
        fn device_width_lays_the_page_out_at_the_screen() {
            let ctx = context(
                true,
                PHONE,
                r#"<meta name="viewport" content="width=device-width, initial-scale=1">"#,
            );
            assert_eq!((ctx.viewport().width, ctx.viewport().height), (360, 780));
            assert!(
                (ctx.page_width() - 360.0).abs() < 1.0,
                "page width {}",
                ctx.page_width()
            );
            assert_eq!(ctx.page_scale().scale, 1.0);
        }

        #[test]
        fn a_desktop_ignores_the_tag() {
            let ctx = context(false, PHONE, r#"<meta name="viewport" content="width=500">"#);
            assert_eq!((ctx.viewport().width, ctx.viewport().height), (360, 780));
            assert_eq!(ctx.page_scale(), PageScale::identity(360, 780));
        }

        /// A rotated phone keeps the page's layout width and shows it at a new scale.
        #[test]
        fn a_rotation_keeps_the_layout_width() {
            let mut ctx = context(true, PHONE, "");
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 780,
                height: 360,
            });
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!((ctx.viewport().width, ctx.viewport().height), (980, 452));
            assert!((ctx.page_scale().scale - 780.0 / 980.0).abs() < 1e-9);
            // The screen is 780 wide now, so the `device-width` rule no longer holds.
            assert!(
                (ctx.page_height() - 10.0).abs() < 1.0,
                "page height {}",
                ctx.page_height()
            );
        }

        /// A screen of the same shape at twice the size keeps the 980px layout, but its
        /// `device-width` is another, and the page is styled for it.
        #[test]
        fn a_new_screen_size_restyles_even_when_the_layout_stays() {
            let mut ctx = context(true, PHONE, "");
            assert!(
                (ctx.page_height() - 20.0).abs() < 1.0,
                "page height {}",
                ctx.page_height()
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 720,
                height: 1560,
            });
            ctx.rebuild_pipeline_cache_if_needed();
            assert_eq!((ctx.viewport().width, ctx.viewport().height), (980, 2123));
            assert!(
                (ctx.page_height() - 10.0).abs() < 1.0,
                "page height {}",
                ctx.page_height()
            );
        }
    }

    /// How much of the pipeline each kind of change actually invalidates. These assert on the
    /// recorded [`DamageLevel`] rather than on timings, so they stay meaningful as the
    /// pipeline gets faster.
    mod invalidation {
        use super::super::*;
        use crate::engine::settings_store;
        use crate::html::DefaultRenderConfig;
        use gosub_css3::system::Css3System;

        /// Load `html` at 800x600 and run one full build, so there is a style cache and a
        /// recorded style environment for the next change to be measured against.
        fn built_context(html: &str) -> BrowsingContext<DefaultRenderConfig> {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            });
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(ctx.damage.is_none(), "the initial build should consume its damage");
            ctx
        }

        fn resize(ctx: &mut BrowsingContext<DefaultRenderConfig>, width: u32) {
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width,
                height: 600,
            });
        }

        const PLAIN: &str = r#"<html><head><style>
                #target { display: block; width: 100px; height: 50px; }
            </style></head><body><div id="target">x</div></body></html>"#;

        /// The Stage B payoff: a resize that changes nothing the cascade reads needs layout,
        /// not a restyle, so every cached computed style survives it.
        #[test]
        fn resize_without_a_breakpoint_does_not_restyle() {
            let mut ctx = built_context(PLAIN);
            resize(&mut ctx, 900);
            assert_eq!(
                ctx.damage.level(),
                DamageLevel::Geometry,
                "no @media condition flipped and no sheet reads the viewport, so neither the \
                 styles nor the layout tree need rebuilding - only the geometry"
            );
        }

        /// ...but a resize that flips a media condition must restyle, or the page would keep
        /// rendering the wrong branch.
        #[test]
        fn resize_across_a_breakpoint_restyles() {
            let html = r#"<html><head><style>
                    #target { display: block; width: 100px; }
                    @media (min-width: 850px) { #target { width: 300px; } }
                </style></head><body><div id="target">x</div></body></html>"#;
            let mut ctx = built_context(html);

            // 800 -> 820 stays on the same side of the 850px breakpoint.
            resize(&mut ctx, 820);
            assert_eq!(
                ctx.damage.level(),
                DamageLevel::Geometry,
                "same side of the breakpoint: styles and the layout tree both still hold"
            );

            ctx.rebuild_pipeline_cache_if_needed();
            // 820 -> 900 crosses it.
            resize(&mut ctx, 900);
            assert_eq!(ctx.damage.level(), DamageLevel::Style, "the breakpoint flipped");
        }

        /// A sheet using `vw`/`vh` resolves those at style-computation time, so every resize
        /// invalidates its computed values no matter what the media conditions say.
        #[test]
        fn resize_with_viewport_units_always_restyles() {
            let html = r#"<html><head><style>
                    #target { display: block; width: 50vw; }
                </style></head><body><div id="target">x</div></body></html>"#;
            let mut ctx = built_context(html);
            resize(&mut ctx, 900);
            assert_eq!(
                ctx.damage.level(),
                DamageLevel::Style,
                "viewport units make any resize a restyle"
            );
        }

        /// Two resizes before a frame is drawn combine into the stronger of the two, so a
        /// breakpoint crossing cannot be masked by a later harmless resize.
        #[test]
        fn damage_from_several_resizes_combines() {
            let html = r#"<html><head><style>
                    #target { display: block; width: 100px; }
                    @media (min-width: 850px) { #target { width: 300px; } }
                </style></head><body><div id="target">x</div></body></html>"#;
            let mut ctx = built_context(html);

            resize(&mut ctx, 900); // crosses the breakpoint -> Style
            resize(&mut ctx, 810); // back over it; on its own this would be Layout
            assert_eq!(
                ctx.damage.level(),
                DamageLevel::Style,
                "the restyle the first resize needed must not be lost"
            );
        }

        /// Focus used to force a full rebuild, re-rasterizing the whole page on every Tab.
        /// `:focus` cannot move a box and `:focus-within` is not implemented, so it is
        /// paint-level damage over the two elements involved.
        #[test]
        fn focus_change_is_paint_only() {
            let html = r#"<html><head><style>
                    a { display: block; height: 30px; }
                    a:focus { background-color: #ff0000; }
                </style></head><body style="margin:0">
                    <a href="/one">first</a>
                    <a href="/two">second</a>
                </body></html>"#;
            let mut ctx = built_context(html);

            assert!(ctx.focus_step(false));
            let first = ctx.focused_node().expect("a focusable link");
            assert_eq!(
                ctx.damage.level(),
                DamageLevel::Paint,
                "focus must not escalate to a rebuild"
            );
            assert_eq!(ctx.damage.nodes(), &[first], "only the newly focused element is stale");
            assert!(
                ctx.damage.bounding_rect().is_some(),
                "the focused element's box should bound the repaint"
            );

            // Moving on records both the element losing focus and the one gaining it.
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(ctx.focus_step(false));
            let second = ctx.focused_node().expect("a second focusable link");
            assert_eq!(ctx.damage.level(), DamageLevel::Paint);
            assert_eq!(ctx.damage.nodes(), &[first, second]);
        }

        /// An image finishing its decode can move boxes but cannot change what any selector
        /// matches, so it needs layout without a restyle.
        #[test]
        fn decoded_media_needs_layout_but_not_restyle() {
            let mut ctx = built_context(PLAIN);
            ctx.damage.escalate(DamageLevel::Layout);
            // The tree must be rebuilt (the new intrinsic size is baked into it) but the
            // computed styles behind it are untouched.
            assert!(ctx.damage.level().needs_layout_tree());
            assert!(!ctx.damage.level().needs_restyle());
        }

        /// The point of the whole exercise: a focus change must rasterize far fewer tiles than
        /// a full rebuild, *and* still leave a complete tile set behind.
        ///
        /// The second half is the one that bites. A partial path that drops or reorders tiles
        /// looks fine in a damage-level assertion and shows up as blank or corrupted regions on
        /// screen, so this compares the resulting tile set against the full rebuild's.
        #[test]
        fn focus_repaint_touches_few_tiles_and_loses_none() {
            use gosub_render_pipeline::common::texture::TextureId;
            use gosub_render_pipeline::common::texture_store::TextureStore;
            use gosub_render_pipeline::render::backend::PixelFormat;
            use gosub_render_pipeline::tiler::Tile;
            use std::sync::atomic::{AtomicUsize, Ordering};

            struct CountingRasterizer {
                calls: Arc<AtomicUsize>,
            }
            impl Rasterable for CountingRasterizer {
                fn rasterize(
                    &self,
                    tile: &Tile,
                    _scale: f64,
                    store: &mut TextureStore,
                    _media: &MediaStore,
                ) -> Option<TextureId> {
                    self.calls.fetch_add(1, Ordering::Relaxed);
                    let (w, h) = (tile.rect.width as usize, tile.rect.height as usize);
                    Some(store.add(w, h, vec![0xFFu8; w * h * 4], PixelFormat::PreMulArgb32))
                }
            }

            /// Tile identity: position plus layer, the key the repaint path carries tiles by.
            fn tile_keys(ctx: &BrowsingContext<DefaultRenderConfig>) -> Vec<(u64, u64, u64)> {
                let Some(cache) = ctx.pipeline_cache.as_ref() else {
                    unreachable!("a build must leave a pipeline cache");
                };
                let mut keys: Vec<(u64, u64, u64)> = cache
                    .tiles
                    .iter()
                    .map(|t| (t.page_x.to_bits(), t.page_y.to_bits(), t.layer_id))
                    .collect();
                keys.sort_unstable();
                keys
            }

            // A page several tile rows tall, so "repaint everything" and "repaint one element"
            // are clearly different amounts of work.
            let html = r#"<html><head><style>
                    a { display: block; height: 40px; }
                    a:focus { background-color: #ff0000; }
                </style></head><body style="margin:0">
                    <div style="height:900px;background:#eee"></div>
                    <a href="/one">first</a>
                    <a href="/two">second</a>
                </body></html>"#;

            let calls = Arc::new(AtomicUsize::new(0));
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_rasterizer(
                Box::new(CountingRasterizer {
                    calls: Arc::clone(&calls),
                }),
                RasterStrategy::ParallelCached,
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 512,
                height: 1024,
            });
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);

            ctx.rebuild_pipeline_cache_if_needed();
            let full_rebuild_calls = calls.swap(0, Ordering::Relaxed);
            let full_keys = tile_keys(&ctx);
            assert!(full_rebuild_calls > 4, "the page should span several tiles");

            // Focus the first link and repaint.
            assert!(ctx.focus_step(false));
            assert_eq!(ctx.damage.level(), DamageLevel::Paint);
            ctx.rebuild_pipeline_cache_if_needed();
            let repaint_calls = calls.swap(0, Ordering::Relaxed);

            // Measured 2 of 8 here. The bound is deliberately loose - what it has to catch is
            // a regression back to repainting the whole page, and the repaint cost is set by
            // the focused element's size, so the margin only widens on a real page.
            assert!(
                repaint_calls * 2 <= full_rebuild_calls,
                "a focus change rasterized {repaint_calls} of the full rebuild's \
                 {full_rebuild_calls} tiles - the partial path is not doing its job"
            );
            assert_eq!(
                tile_keys(&ctx),
                full_keys,
                "the repaint must leave exactly the tiles a full rebuild would - a dropped or \
                 duplicated tile shows up as a blank or corrupted band on screen"
            );
        }

        /// GPU tiles are placed at the size they were cut at, even once `renderer.tile.size` has
        /// changed and they have not been cut again yet.
        #[test]
        fn gpu_tiles_are_placed_at_the_size_they_were_cut_at() {
            use gosub_render_pipeline::common::texture::{GpuTile, TextureId};
            use gosub_render_pipeline::common::texture_store::TextureStore;
            use gosub_render_pipeline::render::backend::PixelFormat;
            use gosub_render_pipeline::tiler::Tile;

            struct Gpu;
            impl Rasterable for Gpu {
                fn rasterize(
                    &self,
                    tile: &Tile,
                    scale: f64,
                    store: &mut TextureStore,
                    _media: &MediaStore,
                ) -> Option<TextureId> {
                    let px = |v: f64| (v * scale).round() as usize;
                    let gpu = GpuTile::untracked(1);
                    Some(store.add_gpu(px(tile.rect.width), px(tile.rect.height), gpu, PixelFormat::Rgba8))
                }
            }

            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_rasterizer(Box::new(Gpu), RasterStrategy::Sequential);
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 512,
                height: 512,
            });
            ctx.set_display_scale(1.5);
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(
                r#"<html><body style="margin:0"><div style="height:2000px;background:#eee"></div></body></html>"#,
            );
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();

            ctx.config_store
                .set("renderer.tile.size", gosub_config::settings::Setting::UInt(512))
                .expect("tile size");
            let view = CompositeView::unzoomed((768, 768), (0.0, 0.0), 1.5);
            let placed = ctx.placed_gpu_tiles(&view);
            assert!(!placed.is_empty());
            assert!(
                placed.iter().all(|t| t.width == 256.0 && t.height == 256.0),
                "{:?}",
                placed.iter().map(|t| (t.width, t.height)).collect::<Vec<_>>()
            );
        }

        /// Zoomed in past the scale its tiles were rasterized at, the page on screen is drawn again
        /// at the zoom, once it holds still: until then the tiles there are stay up, stretched.
        #[test]
        fn a_zoom_that_holds_is_rasterized_at_its_scale() {
            use gosub_render_pipeline::common::texture::{GpuTile, TextureId};
            use gosub_render_pipeline::common::texture_store::TextureStore;
            use gosub_render_pipeline::render::backend::PixelFormat;
            use gosub_render_pipeline::tiler::Tile;

            /// GPU tiles, and the scale each was asked for.
            struct ScaleRecorder {
                scales: Arc<parking_lot::Mutex<Vec<f64>>>,
            }
            impl Rasterable for ScaleRecorder {
                fn rasterize(
                    &self,
                    tile: &Tile,
                    scale: f64,
                    store: &mut TextureStore,
                    _media: &MediaStore,
                ) -> Option<TextureId> {
                    let mut scales = self.scales.lock();
                    scales.push(scale);
                    let px = |v: f64| (v * scale).round() as usize;
                    let gpu = GpuTile::untracked(scales.len() as u64);
                    Some(store.add_gpu(px(tile.rect.width), px(tile.rect.height), gpu, PixelFormat::Rgba8))
                }
            }

            let html = r#"<html><body style="margin:0">
                    <div style="position:fixed;top:0;height:40px;width:100%;background:#00f"></div>
                    <p>Some text to read</p>
                    <div style="height:3000px;background:#eee"></div>
                </body></html>"#;
            let scales = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_rasterizer(
                Box::new(ScaleRecorder {
                    scales: Arc::clone(&scales),
                }),
                RasterStrategy::Sequential,
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 512,
                height: 1024,
            });
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.set_display_scale(1.0);
            ctx.rebuild_pipeline_cache_if_needed();
            scales.lock().clear();

            let unzoomed = CompositeView::unzoomed((512, 1024), (0.0, 0.0), 1.0);
            assert!(
                !ctx.update_zoom_tiles(&unzoomed, true),
                "unzoomed, the page's own tiles are sharp"
            );
            let base = ctx.placed_gpu_tiles(&unzoomed);
            assert!(!base.is_empty());

            // A quarter of the width, at 4x, a way down the page.
            let zoomed = CompositeView {
                scroll: (0.0, 500.0),
                origin: (100.0, 200.0),
                size: (128.0, 256.0),
                scale: 4.0,
            };
            assert!(
                !ctx.update_zoom_tiles(&zoomed, false),
                "nothing is rasterized mid-pinch"
            );
            assert!(scales.lock().is_empty());

            assert!(ctx.update_zoom_tiles(&zoomed, true));
            assert!(!scales.lock().is_empty() && scales.lock().iter().all(|&s| s == 4.0));
            let sharp = ctx.placed_gpu_tiles(&zoomed);
            assert!(
                sharp.iter().all(|t| t.width == 128.0 && t.height == 128.0),
                "every layer on screen comes from 512px tiles at 4x"
            );
            assert_covered(&sharp, &zoomed);

            // Holding still costs nothing more.
            scales.lock().clear();
            assert!(!ctx.update_zoom_tiles(&zoomed, true));
            assert!(scales.lock().is_empty());

            // A pan fills in what comes into view.
            let panned = CompositeView {
                origin: (100.0, 600.0),
                ..zoomed
            };
            assert!(ctx.update_zoom_tiles(&panned, true));
            assert!(!scales.lock().is_empty());
            let sharp = ctx.placed_gpu_tiles(&panned);
            assert!(sharp.iter().all(|t| t.width == 128.0));
            assert_covered(&sharp, &panned);

            // A repaint somewhere else on the page leaves them be.
            scales.lock().clear();
            ctx.damage.escalate(DamageLevel::Paint);
            ctx.damage.add_rect(PipelineRect::new(0.0, 2500.0, 512.0, 100.0));
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(!ctx.update_zoom_tiles(&panned, true));
            assert!(
                !scales.lock().contains(&4.0),
                "only the page's own tiles were painted again"
            );

            // The next pinch shows those tiles, stretched, until it holds.
            scales.lock().clear();
            let further = CompositeView { scale: 6.0, ..panned };
            assert!(!ctx.update_zoom_tiles(&further, false));
            assert!(scales.lock().is_empty());
            assert!(ctx.placed_gpu_tiles(&further).iter().all(|t| t.width == 128.0));

            // A repaint under them, mid-pinch: they show what was there, so the page's own tiles
            // take over until the zoom holds again.
            ctx.damage.escalate(DamageLevel::Paint);
            ctx.damage.add_rect(PipelineRect::new(0.0, 0.0, 1024.0, 4000.0));
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(!ctx.update_zoom_tiles(&further, false));
            let soft = ctx.placed_gpu_tiles(&further);
            assert!(soft.iter().all(|t| t.width != 128.0));
            assert_covered(&soft, &further);
            assert!(ctx.update_zoom_tiles(&further, true));
            let sharp = ctx.placed_gpu_tiles(&further);
            assert!(sharp.iter().all(|t| (t.width - 512.0 / 6.0).abs() < 1e-3));
            assert_covered(&sharp, &further);
        }

        /// A zoom tile the rasterizer gave nothing back for leaves the page's own tiles showing
        /// there, and is tried again on the next fill.
        #[test]
        fn a_zoom_tile_that_fails_to_rasterize_leaves_no_hole() {
            use gosub_render_pipeline::common::texture::{GpuTile, TextureId};
            use gosub_render_pipeline::common::texture_store::TextureStore;
            use gosub_render_pipeline::render::backend::PixelFormat;
            use gosub_render_pipeline::tiler::Tile;
            use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

            /// GPU tiles at the device pixel ratio; at any other scale only once `zoom_works`.
            struct FailsToZoom {
                zoom_works: Arc<AtomicBool>,
                next: AtomicU64,
            }
            impl Rasterable for FailsToZoom {
                fn rasterize(
                    &self,
                    tile: &Tile,
                    scale: f64,
                    store: &mut TextureStore,
                    _media: &MediaStore,
                ) -> Option<TextureId> {
                    if scale != 1.0 && !self.zoom_works.load(Ordering::Relaxed) {
                        return None;
                    }
                    let px = |v: f64| (v * scale).round() as usize;
                    let gpu = GpuTile::untracked(self.next.fetch_add(1, Ordering::Relaxed));
                    Some(store.add_gpu(px(tile.rect.width), px(tile.rect.height), gpu, PixelFormat::Rgba8))
                }
            }

            let html = r#"<html><body style="margin:0">
                    <p>Some text to read</p>
                    <div style="height:3000px;background:#eee"></div>
                </body></html>"#;
            let zoom_works = Arc::new(AtomicBool::new(false));
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_rasterizer(
                Box::new(FailsToZoom {
                    zoom_works: Arc::clone(&zoom_works),
                    next: AtomicU64::new(1),
                }),
                RasterStrategy::Sequential,
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 512,
                height: 1024,
            });
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.set_display_scale(1.0);
            ctx.rebuild_pipeline_cache_if_needed();

            let zoomed = CompositeView {
                scroll: (0.0, 0.0),
                origin: (100.0, 200.0),
                size: (128.0, 256.0),
                scale: 4.0,
            };
            ctx.update_zoom_tiles(&zoomed, true);
            let soft = ctx.placed_gpu_tiles(&zoomed);
            assert!(
                soft.iter().all(|t| t.width != 128.0),
                "no zoom tile was drawn, so the page's own tiles show"
            );
            assert_covered(&soft, &zoomed);

            zoom_works.store(true, Ordering::Relaxed);
            assert!(ctx.update_zoom_tiles(&zoomed, true), "the failed tiles are tried again");
            let sharp = ctx.placed_gpu_tiles(&zoomed);
            assert!(!sharp.is_empty() && sharp.iter().all(|t| t.width == 128.0));
            assert_covered(&sharp, &zoomed);
        }

        /// A zoom tile is painted from the page tiles under it, and those only cover the raster
        /// window. A tile that reached past the window is painted again once the window moves
        /// over what it missed, instead of showing it missing when scrolled to. A fixed layer's
        /// tiles cover the same rows wherever the page is scrolled, so its zoom tiles stay.
        #[test]
        fn a_zoom_tile_past_the_window_is_painted_again_when_the_window_moves() {
            use gosub_render_pipeline::common::texture::{GpuTile, TextureId};
            use gosub_render_pipeline::common::texture_store::TextureStore;
            use gosub_render_pipeline::render::backend::PixelFormat;
            use gosub_render_pipeline::tiler::Tile;

            /// GPU tiles; for every zoom tile, its top and how many elements it painted.
            struct ElementRecorder {
                zoomed: Arc<parking_lot::Mutex<Vec<(f64, usize)>>>,
            }
            impl Rasterable for ElementRecorder {
                fn rasterize(
                    &self,
                    tile: &Tile,
                    scale: f64,
                    store: &mut TextureStore,
                    _media: &MediaStore,
                ) -> Option<TextureId> {
                    if scale != 1.0 {
                        self.zoomed.lock().push((tile.rect.y, tile.elements.len()));
                    }
                    let px = |v: f64| (v * scale).round() as usize;
                    let gpu = GpuTile::untracked(1);
                    Some(store.add_gpu(px(tile.rect.width), px(tile.rect.height), gpu, PixelFormat::Rgba8))
                }
            }

            // The red box sits below the first window and inside the zoom tile over 490 px.
            let html = r#"<html><body style="margin:0">
                    <div style="position:fixed;top:0;height:40px;width:100%;background:#00f"></div>
                    <div style="height:800px;background:#eee"></div>
                    <div style="height:50px;background:#f00"></div>
                    <div style="height:2000px;background:#eee"></div>
                </body></html>"#;
            let zoomed = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_rasterizer(
                Box::new(ElementRecorder {
                    zoomed: Arc::clone(&zoomed),
                }),
                RasterStrategy::Sequential,
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 512,
                height: 200,
            });
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.set_display_scale(1.0);
            // The window is 110..710, so the grid ends at 768, above the red box.
            ctx.set_scroll(0.0, 310.0);
            ctx.rebuild_pipeline_cache_if_needed();

            // At 1.05 a zoom tile is 512 / 1.05 = 487.6 px: the one over 490 reaches to 975, and
            // stays on screen when the page scrolls to 600. So does the fixed header's.
            let top = 512.0 / 1.05;
            let view = |scroll_y: f64| CompositeView {
                scroll: (0.0, scroll_y),
                origin: (0.0, 180.0),
                size: (100.0, 20.0),
                scale: 1.05,
            };
            assert!(ctx.update_zoom_tiles(&view(310.0), true));
            let Some(&(_, before)) = zoomed.lock().iter().find(|(y, _)| *y == top) else {
                unreachable!("the zoom tile on screen is rasterized");
            };
            assert!(
                zoomed.lock().iter().any(|(y, _)| *y == 0.0),
                "the fixed header has a zoom tile"
            );

            // The window moves to 400..1000, over the red box.
            zoomed.lock().clear();
            ctx.set_scroll(0.0, 600.0);
            assert!(ctx.raster_dirty, "scrolling past the slack must raster");
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(ctx.update_zoom_tiles(&view(600.0), true));
            let Some(&(_, after)) = zoomed.lock().iter().find(|(y, _)| *y == top) else {
                unreachable!("the zoom tile that reached past the old window is painted again");
            };
            assert!(
                after > before,
                "painted again from the moved grid, the tile holds the red box ({after} > {before} elements)"
            );
            assert!(
                !zoomed.lock().iter().any(|(y, _)| *y == 0.0),
                "the fixed header's zoom tile is kept"
            );
        }

        /// Every point of the view lands on a tile that scrolls with the page: no hole.
        fn assert_covered(tiles: &[PlacedGpuTile], view: &CompositeView) {
            use gosub_render_pipeline::render::backend::TileAnchor;
            let steps = 16;
            for i in 0..=steps {
                for j in 0..=steps {
                    let x = view.origin.0 + view.size.0 * (i as f64 / steps as f64).min(0.999);
                    let y = view.origin.1 + view.size.1 * (j as f64 / steps as f64).min(0.999);
                    let hit = tiles.iter().filter(|t| t.anchor == TileAnchor::Scroll).any(|t| {
                        let (tx, ty) =
                            anchored_tile_pos(t.page_x as f64, t.page_y as f64, view.scroll.0, view.scroll.1, t.anchor);
                        x >= tx && x < tx + t.width as f64 && y >= ty && y < ty + t.height as f64
                    });
                    assert!(hit, "nothing drawn at ({x}, {y}) of the view");
                }
            }
        }

        /// A resize must re-run taffy over the tree it already has, not build a new one.
        ///
        /// Identity is the check: the retained `Arc<LayoutTree>` has to be the *same allocation*
        /// afterwards. Comparing contents would pass even if the tree were rebuilt from scratch,
        /// which is exactly the thing this is meant to catch. It also catches `Arc::make_mut`
        /// silently deep-copying the tree because the previous frame's cache was still holding
        /// it - that would turn the optimisation into a pessimisation, and the pointer changes.
        #[test]
        fn resize_reuses_the_layout_tree() {
            let mut ctx = built_context(PLAIN);
            let before = ctx
                .retained_layout
                .as_ref()
                .map(|r| Arc::as_ptr(&r.layout_tree))
                .expect("the first build retains a layout tree");

            resize(&mut ctx, 900);
            assert_eq!(ctx.damage.level(), DamageLevel::Geometry);
            ctx.rebuild_pipeline_cache_if_needed();

            let after = ctx
                .retained_layout
                .as_ref()
                .map(|r| Arc::as_ptr(&r.layout_tree))
                .expect("still retained after the resize");
            assert_eq!(
                before, after,
                "the resize rebuilt the layout tree instead of reusing it"
            );

            // And the geometry really was recomputed against the new width.
            let Some(cache) = ctx.pipeline_cache.as_ref() else {
                unreachable!("a resize must leave a pipeline cache");
            };
            assert!(cache.page_height > 0.0);
        }

        /// ...but anything stronger than `Geometry` must build a fresh tree, because the inputs
        /// it was generated from have changed. An image finishing its decode is the case that
        /// matters: its intrinsic size is baked into the tree at generation time.
        #[test]
        fn stronger_damage_rebuilds_the_layout_tree() {
            let mut ctx = built_context(PLAIN);
            let before = ctx
                .retained_layout
                .as_ref()
                .map(|r| Arc::as_ptr(&r.layout_tree))
                .expect("the first build retains a layout tree");

            ctx.damage.escalate(DamageLevel::Layout);
            ctx.rebuild_pipeline_cache_if_needed();

            let after = ctx
                .retained_layout
                .as_ref()
                .map(|r| Arc::as_ptr(&r.layout_tree))
                .expect("a new tree is retained");
            assert_ne!(
                before, after,
                "Layout-level damage must rebuild the tree - reusing it would keep the stale \\
                 intrinsic sizes that caused the damage in the first place"
            );
        }

        /// A new document invalidates everything, and drops the adapter so no stale computed
        /// style can leak from the previous page.
        #[test]
        fn navigation_rebuilds_and_drops_the_style_cache() {
            let mut ctx = built_context(PLAIN);
            assert!(ctx.document_adapter.is_some(), "the first build creates an adapter");

            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(PLAIN);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);

            assert_eq!(ctx.damage.level(), DamageLevel::Rebuild);
            assert!(
                ctx.document_adapter.is_none(),
                "the previous adapter must not be reused"
            );
            assert!(ctx.style_fingerprint.is_none());
        }
    }

    mod tile_budget_integration {
        use super::super::*;
        use crate::engine::settings_store;
        use crate::html::DefaultRenderConfig;
        use gosub_config::settings::Setting;
        use gosub_css3::system::Css3System;
        use gosub_render_pipeline::common::texture::TextureId;
        use gosub_render_pipeline::common::texture_store::TextureStore;
        use gosub_render_pipeline::render::backend::PixelFormat;
        use gosub_render_pipeline::tiler::Tile;
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// Fills every tile with opaque pixels, so a baked tile costs exactly w * h * 4 bytes.
        /// The shared counter lets tests assert how many tiles a pass actually rasterized.
        struct SolidRasterizer {
            calls: Arc<AtomicUsize>,
        }

        impl Rasterable for SolidRasterizer {
            fn rasterize(
                &self,
                tile: &Tile,
                _scale: f64,
                store: &mut TextureStore,
                _media: &MediaStore,
            ) -> Option<TextureId> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let (w, h) = (tile.rect.width as usize, tile.rect.height as usize);
                Some(store.add(w, h, vec![0xFFu8; w * h * 4], PixelFormat::PreMulArgb32))
            }
        }

        /// Unique pixel bytes held by the cache (baked tiles + pixel cache, shared buffers
        /// counted once) - the same accounting the budget enforces.
        fn resident_bytes(cache: &PipelineCache) -> usize {
            let mut counted = std::collections::HashSet::new();
            let mut total = 0usize;
            let buffers = cache
                .tiles
                .iter()
                .map(|t| &t.pixels)
                .chain(cache.tile_pixel_cache.values().map(|(_, _, p)| p));
            for pixels in buffers {
                if let TilePixels::Cpu(d) = pixels {
                    if counted.insert((d.as_ptr() as usize, d.len())) {
                        total += d.len();
                    }
                }
            }
            total
        }

        #[test]
        fn sequential_rasterization_returns_tiles_in_layer_order() {
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(settings_store::default_config());
            ctx.set_rasterizer(
                Box::new(SolidRasterizer {
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
                RasterStrategy::Sequential,
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 1024,
                height: 1024,
            });
            // Every half-transparent box is a layer of its own, over the page's tiles.
            let boxes: String = (0..8)
                .map(|i| {
                    format!(
                        r#"<div style="opacity:0.5;height:100px;margin-top:{}px;background:red"></div>"#,
                        i * 10
                    )
                })
                .collect();
            let html = format!(r#"<html><body style="margin:0;background:#ddd">{boxes}</body></html>"#);
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(&html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);

            ctx.rebuild_pipeline_cache_if_needed();

            let Some(cache) = ctx.pipeline_cache.as_ref() else {
                unreachable!("pipeline cache must exist after rebuild");
            };
            let Some(layer_list) = cache.layer_list.as_ref() else {
                unreachable!("a local pass keeps its layer list");
            };
            let order: Vec<u64> = layer_list.layer_ids.read().iter().map(|id| id.as_u64()).collect();
            assert!(
                order.len() > 2,
                "the page must have several layers, got {}",
                order.len()
            );
            let ranks: Vec<usize> = cache
                .tiles
                .iter()
                .map(|t| order.iter().position(|id| *id == t.layer_id).unwrap_or(usize::MAX))
                .collect();
            assert!(
                ranks.windows(2).all(|w| w[0] <= w[1]),
                "tiles must be composited layer by layer, bottom first: {ranks:?}"
            );
        }

        fn has_tile_near(cache: &PipelineCache, y: f64, within: f64) -> bool {
            cache.tiles.iter().any(|t| (t.page_y - y).abs() <= within)
        }

        const VP_H: u32 = 256;

        /// A context on a 10 000 px page: ~40 tile rows if fully rastered (~20 MiB), against a
        /// raster window three viewports tall.
        fn tall_page_context(budget_mb: usize) -> (BrowsingContext<DefaultRenderConfig>, Arc<AtomicUsize>) {
            page_context(
                budget_mb,
                r#"<html><body style="margin:0"><div style="height:10000px;background:#ddd"></div></body></html>"#,
            )
        }

        fn page_context(budget_mb: usize, html: &str) -> (BrowsingContext<DefaultRenderConfig>, Arc<AtomicUsize>) {
            let config = settings_store::default_config();
            assert!(config
                .set(
                    "renderer.tile.cache_budget_bytes",
                    Setting::UInt(budget_mb * 1024 * 1024)
                )
                .is_ok());

            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(config);
            let calls = Arc::new(AtomicUsize::new(0));
            ctx.set_rasterizer(
                Box::new(SolidRasterizer {
                    calls: Arc::clone(&calls),
                }),
                RasterStrategy::ParallelCached,
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 512,
                height: VP_H,
            });

            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);

            (ctx, calls)
        }

        #[test]
        fn first_render_rasterizes_only_the_window_of_a_tall_page() {
            let (mut ctx, raster_calls) = tall_page_context(128);

            ctx.rebuild_pipeline_cache_if_needed();

            let calls = raster_calls.swap(0, Ordering::Relaxed);
            let Some(cache) = ctx.pipeline_cache.as_ref() else {
                unreachable!("pipeline cache must exist after rebuild");
            };
            assert!(cache.page_height >= 10_000.0, "page must lay out tall");

            // The window at scroll 0 spans 2 tile rows; the whole page would be ~40.
            assert!(
                (1..=12).contains(&calls),
                "first paint rastered {calls} tiles, expected only the window"
            );
            assert!(has_tile_near(cache, 0.0, 0.5), "the viewport itself must be baked");
            assert!(
                !has_tile_near(cache, 5000.0, 256.0),
                "content far below the viewport must stay deferred"
            );
            assert_eq!(cache.cached_tiles.len(), cache.tiles.len());
        }

        #[test]
        fn a_scroll_that_lands_on_a_new_device_pixel_is_kept() {
            let (mut ctx, _) = tall_page_context(128);
            ctx.set_display_scale(3.0);
            // At 3x, 0.4 CSS px renders at device pixel 1 (1.2) and 0.5 at 2 (1.5): a tenth of a
            // CSS pixel, but the page moves.
            ctx.set_scroll(0.0, 0.4);
            ctx.set_scroll(0.0, 0.5);
            assert_eq!(ctx.scroll_xy().1, 0.5);
            // 0.55 renders at 2 (1.65) as well: no visible change, so none is made.
            ctx.set_scroll(0.0, 0.55);
            assert_eq!(ctx.scroll_xy().1, 0.5);
        }

        #[test]
        fn scrolling_extends_the_window_without_relaying_out() {
            let (mut ctx, raster_calls) = tall_page_context(128);
            ctx.rebuild_pipeline_cache_if_needed();
            let first_pass = raster_calls.swap(0, Ordering::Relaxed);
            let page_height = ctx.page_height();

            // Inside the slack: composite-only.
            ctx.set_scroll(0.0, 50.0);
            assert!(!ctx.raster_dirty, "small scroll must not schedule rasterization");

            // Past it: an extension, not a full re-render.
            ctx.set_scroll(0.0, 5000.0);
            assert!(ctx.raster_dirty, "scrolling to unbaked content must raster");
            assert!(
                !ctx.damage.level().needs_geometry(),
                "extending the raster window must not force a re-layout"
            );
            assert!(
                ctx.take_scroll_handle().is_none(),
                "the composite-only path must not serve a frame with unbaked tiles"
            );

            ctx.rebuild_pipeline_cache_if_needed();

            let extend_pass = raster_calls.swap(0, Ordering::Relaxed);
            let Some(cache) = ctx.pipeline_cache.as_ref() else {
                unreachable!("pipeline cache must exist after extend");
            };
            assert!(has_tile_near(cache, 5000.0, 256.0), "the new viewport must be baked");
            assert!(
                extend_pass <= first_pass * 3,
                "extending rastered {extend_pass} tiles, expected a window"
            );
            assert_eq!(ctx.page_height(), page_height, "extending must reuse the cached layout");
            assert!(!ctx.raster_dirty, "the extension must satisfy the scroll");
        }

        /// A page far wider than the viewport rasters only the columns around it, and a sideways
        /// scroll past the slack extends the window there (GOS-285).
        #[test]
        fn a_sideways_scroll_extends_the_window_on_a_wide_page() {
            let (mut ctx, raster_calls) = page_context(
                128,
                r#"<html><body style="margin:0"><div style="width:20000px;height:256px;background:#ddd"></div></body></html>"#,
            );
            ctx.rebuild_pipeline_cache_if_needed();
            let first_pass = raster_calls.swap(0, Ordering::Relaxed);
            assert!(ctx.page_width() >= 20_000.0, "page must lay out wide");
            // Three viewports of 512 px are 6 tile columns; the whole row would be ~80.
            assert!((1..=8).contains(&first_pass), "first paint rastered {first_pass} tiles");
            let has_column = |ctx: &BrowsingContext<DefaultRenderConfig>, x: f64| {
                ctx.pipeline_cache
                    .as_ref()
                    .is_some_and(|c| c.tiles.iter().any(|t| (t.page_x - x).abs() <= 256.0))
            };
            assert!(
                !has_column(&ctx, 10_000.0),
                "content far to the right must stay deferred"
            );

            ctx.set_scroll(100.0, 0.0);
            assert!(!ctx.raster_dirty, "small scroll must not schedule rasterization");

            ctx.set_scroll(10_000.0, 0.0);
            assert!(ctx.raster_dirty, "scrolling sideways to unbaked content must raster");
            assert!(!ctx.damage.level().needs_geometry(), "extending must not re-lay out");

            ctx.rebuild_pipeline_cache_if_needed();
            let extend_pass = raster_calls.swap(0, Ordering::Relaxed);
            assert!(has_column(&ctx, 10_000.0), "the new viewport must be baked");
            assert!(
                extend_pass <= 8,
                "extending rastered {extend_pass} tiles, expected a window"
            );
            assert!(!ctx.raster_dirty, "the extension must satisfy the scroll");
        }

        /// Every tile by layer and page position, with its id: a tile rebuilt in place gets a
        /// new id from the running counter, so this shows both a moved and a rebuilt grid.
        fn grid(ctx: &BrowsingContext<DefaultRenderConfig>) -> std::collections::BTreeMap<(u64, u64, u64), String> {
            let Some(cache) = ctx.pipeline_cache.as_ref() else {
                unreachable!("pipeline cache must exist");
            };
            let Some(tile_list) = cache.tile_list.as_ref() else {
                unreachable!("a local render keeps its tile grid");
            };
            tile_list
                .arena
                .iter()
                .map(|(id, tile)| {
                    (
                        (tile.layer_id.as_u64(), tile.rect.x.to_bits(), tile.rect.y.to_bits()),
                        id.to_string(),
                    )
                })
                .collect()
        }

        /// A scroll moves neither a box nor a layer, so an extension keeps the tiles still inside
        /// the window and only tiles the rows it gained. The rows it left lose their tiles: the
        /// grid follows the viewport, however long the page is (#1393).
        #[test]
        fn extending_the_window_moves_the_tile_grid() {
            let (mut ctx, _calls) = tall_page_context(128);
            ctx.rebuild_pipeline_cache_if_needed();
            let before = grid(&ctx);
            assert!(!before.is_empty(), "a 10 000 px page must produce tiles");

            // Past the slack, but still overlapping the first window.
            ctx.set_scroll(0.0, VP_H as f64 * 1.5);
            assert!(ctx.raster_dirty, "scrolling past the slack must raster");
            ctx.rebuild_pipeline_cache_if_needed();
            let after = grid(&ctx);

            let kept: Vec<_> = after.iter().filter(|(pos, _)| before.contains_key(*pos)).collect();
            assert!(!kept.is_empty(), "the windows overlap, so some tiles must stay");
            for (pos, id) in &kept {
                assert_eq!(&before[*pos], *id, "a tile still in the window must not be tiled again");
            }
            assert!(after.len() > kept.len(), "the rows the window gained must get tiles");

            // However far the page is scrolled, the grid stays a window's worth of tiles, and only
            // what the last pass painted holds paint commands: after the jump, one new row a step.
            ctx.set_scroll(0.0, 5000.0);
            ctx.rebuild_pipeline_cache_if_needed();
            let mut y = 5000.0 + VP_H as f64;
            while y < 10_000.0 {
                ctx.set_scroll(0.0, y);
                ctx.rebuild_pipeline_cache_if_needed();
                let Some(cache) = ctx.pipeline_cache.as_ref() else {
                    unreachable!("pipeline cache must exist while scrolling");
                };
                let Some(tile_list) = cache.tile_list.as_ref() else {
                    unreachable!("a local render keeps its tile grid");
                };
                let total = tile_list.arena.len();
                assert!(
                    total <= before.len() * 2,
                    "at scroll {y} the grid holds {total} tiles, a window holds about {}",
                    before.len()
                );
                let holding = tile_list
                    .arena
                    .values()
                    .filter(|t| t.elements.iter().any(|e| !e.paint_commands.is_empty()))
                    .count();
                assert!(
                    holding * 2 < total,
                    "at scroll {y} the reused grid holds commands for {holding} of {total} tiles, \
                     so a pass is not releasing what it painted"
                );
                // Against the window last rastered: near the end of the page a step can stay
                // inside it and run no pass.
                let Some((lo, hi)) = ctx.tile_budget.rastered_band() else {
                    unreachable!("a pass notes the window it rastered");
                };
                assert!(
                    tile_list
                        .arena
                        .values()
                        .all(|t| t.rect.y < hi && t.rect.y + t.rect.height > lo),
                    "at scroll {y} the grid kept a tile outside the window"
                );
                y += VP_H as f64;
            }
        }

        /// The grid drops the rows a scroll leaves, but their pixels stay baked until the budget
        /// evicts them: scrolling back composites them instead of rastering the page again.
        #[test]
        fn scrolling_back_reuses_what_was_baked_outside_the_grid() {
            let (mut ctx, raster_calls) = tall_page_context(128);
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(raster_calls.swap(0, Ordering::Relaxed) > 0);

            ctx.set_scroll(0.0, 5000.0);
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(
                raster_calls.swap(0, Ordering::Relaxed) > 0,
                "the new window must be rastered"
            );
            let Some(cache) = ctx.pipeline_cache.as_ref() else {
                unreachable!("pipeline cache must exist after extend");
            };
            assert!(
                has_tile_near(cache, 0.0, 0.5),
                "the top of the page must still be baked"
            );

            ctx.set_scroll(0.0, 0.0);
            if ctx.raster_dirty {
                ctx.rebuild_pipeline_cache_if_needed();
            }
            assert_eq!(
                raster_calls.swap(0, Ordering::Relaxed),
                0,
                "scrolling back to baked rows must not raster them again"
            );
            let Some(cache) = ctx.pipeline_cache.as_ref() else {
                unreachable!("pipeline cache must exist");
            };
            assert!(has_tile_near(cache, 0.0, 0.5), "the viewport must be baked");
        }

        /// Paints every tile at twice its size, as a rasterizer does at a device pixel ratio of 2.
        struct DoubleDensityRasterizer;

        impl Rasterable for DoubleDensityRasterizer {
            fn rasterize(
                &self,
                tile: &Tile,
                _scale: f64,
                store: &mut TextureStore,
                _media: &MediaStore,
            ) -> Option<TextureId> {
                let (w, h) = (tile.rect.width as usize * 2, tile.rect.height as usize * 2);
                Some(store.add(w, h, vec![0xFFu8; w * h * 4], PixelFormat::PreMulArgb32))
            }
        }

        /// A repaint drops the baked tiles outside the grid that the damage touches. At a device
        /// pixel ratio of 2 a tile's pixels are twice its size on the page; measured in pixels,
        /// its neighbours above and to the left would look damaged too and be dropped.
        #[test]
        fn a_repaint_at_dpr_2_keeps_the_baked_tiles_next_to_the_damage() {
            let (mut ctx, _calls) = tall_page_context(128);
            ctx.set_rasterizer(Box::new(DoubleDensityRasterizer), RasterStrategy::ParallelCached);
            ctx.set_display_scale(2.0);
            ctx.rebuild_pipeline_cache_if_needed();
            ctx.set_scroll(0.0, 5000.0);
            ctx.rebuild_pipeline_cache_if_needed();

            let baked_at = |ctx: &BrowsingContext<DefaultRenderConfig>, x: f64, y: f64| {
                ctx.pipeline_cache
                    .as_ref()
                    .is_some_and(|c| c.tiles.iter().any(|t| t.page_x == x && t.page_y == y))
            };
            assert!(baked_at(&ctx, 0.0, 0.0) && baked_at(&ctx, 256.0, 256.0));

            // Inside the tile at (256, 256) alone, far outside the grid around the viewport.
            ctx.damage.escalate(DamageLevel::Paint);
            ctx.damage.add_rect(PipelineRect::new(300.0, 300.0, 10.0, 10.0));
            ctx.rebuild_pipeline_cache_if_needed();

            assert!(!baked_at(&ctx, 256.0, 256.0), "the damaged tile is stale and must go");
            for (x, y) in [(0.0, 0.0), (256.0, 0.0), (0.0, 256.0)] {
                assert!(baked_at(&ctx, x, y), "the undamaged tile at ({x}, {y}) must stay baked");
            }
        }

        #[test]
        fn cache_stays_under_budget_while_scrolling_the_whole_page() {
            const BUDGET_MB: usize = 4;
            const BUDGET_BYTES: usize = BUDGET_MB * 1024 * 1024;

            let (mut ctx, _calls) = tall_page_context(BUDGET_MB);
            ctx.rebuild_pipeline_cache_if_needed();

            // Doom-scroll the whole page in viewport-sized steps.
            let mut y = 0.0;
            while y < 10_000.0 {
                ctx.set_scroll(0.0, y);
                ctx.rebuild_pipeline_cache_if_needed();

                let Some(cache) = ctx.pipeline_cache.as_ref() else {
                    unreachable!("pipeline cache must exist while scrolling");
                };
                assert!(
                    resident_bytes(cache) <= BUDGET_BYTES,
                    "cache must stay within budget at scroll {y}: {} > {BUDGET_BYTES}",
                    resident_bytes(cache)
                );
                assert!(has_tile_near(cache, y, VP_H as f64), "viewport not baked at scroll {y}");
                y += VP_H as f64;
            }
        }

        /// Repro attempt for "the bottom-right tile is white": every grid cell that overlaps the
        /// visible viewport must come back baked, including the partial cells on the right and
        /// bottom edges when the viewport is not a whole number of tiles.
        #[test]
        fn every_tile_cell_covering_the_viewport_is_baked() {
            const VW: u32 = 1000;
            const VH: u32 = 700;

            let config = settings_store::default_config();
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(config);
            let calls = Arc::new(AtomicUsize::new(0));
            ctx.set_rasterizer(
                Box::new(SolidRasterizer {
                    calls: Arc::clone(&calls),
                }),
                RasterStrategy::ParallelCached,
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: VW,
                height: VH,
            });

            let html = r#"<html><body style="margin:0"><div style="width:1000px;height:2000px;background:#ddd"></div></body></html>"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);

            ctx.rebuild_pipeline_cache_if_needed();

            let Some(cache) = ctx.pipeline_cache.as_ref() else {
                unreachable!("pipeline cache must exist after rebuild");
            };
            let present: std::collections::HashSet<(i64, i64)> =
                cache.tiles.iter().map(|t| (t.page_x as i64, t.page_y as i64)).collect();

            let mut missing = Vec::new();
            let mut y = 0i64;
            while y < VH as i64 {
                let mut x = 0i64;
                while x < VW as i64 {
                    if !present.contains(&(x, y)) {
                        missing.push((x, y));
                    }
                    x += 256;
                }
                y += 256;
            }
            assert!(
                missing.is_empty(),
                "tile cells overlapping the viewport were never baked: {missing:?}; baked = {:?}",
                {
                    let mut v: Vec<_> = present.iter().copied().collect();
                    v.sort();
                    v
                }
            );
        }

        /// The startup sequence: a tab is built at one viewport (the engine fallback, or the
        /// host's first guess) and then resized to the real one. Every cell covering the new
        /// viewport must be baked afterwards -- a hole here is a white tile on screen.
        #[test]
        fn viewport_change_keeps_every_visible_tile_baked() {
            fn missing_cells(ctx: &BrowsingContext<DefaultRenderConfig>, vw: u32, vh: u32) -> Vec<(i64, i64)> {
                let cache = ctx.pipeline_cache.as_ref().expect("pipeline cache");
                let present: std::collections::HashSet<(i64, i64)> =
                    cache.tiles.iter().map(|t| (t.page_x as i64, t.page_y as i64)).collect();
                let mut missing = Vec::new();
                let mut y = 0i64;
                while y < vh as i64 {
                    let mut x = 0i64;
                    while x < vw as i64 {
                        if !present.contains(&(x, y)) {
                            missing.push((x, y));
                        }
                        x += 256;
                    }
                    y += 256;
                }
                missing
            }

            let config = settings_store::default_config();
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(config);
            let calls = Arc::new(AtomicUsize::new(0));
            ctx.set_rasterizer(
                Box::new(SolidRasterizer {
                    calls: Arc::clone(&calls),
                }),
                RasterStrategy::ParallelCached,
            );

            // Built at the fallback size first, exactly like a tab created before its host
            // window is allocated.
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 1280,
                height: 800,
            });
            let html = r#"<html><body style="margin:0"><div style="width:100%;height:2000px;background:#ddd"></div></body></html>"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();
            assert!(
                missing_cells(&ctx, 1280, 800).is_empty(),
                "holes already at the fallback size: {:?}",
                missing_cells(&ctx, 1280, 800)
            );

            // Now the real GLArea size lands.
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 1000,
                height: 700,
            });
            ctx.rebuild_pipeline_cache_if_needed();

            let missing = missing_cells(&ctx, 1000, 700);
            assert!(missing.is_empty(), "white tiles after the viewport change: {missing:?}");
        }

        /// A hover repaint reuses the cached layout and carries unaffected tiles forward. If the
        /// carry-over drops one, that tile turns white on screen and stays white until another
        /// repaint happens to cover it -- which is exactly "the bottom-right tile is white until
        /// I move the mouse".
        #[test]
        fn hover_repaint_does_not_drop_visible_tiles() {
            const VW: u32 = 1000;
            const VH: u32 = 700;

            fn cells(ctx: &BrowsingContext<DefaultRenderConfig>) -> std::collections::BTreeSet<(i64, i64)> {
                ctx.pipeline_cache
                    .as_ref()
                    .expect("pipeline cache")
                    .tiles
                    .iter()
                    .map(|t| (t.page_x as i64, t.page_y as i64))
                    .collect()
            }

            let config = settings_store::default_config();
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(config);
            let calls = Arc::new(AtomicUsize::new(0));
            ctx.set_rasterizer(
                Box::new(SolidRasterizer {
                    calls: Arc::clone(&calls),
                }),
                RasterStrategy::ParallelCached,
            );
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: VW,
                height: VH,
            });

            let html = r#"<html><body style="margin:0">
                <a href="https://example.com" style="display:block;width:300px;height:100px">hover me</a>
                <div style="width:1000px;height:2000px;background:#ddd"></div>
                </body></html>"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);
            ctx.rebuild_pipeline_cache_if_needed();

            let before = cells(&ctx);
            assert!(!before.is_empty(), "nothing baked on the first pass");

            // Hover the link in the top-left, then repaint. Tiles far from the pointer must be
            // carried forward untouched, not dropped.
            let _ = ctx.update_hover(50.0, 50.0);
            ctx.rebuild_pipeline_cache_if_needed();
            let after = cells(&ctx);

            let lost: Vec<_> = before.difference(&after).copied().collect();
            assert!(
                lost.is_empty(),
                "hover repaint dropped tiles that were baked before: {lost:?}"
            );
        }

        /// Regression: a viewport narrower than the laid-out page must still paint every tile
        /// COLUMN, not just the one at x = 0.
        ///
        /// A zero width makes the layouter fall back to `MAX_CONTENT`, so the page lays out far
        /// wider than the viewport. The painter's page rect used to take its width from the
        /// viewport, which collapsed it to a degenerate zero-width envelope; the r-tree query
        /// then matched only tiles whose left edge touches x = 0, so exactly one 256 px column
        /// was ever painted and rasterized. A host that creates a tab before its window is
        /// allocated (GTK reports 0x0 for an unallocated widget) hit this on every tab switch.
        #[test]
        fn narrow_viewport_still_paints_every_tile_column() {
            let config = settings_store::default_config();
            let mut ctx: BrowsingContext<DefaultRenderConfig> = BrowsingContext::new(config);
            let calls = Arc::new(AtomicUsize::new(0));
            ctx.set_rasterizer(
                Box::new(SolidRasterizer {
                    calls: Arc::clone(&calls),
                }),
                RasterStrategy::ParallelCached,
            );
            // Width 0 is the shape an unallocated host window reports; height is kept non-zero
            // so the raster window still admits the top rows and the test isolates the width.
            ctx.set_viewport(Viewport {
                x: 0,
                y: 0,
                width: 0,
                height: VP_H,
            });

            let html = r#"<html><body style="margin:0"><div style="width:2000px;height:300px;background:#ddd"></div></body></html>"#;
            let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            ctx.set_document(Arc::new(doc), None);

            ctx.rebuild_pipeline_cache_if_needed();

            let Some(cache) = ctx.pipeline_cache.as_ref() else {
                unreachable!("pipeline cache must exist after rebuild");
            };
            assert!(
                cache.page_height > 0.0,
                "page must lay out with a real height, got {}",
                cache.page_height
            );
            let columns: std::collections::BTreeSet<i64> = cache.tiles.iter().map(|t| t.page_x as i64).collect();
            assert!(
                columns.iter().any(|&x| x > 0),
                "only the x=0 column was rasterized ({columns:?}); the page rect collapsed to zero width"
            );
            assert!(
                columns.len() >= 2,
                "expected several tile columns across a 2000px page, got {columns:?}"
            );
        }
    }

    #[test]
    fn parse_clear_color_handles_rgb_rgba_and_garbage() {
        // 8-digit #rrggbbaa
        let c = parse_clear_color("#ff8000cc");
        assert!((c.r - 1.0).abs() < 1e-4);
        assert!((c.g - 0.5020).abs() < 1e-3);
        assert!((c.b - 0.0).abs() < 1e-4);
        assert!((c.a - 0.8).abs() < 1e-2);

        // 6-digit #rrggbb defaults alpha to opaque, leading '#' optional
        let c = parse_clear_color("00ff00");
        assert!((c.g - 1.0).abs() < 1e-4);
        assert!((c.a - 1.0).abs() < 1e-4);

        // Malformed input falls back to opaque white
        let c = parse_clear_color("not-a-color");
        assert_eq!((c.r, c.g, c.b, c.a), (1.0, 1.0, 1.0, 1.0));
    }
}
