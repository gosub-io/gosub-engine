//! The renderer role: the render pipeline, run inside a forked, confined
//! child.
//!
//! [`RetainedPage`] is a parsed, styled, laid-out page kept between renders:
//! a one-shot renderer builds one and renders the whole page, a resident
//! renderer keeps it and renders only the raster window around the viewport,
//! rasterizing more as the viewport moves, repainting the few tiles a hover
//! touches, and letting go of tiles that drift too far.

use crate::engine::events::{CursorShape, Modifiers, MouseButton};
use crate::engine::input::{InputHost, KeyOutcome, PageInput};
use crate::fork_server::protocol::{
    Effect, HitCursor, HitRegion, InputEvent, MediaPrefs, PageSummary, WireRect, MAX_HIT_REGIONS,
};
use crate::html::{EngineDocument, RenderConfiguration};
use crate::net::resource_loader::ResourceLoader;
use crate::net::types::ResourceKind;
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::parser::{Html5Parser, Html5ParserOptions};
use gosub_interface::css3::CssSystem as _;
use gosub_interface::document::Document as _;
use gosub_interface::font_system::FontSystem;
use gosub_interface::interaction::{InteractionSnapshot, InteractionState};
use gosub_interface::node::QuirksMode;
use gosub_render_pipeline::common::document::pipeline_doc::{GosubDocumentAdapter, PipelineDocument};
use gosub_render_pipeline::common::geo::{Dimension, Rect};
use gosub_render_pipeline::layering::layer::{LayerId, LayerList};
use gosub_render_pipeline::layouter::taffy::TaffyLayouter;
use gosub_render_pipeline::layouter::LayoutElementId;
use gosub_render_pipeline::rasterizer::{BakedTile, Rasterable};
use gosub_render_pipeline::render::backend::TileAnchor;
use gosub_render_pipeline::tile_budget::{
    defer_tiles_outside_band, defer_tiles_outside_window, raster_columns, raster_window, window_band, TilePosKey,
};
use gosub_render_pipeline::tiler::{TileBand, TileList, TileState};
use gosub_shared::byte_stream::{ByteStream, Encoding};
use gosub_shared::node::NodeId;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use url::Url;

/// Tile edge in CSS pixels, matching the engine's default.
const TILE_SIZE: f64 = 256.0;

/// How far (in viewport heights) from the raster window a shipped tile may
/// drift before a retained page lets go of it. Wider than the window's own
/// margin so ordinary back-and-forth scrolling reuses tiles rather than
/// re-shipping them.
pub const EVICT_MARGIN_VIEWPORTS: f64 = 3.0;

/// Parse, style, lay out, layer, tile, paint - and, when the configuration
/// provides a forked rasterizer, rasterize - the whole of `html`, measuring
/// and shaping through `fonts`. Pure compute plus allocation: safe under the
/// strictest renderer filter. Returns the summary and the baked tiles (empty
/// without a rasterizer); sealing them into memfds is the caller's business,
/// since that is transport, not rendering.
pub fn render_page<C: RenderConfiguration>(
    page: PageRequest<'_>,
    fonts: Arc<Mutex<dyn FontSystem>>,
    media_store: Arc<gosub_render_pipeline::common::media::MediaStore>,
    loader: Arc<dyn ResourceLoader>,
) -> (PageSummary, Vec<RenderedTile>, Vec<HitRegion>) {
    let known_tiles = page.known_tiles;
    let mut retained = RetainedPage::<C>::build(page, fonts, media_store, loader);
    let pass = retained.render(None, known_tiles);
    (pass.summary, pass.tiles, retained.hit_regions)
}

/// A tile's content hash at the scale it is drawn at. The content hash covers position, layer
/// and paint commands, not the scale, and the same commands drawn at another scale are other
/// pixels: a tile the broker kept from before a zoom is never taken for one drawn after it.
fn scaled_tile_hash(content: u64, scale: f64) -> u64 {
    let mut h = content;
    for b in scale.to_bits().to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(1099511628211);
    }
    h
}

/// Install what the broker's render state would have supplied in-process:
/// the tab's media preferences, which `@media` queries, `light-dark()` and the
/// engine-drawn controls read. The page sees the ratio `media` carries as its
/// device pixel ratio, else `dpr`, the scale its tiles are drawn at. On the
/// thread that renders, before each page is laid out; `set_layout_viewport`
/// keeps the rest of the environment.
pub fn apply_media_prefs(dpr: f64, media: crate::fork_server::protocol::MediaPrefs) {
    let mut env = gosub_css3::media_query::media_environment();
    env.device_pixel_ratio = dpr as f32;
    media.apply_to(&mut env);
    gosub_render_pipeline::common::theme::set_dark(env.color_scheme == gosub_css3::media_query::ColorScheme::Dark);
    gosub_css3::media_query::set_media_environment(env);
}

/// What to render: the page, the viewport it is laid out against, and the
/// tiles the broker already holds.
pub struct PageRequest<'a> {
    pub html: &'a str,
    /// Base URL for the page's relative subresource URLs.
    pub page_url: &'a str,
    pub viewport_width: f64,
    pub viewport_height: f64,
    /// Content hashes the broker kept from a previous render; a tile whose
    /// hash is here is neither rasterized nor shipped.
    pub known_tiles: &'a HashSet<u64>,
    /// The DOM node under the pointer, for `:hover` styling.
    pub hovered_node: Option<u64>,
    /// Device px per CSS px the tiles are drawn at and the media preferences
    /// the page is laid out under, applied when it is built; a retained page
    /// keeps them for every later pass.
    pub dpr: f64,
    pub media: MediaPrefs,
}

/// One tile as the renderer decided to handle it, in composite order.
pub enum RenderedTile {
    /// Rasterized here; its pixels must be shipped.
    Fresh { tile: BakedTile, hash: u64 },
    /// The broker already holds this tile's pixels: nothing was rasterized
    /// and nothing travels but the identity. The broker fills the physical
    /// dimensions from what it kept - the renderer never produced them.
    Unchanged {
        page_x: f64,
        page_y: f64,
        layer_id: u64,
        hash: u64,
    },
}

/// What one render pass produced.
pub struct RenderPass {
    pub summary: PageSummary,
    pub tiles: Vec<RenderedTile>,
    /// Content hashes of tiles the broker held that this page no longer
    /// accounts for.
    pub evicted: Vec<u64>,
}

/// A tile the broker holds from this page.
struct Shipped {
    hash: u64,
    rect: Rect,
    /// Viewport-pinned tiles are never far from the viewport.
    scrolls: bool,
}

/// A page after stages 1-3: everything up to the layer list, retained so
/// later passes can tile, paint and rasterize any window of it without
/// parsing again - and, since the document stays with it, take the user's
/// input where the DOM is (see [`Self::input`]).
pub struct RetainedPage<C: RenderConfiguration> {
    title: Option<String>,
    favicon: Option<String>,
    /// The parsed document, typed: the input layer and the hit-region walk
    /// need the concrete type, not the pipeline's view of it.
    doc: Arc<EngineDocument<C>>,
    /// The pipeline's view of the document, with the per-node style cache a
    /// re-layout keeps.
    adapter: Arc<GosubDocumentAdapter<C>>,
    base_url: Option<Url>,
    layer_list: Arc<LayerList>,
    layer_ids: Vec<LayerId>,
    /// The layouter that built the tree `layer_list` holds, kept so a resize
    /// that changes no style can run taffy over that tree again instead of
    /// rebuilding it (see [`Self::lay_out_again`]).
    layouter: TaffyLayouter,
    /// The style environment the page was last laid out under (which
    /// `@media` conditions held, the viewport if a sheet reads it): equal
    /// after a resize means every computed style still stands.
    style_fingerprint: Option<u64>,
    /// Web fonts the page declares under media conditions that did not hold when it was built,
    /// not yet fetched; a re-layout under a changed environment fetches and registers the ones
    /// that hold then.
    deferred_fonts: crate::engine::resource_pipeline::webfonts::DeferredFonts,
    /// What the page's subresources come through, kept for those fonts.
    loader: Arc<dyn ResourceLoader>,
    fonts: Arc<Mutex<dyn FontSystem>>,
    media_store: Arc<gosub_render_pipeline::common::media::MediaStore>,
    rasterizer: Option<Box<dyn Rasterable + Send + Sync>>,
    viewport_width: f64,
    viewport_height: f64,
    page_width: f64,
    page_height: f64,
    /// Device px per CSS px the tiles are drawn at and the media preferences
    /// the page was laid out under. Another tab's page in this renderer may
    /// have installed its own since; every pass puts these back first (see
    /// `enter`).
    dpr: f64,
    media: MediaPrefs,
    /// The page's hit-test geometry, fixed at layout time.
    pub hit_regions: Vec<HitRegion>,
    /// Where the page's `#fragment` targets are, fixed at layout time.
    fragment_targets: Vec<crate::fork_server::protocol::FragmentTarget>,
    /// What the broker holds of this page, by tile position: the tiles a
    /// pass need not produce, and the pool eviction draws from.
    shipped: HashMap<TilePosKey, Shipped>,
    /// Where the viewport was last: a hover repaint stays within that window.
    scroll_x: f64,
    scroll_y: f64,
    /// What the user did to the page. The node under the pointer is the one the broker last
    /// told us; the rest is the input layer's.
    interaction: InteractionState,
    /// Gestures in progress and what the last one asked of the embedder.
    input: PageInput,
    /// The page's autofocus candidates and whether they were processed.
    autofocus: crate::engine::focus::Autofocus,
    /// What the input layer changed since the last pass.
    dirty: Dirty,
    /// Stage costs of `build`, reported with the first pass only.
    build_timings: Vec<(String, u64)>,
    /// What the parse and the first cascade could not use, for the first pass to carry.
    diagnostics: Option<crate::engine::diagnostics::PageDiagnostics>,
}

/// How much of the page around the viewport a pass rasterizes.
#[derive(Clone, Copy)]
enum RasterBand {
    /// The viewport and one viewport above and below: what a scroll can
    /// reach before the next pass lands.
    Window,
    /// The viewport alone. A resize is one of many during a drag, each
    /// replacing every tile; the margin follows once the drag pauses.
    Viewport,
}

/// How far a re-layout has to go.
#[derive(Clone, Copy)]
enum Relayout {
    /// Styles again, the tree again, then layout: the DOM changed (a toggle,
    /// typed text), and what rules reach where is the cascade's to decide.
    Full,
    /// Only the boxes moved: run taffy over the kept tree when the style
    /// environment is unchanged - no `@media` condition flipped and no sheet
    /// reads the viewport - and lay out in full otherwise.
    GeometryIfUnchanged,
}

/// What an input pass has to redo: nothing, the tiles under some elements
/// (their margin boxes, unioned), or the layout.
enum Dirty {
    None,
    Paint(Rect),
    Relayout,
}

/// What one input pass produced: the tiles it changed, what it asked of the
/// broker, and whether the page was laid out again (its hit regions are new
/// then).
pub struct InputPass {
    pub pass: RenderPass,
    pub effects: Vec<Effect>,
    pub relayouted: bool,
}

/// Stages 1-3 from a styled document: render tree, layout, layering.
/// Returns the layer list and its ids, the page size, and the two stage
/// costs in microseconds.
fn lay_out<C: RenderConfiguration>(
    adapter: &Arc<GosubDocumentAdapter<C>>,
    fonts: &Arc<Mutex<dyn FontSystem>>,
    media_store: &Arc<gosub_render_pipeline::common::media::MediaStore>,
    viewport_width: f64,
    viewport_height: f64,
) -> (Arc<LayerList>, Vec<LayerId>, f64, f64, u64, u64, TaffyLayouter) {
    use gosub_render_pipeline::layouter::CanLayout;
    use gosub_render_pipeline::rendertree_builder::RenderTree;

    let started = std::time::Instant::now();
    let mut render_tree = RenderTree::new(Arc::clone(adapter) as Arc<dyn PipelineDocument>);
    if let Err(e) = render_tree.parse() {
        // Same degradation as the engine: the layouter tolerates a rootless
        // tree and the page renders empty.
        log::error!("failed to build render tree in the forked renderer: {e}");
    }
    let render_tree_us = started.elapsed().as_micros() as u64;

    // Layout, measured through the inherited font system. The media store
    // must be passed at construction: `with_font_system` builds a private
    // default store first, which is exactly the filesystem-touching
    // construction this process can no longer do.
    let mut layouter = TaffyLayouter::with_font_system_and_media_store(Arc::clone(fonts), Arc::clone(media_store));
    let vp_dim =
        (viewport_width > 0.0 && viewport_height > 0.0).then(|| Dimension::new(viewport_width, viewport_height));
    let layout_tree = layouter.layout(render_tree, vp_dim, 1.0);
    let page_width = layout_tree.root_dimension.width;
    let page_height = layout_tree.root_dimension.height;
    let layout_us = started.elapsed().as_micros() as u64 - render_tree_us;

    let layer_list = Arc::new(LayerList::new(Arc::new(layout_tree)));
    let layer_ids = layer_list.layer_ids.read().clone();
    (
        layer_list,
        layer_ids,
        page_width,
        page_height,
        render_tree_us,
        layout_us,
        layouter,
    )
}

/// Union of two rectangles.
fn union(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = (a.x + a.width).max(b.x + b.width);
    let y1 = (a.y + a.height).max(b.y + b.height);
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

impl<C: RenderConfiguration> RetainedPage<C> {
    /// Stages 1-3 over `page`: parse (subresources through `loader`), apply
    /// hover, register web fonts, build the render tree, lay out, layer.
    pub fn build(
        page: PageRequest<'_>,
        fonts: Arc<Mutex<dyn FontSystem>>,
        media_store: Arc<gosub_render_pipeline::common::media::MediaStore>,
        loader: Arc<dyn ResourceLoader>,
    ) -> Self {
        Self::build_with(page, fonts, media_store, loader, Html5ParserOptions::default())
    }

    /// [`Self::build`] with the parser set up by the caller: whether the document's
    /// scripts run, and through what.
    pub fn build_with(
        page: PageRequest<'_>,
        fonts: Arc<Mutex<dyn FontSystem>>,
        media_store: Arc<gosub_render_pipeline::common::media::MediaStore>,
        loader: Arc<dyn ResourceLoader>,
        parser: Html5ParserOptions,
    ) -> Self {
        let PageRequest {
            html,
            page_url,
            viewport_width,
            viewport_height,
            hovered_node,
            dpr,
            media,
            ..
        } = page;

        // Viewport-relative CSS units resolve against the real viewport, and
        // `@media` against the tab's media; must precede parse(), which
        // computes styles for display:none filtering.
        apply_media_prefs(dpr, media);
        gosub_css3::stylesheet::set_layout_viewport(viewport_width as f32, viewport_height as f32);
        gosub_css3::stylesheet::set_scripting(parser.scripting_enabled);

        // Parse with the page's base URL (relative subresource URLs resolve
        // against it). The parser records `<link rel="stylesheet">` and moves on;
        // the sheets are fetched through the broker once it is done and slotted
        // in where the parser found them - the engine's own arrangement, with the
        // renderer's loader in the fetcher's seat.
        let started = std::time::Instant::now();
        let base_url = Url::parse(page_url).ok();
        let mut stream = ByteStream::from_str(html, Encoding::UTF8);
        let mut doc = DocumentBuilderImpl::new_document::<C>(base_url.clone());
        match Html5Parser::<C>::parse_document(&mut stream, &mut doc, Some(parser)) {
            Ok(errors) => doc.set_parse_errors(errors),
            Err(e) => log::warn!("HTML parse of {page_url} stopped early: {e}"),
        }
        doc.add_stylesheet(C::CssSystem::load_default_useragent_stylesheet());
        if doc.quirks_mode() == QuirksMode::Quirks {
            if let Some(quirks) = C::CssSystem::load_quirks_useragent_stylesheet() {
                doc.add_stylesheet(quirks);
            }
        }
        crate::engine::resource_pipeline::html::resolve_pending_stylesheets_blocking::<C>(&mut doc, &|url| {
            loader.fetch(url, ResourceKind::Stylesheet)
        });

        // Hover state, as the broker hit-tested it. Applied before the render
        // tree is built, which is when styles (including `:hover`) are computed.
        let interaction = InteractionState {
            hover_leaf: hovered_node.map(NodeId::from),
            ..Default::default()
        };

        // `@font-face` web fonts: the same walk the tab worker runs, fetching
        // through this renderer's loader and registering into the inherited font
        // system - so text set in a web font lays out here exactly as in-process.
        let mut deferred_fonts = Default::default();
        if let Some(base) = &base_url {
            deferred_fonts = crate::engine::resource_pipeline::webfonts::load_web_fonts_blocking::<C>(
                &doc,
                base,
                &|url| loader.fetch(url, ResourceKind::Font),
                &mut |bytes, family| fonts.lock().register_font(bytes, Some(family)),
            );
        }
        let parse_us = started.elapsed().as_micros() as u64;
        let title = crate::html::document_title::<C>(&doc);
        let favicon = base_url
            .as_ref()
            .and_then(|base| crate::html::favicon_url::<C>(&doc, base))
            .map(|url| url.to_string());

        // Stages 1-3, from the document kept beside the pipeline's view of it.
        let doc = Arc::new(doc);
        let adapter = Arc::new(GosubDocumentAdapter::<C>::new(Arc::clone(&doc)));
        adapter.set_interaction(InteractionSnapshot::new::<C>(&interaction, &doc));
        let (layer_list, layer_ids, page_width, page_height, render_tree_us, layout_us, layouter) =
            lay_out::<C>(&adapter, &fonts, &media_store, viewport_width, viewport_height);
        let style_fingerprint = C::CssSystem::style_environment_fingerprint(doc.stylesheets());
        let hit_regions = collect_hit_regions::<C>(&layer_list, &doc, base_url.as_ref());
        let mut fragment_targets = crate::html::collect_fragment_targets(&layer_list, &doc);
        // The broker bounds what it keeps too; this bounds what crosses.
        fragment_targets.truncate(crate::fork_server::protocol::MAX_FRAGMENT_TARGETS);
        let diagnostics = Some(crate::engine::diagnostics::gather::<C>(&doc));
        let build_timings = vec![
            ("build.parse".to_string(), parse_us),
            ("build.render_tree".to_string(), render_tree_us),
            ("build.layout".to_string(), layout_us),
        ];

        Self {
            title,
            favicon,
            doc,
            adapter,
            base_url,
            layer_list,
            layer_ids,
            layouter,
            style_fingerprint,
            deferred_fonts,
            loader,
            rasterizer: C::forked_tile_rasterizer(Arc::clone(&fonts)),
            fonts,
            media_store,
            viewport_width,
            viewport_height,
            page_width,
            page_height,
            dpr,
            media,
            hit_regions,
            fragment_targets,
            shipped: HashMap::new(),
            scroll_x: 0.0,
            scroll_y: 0.0,
            interaction,
            input: PageInput::default(),
            autofocus: Default::default(),
            dirty: Dirty::None,
            build_timings,
            diagnostics,
        }
    }

    /// Flush the page's autofocus candidates (HTML, "update the rendering"), as the tab
    /// worker does for a page it lays out itself, and run the focusing steps for the one
    /// that takes focus: the effect telling the broker, when focus moved. Run before the
    /// page's full render, which then paints the focus as it is.
    pub fn flush_autofocus(&mut self) -> Option<Effect> {
        if !self.autofocus.pending() {
            return None;
        }
        self.enter();
        let rendered: HashSet<NodeId> = self
            .layer_list
            .layout_tree
            .arena
            .values()
            .map(|el| el.dom_node_id)
            .collect();
        let fragment = self.base_url.as_ref().and_then(Url::fragment);
        let focused = self.interaction_snapshot().focused_node();
        let target = self.autofocus.flush(&self.doc, focused, Some(&rendered), fragment)?;
        let visible = crate::engine::focus::click_shows_ring(&self.doc, target);
        if !self.with_input(|input, host| input.set_focus(host, Some(target), visible)) {
            return None;
        }
        // The full render that follows paints everything; nothing is left to repaint.
        if matches!(self.dirty, Dirty::Paint(_)) {
            self.dirty = Dirty::None;
        }
        Some(Effect::Focus {
            focused: true,
            editable: PageInput::focused_editable(self),
            bounds: self.control_bounds(target),
        })
    }

    /// Stages 4-6 over one window of the page: the raster window around
    /// `scroll` (x, y), or the whole page for `None`. Tiles the broker already
    /// holds - from an earlier pass of this page, or (by content hash) from
    /// `known_tiles` - are neither rasterized nor shipped. With a window,
    /// shipped tiles that now lie further than [`EVICT_MARGIN_VIEWPORTS`]
    /// from it are given up and reported as evicted.
    pub fn render(&mut self, scroll: Option<(f64, f64)>, known_tiles: &HashSet<u64>) -> RenderPass {
        self.enter();
        if let Some((x, y)) = scroll {
            (self.scroll_x, self.scroll_y) = (x, y);
        }
        self.pass(scroll, known_tiles, None, RasterBand::Window)
    }

    /// The pointer moved to `node` (a DOM node id, or nothing): restyle the
    /// old and new hover chains and repaint only the tiles those elements
    /// cover, within the current raster window. No re-layout - the same
    /// simplification as the in-process hover repaint. Tiles whose painted
    /// content comes out identical are not shipped again.
    pub fn hover(&mut self, node: Option<u64>) -> RenderPass {
        let new_leaf = node.map(NodeId::from);
        let old_leaf = self.interaction.hover_leaf;
        if new_leaf == old_leaf {
            return self.empty_pass();
        }
        self.interaction.hover_leaf = new_leaf;

        // Only the two ancestor chains can gain or lose `:hover`.
        let mut dirty_nodes: Vec<NodeId> = Vec::new();
        let mut seen = HashSet::new();
        for start in [old_leaf, new_leaf].into_iter().flatten() {
            let mut id = start;
            loop {
                if seen.insert(id) {
                    dirty_nodes.push(id);
                }
                match self.doc.parent(id) {
                    Some(parent) => id = parent,
                    None => break,
                }
            }
        }
        self.sync_interaction();
        self.enter();
        self.adapter.invalidate_style_for_nodes(&dirty_nodes);

        // Everything either element covers, as laid out.
        let mut repaint: Option<Rect> = None;
        for element in self.layer_list.layout_tree.arena.values() {
            let matches = [old_leaf, new_leaf]
                .into_iter()
                .flatten()
                .any(|leaf| element.dom_node_id == leaf);
            if !matches {
                continue;
            }
            let r = self.layer_list.to_page(element.id, element.box_model.margin_box);
            repaint = Some(match repaint {
                None => r,
                Some(u) => union(u, r),
            });
        }
        let Some(repaint) = repaint else {
            return self.empty_pass();
        };
        self.pass(
            Some((self.scroll_x, self.scroll_y)),
            &HashSet::new(),
            Some(repaint),
            RasterBand::Window,
        )
    }

    /// The user acted on this page: apply `event` to the document through the
    /// input layer, then produce what it changed. Focus rings, carets and
    /// toggled controls that keep their box are a repaint of the tiles under
    /// them; anything that may move a box lays the page out again, after
    /// which the page ships by content hash against `known_tiles` (the
    /// broker's), as a navigate does - the tile bookkeeping by position does
    /// not survive a layout. What the input asked of the broker travels as
    /// effects.
    pub fn input(&mut self, scroll: (f64, f64), known_tiles: &HashSet<u64>, event: InputEvent) -> InputPass {
        self.enter();
        (self.scroll_x, self.scroll_y) = scroll;
        self.dirty = Dirty::None;
        let focus_before = self.interaction_snapshot().focused_node();
        let capture_before = self.holds_pointer();
        let pointer = match &event {
            InputEvent::PointerDown { x, y, .. }
            | InputEvent::PointerUp { x, y, .. }
            | InputEvent::PointerMove { x, y }
            | InputEvent::Wheel { x, y, .. } => Some((*x, *y)),
            _ => None,
        };
        let mut effects = Vec::new();

        match event {
            InputEvent::PointerDown { x, y, button } => {
                if button == MouseButton::Left {
                    // Click-to-focus before any activation, as the tab worker orders it;
                    // a link under the pointer is the broker's to follow, not a control
                    // to activate.
                    self.with_input(|input, host| input.focus_at(host, x, y));
                    match self.link_under(x, y) {
                        Some((url, referrer_policy)) => effects.push(Effect::Navigate {
                            url,
                            post: false,
                            body: None,
                            referrer_policy,
                        }),
                        None => {
                            self.with_input(|input, host| input.activate_at(host, x, y));
                        }
                    }
                }
            }
            InputEvent::PointerUp { .. } => self.input.end_drag(),
            InputEvent::PointerMove { x, y } => {
                self.with_input(|input, host| {
                    PageInput::popup_hover_at(host, x, y);
                    input.drag_move(host, x, y)
                });
            }
            InputEvent::Wheel { x, y, delta_y } => {
                let _ = PageInput::popup_scroll(self, x, y, delta_y) || PageInput::area_scroll(self, x, y, delta_y);
            }
            InputEvent::KeyDown { key, modifiers } => {
                let modifiers = Modifiers::from_bits_truncate(modifiers);
                if let KeyOutcome::FollowLink { href, referrer_policy } =
                    self.with_input(|input, host| input.key_down(host, &key, modifiers))
                {
                    if let Some(url) = self.resolve(&href) {
                        effects.push(Effect::Navigate {
                            url,
                            post: false,
                            body: None,
                            referrer_policy: referrer_policy.map(Into::into),
                        });
                    }
                }
            }
            InputEvent::KeyUp { .. } => {}
            InputEvent::Text { text } => {
                self.with_input(|input, host| input.insert_text(host, &text));
            }
            InputEvent::PickerChanged { value } => {
                self.with_input(|input, host| input.set_picker_value(host, &value));
            }
            InputEvent::PickerClosed => self.input.end_picker(),
            InputEvent::Blur => {
                self.with_input(|input, host| input.blur(host));
            }
        }

        // What the input asked for, in the order the tab worker collects it.
        if let Some(submission) = self.input.take_submission() {
            effects.push(Effect::Navigate {
                url: submission.url.to_string(),
                post: submission.post,
                body: submission.body,
                referrer_policy: submission.referrer_policy.map(Into::into),
            });
        }
        if let Some(request) = self.input.take_picker_request() {
            effects.push(Effect::Picker {
                kind: request.kind,
                bounds: wire_rect(request.anchor),
                value: request.value,
                min: request.min,
                max: request.max,
                step: request.step,
            });
        }
        if let Some(text) = self.input.take_clipboard_write() {
            effects.push(Effect::ClipboardWrite { text });
        }
        if self.input.take_paste_request() {
            effects.push(Effect::PasteRequested);
        }
        let focus_after = self.interaction_snapshot().focused_node();
        if focus_after != focus_before {
            effects.push(Effect::Focus {
                focused: focus_after.is_some(),
                editable: PageInput::focused_editable(self),
                bounds: focus_after.and_then(|node| self.control_bounds(node)),
            });
        }
        // After the focus it moved, as the embedder is told in that order.
        if let Some(report) = self.input.take_invalid_report() {
            match report.anchor {
                Some((bounds, anchor)) => effects.push(Effect::Invalid {
                    bounds: wire_rect(bounds),
                    anchor: anchor.into(),
                    message: report.message,
                }),
                None => log::warn!("an invalid form control that is not rendered stopped a submit"),
            }
        }
        let capture = self.holds_pointer();
        if capture != capture_before {
            effects.push(Effect::Capture { pointer: capture });
        }
        if let Some((x, y)) = pointer {
            effects.push(Effect::Cursor {
                cursor: wire_cursor(self.input.cursor_at(self, x, y)),
            });
        }

        let (pass, relayouted) = self.finish_dirty(scroll, known_tiles, "input", Relayout::Full, RasterBand::Window);
        InputPass {
            pass,
            effects,
            relayouted,
        }
    }

    /// The viewport changed size or device pixel ratio, or the tab's media
    /// did: lay the retained page out again at the new size and ship the
    /// window by hash, as an input that moved the boxes would. The one path a
    /// window resize takes; nothing is parsed or fetched again.
    pub fn resize(
        &mut self,
        viewport: (f64, f64),
        dpr: f64,
        media: MediaPrefs,
        scroll: (f64, f64),
        known_tiles: &HashSet<u64>,
    ) -> InputPass {
        // The ratio the page sees, which `hairline`, `image-set()` and `srcset` read whether or
        // not a `resolution` query flips, so the style fingerprint does not see it change.
        let seen = |media: &MediaPrefs, dpr: f64| media.device_pixel_ratio.unwrap_or(dpr as f32);
        let ratio_moved = seen(&media, dpr) != seen(&self.media, self.dpr);
        self.viewport_width = viewport.0;
        self.viewport_height = viewport.1;
        self.dpr = dpr;
        // Other media restyle whatever the fingerprint says: it does not see `light-dark()`.
        let relayout = if media == self.media && !ratio_moved {
            Relayout::GeometryIfUnchanged
        } else {
            Relayout::Full
        };
        self.media = media;
        (self.scroll_x, self.scroll_y) = scroll;
        self.dirty = Dirty::Relayout;
        let (pass, relayouted) = self.finish_dirty(scroll, known_tiles, "resize", relayout, RasterBand::Viewport);
        InputPass {
            pass,
            effects: Vec::new(),
            relayouted,
        }
    }

    /// Images the page went without have arrived: lay it out again in full, which asks the
    /// media store for them again, and ship the window by hash. The DOM stays as the user
    /// left it.
    pub fn media_landed(&mut self, scroll: (f64, f64), known_tiles: &HashSet<u64>) -> InputPass {
        (self.scroll_x, self.scroll_y) = scroll;
        self.dirty = Dirty::Relayout;
        let (pass, relayouted) = self.finish_dirty(scroll, known_tiles, "media", Relayout::Full, RasterBand::Window);
        InputPass {
            pass,
            effects: Vec::new(),
            relayouted,
        }
    }

    /// Turn what is dirty into a pass: nothing, a repaint of a rectangle, or a
    /// layout again with the window shipped by content hash. Returns the pass
    /// and whether the page was laid out again (positions and layer ids then
    /// mean nothing across the two).
    fn finish_dirty(
        &mut self,
        scroll: (f64, f64),
        known_tiles: &HashSet<u64>,
        pass_name: &str,
        relayout: Relayout,
        band: RasterBand,
    ) -> (RenderPass, bool) {
        self.enter();
        match std::mem::replace(&mut self.dirty, Dirty::None) {
            Dirty::None => (self.empty_pass(), false),
            Dirty::Paint(rect) => (self.pass(Some(scroll), &HashSet::new(), Some(rect), band), false),
            Dirty::Relayout => {
                let (layout_us, geometry_only) = self.lay_out_again(relayout);
                // `<pass>.layout` is the full re-layout, `<pass>.geometry` taffy over the kept tree.
                let stage = if geometry_only { "geometry" } else { "layout" };
                self.build_timings.push((format!("{pass_name}.{stage}"), layout_us));
                // Positions and layer ids mean nothing across a layout: ship the
                // window again by content hash, and let go of what the broker
                // held that this pass did not account for.
                let held: HashSet<u64> = self.shipped.values().map(|s| s.hash).collect();
                self.shipped.clear();
                let mut pass = self.pass(Some(scroll), known_tiles, None, band);
                let now: HashSet<u64> = self.shipped.values().map(|s| s.hash).collect();
                pass.evicted.extend(held.difference(&now).copied());
                (pass, true)
            }
        }
    }

    /// Make this thread style and paint for this page: its tab's media, its
    /// viewport and its document's scripting flag. The thread is shared by
    /// every tab of the site, so each pass starts here, whatever another
    /// tab's pass left behind.
    fn enter(&self) {
        apply_media_prefs(self.dpr, self.media);
        gosub_css3::stylesheet::set_layout_viewport(self.viewport_width as f32, self.viewport_height as f32);
        gosub_css3::stylesheet::set_scripting(self.doc.scripting_enabled());
    }

    /// Stages 1-3 again over the retained document. In full, every style is
    /// recomputed: a toggled control restyles its siblings through
    /// `:checked`, and which rules reach where is the cascade's to decide.
    /// For a resize that left the style environment as it was, taffy runs
    /// over the kept tree instead - the same shortcut the in-process pipeline
    /// takes for geometry-only damage, and the larger half of the cost.
    /// Returns the cost in microseconds and whether the shortcut was taken.
    fn lay_out_again(&mut self, relayout: Relayout) -> (u64, bool) {
        let started = std::time::Instant::now();
        self.sync_interaction();
        self.enter();
        // Under the environment the layout is about to use: what the cascade
        // would produce now, against what it produced last time.
        let fingerprint = C::CssSystem::style_environment_fingerprint(self.doc.stylesheets());
        let geometry_only = matches!(relayout, Relayout::GeometryIfUnchanged)
            && fingerprint.is_some()
            && fingerprint == self.style_fingerprint
            && self.relayout_geometry();
        if !geometry_only {
            // A web font whose condition now holds is set in from this layout on.
            if let Some(base) = &self.base_url {
                let (fonts, loader) = (Arc::clone(&self.fonts), Arc::clone(&self.loader));
                self.deferred_fonts.register_applicable_fetching::<C>(
                    &self.doc,
                    base,
                    &|url| loader.fetch(url, ResourceKind::Font),
                    &mut |bytes, family| fonts.lock().register_font(bytes, Some(family)),
                );
            }
            self.adapter.clear_style_cache();
            let (layer_list, layer_ids, page_width, page_height, _, _, layouter) = lay_out::<C>(
                &self.adapter,
                &self.fonts,
                &self.media_store,
                self.viewport_width,
                self.viewport_height,
            );
            self.layer_list = layer_list;
            self.layer_ids = layer_ids;
            self.layouter = layouter;
            self.page_width = page_width;
            self.page_height = page_height;
        }
        self.style_fingerprint = fingerprint;
        self.hit_regions = collect_hit_regions::<C>(&self.layer_list, &self.doc, self.base_url.as_ref());
        self.fragment_targets = crate::html::collect_fragment_targets(&self.layer_list, &self.doc);
        self.fragment_targets
            .truncate(crate::fork_server::protocol::MAX_FRAGMENT_TARGETS);
        (started.elapsed().as_micros() as u64, geometry_only)
    }

    /// Taffy over the kept layout tree at the current viewport, then a new
    /// layer list from it. False when the tree cannot be reused: something
    /// else still holds the layer list (a pass of this page is mid-flight on
    /// another path), and the caller lays out in full instead.
    fn relayout_geometry(&mut self) -> bool {
        let vp_dim = (self.viewport_width > 0.0 && self.viewport_height > 0.0)
            .then(|| Dimension::new(self.viewport_width, self.viewport_height));
        let Some(list) = Arc::get_mut(&mut self.layer_list) else {
            return false;
        };
        // Unique here: the layer list is the tree's only holder, so this mutates in place.
        let tree = Arc::make_mut(&mut list.layout_tree);
        self.layouter.relayout(tree, vp_dim);
        self.page_width = tree.root_dimension.width;
        self.page_height = tree.root_dimension.height;
        let tree = Arc::clone(&list.layout_tree);
        self.layer_list = Arc::new(LayerList::new(tree));
        self.layer_ids = self.layer_list.layer_ids.read().clone();
        true
    }

    /// Whether the page wants the pointer's moves and wheel sent here rather
    /// than hover-tested and scrolled by the broker: a gesture in progress, or
    /// an open dropdown, whose rows highlight under the pointer and scroll
    /// under the wheel.
    fn holds_pointer(&self) -> bool {
        self.input.has_capture() || self.interaction_snapshot().open_select().is_some()
    }

    /// Hand the adapter the interaction state as it is now, read against the tree as it is now,
    /// dropping entries for deleted nodes. Every pass and re-layout goes through here first.
    fn sync_interaction(&mut self) {
        self.interaction.prune::<C>(&self.doc);
        self.adapter
            .set_interaction(InteractionSnapshot::new::<C>(&self.interaction, &self.doc));
    }

    /// The input layer, run against this page as its host. Taken out for the
    /// call, as the browsing context does: the host borrow is the whole page.
    fn with_input<R>(&mut self, f: impl FnOnce(&mut PageInput, &mut Self) -> R) -> R {
        let mut input = std::mem::take(&mut self.input);
        let out = f(&mut input, self);
        self.input = input;
        out
    }

    /// The link under a viewport point, resolved: the nearest `<a href>`
    /// enclosing the hit node, and the referrer policy it asks for, as a hit
    /// region would carry them.
    fn link_under(
        &self,
        vp_x: f64,
        vp_y: f64,
    ) -> Option<(String, Option<crate::fork_server::protocol::WireReferrerPolicy>)> {
        let (node, _) =
            crate::engine::input::hit_at(Some(&self.layer_list), (self.scroll_x, self.scroll_y), vp_x, vp_y);
        let (link, _, _, _, policy) = describe_hit::<C>(&self.doc, node?, self.base_url.as_ref());
        link.map(|link| (link, policy))
    }

    /// `href` resolved against the page, bounded like a hit region's link.
    fn resolve(&self, href: &str) -> Option<String> {
        self.base_url
            .as_ref()
            .and_then(|base| base.join(href).ok())
            .map(|url| url.to_string())
            .filter(|url| url.len() <= crate::fork_server::protocol::MAX_HIT_TEXT)
    }

    /// The border box of `node`'s layout element, in viewport CSS px.
    fn control_bounds(&self, node: NodeId) -> Option<WireRect> {
        let lei = crate::engine::input::layout_element_of(Some(&self.layer_list), node)?;
        let bb = self.layer_list.layout_tree.get_node_by_id(lei)?.box_model.border_box;
        let bb = self.layer_list.to_page(lei, bb);
        Some(WireRect {
            x: bb.x - self.scroll_x,
            y: bb.y - self.scroll_y,
            width: bb.width,
            height: bb.height,
        })
    }

    /// What the hovered node's ancestry says: whether a link encloses it and
    /// the cursor for it, as a hit region would carry them.
    fn hover_facts(&self) -> (bool, CursorShape) {
        let Some(leaf) = self.interaction.hover_leaf else {
            return (false, CursorShape::Default);
        };
        let (link, _, cursor, _, _) = describe_hit::<C>(&self.doc, leaf, self.base_url.as_ref());
        let cursor = match cursor {
            HitCursor::Pointer => CursorShape::Pointer,
            HitCursor::Text => CursorShape::Text,
            HitCursor::Resize => CursorShape::Resize,
            HitCursor::Default => CursorShape::Default,
        };
        (link.is_some(), cursor)
    }

    fn empty_pass(&self) -> RenderPass {
        RenderPass {
            summary: self.summary(0, 0, Vec::new()),
            tiles: Vec::new(),
            evicted: Vec::new(),
        }
    }

    fn summary(&self, painted_tiles: u64, paint_commands: u64, timings_us: Vec<(String, u64)>) -> PageSummary {
        PageSummary {
            title: self.title.clone(),
            favicon: self.favicon.clone(),
            page_width: self.page_width,
            page_height: self.page_height,
            layer_count: self.layer_ids.len() as u64,
            painted_tiles,
            paint_commands,
            layer_order: self.layer_ids.iter().map(|id| id.as_u64()).collect(),
            timings_us,
            fragment_targets: self.fragment_targets.clone(),
            no_page: false,
            diagnostics: None,
        }
    }

    /// One pass: tile, decide which tiles need paint, paint, hash, rasterize,
    /// evict. `repaint` narrows the work to tiles overlapping it (a hover),
    /// forcing those even if the broker holds them; otherwise a tile the
    /// broker already holds by position needs nothing.
    fn pass(
        &mut self,
        scroll: Option<(f64, f64)>,
        known_tiles: &HashSet<u64>,
        repaint: Option<Rect>,
        band: RasterBand,
    ) -> RenderPass {
        use gosub_render_pipeline::common::browser_state::{BrowserState, WireframeState};
        use gosub_render_pipeline::painter::Painter;

        let started = std::time::Instant::now();
        self.sync_interaction();
        let mut timings = std::mem::take(&mut self.build_timings);
        let lap = |name: &str, timings: &mut Vec<(String, u64)>, since: &mut u64| {
            let now = started.elapsed().as_micros() as u64;
            timings.push((name.to_string(), now - *since));
            *since = now;
        };
        let mut since = 0u64;

        // Stage 4: tiling, from the retained layer list.
        // Only the band gets tiles; the whole page only for a one-shot render that has no viewport.
        let mut tile_list =
            TileList::from_arc(Arc::clone(&self.layer_list), Dimension::new(TILE_SIZE, TILE_SIZE)).with_scale(self.dpr);
        match (scroll.map(|(_, y)| y), band) {
            (Some(scroll_y), RasterBand::Window) => tile_list.cover(window_band(scroll_y, self.viewport_height)),
            (Some(scroll_y), RasterBand::Viewport) => tile_list.cover(TileBand::Rows {
                lo: scroll_y,
                hi: scroll_y + self.viewport_height,
                vp_h: self.viewport_height,
            }),
            (None, _) => tile_list.generate(),
        }
        if let Some((scroll_x, scroll_y)) = scroll {
            let view = Rect::new(scroll_x, scroll_y, self.viewport_width, self.viewport_height);
            match band {
                RasterBand::Window => defer_tiles_outside_window(&mut tile_list, view),
                RasterBand::Viewport => defer_tiles_outside_band(&mut tile_list, view),
            };
        }

        for tile in tile_list.arena.values_mut() {
            if tile.state != TileState::Dirty {
                continue;
            }
            let key = (tile.rect.x.to_bits(), tile.rect.y.to_bits(), tile.layer_id.as_u64());
            let needs_paint = match repaint {
                // In device px, as the in-process repaint compares.
                Some(area) => gosub_render_pipeline::render::backend::device_rect_meets(
                    gosub_render_pipeline::render::backend::tile_device_rect(
                        tile.rect.x,
                        tile.rect.y,
                        tile.rect.width,
                        tile.rect.height,
                        self.dpr,
                    ),
                    area.x,
                    area.y,
                    area.width,
                    area.height,
                    self.dpr,
                ),
                None => !self.shipped.contains_key(&key),
            };
            if !needs_paint {
                tile.state = TileState::Ready;
            }
        }
        lap("render.tiling", &mut timings, &mut since);

        // Stage 5: paint what is still dirty.
        // Across the layout width, not the viewport's: the tile grid takes its columns
        // from the layout, so a page that overflows sideways (or a zero-width viewport)
        // would otherwise leave every column past the viewport unpainted - the same
        // rule the in-process pipeline applies.
        let full_page_rect = Rect::new(
            0.0,
            0.0,
            self.page_width.max(self.viewport_width),
            self.page_height.max(1.0),
        );
        let paint_state = BrowserState {
            visible_layer_list: vec![true; self.layer_ids.len()],
            wireframed: WireframeState::None,
            debug_hover: false,
            current_hovered_element: None,
            show_tilegrid: false,
            debug_table_cells: false,
            viewport: full_page_rect,
            tile_list: None,
            dpi_scale_factor: 1.0,
        };
        let painter =
            Painter::new(Arc::clone(&tile_list.layer_list), Some(Arc::clone(&self.fonts))).with_scale(self.dpr);
        let mut painted_tiles: u64 = 0;
        let mut paint_commands: u64 = 0;
        for &layer_id in &self.layer_ids {
            for tile_id in tile_list.get_intersecting_tiles(layer_id, full_page_rect) {
                let Some(tile) = tile_list.get_tile_mut(tile_id) else {
                    continue;
                };
                if tile.state != TileState::Dirty {
                    continue;
                }
                painted_tiles += 1;
                for tiled_element in &mut tile.elements {
                    tiled_element.paint_commands = painter.paint(tiled_element, &paint_state);
                    paint_commands += tiled_element.paint_commands.len() as u64;
                }
            }
        }
        lap("render.paint", &mut timings, &mut since);

        // Between painting and rasterizing: a tile's hash covers its position,
        // layer and painted content, so a hit in `known_tiles` - or the same
        // hash the broker already holds for this position - means the pixels
        // would come out byte-identical: no reason to rasterize it, let alone
        // ship it. Marking such a tile non-dirty is what makes stage 6 skip it.
        let mut plan: Vec<TilePlan> = Vec::new();
        for &layer_id in &self.layer_ids {
            let scrolls = self.layer_list.layer_anchor(layer_id) == TileAnchor::Scroll;
            for tile_id in tile_list.get_intersecting_tiles(layer_id, full_page_rect) {
                let Some(tile) = tile_list.get_tile_mut(tile_id) else {
                    continue;
                };
                if tile.state != TileState::Dirty {
                    continue;
                }
                let key = (tile.rect.x.to_bits(), tile.rect.y.to_bits(), layer_id.as_u64());
                let hash = scaled_tile_hash(gosub_render_pipeline::rasterizer::tile_content_hash(tile), self.dpr);
                if self.shipped.get(&key).is_some_and(|s| s.hash == hash) {
                    tile.state = TileState::Ready;
                    continue;
                }
                let unchanged = known_tiles.contains(&hash);
                if unchanged {
                    tile.state = TileState::Ready;
                }
                plan.push(TilePlan {
                    key,
                    rect: tile.rect,
                    scrolls,
                    hash,
                    unchanged,
                });
            }
        }

        // Stage 6, when this configuration can rasterize in a forked child.
        // Sequential on purpose: the renderer filter has no `clone`, so the
        // parallel strategy is not merely unwanted here, it is impossible.
        let baked = match &self.rasterizer {
            Some(rasterizer) => {
                let (baked, _tile_cache) = gosub_render_pipeline::rasterizer::rasterize_sequential(
                    rasterizer.as_ref(),
                    self.dpr,
                    &self.layer_ids,
                    &mut tile_list,
                    full_page_rect,
                    &self.media_store,
                );
                baked
            }
            None => Vec::new(),
        };
        lap("render.raster", &mut timings, &mut since);

        // Re-join the freshly baked tiles with the plan, so what leaves this
        // process is in composite order regardless of which tiles were skipped.
        let mut fresh: HashMap<TilePosKey, BakedTile> = baked
            .into_iter()
            .map(|tile| ((tile.page_x.to_bits(), tile.page_y.to_bits(), tile.layer_id), tile))
            .collect();
        let mut tiles: Vec<RenderedTile> = Vec::with_capacity(plan.len());
        let mut evicted = Vec::new();
        for entry in plan {
            let rendered = if entry.unchanged {
                Some(RenderedTile::Unchanged {
                    page_x: entry.rect.x,
                    page_y: entry.rect.y,
                    layer_id: entry.key.2,
                    hash: entry.hash,
                })
            } else {
                fresh
                    .remove(&entry.key)
                    .map(|tile| RenderedTile::Fresh { tile, hash: entry.hash })
            };
            let Some(rendered) = rendered else {
                continue;
            };
            // A repainted position replaces what the broker held there.
            if let Some(previous) = self.shipped.insert(
                entry.key,
                Shipped {
                    hash: entry.hash,
                    rect: entry.rect,
                    scrolls: entry.scrolls,
                },
            ) {
                evicted.push(previous.hash);
            }
            tiles.push(rendered);
        }

        // Let go of what drifted out of reach. Whole-page passes keep
        // everything: there is no viewport to measure distance from.
        if let Some((scroll_x, scroll_y)) = scroll {
            let (lo, hi) = raster_window(scroll_y, self.viewport_height);
            let margin = EVICT_MARGIN_VIEWPORTS * self.viewport_height;
            let (keep_lo, keep_hi) = (lo - margin, hi + margin);
            // No width yet keeps every column, as the raster window does.
            let (keep_left, keep_right) = if self.viewport_width > 0.0 {
                let (left, right) = raster_columns(scroll_x, self.viewport_width);
                let margin_x = EVICT_MARGIN_VIEWPORTS * self.viewport_width;
                (left - margin_x, right + margin_x)
            } else {
                (f64::MIN, f64::MAX)
            };
            self.shipped.retain(|_, shipped| {
                let r = shipped.rect;
                let far = shipped.scrolls
                    && (r.y + r.height <= keep_lo || r.y >= keep_hi || r.x + r.width <= keep_left || r.x >= keep_right);
                if far {
                    evicted.push(shipped.hash);
                }
                !far
            });
        }

        let mut summary = self.summary(painted_tiles, paint_commands, timings);
        summary.diagnostics = self.diagnostics.take();
        RenderPass {
            summary,
            tiles,
            evicted,
        }
    }
}

impl<C: RenderConfiguration> InputHost for RetainedPage<C> {
    type Config = C;

    fn document(&self) -> Option<Arc<EngineDocument<C>>> {
        Some(Arc::clone(&self.doc))
    }

    fn interaction(&self) -> &InteractionState {
        &self.interaction
    }

    fn interaction_mut(&mut self) -> &mut InteractionState {
        &mut self.interaction
    }

    fn layer_list(&self) -> Option<Arc<LayerList>> {
        Some(Arc::clone(&self.layer_list))
    }

    fn scroll(&self) -> (f64, f64) {
        (self.scroll_x, self.scroll_y)
    }

    fn viewport_height(&self) -> f64 {
        self.viewport_height
    }

    fn font_system(&self) -> Arc<Mutex<dyn FontSystem>> {
        Arc::clone(&self.fonts)
    }

    fn hover_has_link(&self) -> bool {
        self.hover_facts().0
    }

    fn hover_cursor(&self) -> CursorShape {
        self.hover_facts().1
    }

    fn repaint_elements(&mut self, elements: &[Option<LayoutElementId>]) {
        if matches!(self.dirty, Dirty::Relayout) {
            return;
        }
        for lei in elements.iter().flatten() {
            let Some(element) = self.layer_list.layout_tree.get_node_by_id(*lei) else {
                continue;
            };
            let r = self.layer_list.to_page(*lei, element.box_model.margin_box);
            self.dirty = match std::mem::replace(&mut self.dirty, Dirty::None) {
                Dirty::Paint(u) => Dirty::Paint(union(u, r)),
                _ => Dirty::Paint(r),
            };
        }
    }

    fn damage_nodes(&mut self, nodes: &[NodeId]) {
        // The adapter restyles these nodes right away, so it has to see the focus the caller
        // just moved, not the one from the last pass.
        self.sync_interaction();
        self.adapter.invalidate_style_for_nodes(nodes);
    }

    fn relayout(&mut self) {
        self.dirty = Dirty::Relayout;
    }
}

/// A pipeline rectangle in viewport coordinates, as an effect carries it.
fn wire_rect(r: Rect) -> WireRect {
    WireRect {
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    }
}

fn wire_cursor(cursor: CursorShape) -> HitCursor {
    match cursor {
        CursorShape::Default => HitCursor::Default,
        CursorShape::Pointer => HitCursor::Pointer,
        CursorShape::Text => HitCursor::Text,
        CursorShape::Resize => HitCursor::Resize,
    }
}

/// Bookkeeping between the paint and rasterize stages: what each tile is and
/// whether the broker already has it.
struct TilePlan {
    key: TilePosKey,
    rect: Rect,
    scrolls: bool,
    hash: u64,
    unchanged: bool,
}

/// Flatten the layer list into hit-test geometry for the broker.
/// Everything the broker needs to answer hit tests and hovers without a DOM
/// of its own, resolved here per box.
fn describe_hit<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    node: NodeId,
    base_url: Option<&Url>,
) -> (
    Option<String>,
    Option<String>,
    crate::fork_server::protocol::HitCursor,
    bool,
    Option<crate::fork_server::protocol::WireReferrerPolicy>,
) {
    use crate::fork_server::protocol::{HitCursor, MAX_HIT_TEXT};
    use gosub_interface::node::NodeType;
    // A URL past the bound is dropped, not cut: the broker navigates to it.
    let resolve = |raw: &str| {
        base_url
            .and_then(|b| b.join(raw).ok())
            .map(|u| u.to_string())
            .filter(|u| u.len() <= MAX_HIT_TEXT)
    };
    let mut link = None;
    let mut link_policy = None;
    let mut image = None;
    let mut editable = false;
    let mut cursor = if doc.node_type(node) == NodeType::TextNode {
        HitCursor::Text
    } else {
        HitCursor::Default
    };
    let mut id = Some(node);
    while let Some(current) = id {
        if link.is_none() && doc.tag_name(current) == Some("a") {
            if let Some(href) = doc.attribute(current, "href") {
                link = resolve(href);
                link_policy = crate::html::link_referrer_policy::<C>(doc, current).map(Into::into);
                cursor = HitCursor::Pointer;
            }
        }
        if image.is_none() && doc.tag_name(current) == Some("img") {
            image = gosub_render_pipeline::common::media::image_source::select_in_document::<C>(doc, current)
                .and_then(|selected| resolve(&selected.url));
        }
        if crate::html::is_text_input::<C>(doc, current) {
            editable = true;
            if cursor != HitCursor::Pointer {
                cursor = HitCursor::Text;
            }
        }
        id = doc.parent(current);
    }
    (link, image, cursor, editable, link_policy)
}

fn collect_hit_regions<C: RenderConfiguration>(
    layer_list: &LayerList,
    doc: &EngineDocument<C>,
    base_url: Option<&Url>,
) -> Vec<HitRegion> {
    use crate::fork_server::protocol::MAX_HIT_TEXT_TOTAL;
    let mut regions = Vec::new();
    let layer_ids = layer_list.layer_ids.read();
    let layers = layer_list.layers.read();
    let mut text_bytes = 0usize;
    let mut text_dropped = false;

    'outer: for layer_id in layer_ids.iter().rev() {
        let Some(layer) = layers.get(layer_id) else {
            continue;
        };
        for element_id in layer.elements.iter().rev() {
            let Some(element) = layer_list.layout_tree.get_node_by_id(*element_id) else {
                continue;
            };
            // A hidden box is not a hit target, the rule `LayerList::find_element_at` keeps
            // in-process.
            let style = layer_list
                .layout_tree
                .render_tree
                .doc
                .computed_style(element.dom_node_id);
            if !style.inherited.visibility.is_visible() {
                continue;
            }
            if regions.len() >= MAX_HIT_REGIONS {
                log::warn!(
                    "page has more than {MAX_HIT_REGIONS} hit-testable boxes;                      hit testing covers the topmost {MAX_HIT_REGIONS}"
                );
                break 'outer;
            }
            // A rotated or skewed box hit-tests as its bounding box here.
            let margin = layer_list.to_page(*element_id, element.box_model.margin_box);
            let (mut link, mut image, cursor, editable, link_referrer_policy) =
                describe_hit::<C>(doc, element.dom_node_id, base_url);
            // Past the page's text budget the region still hit-tests and
            // still says pointer; only the strings stay behind.
            text_bytes += link.as_ref().map_or(0, String::len) + image.as_ref().map_or(0, String::len);
            if text_bytes > MAX_HIT_TEXT_TOTAL {
                link = None;
                image = None;
                if !text_dropped {
                    text_dropped = true;
                    log::warn!("page carries more than {MAX_HIT_TEXT_TOTAL} bytes of link text; the rest ship without");
                }
            }
            regions.push(HitRegion {
                x: margin.x,
                y: margin.y,
                width: margin.width,
                height: margin.height,
                node_id: element.dom_node_id.into(),
                anchor: layer.anchor.into(),
                link,
                image,
                cursor,
                editable,
                link_referrer_policy,
            });
        }
    }
    regions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fork_server::protocol::MediaPrefs;
    use gosub_css3::media_query::{media_environment, ColorScheme, Contrast, ForcedColors, MediaType, ReducedMotion};

    /// What the broker sends reaches the environment `@media` reads; the
    /// viewport setter that follows keeps it.
    #[test]
    fn media_prefs_reach_the_media_environment() {
        apply_media_prefs(
            2.0,
            MediaPrefs {
                media_type: MediaType::Print,
                color_scheme: ColorScheme::Dark,
                reduced_motion: ReducedMotion::Reduce,
                contrast: Contrast::More,
                forced_colors: ForcedColors::Active,
                device_pixel_ratio: None,
            },
        );
        gosub_css3::stylesheet::set_layout_viewport(800.0, 600.0);
        let env = media_environment();
        assert_eq!(env.device_pixel_ratio, 2.0);
        assert_eq!(env.media_type, MediaType::Print);
        assert_eq!(env.color_scheme, ColorScheme::Dark);
        assert_eq!(env.reduced_motion, ReducedMotion::Reduce);
        assert_eq!(env.contrast, Contrast::More);
        assert_eq!(env.forced_colors, ForcedColors::Active);
        assert_eq!((env.width, env.height), (800.0, 600.0));
        // The renderer's viewport is the whole screen it is told about, so `device-width`
        // agrees with `width`, as it does in the broker.
        assert_eq!((env.device_width, env.device_height), (800.0, 600.0));
        apply_media_prefs(1.0, MediaPrefs::default());
    }

    /// The page sees the tab's ratio override, fractional too; without one it sees the
    /// request's.
    #[test]
    fn a_ratio_override_is_what_the_page_sees() {
        let at = |dpr: Option<f32>| MediaPrefs {
            device_pixel_ratio: dpr,
            ..MediaPrefs::default()
        };
        apply_media_prefs(1.0, at(Some(2.0)));
        assert_eq!(media_environment().device_pixel_ratio, 2.0);
        apply_media_prefs(2.0, at(Some(1.5)));
        assert_eq!(media_environment().device_pixel_ratio, 1.5);
        apply_media_prefs(2.0, at(None));
        assert_eq!(media_environment().device_pixel_ratio, 2.0, "the request's without one");
        apply_media_prefs(1.0, MediaPrefs::default());
    }

    /// A resize that brings another ratio override lays the retained page out under it, at the
    /// same raster ratio.
    #[test]
    fn a_resize_with_another_ratio_override_restyles_the_retained_page() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let known = HashSet::new();
        let mut page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html: "<html><head><style>body { margin: 0 } #box { height: 100px } \
                       @media (min-resolution: 1.5dppx) { #box { height: 1000px } }</style></head>\
                       <body><div id=\"box\"></div></body></html>",
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 50.0,
                known_tiles: &known,
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            fonts,
            Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
            Arc::new(crate::net::resource_loader::NoResourceLoader),
        );
        assert_eq!(page.render(Some((0.0, 0.0)), &known).summary.page_height, 100.0);

        let hidpi = MediaPrefs {
            device_pixel_ratio: Some(1.5),
            ..MediaPrefs::default()
        };
        let out = page.resize((800.0, 50.0), 1.0, hidpi, (0.0, 0.0), &known);
        assert_eq!(out.pass.summary.page_height, 1000.0, "laid out at 1.5");
        let out = page.resize((800.0, 50.0), 1.0, MediaPrefs::default(), (0.0, 0.0), &known);
        assert_eq!(out.pass.summary.page_height, 100.0, "and at the request's 1 again");
        apply_media_prefs(1.0, MediaPrefs::default());
    }

    /// A resize that brings other media lays the retained page out under them: a tab's media
    /// overrides changed while its renderer holds the page.
    #[test]
    fn a_resize_with_other_media_restyles_the_retained_page() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let known = HashSet::new();
        let mut page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html: "<html><head><style>body { margin: 0 } #box { height: 100px } \
                       @media print { #box { height: 1000px } }</style></head>\
                       <body><div id=\"box\"></div></body></html>",
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 50.0,
                known_tiles: &known,
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            fonts,
            Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
            Arc::new(crate::net::resource_loader::NoResourceLoader),
        );
        assert_eq!(page.render(Some((0.0, 0.0)), &known).summary.page_height, 100.0);

        let print = MediaPrefs {
            media_type: MediaType::Print,
            ..MediaPrefs::default()
        };
        let out = page.resize((800.0, 50.0), 1.0, print, (0.0, 0.0), &known);
        assert_eq!(out.pass.summary.page_height, 1000.0, "laid out for print");
        let out = page.resize((800.0, 50.0), 1.0, MediaPrefs::default(), (0.0, 0.0), &known);
        assert_eq!(out.pass.summary.page_height, 100.0, "and for the screen again");
        apply_media_prefs(1.0, MediaPrefs::default());
    }

    /// A renderer reports the page's parse errors and dropped CSS with its first pass, the
    /// broker having parsed nothing of the page; later passes of the same page do not repeat it.
    #[test]
    fn the_first_pass_carries_the_pages_diagnostics() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let known = HashSet::new();
        let mut page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html: "<html><head><style>a { dsiplay: block }</style></head><body><a>x</a></body></html>",
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 600.0,
                known_tiles: &known,
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            fonts,
            Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
            Arc::new(crate::net::resource_loader::NoResourceLoader),
        );

        let first = page
            .render(Some((0.0, 0.0)), &known)
            .summary
            .diagnostics
            .expect("with the first pass");
        assert_eq!(first.html_error_count, 1, "no doctype: {first:?}");
        assert!(
            first.css_dropped.iter().any(|dropped| dropped.subject == "dsiplay"),
            "{first:?}"
        );
        assert!(
            page.render(Some((0.0, 0.0)), &known).summary.diagnostics.is_none(),
            "only once"
        );
    }

    /// A renderer that holds the page runs autofocus itself and tells the broker where focus
    /// went, once; a fragment that indicates an element keeps it from running.
    #[test]
    fn a_retained_page_autofocuses_and_says_so() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let build = |page_url: &str| {
            let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
            RetainedPage::<DefaultRenderConfig>::build(
                PageRequest {
                    html: "<!DOCTYPE html><p id=\"p\">x</p><input id=\"i\" autofocus>",
                    page_url,
                    viewport_width: 800.0,
                    viewport_height: 600.0,
                    known_tiles: &HashSet::new(),
                    hovered_node: None,
                    dpr: 1.0,
                    media: MediaPrefs::default(),
                },
                fonts,
                Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
                Arc::new(crate::net::resource_loader::NoResourceLoader),
            )
        };

        let mut page = build("https://example.test/");
        let effect = page.flush_autofocus();
        assert!(
            matches!(
                effect,
                Some(Effect::Focus {
                    focused: true,
                    editable: true,
                    bounds: Some(_)
                })
            ),
            "{effect:?}"
        );
        assert_eq!(
            page.interaction_snapshot().focused_node(),
            page.doc.node_by_named_id("i")
        );
        assert!(page.flush_autofocus().is_none(), "only once");

        let mut page = build("https://example.test/#p");
        assert!(page.flush_autofocus().is_none());
        assert_eq!(page.interaction_snapshot().focused_node(), None);
    }

    /// A retained page runs the HTML removing steps the browsing context does: when an ancestor
    /// of the focused control leaves the document, focus goes to the viewport, keys reach no
    /// control, and a pass forgets the focus.
    #[test]
    fn a_retained_page_drops_focus_that_left_the_document() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let known = HashSet::new();
        let mut page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html: "<!DOCTYPE html><div id=\"w\"><p><input id=\"i\" value=\"ab\" autofocus></p></div>",
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 600.0,
                known_tiles: &known,
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            fonts,
            Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
            Arc::new(crate::net::resource_loader::NoResourceLoader),
        );
        assert!(page.flush_autofocus().is_some());
        let w = page.doc.node_by_named_id("w").expect("the wrapper");
        let input = page.doc.node_by_named_id("i").expect("the field");
        assert_eq!(page.interaction_snapshot().focused_node(), Some(input));

        // Edit the document in place, as script will. The adapter and the layout built from it
        // hold the document, so both let go of it meanwhile.
        let placeholder = Arc::new(GosubDocumentAdapter::new(Arc::new(gosub_html5::html_compile::<
            DefaultRenderConfig,
        >("<!DOCTYPE html>"))));
        (page.layer_list, ..) =
            lay_out::<DefaultRenderConfig>(&placeholder, &page.fonts, &page.media_store, 800.0, 600.0);
        page.adapter = placeholder;
        Arc::get_mut(&mut page.doc).expect("sole owner").detach(w);
        page.adapter = Arc::new(GosubDocumentAdapter::new(Arc::clone(&page.doc)));

        assert_eq!(
            page.interaction_snapshot().focused_node(),
            None,
            "already before the next pass"
        );
        page.input(
            (0.0, 0.0),
            &known,
            InputEvent::KeyDown {
                key: "c".into(),
                modifiers: 0,
            },
        );
        assert_eq!(
            page.interaction_snapshot().control_edit_state(input),
            None,
            "the key went nowhere"
        );
        page.lay_out_again(Relayout::Full);
        assert_eq!(page.interaction.focus, None);
    }

    /// Moving focus restyles both controls with the new focus: `:focus` leaves the one that lost
    /// it and lands on the one that got it, and a pass afterwards keeps it that way.
    #[test]
    fn moving_focus_restyles_both_controls() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        use gosub_interface::style::Color;
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let known = HashSet::new();
        let mut page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html: "<!DOCTYPE html><style>input:focus { color: rgb(255, 0, 0) }</style>\
<input id=\"a\"><input id=\"b\">",
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 600.0,
                known_tiles: &known,
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            fonts,
            Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
            Arc::new(crate::net::resource_loader::NoResourceLoader),
        );
        page.render(Some((0.0, 0.0)), &known);
        let a = page.doc.node_by_named_id("a").expect("input a");
        let b = page.doc.node_by_named_id("b").expect("input b");
        let red = |page: &RetainedPage<DefaultRenderConfig>, id| {
            page.adapter.computed_style(id).inherited.color == Color::rgba(255, 0, 0, 255)
        };

        assert!(page.with_input(|input, host| input.set_focus(host, Some(a), true)));
        assert!(red(&page, a) && !red(&page, b));
        page.render(Some((0.0, 0.0)), &known);
        assert!(red(&page, a) && !red(&page, b), "after a pass");

        assert!(page.with_input(|input, host| input.set_focus(host, Some(b), true)));
        assert!(!red(&page, a) && red(&page, b));
        page.render(Some((0.0, 0.0)), &known);
        assert!(!red(&page, a) && red(&page, b), "after a pass");
    }

    /// A hover restyles under the scripting flag of its own document, whatever page the
    /// renderer loaded since.
    #[test]
    fn a_hover_restyles_with_the_scripting_of_its_document() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        use gosub_interface::style::Display;
        use gosub_render_pipeline::common::document::pipeline_doc::PipelineDocument;
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let build = |scripting_enabled: bool| {
            let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
            RetainedPage::<DefaultRenderConfig>::build_with(
                PageRequest {
                    html: "<!DOCTYPE html><body><noscript id=\"n\"><p id=\"p\">fallback</p></noscript>",
                    page_url: "https://example.test/",
                    viewport_width: 800.0,
                    viewport_height: 600.0,
                    known_tiles: &HashSet::new(),
                    hovered_node: None,
                    dpr: 1.0,
                    media: MediaPrefs::default(),
                },
                fonts,
                Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
                Arc::new(crate::net::resource_loader::NoResourceLoader),
                Html5ParserOptions {
                    scripting_enabled,
                    ..Default::default()
                },
            )
        };

        let mut without = build(false);
        let noscript = without.doc.node_by_named_id("n").expect("the noscript element");
        let fallback = without.doc.node_by_named_id("p").expect("its paragraph");
        assert_ne!(
            without.adapter.computed_style(noscript).box_group.display,
            Display::None
        );

        // another tab's page, with scripting
        let _with = build(true);

        without.hover(Some(fallback.into()));
        assert_ne!(
            without.adapter.computed_style(noscript).box_group.display,
            Display::None
        );
    }

    /// A resize at the same size with another colour scheme restyles a page whose only use of
    /// the scheme is `light-dark()`, which no `@media` condition flags.
    #[test]
    fn a_resize_with_another_scheme_restyles_light_dark() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        use gosub_interface::style::Color;
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let known = HashSet::new();
        let mut page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html: "<!DOCTYPE html><style>#t { color: light-dark(rgb(1, 2, 3), rgb(4, 5, 6)) }</style>\
                       <p id=\"t\">x</p>",
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 600.0,
                known_tiles: &known,
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            fonts,
            Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
            Arc::new(crate::net::resource_loader::NoResourceLoader),
        );
        page.render(Some((0.0, 0.0)), &known);
        let color = |page: &RetainedPage<DefaultRenderConfig>| {
            let t = page.doc.node_by_named_id("t").expect("#t");
            page.adapter.computed_style(t).inherited.color
        };
        assert_eq!(color(&page), Color::rgba(1, 2, 3, 255));

        let dark = MediaPrefs {
            color_scheme: ColorScheme::Dark,
            ..MediaPrefs::default()
        };
        page.resize((800.0, 600.0), 1.0, dark, (0.0, 0.0), &known);
        assert_eq!(color(&page), Color::rgba(4, 5, 6, 255), "dark");
        assert!(gosub_render_pipeline::common::theme::is_dark());
        page.resize((800.0, 600.0), 1.0, MediaPrefs::default(), (0.0, 0.0), &known);
        assert_eq!(color(&page), Color::rgba(1, 2, 3, 255), "light again");
        assert!(!gosub_render_pipeline::common::theme::is_dark());
        apply_media_prefs(1.0, MediaPrefs::default());
    }

    /// A one-shot render (a fork server's child, an exec'd renderer) lays the page out under the
    /// media its request carries.
    #[test]
    fn a_one_shot_render_answers_the_requests_media() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let known = HashSet::new();
        let height = |media: MediaPrefs| {
            let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
            let (summary, _, _) = render_page::<DefaultRenderConfig>(
                PageRequest {
                    html: "<html><head><style>body { margin: 0 } #box { height: 100px } \
                           @media print { #box { height: 1000px } }</style></head>\
                           <body><div id=\"box\"></div></body></html>",
                    page_url: "https://example.test/",
                    viewport_width: 800.0,
                    viewport_height: 50.0,
                    known_tiles: &known,
                    hovered_node: None,
                    dpr: 1.0,
                    media,
                },
                fonts,
                Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
                Arc::new(crate::net::resource_loader::NoResourceLoader),
            );
            summary.page_height
        };
        let print = MediaPrefs {
            media_type: MediaType::Print,
            ..MediaPrefs::default()
        };
        assert_eq!(height(print), 1000.0);
        assert_eq!(height(MediaPrefs::default()), 100.0);
    }

    /// Each pass of a retained page runs under its own tab's media, whatever page another tab
    /// built on the same renderer thread since: a hover restyles, and a scroll paints, as that tab.
    #[test]
    fn a_pass_runs_under_the_media_of_its_own_tab() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        use gosub_interface::style::Color;
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let known = HashSet::new();
        let build = |media: MediaPrefs| {
            let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
            let mut page = RetainedPage::<DefaultRenderConfig>::build(
                PageRequest {
                    html: "<!DOCTYPE html><style>#t { color: light-dark(rgb(1, 2, 3), rgb(4, 5, 6)) } \
                           #t:hover { background: red } @media print { #t { color: rgb(7, 8, 9) } }</style>\
                           <p id=\"t\">x</p>",
                    page_url: "https://example.test/",
                    viewport_width: 800.0,
                    viewport_height: 600.0,
                    known_tiles: &known,
                    hovered_node: None,
                    dpr: 1.0,
                    media,
                },
                fonts,
                Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
                Arc::new(crate::net::resource_loader::NoResourceLoader),
            );
            page.render(Some((0.0, 0.0)), &known);
            page
        };
        let color = |page: &RetainedPage<DefaultRenderConfig>| {
            let t = page.doc.node_by_named_id("t").expect("#t");
            page.adapter.computed_style(t).inherited.color
        };

        let mut plain = build(MediaPrefs::default());
        assert_eq!(color(&plain), Color::rgba(1, 2, 3, 255));
        let mut other = build(MediaPrefs {
            media_type: MediaType::Print,
            color_scheme: ColorScheme::Dark,
            ..MediaPrefs::default()
        });
        assert_eq!(color(&other), Color::rgba(7, 8, 9, 255));

        let t = plain.doc.node_by_named_id("t").expect("#t");
        plain.hover(Some(t.into()));
        assert_eq!(color(&plain), Color::rgba(1, 2, 3, 255), "after a hover");
        assert!(!gosub_render_pipeline::common::theme::is_dark(), "plain draws light");

        other.render(Some((0.0, 0.0)), &known);
        assert!(
            gosub_render_pipeline::common::theme::is_dark(),
            "the other tab draws dark"
        );
        plain.render(Some((0.0, 0.0)), &known);
        assert!(
            !gosub_render_pipeline::common::theme::is_dark(),
            "a scroll of plain draws light"
        );
        apply_media_prefs(1.0, MediaPrefs::default());
    }

    /// So does a focus change, which restyles without a layout.
    #[test]
    fn a_focus_change_restyles_with_the_scripting_of_its_document() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        use gosub_interface::style::Color;
        use gosub_render_pipeline::common::document::pipeline_doc::PipelineDocument;
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let build = |scripting_enabled: bool| {
            let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
            RetainedPage::<DefaultRenderConfig>::build_with(
                PageRequest {
                    html: "<!DOCTYPE html><style>@media (scripting: none) { input { color: red } }</style><body><input id=\"p\">",
                    page_url: "https://example.test/",
                    viewport_width: 800.0,
                    viewport_height: 600.0,
                    known_tiles: &HashSet::new(),
                    hovered_node: None,
                    dpr: 1.0,
                    media: MediaPrefs::default(),
                },
                fonts,
                Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
                Arc::new(crate::net::resource_loader::NoResourceLoader),
                Html5ParserOptions {
                    scripting_enabled,
                    ..Default::default()
                },
            )
        };

        let mut without = build(false);
        let field = without.doc.node_by_named_id("p").expect("the field");
        let red = |page: &RetainedPage<DefaultRenderConfig>| {
            page.adapter.computed_style(field).inherited.color == Color::rgba(255, 0, 0, 255)
        };
        assert!(red(&without));

        // another tab's page, with scripting
        let _with = build(true);

        without.input(
            (0.0, 0.0),
            &HashSet::new(),
            InputEvent::KeyDown {
                key: "Tab".into(),
                modifiers: 0,
            },
        );
        assert_eq!(without.interaction_snapshot().focused_node(), Some(field));
        assert!(red(&without), "restyled as a page with scripting");
    }

    /// A viewport with no width yet keeps every column, so what the broker holds stays there.
    #[test]
    fn a_zero_width_viewport_evicts_nothing_sideways() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let known = HashSet::new();
        let mut page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html: "<!DOCTYPE html><body style=\"margin:0\"><div style=\"width:600px;height:50px\"></div></body>",
                page_url: "https://example.test/",
                viewport_width: 0.0,
                viewport_height: 600.0,
                known_tiles: &known,
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            fonts,
            Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
            Arc::new(crate::net::resource_loader::NoResourceLoader),
        );

        let key = (256f64.to_bits(), 0f64.to_bits(), u64::MAX);
        page.shipped.insert(
            key,
            Shipped {
                hash: 1,
                rect: Rect::new(256.0, 0.0, 256.0, 256.0),
                scrolls: true,
            },
        );

        let pass = page.render(Some((0.0, 0.0)), &known);
        assert!(!pass.evicted.contains(&1), "{:?}", pass.evicted);
        assert!(page.shipped.contains_key(&key));
    }

    /// A click on a page scrolled sideways hits what is under the pointer there, and the
    /// focused control's bounds come back in viewport coordinates.
    #[test]
    fn input_on_a_page_scrolled_sideways() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let known = HashSet::new();
        let mut page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html: "<!DOCTYPE html><body style=\"margin:0\"><div style=\"width:4000px;height:50px\"></div>\
<input id=\"i\" style=\"position:absolute;left:2000px;top:0;width:100px;height:40px\"></body>",
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 600.0,
                known_tiles: &known,
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            fonts,
            Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
            Arc::new(crate::net::resource_loader::NoResourceLoader),
        );
        page.render(Some((1900.0, 0.0)), &known);

        let out = page.input(
            (1900.0, 0.0),
            &known,
            InputEvent::PointerDown {
                x: 150.0,
                y: 20.0,
                button: MouseButton::Left,
            },
        );
        assert_eq!(
            page.interaction_snapshot().focused_node(),
            page.doc.node_by_named_id("i")
        );
        let bounds = out.effects.iter().find_map(|effect| match effect {
            Effect::Focus { bounds, .. } => *bounds,
            _ => None,
        });
        let bounds = bounds.expect("a focus effect with bounds");
        assert!((bounds.x - 100.0).abs() < 1.0, "{bounds:?}");
    }

    /// A scaled control is hit, and reports its bounds and hit region, where it shows.
    #[test]
    fn a_scaled_control_is_where_it_shows() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let known = HashSet::new();
        let mut page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html:
                    "<!DOCTYPE html><body style=\"margin:0\">\
<input id=\"i\" style=\"box-sizing:border-box;width:100px;height:40px;transform:scale(2);transform-origin:0 0\"></body>",
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 600.0,
                known_tiles: &known,
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            fonts,
            Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
            Arc::new(crate::net::resource_loader::NoResourceLoader),
        );
        page.render(Some((0.0, 0.0)), &known);
        let input = page.doc.node_by_named_id("i");

        let region = page
            .hit_regions
            .iter()
            .find(|r| Some(NodeId::from(r.node_id)) == input)
            .expect("a hit region for the input");
        assert!((region.width - 200.0).abs() < 1.0, "{region:?}");
        assert!((region.height - 80.0).abs() < 1.0, "{region:?}");

        let out = page.input(
            (0.0, 0.0),
            &known,
            InputEvent::PointerDown {
                x: 180.0,
                y: 70.0,
                button: MouseButton::Left,
            },
        );
        assert_eq!(page.interaction_snapshot().focused_node(), input);
        let bounds = out.effects.iter().find_map(|effect| match effect {
            Effect::Focus { bounds, .. } => *bounds,
            _ => None,
        });
        let bounds = bounds.expect("a focus effect with bounds");
        assert!((bounds.width - 200.0).abs() < 1.0, "{bounds:?}");
    }

    /// A key typed into a laid-out field repaints it with the new value, without a re-layout.
    #[test]
    fn a_retained_page_paints_what_was_typed() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let known = HashSet::new();
        let mut page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html: "<!DOCTYPE html><body style=\"margin:0\"><input id=\"i\" value=\"ab\" \
style=\"width:100px;height:40px\"></body>",
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 600.0,
                known_tiles: &known,
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            fonts,
            Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
            Arc::new(crate::net::resource_loader::NoResourceLoader),
        );
        page.render(Some((0.0, 0.0)), &known);
        page.input(
            (0.0, 0.0),
            &known,
            InputEvent::PointerDown {
                x: 50.0,
                y: 20.0,
                button: MouseButton::Left,
            },
        );
        let node = page.doc.node_by_named_id("i").expect("the field");
        let layer_list = Arc::clone(&page.layer_list);

        page.input(
            (0.0, 0.0),
            &known,
            InputEvent::KeyDown {
                key: "c".into(),
                modifiers: 0,
            },
        );

        assert!(
            Arc::ptr_eq(&layer_list, &page.layer_list),
            "typing does not lay out again"
        );
        let painted = page.adapter.interaction();
        assert_eq!(painted.control_edit_state(node).map(|s| s.value.as_str()), Some("abc"));
    }

    /// A submit the form's constraints stop is reported to the broker, not navigated, and the
    /// control it stopped at has the focus.
    #[test]
    fn a_retained_page_reports_an_invalid_form() {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let known = HashSet::new();
        let mut page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html: "<!DOCTYPE html><body style=\"margin:0\"><form action=\"/go\">\
<input id=\"f\" required style=\"display:block;box-sizing:border-box;width:100px;height:40px\">\
<button style=\"display:block;width:100px;height:40px\">go</button></form></body>",
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 600.0,
                known_tiles: &known,
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            fonts,
            Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
            Arc::new(crate::net::resource_loader::NoResourceLoader),
        );
        page.render(Some((0.0, 0.0)), &known);
        let mut effects = Vec::new();
        for event in [
            InputEvent::PointerDown {
                x: 50.0,
                y: 60.0,
                button: MouseButton::Left,
            },
            InputEvent::PointerUp {
                x: 50.0,
                y: 60.0,
                button: MouseButton::Left,
            },
        ] {
            effects.extend(page.input((0.0, 0.0), &known, event).effects);
        }
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::Navigate { .. })),
            "{effects:?}"
        );
        let invalid: Vec<_> = effects
            .iter()
            .filter_map(|e| match e {
                Effect::Invalid { bounds, message, .. } => Some((bounds.y, bounds.height, message.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(invalid, vec![(0.0, 40.0, "Please fill out this field.")]);
        // The focus the report moved comes first.
        let focus = effects
            .iter()
            .rposition(|e| matches!(e, Effect::Focus { editable: true, .. }));
        let report = effects.iter().position(|e| matches!(e, Effect::Invalid { .. }));
        assert!(focus.is_some_and(|focus| Some(focus) < report), "{effects:?}");
        assert_eq!(
            page.interaction_snapshot().focused_node(),
            page.doc.node_by_named_id("f")
        );
    }

    /// The broker's deferred loader for one image: "not yet" until it has landed.
    #[derive(Debug)]
    struct Landing {
        landed: std::sync::atomic::AtomicBool,
        png: Vec<u8>,
    }

    impl crate::net::resource_loader::ResourceLoader for Landing {
        fn load(
            &self,
            _url: &Url,
            _kind: ResourceKind,
        ) -> Result<crate::net::resource_loader::LoadedResource, crate::net::resource_loader::LoadError> {
            if !self.landed.load(std::sync::atomic::Ordering::Acquire) {
                return Err(crate::net::resource_loader::LoadError::Pending);
            }
            Ok(crate::net::resource_loader::LoadedResource {
                status: 200,
                content_type: Some("image/png".into()),
                body: self.png.clone().into(),
                final_url: None,
            })
        }
    }

    /// Fills every tile, so a pass ships what it rasterized.
    struct Solid;

    impl Rasterable for Solid {
        fn rasterize(
            &self,
            tile: &gosub_render_pipeline::tiler::Tile,
            _scale: f64,
            store: &mut gosub_render_pipeline::common::texture_store::TextureStore,
            _media: &gosub_render_pipeline::common::media::MediaStore,
        ) -> Option<gosub_render_pipeline::common::texture::TextureId> {
            let (w, h) = (tile.rect.width as usize, tile.rect.height as usize);
            Some(store.add(
                w,
                h,
                vec![0xFF; w * h * 4],
                gosub_render_pipeline::render::backend::PixelFormat::PreMulArgb32,
            ))
        }
    }

    /// Sizes each tile as the CPU rasterizers do at the scale it is given, and keeps the scale.
    struct ScaleRecorder(Arc<Mutex<Vec<f64>>>);

    impl Rasterable for ScaleRecorder {
        fn rasterize(
            &self,
            tile: &gosub_render_pipeline::tiler::Tile,
            scale: f64,
            store: &mut gosub_render_pipeline::common::texture_store::TextureStore,
            _media: &gosub_render_pipeline::common::media::MediaStore,
        ) -> Option<gosub_render_pipeline::common::texture::TextureId> {
            self.0.lock().push(scale);
            let r = tile.rect;
            let (_, _, w, h) =
                gosub_render_pipeline::render::backend::tile_device_rect(r.x, r.y, r.width, r.height, scale);
            let (w, h) = (w as usize, h as usize);
            Some(store.add(
                w,
                h,
                vec![0xFF; w * h * 4],
                gosub_render_pipeline::render::backend::PixelFormat::PreMulArgb32,
            ))
        }
    }

    /// A renderer draws a page's tiles at the scale the broker sent for its tab, which need not
    /// be a whole number, and at the new one a resize brings.
    #[test]
    fn tiles_are_drawn_at_the_tabs_scale() {
        let (mut page, _) = page_at("<!DOCTYPE html><body style=\"margin:0\">text</body>", 1.5);
        let scales = Arc::new(Mutex::new(Vec::new()));
        page.rasterizer = Some(Box::new(ScaleRecorder(Arc::clone(&scales))));
        let widths = |pass: &RenderPass| -> Vec<u32> {
            pass.tiles
                .iter()
                .filter_map(|tile| match tile {
                    RenderedTile::Fresh { tile, .. } if tile.page_y == 0.0 => Some(tile.width),
                    _ => None,
                })
                .collect()
        };
        let first = page.render(Some((0.0, 0.0)), &HashSet::new());
        assert!(!scales.lock().is_empty());
        assert!(scales.lock().iter().all(|&s| s == 1.5), "{:?}", scales.lock());
        assert!(widths(&first).contains(&384), "{:?}", widths(&first));
        assert_eq!(media_environment().device_pixel_ratio, 1.5);

        scales.lock().clear();
        let out = page.resize((800.0, 600.0), 1.1, MediaPrefs::default(), (0.0, 0.0), &HashSet::new());
        assert!(scales.lock().iter().all(|&s| s == 1.1), "{:?}", scales.lock());
        assert!(widths(&out.pass).contains(&281), "{:?}", widths(&out.pass));
        apply_media_prefs(1.0, MediaPrefs::default());
    }

    /// Tiles the broker kept from a render at 2 are not the tiles of the same page at 1, though a
    /// box on whole CSS px paints the same commands at both: a resize to 1 that names them all
    /// draws every tile again, at 256 px, and ships none as unchanged.
    #[test]
    fn tiles_kept_at_another_scale_are_drawn_again() {
        let (mut page, _) = page_at(
            "<!DOCTYPE html><body style=\"margin:0\"><div style=\"width:512px;height:256px;background:red\"></div></body>",
            2.0,
        );
        page.rasterizer = Some(Box::new(ScaleRecorder(Default::default())));
        let first = page.render(Some((0.0, 0.0)), &HashSet::new());
        let kept: HashSet<u64> = first
            .tiles
            .iter()
            .map(|tile| match tile {
                RenderedTile::Fresh { hash, .. } | RenderedTile::Unchanged { hash, .. } => *hash,
            })
            .collect();
        assert!(!kept.is_empty());

        let out = page.resize((800.0, 600.0), 1.0, MediaPrefs::default(), (0.0, 0.0), &kept);
        let unchanged = out
            .pass
            .tiles
            .iter()
            .filter(|tile| matches!(tile, RenderedTile::Unchanged { .. }))
            .count();
        assert_eq!(unchanged, 0);
        assert!(out.pass.tiles.iter().any(|tile| matches!(
            tile,
            RenderedTile::Fresh { tile, .. } if tile.page_y == 0.0 && tile.width == 256
        )));
        apply_media_prefs(1.0, MediaPrefs::default());
    }

    /// At 1.1 the tile at page x 512 starts at device px 563, CSS 511.82. A link 511.9 px wide
    /// paints into that column, so a hover on it ships that tile again; at 1 it does not.
    #[test]
    fn a_hover_repaints_the_tile_whose_first_column_it_reaches() {
        let shipped = |scale: f64| {
            let (mut page, _) = page_at(
                "<!DOCTYPE html><style>a:hover { background: red }</style><body style=\"margin:0\">\
                 <a id=\"l\" href=\"https://example.com\" style=\"display:block;width:511.9px;height:100px\">x</a></body>",
                scale,
            );
            page.rasterizer = Some(Box::new(ScaleRecorder(Default::default())));
            page.render(Some((0.0, 0.0)), &HashSet::new());
            let link = page.doc.node_by_named_id("l").expect("#l");
            let pass = page.hover(Some(link.into()));
            let mut xs: Vec<f64> = pass
                .tiles
                .iter()
                .filter_map(|tile| match tile {
                    RenderedTile::Fresh { tile, .. } if tile.page_y == 0.0 => Some(tile.page_x),
                    _ => None,
                })
                .collect();
            xs.sort_by(f64::total_cmp);
            xs
        };
        assert_eq!(shipped(1.1), vec![0.0, 256.0, 512.0]);
        assert_eq!(shipped(1.0), vec![0.0, 256.0]);
        apply_media_prefs(1.0, MediaPrefs::default());
    }

    /// Ten boxes with a `hairline` border top and bottom: a device pixel each, so the page is
    /// 20 px tall at ratio 1 and 10 at ratio 2.
    const HAIRLINES: &str = "<!DOCTYPE html><body style=\"margin:0\"><style>div { border-top: hairline solid; \
        border-bottom: hairline solid }</style><div></div><div></div><div></div><div></div><div></div>\
        <div></div><div></div><div></div><div></div><div></div></body>";

    /// A zoom that changes nothing but the ratio the page sees styles it again: `hairline` comes
    /// out as on a page built at the new ratio, though no media query flips. Also when the
    /// ratio is the one the request carries, apart from a raster scale held to 4.
    #[test]
    fn a_ratio_change_alone_styles_the_page_again() {
        let height = |pass: &RenderPass| pass.summary.page_height;
        let (mut at_two, _) = page_at(HAIRLINES, 2.0);
        let built_at_two = height(&at_two.render(Some((0.0, 0.0)), &HashSet::new()));
        let (mut at_one, _) = page_at(HAIRLINES, 1.0);
        let built_at_one = height(&at_one.render(Some((0.0, 0.0)), &HashSet::new()));
        assert_ne!(built_at_one, built_at_two);

        let resized = at_one.resize((800.0, 600.0), 2.0, MediaPrefs::default(), (0.0, 0.0), &HashSet::new());
        assert_eq!(height(&resized.pass), built_at_two);

        let (mut at_six, _) = page_at(HAIRLINES, 6.0);
        let built_at_six = height(&at_six.render(Some((0.0, 0.0)), &HashSet::new()));
        let six = MediaPrefs {
            device_pixel_ratio: Some(6.0),
            ..MediaPrefs::default()
        };
        let resized = at_two.resize((800.0, 600.0), 4.0, six, (0.0, 0.0), &HashSet::new());
        assert_eq!(height(&resized.pass), built_at_six);
        assert_eq!(media_environment().device_pixel_ratio, 6.0);
        apply_media_prefs(1.0, MediaPrefs::default());
    }

    /// `html` built as a renderer builds it, its images still on their way.
    fn page_waiting_for_an_image(html: &str) -> (RetainedPage<crate::html::DefaultRenderConfig>, Arc<Landing>) {
        page_at(html, 1.0)
    }

    /// As [`page_waiting_for_an_image`], drawn at `dpr`.
    fn page_at(html: &str, dpr: f64) -> (RetainedPage<crate::html::DefaultRenderConfig>, Arc<Landing>) {
        use crate::html::{DefaultRenderConfig, RenderConfiguration};
        use crate::net::resource_loader::{LoaderMediaSource, ResourceLoader};
        type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;

        let mut png = Vec::new();
        image::RgbaImage::from_pixel(10, 400, image::Rgba([200, 0, 0, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode");
        let loader = Arc::new(Landing {
            landed: Default::default(),
            png,
        });
        let media_store = Arc::new(gosub_render_pipeline::common::media::MediaStore::new());
        media_store.set_source(Arc::new(LoaderMediaSource::new(
            Arc::clone(&loader) as Arc<dyn ResourceLoader>
        )));
        media_store.set_synchronous_fetch(true);
        let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(Fonts::default()));
        let page = RetainedPage::<DefaultRenderConfig>::build(
            PageRequest {
                html,
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 600.0,
                known_tiles: &HashSet::new(),
                hovered_node: None,
                dpr,
                media: MediaPrefs::default(),
            },
            fonts,
            media_store,
            Arc::clone(&loader) as Arc<dyn ResourceLoader>,
        );
        (page, loader)
    }

    /// An image that was still on its way when the page was built lands, and the page is laid
    /// out again around it: the focus stays where the user put it, autofocus does not run
    /// again, and the image takes its room.
    #[test]
    fn a_landed_image_keeps_the_users_focus() {
        let (mut page, loader) = page_waiting_for_an_image(
            "<!DOCTYPE html><body style=\"margin:0\"><input id=\"a\" autofocus><input id=\"b\"><br>\
<img src=\"https://example.test/tall.png\"></body>",
        );
        let known = HashSet::new();
        assert!(page.flush_autofocus().is_some());
        page.render(Some((0.0, 0.0)), &known);
        let before = page.page_height;
        let b = page.doc.node_by_named_id("b");
        assert!(page.with_input(|input, host| input.set_focus(host, b, true)));

        loader.landed.store(true, std::sync::atomic::Ordering::Release);
        let out = page.media_landed((0.0, 0.0), &known);
        assert!(out.relayouted);
        assert!(out.effects.is_empty(), "{:?}", out.effects);
        assert_eq!(
            page.interaction_snapshot().focused_node(),
            b,
            "the focus went back to the autofocus field"
        );
        // It takes the room it would have had from the start: the same page with the image's
        // size fixed in its attributes.
        let (mut fixed, _) = page_waiting_for_an_image(
            "<!DOCTYPE html><body style=\"margin:0\"><input id=\"a\" autofocus><input id=\"b\"><br>\
<img src=\"https://example.test/tall.png\" width=\"10\" height=\"400\"></body>",
        );
        fixed.render(Some((0.0, 0.0)), &known);
        assert!(
            page.page_height > before && (page.page_height - fixed.page_height).abs() < 0.5,
            "the image took no room: {before} -> {}, where {}",
            page.page_height,
            fixed.page_height
        );
    }

    /// An image whose size the page fixed lands without moving a box: its tile still paints
    /// it, so it travels again rather than being taken for the placeholder the broker holds.
    #[test]
    fn a_landed_image_of_fixed_size_is_shipped() {
        let (mut page, loader) = page_waiting_for_an_image(
            "<!DOCTYPE html><body style=\"margin:0\">\
<img src=\"https://example.test/tall.png\" width=\"10\" height=\"400\"></body>",
        );
        let hash = |tile: &RenderedTile| match tile {
            RenderedTile::Fresh { hash, .. } | RenderedTile::Unchanged { hash, .. } => *hash,
        };
        page.rasterizer = Some(Box::new(Solid));
        let first = page.render(Some((0.0, 0.0)), &HashSet::new());
        let held: HashSet<u64> = first.tiles.iter().map(hash).collect();
        assert!(!held.is_empty());
        let before = page.page_height;
        let still_waiting = page.media_landed((0.0, 0.0), &held);
        assert!(
            still_waiting.pass.tiles.iter().all(|tile| held.contains(&hash(tile))),
            "nothing changed yet"
        );

        loader.landed.store(true, std::sync::atomic::Ordering::Release);
        let out = page.media_landed((0.0, 0.0), &held);
        assert_eq!(page.page_height, before, "a fixed size moves nothing");
        assert!(
            out.pass.tiles.iter().any(|tile| !held.contains(&hash(tile))),
            "every tile was taken for one the broker held"
        );
    }
}
