//! [`DocumentState`]: the half of a tab's browsing context that a document parsed in this
//! process owns - the DOM and everything derived from it: styles, layout, tiles, the GPU
//! scene, hit testing, hover, focus, forms and editing.
//!
//! The tab half ([`BrowsingContext`]) keeps navigation-level state, scrolling and what a
//! renderer process sent, and hands the document half the viewport and scroll it renders at.
//! One is made per document and dropped with it.

use super::*;

/// The document half of a [`BrowsingContext`]; see the module docs.
pub(crate) struct DocumentState<C: RenderConfiguration = crate::html::DefaultRenderConfig> {
    /// Parsed DOM document
    pub(super) document: Option<Arc<EngineDocument<C>>>,
    /// The document's URL: the base for its web fonts, and the fragment autofocus defers to.
    pub(super) document_url: Option<Url>,

    // Rendering commands to paint the tab onto a surface
    pub(super) render_list: RenderList,
    /// What changed since the last frame and how much of the pipeline that invalidates.
    /// Replaces the former cluster of whole-document dirty booleans; see [`Damage`].
    pub(super) damage: Damage,
    /// The layout viewport: what the page is laid out in, scrolled by and hit-tested against, in
    /// CSS px. It is `device_viewport` unless mobile viewport handling makes it something else.
    pub(super) viewport: Viewport,
    /// The screen the embedder renders this tab into, in its CSS px (see
    /// [`set_viewport`](Self::set_viewport)).
    pub(super) device_viewport: Viewport,
    /// The document's viewport `<meta>`, read when the document was installed.
    pub(super) viewport_meta: Option<ViewportMeta>,
    /// How `viewport` was made from `device_viewport`, and at what scale it is shown.
    pub(super) page_scale: PageScale,
    /// Epoch of the scene, used to determine if the scene has changed. Carried over from the
    /// document before, so a new document never answers with an epoch already presented.
    pub(super) scene_epoch: u64,
    /// Navigation the pipeline's timings are attributed to.
    pub(super) timing_scope: Option<gosub_shared::timing::ScopeId>,

    /// Current scroll offset in CSS pixels.
    pub(super) scroll_x: f64,
    pub(super) scroll_y: f64,
    /// True when only the scroll offset changed (no full re-layout needed).
    pub(super) scroll_dirty: bool,
    /// True when the scroll moved far enough that the raster window must be extended.
    /// Cheaper than a content rebuild: extending re-uses the cached layout.
    pub(super) raster_dirty: bool,

    /// Device-pixel ratio the cached tiles were rasterized at, or `None` before the first
    /// render. See [`BrowsingContext::invalidate_raster_if_dpr_changed`].
    pub(super) cache_dpr: Option<u32>,

    /// Counts the passes that laid the page out anew, so tiles painted from an older layout can
    /// tell they are out of date. A repaint drops only the zoom tiles under its damage, and a
    /// raster-window extension paints nothing new.
    pub(super) content_generation: u64,
    /// See [`Self::set_scroll_scale`].
    pub(super) scroll_scale: f64,
    /// Tiles at the scale a zoomed-in page is shown at, when that is sharper than the page's own.
    pub(super) zoom_tiles: Option<zoom_tiles::ZoomTiles>,

    /// Cached rasterized tiles for the full page. Valid until content damage is recorded.
    pub(super) pipeline_cache: Option<PipelineCache>,
    /// GPU-scene cache (paint commands + layer list) for GPU backends. Mutually exclusive in
    /// practice with `pipeline_cache`: a tab uses one path or the other per its backend.
    pub(super) scene_cache: Option<SceneCache>,
    /// The DOM node currently under the pointer (for :hover matching).
    pub(super) hover_leaf: Option<NodeId>,
    /// The layout element currently under the pointer, used for bounding-box pre-check.
    pub(super) hover_layout_element: Option<LayoutElementId>,
    /// Cached :hover fingerprints for the document, built on first use.
    pub(super) hover_fingerprints: Option<HoverFingerprints>,
    /// The document adapter, and with it the per-node computed-style cache, kept alive across
    /// rebuilds. Rebuilding it per frame threw every cached style away, so a resize restyled
    /// the whole document even when nothing about the cascade had changed.
    pub(super) document_adapter: Option<Arc<GosubDocumentAdapter<C>>>,
    /// What the user did to the document: focus, hover, typed values, toggles, picks, the open
    /// dropdown. Belongs to the document, so it goes with it.
    pub(super) interaction: InteractionState,
    /// Layout state reused across frames; see [`RetainedLayout`].
    pub(super) retained_layout: Option<RetainedLayout>,
    /// The style environment the currently cached computed styles were produced under
    /// (see `CssSystem::style_environment_fingerprint`). A resize that leaves this unchanged
    /// needs layout but no restyle. `None` before the first frame.
    pub(super) style_fingerprint: Option<u64>,
    /// The document's web fonts that were fetched but not registered, their media conditions
    /// not holding when it loaded. Registered by `build_layer_list` as they come to.
    pub(super) deferred_fonts: crate::engine::resource_pipeline::webfonts::DeferredFonts,
    /// True when the last hover chain contained a fingerprint-sensitive node.
    pub(super) hover_chain_sensitive: bool,
    /// The href of the link currently under the pointer, if any.
    pub(super) hover_link_url: Option<String>,
    /// The referrer policy that link asks for (see [`crate::html::link_referrer_policy`]);
    /// `None` leaves the document's.
    pub(super) hover_link_policy: Option<gosub_sonar::ReferrerPolicy>,
    /// Cursor shape for what is under the pointer, derived from the hovered node's ancestry.
    pub(super) hover_cursor: CursorShape,
    /// The last point hit-tested: the point, the scroll it was tested against, and the scene
    /// it was tested in. Asking again with all of those the same can only produce the answer
    /// already held.
    ///
    /// The scene is part of it because the geometry is what a hit test reads. A re-layout
    /// under a pointer that has not moved answers the same question differently, and without
    /// the epoch the cached answer -- hover styling, cursor shape, link URL -- would stand
    /// until the reader moved the mouse.
    pub(super) hover_probe: Option<(f64, f64, f64, f64, u64)>,
    /// Gestures in progress and what the last one asked of the embedder; see [`PageInput`].
    pub(super) input: PageInput,
    /// The document's autofocus candidates and whether they were processed; see
    /// [`Autofocus`](crate::engine::focus::Autofocus).
    pub(super) autofocus: crate::engine::focus::Autofocus,
    /// Font system for caret placement when the rasterizer doesn't share one (tests, null
    /// backend): the same default the layouter falls back to, so measurements agree.
    pub(super) fallback_font_system: FallbackFontSystem,

    /// The active backend's per-tile rasterizer and how to drive it, shared with the tab.
    pub(super) rasterizer: Option<Arc<dyn Rasterable + Send + Sync>>,
    pub(super) raster_strategy: RasterStrategy,
    /// Set while this half renders an internal page whose one-shot renderer failed: that
    /// renderer has nothing to repaint from, so a `:hover` change goes back to it as a full
    /// render (style damage), which is also what tries it again.
    pub(super) hover_rerenders: bool,

    /// Media store shared between the layout and rasterization stages, and with the tab: it
    /// outlives the document, so paint-only repaints still find previously loaded media.
    pub(super) media_store: std::sync::Arc<MediaStore>,

    /// Per-engine settings store (cloned from the zone/engine).
    pub(super) config_store: Config,

    /// LRU bookkeeping + eviction for the tile caches, bounded by the
    /// `renderer.tile.cache_budget_bytes` setting.
    pub(super) tile_budget: TileBudget,
    /// The tab's name on the telemetry firehose.
    telemetry_tab: String,
}

/// The font system caret placement falls back to, made at most once per tab.
pub(super) type FallbackFontSystem =
    Arc<std::sync::OnceLock<Arc<parking_lot::Mutex<dyn gosub_interface::font_system::FontSystem>>>>;

/// What a [`DocumentState`] starts from: the tab's resources and where the tab stands.
pub(super) struct DocumentSetup {
    pub config_store: Config,
    pub rasterizer: Option<Arc<dyn Rasterable + Send + Sync>>,
    pub raster_strategy: RasterStrategy,
    pub media_store: Arc<MediaStore>,
    pub device_viewport: Viewport,
    pub scroll: (f64, f64),
    pub scroll_scale: f64,
    pub cache_dpr: Option<u32>,
    pub scene_epoch: u64,
    pub timing_scope: Option<gosub_shared::timing::ScopeId>,
    /// The tab's name on the telemetry firehose.
    pub telemetry_tab: String,
    /// The last document's input state: double-click counting and the like go on.
    pub input: PageInput,
    pub fallback_font_system: FallbackFontSystem,
    /// A `:hover` change renders the page again instead of repainting it; see
    /// [`DocumentState::hover_rerenders`].
    pub hover_rerenders: bool,
}

impl<C: RenderConfiguration> DocumentState<C> {
    /// The state of `doc`, laid out for the tab as `setup` describes it. Nothing is rendered
    /// until the first frame asks.
    pub(super) fn new(doc: Arc<EngineDocument<C>>, setup: DocumentSetup) -> Self {
        let document_url = doc.url();
        let mut state = Self {
            document: Some(doc),
            document_url,
            render_list: RenderList::new(),
            damage: Damage::none(),
            viewport: setup.device_viewport,
            device_viewport: setup.device_viewport,
            viewport_meta: None,
            page_scale: PageScale::identity(setup.device_viewport.width, setup.device_viewport.height),
            scene_epoch: setup.scene_epoch,
            timing_scope: setup.timing_scope,
            scroll_x: setup.scroll.0,
            scroll_y: setup.scroll.1,
            scroll_dirty: false,
            raster_dirty: false,
            cache_dpr: setup.cache_dpr,
            content_generation: 0,
            scroll_scale: setup.scroll_scale,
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
            input: setup.input,
            autofocus: Default::default(),
            fallback_font_system: setup.fallback_font_system,
            hover_rerenders: setup.hover_rerenders,
            rasterizer: setup.rasterizer,
            raster_strategy: setup.raster_strategy,
            media_store: setup.media_store,
            config_store: setup.config_store,
            tile_budget: TileBudget::new(),
            telemetry_tab: setup.telemetry_tab,
        };
        state.damage.rebuild();
        // The document may ask for another layout width. Its first layout is still ahead, and
        // everything that depends on the size is rebuilt for it anyway, so the size is set here
        // rather than through `set_viewport`. Without mobile viewport handling the tag is never
        // read, and the document is not walked for it.
        state.viewport_meta = state
            .document
            .as_deref()
            .filter(|_| state.mobile_viewport())
            .and_then(crate::html::viewport_meta_content::<C>)
            .map(|content| ViewportMeta::parse(&content));
        state.page_scale = state.resolve_page_scale();
        state.viewport.width = state.page_scale.layout_width;
        state.viewport.height = state.page_scale.layout_height;
        state
    }

    /// The document.
    pub(super) fn document(&self) -> Option<&Arc<EngineDocument<C>>> {
        self.document.as_ref()
    }

    /// Install the rasterizer the tab got after this document.
    pub(super) fn set_rasterizer(&mut self, rasterizer: Arc<dyn Rasterable + Send + Sync>, strategy: RasterStrategy) {
        self.rasterizer = Some(rasterizer);
        self.raster_strategy = strategy;
    }

    /// Say on the firehose why a full render is about to happen.
    fn note_invalidate(&self, reason: &str) {
        if !crate::telemetry::enabled() {
            return;
        }
        crate::telemetry::emit(
            "tab.invalidate",
            serde_json::json!({ "tab": self.telemetry_tab, "reason": reason }),
        );
    }

    /// Hand over the web fonts the document's load kept back (see
    /// [`DeferredFonts`](crate::engine::resource_pipeline::webfonts::DeferredFonts)), still
    /// being fetched. The first frame registers the ones that apply then, under the viewport the
    /// page is really laid out at, and [`Self::poll_deferred_fonts`] the ones that land after.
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
        gosub_css3::media_query::set_media_environment(self.media_environment());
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

    /// The document's HTML parse errors and dropped CSS.
    pub fn page_diagnostics(&self) -> Option<crate::engine::diagnostics::PageDiagnostics> {
        self.document
            .as_ref()
            .map(|doc| crate::engine::diagnostics::gather::<C>(doc))
    }

    /// Drop cached raster output when the device-pixel ratio has moved since it was produced.
    ///
    /// Tile pixel data is sized in *physical* pixels, so a DPR change makes every cached tile
    /// the wrong size for the frame about to be composited. Unlike a viewport change there is
    /// no command to hang this off: the host writes `DEVICE_PIXEL_RATIO` directly (page zoom
    /// does exactly that), so the engine only learns about it when a backend reports the new
    /// value. Without this the cached tiles are handed out stamped with the *new* DPR while
    /// still holding pixels rasterized at the old one, and the host scales them by a
    /// correction they do not match - leaving part of the viewport unpainted.
    ///
    /// Must run before the scroll fast path, which returns cached tiles without consulting the
    /// viewport at all.
    pub fn invalidate_raster_if_dpr_changed(&mut self, dpr: u32) {
        if self.cache_dpr == Some(dpr) {
            return;
        }
        let first_render = self.cache_dpr.is_none();
        self.cache_dpr = Some(dpr);
        if first_render {
            // Nothing cached yet; recording the value is enough.
            return;
        }
        self.pipeline_cache = None;
        self.scene_cache = None;
        self.content_generation = self.content_generation.wrapping_add(1);
        self.tile_budget.reset();
        self.invalidate_render();
        self.raster_dirty = false;
    }

    /// Update the layout viewport's SIZE. Only triggers a full re-layout when width or height
    /// changes. Scroll offset is managed separately via `set_scroll`.
    fn set_layout_viewport(&mut self, vp: Viewport) {
        if self.viewport.width == vp.width && self.viewport.height == vp.height {
            return;
        }
        self.viewport.width = vp.width;
        self.viewport.height = vp.height;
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
    }

    /// The layout viewport for the current screen and document: the screen's size, or with
    /// mobile viewport handling what the document's viewport `<meta>` asks for.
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
        let dpr = f64::from(self.cache_dpr.unwrap_or(1).max(1)).max(self.scroll_scale);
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
    /// device pixel ratio: a zoomed-in page shows a scroll the DPR would round away.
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
    /// against for this document; see [`media_environment`].
    pub(crate) fn media_environment(&self) -> MediaEnvironment {
        // the document's own flag, not the tab's setting now: it is what the parser went by
        let scripting = self.document.as_ref().is_some_and(|doc| doc.scripting_enabled());
        media_environment(&self.config_store, &self.viewport, &self.device_viewport, scripting)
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

    /// Drop what this half rendered: a renderer process renders the page again, and input
    /// must not hit-test a layout that is no longer shown.
    #[cfg(all(feature = "process-isolation", target_os = "linux"))]
    pub(super) fn drop_render(&mut self) {
        self.pipeline_cache = None;
        self.scene_cache = None;
        self.zoom_tiles = None;
        self.render_list = RenderList::new();
        self.hover_rerenders = false;
    }

    /// The damage a viewport resize causes.
    ///
    /// Boxes always move, so layout is the floor. Styles only go stale when the resize changes
    /// what the cascade would produce - a `@media` condition flipping, or viewport-relative
    /// units resolving differently - which [`Self::style_environment_fingerprint`] detects.
    pub(super) fn viewport_change_level(&self) -> DamageLevel {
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
        gosub_css3::media_query::set_media_environment(self.media_environment());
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
    /// restyle the whole document even when nothing about the cascade had changed. It goes with
    /// the document: a new one gets a new `DocumentState`.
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
        gosub_css3::media_query::set_media_environment(media_env);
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
    pub(super) fn rebuild_full_pipeline(&mut self) {
        self.content_generation = self.content_generation.wrapping_add(1);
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
            tile_list,
            page_height,
            tile_pixel_cache,
            tiles,
            ..
        } = old_cache;

        // Every pass here tiles the page; without a grid there is nothing to extend.
        let Some(tile_list) = tile_list else {
            self.rebuild_full_pipeline();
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
        let budget = self.config_store.get_uint("renderer.tile.cache_budget_bytes");
        let report = self
            .tile_budget
            .enforce(&mut cache.tiles, &mut cache.tile_pixel_cache, view, budget);
        if report.evicted_tiles > 0 {
            // The compositor tile list must not keep evicted pixels alive; rebuild it.
            cache.cached_tiles = Arc::new(cpu_cached_tiles(&cache.tiles));
        }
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
        let Some(layer_list) = old_cache.layer_list.clone() else {
            self.pipeline_cache = Some(old_cache);
            self.damage = Damage::none();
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
            f64::from(self.cache_dpr.unwrap_or(1).max(1)),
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
                &mut rl,
            );
            self.tile_budget.touch_composited(
                &cache.tiles,
                self.scroll_x,
                self.scroll_y,
                self.viewport.width as f64,
                self.viewport.height as f64,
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
                self.scene_cache = Some(pipeline_build_scene(
                    layer_list,
                    page_height,
                    &self.viewport,
                    self.rasterizer.as_deref(),
                    self.media_store.clone(),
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
    pub(super) fn active_layer_list(&self) -> Option<&Arc<LayerList>> {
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
        let layer_list = self.active_layer_list()?;
        let doc = self.document.as_ref()?;
        find_fragment_target(&crate::html::collect_fragment_targets(layer_list, doc), &decoded)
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
    pub fn take_scroll_handle(&mut self, dpr: u32) -> Option<ExternalHandle> {
        // With `raster_dirty` the cached tile list is missing tiles this frame needs, and any
        // content damage means the tiles themselves are wrong.
        if !self.scroll_dirty || !self.damage.is_none() || self.raster_dirty {
            return None;
        }
        let cache = self.pipeline_cache.as_ref()?;
        let handle = ExternalHandle::TileCache {
            viewport_width: self.viewport.width,
            viewport_height: self.viewport.height,
            dpr,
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
        );
        self.scroll_dirty = false;
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
        Some(handle)
    }

    /// Returns a `TileCache` handle from the current pipeline cache regardless of dirty flags.
    pub fn tile_cache_handle(&self, dpr: u32) -> Option<ExternalHandle> {
        tile_cache_handle(
            self.pipeline_cache.as_ref()?,
            &self.tile_budget,
            &self.viewport,
            (self.scroll_x, self.scroll_y),
            dpr,
        )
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
        let dpr = f64::from(self.cache_dpr.unwrap_or(1).max(1));
        let zoom = self
            .zoom_tiles
            .as_ref()
            .filter(|z| z.generation() == self.content_generation)
            .zip(cache.tile_list.as_ref());
        let Some((zoom, tile_list)) = zoom else {
            return collect_placed_gpu_tiles(&cache.tiles, dpr);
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
                placed.extend(collect_placed_gpu_tiles(tiles.iter().copied(), dpr));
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
        let base = f64::from(self.cache_dpr.unwrap_or(1).max(1));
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

    pub(super) fn hit_test_unchecked(&self, vp_x: f64, vp_y: f64, base: Option<&Url>) -> HitTestResponse {
        let mut out = HitTestResponse::default();
        let (Some(layer_list), Some(doc)) = (self.active_layer_list(), self.document.as_ref()) else {
            return out;
        };
        let Some(lei) = layer_list.find_element_at(vp_x, vp_y, self.scroll_x, self.scroll_y) else {
            return out;
        };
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
    pub(super) fn font_system(&self) -> Arc<parking_lot::Mutex<dyn gosub_interface::font_system::FontSystem>> {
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
    pub(super) fn with_input<R>(&mut self, f: impl FnOnce(&mut PageInput, &mut Self) -> R) -> R {
        let mut input = std::mem::take(&mut self.input);
        let out = f(&mut input, self);
        self.input = input;
        out
    }

    /// The user acted on the page: apply `event` through the input layer and return what it
    /// asks of the tab, as a renderer process answers for the page it retains (see
    /// [`input::dispatch_event`]).
    pub fn input(
        &mut self,
        event: crate::fork_server::protocol::InputEvent,
    ) -> Vec<crate::fork_server::protocol::Effect> {
        input::dispatch_event(self, event)
    }

    /// Whether the focused element is text-editable (input/textarea/contenteditable).
    pub fn focused_editable(&self) -> bool {
        PageInput::focused_editable(self)
    }

    /// The focused element's link target (`<a href>`) and the referrer policy it asks for,
    /// for Enter-to-activate.
    #[cfg(test)]
    pub fn focused_link(&self) -> Option<(String, Option<gosub_sonar::ReferrerPolicy>)> {
        PageInput::focused_link(self)
    }

    pub fn focused_node(&self) -> Option<NodeId> {
        self.interaction_snapshot().focused_node()
    }

    /// Flush the document's autofocus candidates once it has laid out (HTML, "update the
    /// rendering"), focusing the first that can be. Whether focus moved.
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
    #[cfg(test)]
    pub fn focus_at(&mut self, vp_x: f64, vp_y: f64) -> bool {
        self.with_input(|input, host| input.focus_at(host, vp_x, vp_y))
    }

    /// Click activation of what's under the point: picks a dropdown row, opens/closes a
    /// `<select>`, toggles a checkbox / selects a radio. Any click closes an open dropdown.
    #[cfg(test)]
    pub fn activate_at(&mut self, vp_x: f64, vp_y: f64) -> bool {
        self.with_input(|input, host| input.activate_at(host, vp_x, vp_y))
    }

    /// The picker input activated since the last call, for the tab worker to pass on.
    #[cfg(test)]
    pub fn take_picker_request(&mut self) -> Option<PickerRequest> {
        self.input.take_picker_request()
    }

    /// The embedder's picker moved to `value`: store it on the input that asked, sanitised for
    /// its kind. False when nothing changed, or no picker is open.
    #[cfg(test)]
    pub fn set_picker_value(&mut self, value: &str) -> bool {
        self.with_input(|input, host| input.set_picker_value(host, value))
    }

    /// The embedder closed its picker; further answers are ignored until the next request.
    #[cfg(test)]
    pub fn end_picker(&mut self) {
        self.input.end_picker();
    }

    /// Pointer moved with the button held: follow a slider drag (paint-only) or a textarea
    /// resize (re-layout).
    #[cfg(test)]
    pub fn drag_move(&mut self, vp_x: f64, vp_y: f64) -> bool {
        self.with_input(|input, host| input.drag_move(host, vp_x, vp_y))
    }

    pub fn end_drag(&mut self) {
        self.input.end_drag();
    }

    pub fn is_resizing(&self) -> bool {
        self.input.is_resizing()
    }

    /// The submission the last click/Enter asked for, if any (consumed).
    #[cfg(test)]
    pub fn take_submission(&mut self) -> Option<Submission> {
        self.input.take_submission()
    }

    /// The submit constraint validation stopped since the last call, if any (consumed).
    #[cfg(test)]
    pub fn take_invalid_report(&mut self) -> Option<crate::engine::input::InvalidReport> {
        self.input.take_invalid_report()
    }

    /// Key press for the focused control: text editing, or Space toggling a checkbox/radio.
    /// Returns whether the key was consumed. Ctrl/Meta chords are left alone.
    #[cfg(test)]
    pub fn edit_key(&mut self, key: &str, ctrl_or_meta: bool, alt: bool, shift: bool) -> bool {
        self.with_input(|input, host| input.edit_key(host, key, ctrl_or_meta, alt, shift))
    }

    /// Committed text (IME / `TextInput`) into the focused text control.
    #[cfg(test)]
    pub fn insert_text(&mut self, text: &str) -> bool {
        self.with_input(|input, host| input.insert_text(host, text))
    }

    /// Tab / Shift+Tab: next/previous element in tab order, wrapping.
    #[cfg(test)]
    pub fn focus_step(&mut self, backwards: bool) -> bool {
        self.with_input(|input, host| input.focus_step(host, backwards))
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
    #[cfg(test)]
    pub fn take_clipboard_write(&mut self) -> Option<String> {
        self.input.take_clipboard_write()
    }

    /// Whether the page asked for a paste (Ctrl+V) since the last call; answer with the
    /// clipboard text as `TextInput`.
    #[cfg(test)]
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
            // pipeline repaint just those tiles. A one-shot remote renderer has nothing to
            // repaint from, so hover there renders again; the renderer skips tiles with
            // unchanged content, so this stays cheap.
            if self.hover_rerenders {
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

impl<C: RenderConfiguration> HasConfig for DocumentState<C> {
    fn config(&self) -> &Config {
        &self.config_store
    }
}

impl<C: RenderConfiguration> InputHost for DocumentState<C> {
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
        DocumentState::font_system(self)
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

impl<C: RenderConfiguration> input::EventHost for DocumentState<C> {
    fn page_input(&mut self) -> &mut PageInput {
        &mut self.input
    }

    /// The link the last hover found: the pointer was moved to where it is pressed.
    fn press_link(
        &self,
        _vp_x: f64,
        _vp_y: f64,
    ) -> Option<(String, Option<crate::fork_server::protocol::WireReferrerPolicy>)> {
        let url = self.hover_link_url.clone()?;
        Some((url, self.hover_link_policy.map(Into::into)))
    }

    /// As written: the tab resolves it against the document it navigates from.
    fn link_target(&self, href: &str) -> Option<String> {
        Some(href.to_owned())
    }

    fn control_bounds(&self, node: NodeId) -> Option<crate::fork_server::protocol::WireRect> {
        let layer_list = self.active_layer_list()?;
        let lei = input::layout_element_of(Some(layer_list), node)?;
        let bb = layer_list.layout_tree.get_node_by_id(lei)?.box_model.border_box;
        let bb = layer_list.to_page(lei, bb);
        Some(crate::fork_server::protocol::WireRect {
            x: bb.x - self.scroll_x,
            y: bb.y - self.scroll_y,
            width: bb.width,
            height: bb.height,
        })
    }
}

impl<C: RenderConfiguration> RenderContext for DocumentState<C> {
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
}
