pub mod commands;
pub mod shape_cache;
pub mod text_field;
pub mod text_overflow;

use crate::common::browser_state::{BrowserState, WireframeState};
use crate::common::document::node::NodeId;
use gosub_interface::style::{
    Anchor, BackgroundBox, BackgroundImage, BackgroundRepeat, BackgroundSize, BackgroundTile, BorderCollapse,
    BorderStyle as CssBorderStyle, Color as CssColor, ComputedStyle, Display, EmptyCells,
    LinearGradient as CssLinearGradient, ObjectFit, OverflowWrap, Position, Prop, WordBreak,
};

/// Which colour of a [`ComputedStyle`] a brush is made from. A function pointer rather than a
/// property id: the field is the property, now that the style is a struct.
type ColorOf = fn(&ComputedStyle) -> CssColor;

use crate::common::font::{FontAlignment, FontInfo};
use crate::common::geo::Rect;
use crate::common::media::MediaStore;
use crate::layering::clip::{self, Step};
use crate::layering::layer::LayerList;
use crate::layouter::{
    fraction_between, BackgroundMedia, CollapsedCellBorders, ElementContext, ElementContextFormControl,
    ElementContextSelectPopup, FormControl, LayoutElementId, LayoutElementNode, MeterLevel, PopupRow,
};
use crate::painter::commands::border::{Border, BorderStyle};
use crate::painter::commands::brush::Brush;
use crate::painter::commands::color::Color;
use crate::painter::commands::gradient::{ColorStop, Gradient, LinearGradient, Tiling};
use crate::painter::commands::rectangle::{BlendMode, Radius, Rectangle};
use crate::painter::commands::shadow::{RoundedRect, Shadow};
use crate::painter::commands::text::{Text, TextDecoration, TextShadow};
use crate::painter::commands::PaintCommand;
use crate::painter::shape_cache::ShapeCache;
use crate::render::backend::TileAnchor;
use crate::tiler::TiledLayoutElement;
use gosub_interface::document::ControlEditState;
use gosub_interface::font::FontStyle;
use gosub_interface::font_system::{FontStretch, FontSystem, FontWeight, ShapedText, TextAlign, TextStyle};
use gosub_interface::used;
use gosub_lattice::{BorderOwner, EdgeSegment, Side};
use gosub_shared::microsyntax::parse_floating_point_number;
use parking_lot::Mutex;
use std::sync::Arc;

/// A whole-viewport paint command list for the GPU-scene path, translated by a backend's `render`
/// into its native scene. Replaces the tile/rasterize/composite stages for GPU backends.
pub struct PaintScene {
    /// Paint order, bottom layer first.
    pub commands: Vec<PaintCommand>,
    pub media_store: Arc<MediaStore>,
    /// Full laid-out page height in CSS pixels (for scroll clamping on the host).
    pub page_height: f64,
}

/// The same [`TextStyle`] mapping the layouter measured with, so shaping reproduces its box.
///
/// Start-aligned text wraps at the layouter's container width to reproduce its line breaks (a
/// fragment can carry a whole multi-line paragraph). Center/End/Justify wrap at the fragment's
/// own box instead - glyphs shifted outside it would land in tiles that never repaint the command.
fn paint_text_style(font_info: &FontInfo, rect_width: f64, available_width: f64) -> TextStyle {
    let align = match font_info.alignment {
        FontAlignment::Start => TextAlign::Start,
        FontAlignment::Center => TextAlign::Center,
        FontAlignment::End => TextAlign::End,
        FontAlignment::Justify => TextAlign::Justify,
    };
    let max_width = match align {
        TextAlign::Start => available_width.max(rect_width).max(1.0) as f32,
        _ => rect_width.max(1.0) as f32,
    };
    TextStyle {
        family: font_info.family.clone(),
        size: font_info.size as f32,
        weight: FontWeight(font_info.weight.clamp(1, 1000) as u16),
        style: if font_info.slant != 0 {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        },
        stretch: FontStretch::NORMAL,
        line_height: font_info.line_height.map(|v| v as f32),
        letter_spacing: font_info.letter_spacing as f32,
        max_width: Some(max_width),
        align,
        word_break: font_info.word_break,
        overflow_wrap: font_info.overflow_wrap,
        // Paint commands are in CSS pixels; DPI scaling is applied later in the pipeline.
        display_scale: 1.0,
    }
}

/// Turns the layout tree into paint commands for the renderer.
pub struct Painter {
    layer_list: Arc<LayerList>,
    /// The same instance the layouter measured with; text is shaped here once at command-build
    /// time. `None` (e.g. the null backend) yields empty glyph runs, drawable only by
    /// engine-native text rasterizers.
    font_system: Option<Arc<Mutex<dyn FontSystem>>>,
    /// Commands per element for this paint pass. An element straddling several tiles is asked for
    /// its commands once per tile; they don't depend on the tile (page coordinates), and shaping
    /// a textarea's text six times per keystroke is what made typing feel slow.
    memo: Mutex<std::collections::HashMap<LayoutElementId, Vec<PaintCommand>>>,
    /// Shaped runs shared with the passes before and after this one. The per-pass `memo` above
    /// stops at the pass boundary, and a scrolling page keeps handing the next pass the runs at
    /// the window edge that the last one already shaped. `None` when the caller has no grid to
    /// hang a cache on (a one-shot whole-page paint), and then every run is shaped here.
    shape_cache: Option<Arc<ShapeCache>>,
    /// Device px per CSS px the tiles are rasterized at; box edges snap to its pixel grid.
    scale: f64,
}

impl Painter {
    pub fn new(layer_list: Arc<LayerList>, font_system: Option<Arc<Mutex<dyn FontSystem>>>) -> Painter {
        Painter {
            layer_list,
            font_system,
            memo: Mutex::new(std::collections::HashMap::new()),
            shape_cache: None,
            scale: crate::render::default_raster_scale(),
        }
    }

    /// Snap to the pixel grid of tiles rasterized at `scale` device px per CSS px, rather than
    /// the process-wide default. Not held to the tab's range: a zoom tile is drawn at the zoom
    /// on top of it. A scale that is not finite or not above 0 keeps the default.
    #[must_use]
    pub fn with_scale(mut self, scale: f64) -> Painter {
        if scale.is_finite() && scale > 0.0 {
            self.scale = scale;
        }
        self
    }

    /// Share `cache` with the other passes over the same tile grid, so a run at the window edge
    /// is shaped by the first pass that reaches it and read by the rest.
    #[must_use]
    pub fn with_shape_cache(mut self, cache: Arc<ShapeCache>) -> Painter {
        self.shape_cache = Some(cache);
        self
    }

    /// Shape `text` into the positioned glyph runs a glyph-based rasterizer will paint.
    ///
    /// Shared rather than copied: the same run reaches every tile the element covers, and with a
    /// grid cache every pass over those tiles as well.
    fn shape_text(&self, text: &str, font_info: &FontInfo, rect_width: f64, available_width: f64) -> Arc<ShapedText> {
        let Some(ref fs) = self.font_system else {
            return Arc::new(ShapedText::empty());
        };
        if text.is_empty() || font_info.size <= 0.0 {
            return Arc::new(ShapedText::empty());
        }
        let style = paint_text_style(font_info, rect_width, available_width);
        match self.shape_cache {
            Some(ref cache) => cache.get_or_shape(text, &style, || fs.lock().shape(text, &style)),
            None => Arc::new(fs.lock().shape(text, &style)),
        }
    }

    /// The advance of `text` on one unbroken line, measured as the layouter measures.
    fn advance(&self, text: &str, font_info: &FontInfo) -> f64 {
        let Some(ref fs) = self.font_system else {
            return 0.0;
        };
        crate::layouter::text::get_text_layout(text, font_info, 1_000_000_000.0, &mut *fs.lock())
            .map_or(0.0, |dimension| dimension.width)
    }

    pub fn paint(&self, element: &TiledLayoutElement, state: &BrowserState) -> Vec<PaintCommand> {
        if let Some(cmds) = self.memo.lock().get(&element.id) {
            return cmds.clone();
        }
        let cmds = self.paint_element(element.id, state);
        self.memo.lock().insert(element.id, cmds.clone());
        cmds
    }

    /// Flattens every element into one command list, in z-order (`layer_ids`) then paint order
    /// (`layer.elements`) - matching the tiler's z-ordering. For GPU-scene backends that render
    /// the whole viewport in one pass.
    pub fn paint_all(&self, state: &BrowserState) -> Vec<PaintCommand> {
        let mut out = Vec::new();
        let layer_ids = self.layer_list.layer_ids.read();
        let layers = self.layer_list.layers.read();
        for layer_id in layer_ids.iter() {
            let Some(layer) = layers.get(layer_id) else {
                continue;
            };
            // A promoted layer (faded by group opacity, or pinned/sticky) becomes a compositing
            // group the scene backend fades + positions as a unit. The base scroll layer at full
            // opacity needs no wrapper.
            let promoted = layer.opacity < 1.0 || !matches!(layer.anchor, TileAnchor::Scroll);
            if promoted {
                out.push(PaintCommand::PushLayer {
                    opacity: layer.opacity,
                    anchor: layer.anchor,
                });
            }
            for &element_id in &layer.elements {
                out.extend(self.paint_element(element_id, state));
            }
            if promoted {
                out.push(PaintCommand::PopLayer);
            }
        }
        out
    }

    pub fn paint_element(&self, element_id: LayoutElementId, state: &BrowserState) -> Vec<PaintCommand> {
        let mut commands = Vec::new();

        let Some(layout_element) = self.layer_list.layout_tree.get_node_by_id(element_id) else {
            return Vec::new();
        };
        let dom_node_id = layout_element.dom_node_id;

        if state.debug_hover && state.current_hovered_element == Some(layout_element.id) {
            commands.extend(self.generate_boxmodel_commands(layout_element));
        }

        // A `visibility: hidden` box keeps its place in layout and paints nothing of its own.
        // Its children are elements of their own: they inherit the hidden and stay unpainted,
        // unless one says `visible` again outside any `force-hidden` box.
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let visible = doc.computed_style(dom_node_id).is_visible();

        // An ancestor's `overflow`, and its own or an ancestor's `clip`/`clip-path`, clip the element's
        // own paint, and its own and its ancestors' transforms move it; the debug overlays stay
        // whole and in place. A clip in page coordinates snaps as the boxes it cuts do; one after
        // a transform is in the transformed box's own coordinates, where a fraction of a pixel can
        // be many device pixels, so it keeps its exact bounds.
        let placement = self.layer_list.placement(element_id);
        let clipped = |own: Vec<PaintCommand>| match placement {
            None => own,
            Some(_) if own.is_empty() => own,
            Some(placement) if placement.is_empty() => Vec::new(),
            Some(placement) => {
                let steps = placement.steps.iter().copied().chain(placement.clip.map(Step::Clip));
                let mut out = Vec::with_capacity(own.len() + 2 * (placement.steps.len() + 1));
                let mut pops = Vec::new();
                let mut transformed = false;
                for step in steps {
                    match step {
                        Step::Clip(rect) => {
                            let rect = if transformed {
                                rect
                            } else {
                                snap_to_pixels(rect, self.scale)
                            };
                            out.push(PaintCommand::PushClip(rect));
                            pops.push(PaintCommand::PopClip);
                        }
                        Step::Transform(transform) => {
                            transformed = true;
                            out.push(PaintCommand::PushTransform(transform));
                            pops.push(PaintCommand::PopTransform);
                        }
                    }
                }
                out.extend(own);
                out.extend(pops.into_iter().rev());
                out
            }
        };

        match state.wireframed {
            WireframeState::Only => {
                commands.extend(self.generate_wireframe_commands(layout_element));
            }
            WireframeState::Both => {
                if visible {
                    commands.extend(clipped(self.generate_element_commands(layout_element, dom_node_id)));
                }
                commands.extend(self.generate_wireframe_commands(layout_element));
            }
            WireframeState::None => {
                if visible {
                    commands.extend(clipped(self.generate_element_commands(layout_element, dom_node_id)));
                }
            }
        }

        if state.debug_table_cells {
            commands.extend(self.generate_table_debug_commands(layout_element, dom_node_id));
        }

        commands
    }

    fn get_brush(&self, node_id: NodeId, color_of: ColorOf, _default: Brush) -> Brush {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let color = color_of(&doc.computed_style(node_id));
        let brush = Brush::solid(Color::from_rgba8(color.r, color.g, color.b, color.a));
        self.apply_opacity(node_id, brush)
    }

    /// The node's `text-shadow`s with their colours settled: `currentColor` is its `color`, and
    /// its `opacity` fades them as it fades the text.
    fn text_shadows(&self, node_id: NodeId) -> Arc<[TextShadow]> {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let style = doc.computed_style(node_id);
        if style.inherited.text_shadows.is_empty() {
            return Arc::new([]);
        }
        let current = style.inherited.color;
        style
            .inherited
            .text_shadows
            .iter()
            .filter_map(|shadow| {
                let c = shadow.color.unwrap_or(current);
                let brush = self.apply_opacity(node_id, Brush::solid(Color::from_rgba8(c.r, c.g, c.b, c.a)));
                let Brush::Solid(color) = brush else {
                    return None;
                };
                (color.a() > 0.0).then_some(TextShadow {
                    offset_x: f64::from(shadow.offset_x),
                    offset_y: f64::from(shadow.offset_y),
                    blur: f64::from(shadow.blur),
                    color,
                })
            })
            .collect()
    }

    /// Scales a brush's alpha by the element's `opacity`. Per-element approximation - no group
    /// compositing with descendants; exact for leaf boxes, approximate otherwise.
    fn apply_opacity(&self, node_id: NodeId, brush: Brush) -> Brush {
        // Elements promoted into an opacity compositing group are faded as a whole layer at
        // composite time; applying opacity per-element here too would darken them twice.
        if self.layer_list.is_opacity_grouped(node_id) {
            return brush;
        }

        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let opacity = doc.computed_style(node_id).box_group.opacity;
        if opacity >= 1.0 {
            return brush;
        }
        let op = opacity.clamp(0.0, 1.0);
        match brush {
            Brush::Solid(c) => Brush::Solid(Color::from_rgba(c.r(), c.g(), c.b(), c.a() * op)),
            // Gradient/image opacity (true group compositing) is not yet modelled.
            other => other,
        }
    }

    /// How the node's text draws its underline and line-through: the decorating box's colour,
    /// faded by `opacity` as the text is, thickness and underline offset.
    fn text_decoration(&self, node_id: NodeId) -> TextDecoration {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let style = doc.computed_style(node_id);
        let c = style.inherited.text_decoration_color;
        let color = match self.apply_opacity(node_id, Brush::solid(Color::from_rgba8(c.r, c.g, c.b, c.a))) {
            Brush::Solid(color) => Some(color),
            _ => None,
        };
        TextDecoration {
            color,
            thickness: style.inherited.text_decoration_thickness,
            underline_offset: style.inherited.text_underline_offset,
        }
    }

    /// The element's CSS `mix-blend-mode`. Blends against whatever is already painted beneath it
    /// (tile content for canvas backends, the scene for Vello) - stacking-context isolation is
    /// not modelled.
    fn mix_blend_mode(&self, node_id: NodeId) -> BlendMode {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        BlendMode::from_css_keyword(&doc.computed_style(node_id).box_group.mix_blend_mode)
    }

    /// Base fill plus overlay `background-image` gradient layers to paint on top, back-to-front.
    /// The base fill paints over the colour's clip box, each overlay over its own.
    ///
    /// A lone gradient that is one tile over the colour's clip box, and under any image, becomes
    /// the base brush directly, so border/radius decorate the same rect. Multiple or tiled layers
    /// instead stack as separate rects over `background-color`.
    fn background_fill(&self, node_id: NodeId, areas: &BackgroundAreas) -> (Brush, Vec<GradientLayer>) {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let style = doc.computed_style(node_id);
        let url_index = style
            .background
            .layers
            .iter()
            .position(|layer| matches!(layer.image, BackgroundImage::Url(_)));
        let layers: Vec<GradientLayer> = style
            .background
            .layers
            .iter()
            .enumerate()
            .filter_map(|(index, layer)| match &layer.image {
                BackgroundImage::Linear(gradient) => {
                    let area = areas.clip(layer.tile.clip);
                    let gradient = gradient_layer(gradient, &layer.tile, areas.origin(layer.tile.origin), area)?;
                    let above_image = url_index.is_some_and(|url| index < url);
                    Some(GradientLayer {
                        area,
                        gradient,
                        above_image,
                    })
                }
                BackgroundImage::None | BackgroundImage::Url(_) | BackgroundImage::Other => None,
            })
            .collect();
        let color = self.get_brush(
            node_id,
            |style| style.background.color,
            Brush::solid(Color::TRANSPARENT),
        );
        let color_area = areas.clip(style.background.clip);
        match layers.as_slice() {
            [] => (color, Vec::new()),
            [GradientLayer {
                area,
                gradient: Gradient::Linear(g),
                above_image: false,
            }] if g.tiling.is_none() && *area == color_area && style.background.color.a == 0 => {
                (Brush::gradient(Gradient::Linear(g.clone())), Vec::new())
            }
            _ => (color, layers),
        }
    }

    /// An element's backgrounds back to front: the colour, then the layers, the first listed on
    /// top - the gradients listed after the `url()` image, `media` (that image), then those listed
    /// before it - and, with `with_border`, the border once over them all. Without it a
    /// transparent colour paints nothing. A collapsed cell paints no border: the table's border
    /// overlay paints it, after all table content.
    fn background_commands(
        &self,
        layout_element: &LayoutElementNode,
        dom_node_id: NodeId,
        media: Option<BackgroundMedia>,
        with_border: bool,
    ) -> Vec<PaintCommand> {
        let areas = BackgroundAreas::of(layout_element, self.scale);
        let (brush, layers) = self.background_fill(dom_node_id, &areas);
        let collapsed = layout_element.collapsed_borders.is_some();
        let layered = media.is_some() || !layers.is_empty();
        let mut commands = Vec::new();
        if with_border || !matches!(&brush, Brush::Solid(c) if c.a() == 0.0) {
            // With layers over the colour, the border waits until they are painted.
            commands.extend(self.background_color_commands(
                dom_node_id,
                &areas,
                brush,
                collapsed,
                with_border && !layered,
            ));
        }
        let blend = self.mix_blend_mode(dom_node_id);
        let (above, below): (Vec<_>, Vec<_>) = layers.into_iter().partition(|layer| layer.above_image);
        let gradients = |layers: Vec<GradientLayer>| {
            layers.into_iter().rev().map(|layer| {
                let r = Rectangle::new(layer.area)
                    .with_background(Brush::gradient(layer.gradient))
                    .with_blend_mode(blend);
                PaintCommand::rectangle(self.round_background_layer(dom_node_id, r, &areas, collapsed))
            })
        };
        commands.extend(gradients(below));
        if let Some(bg) = media {
            commands.extend(self.background_media_commands(bg, layout_element, dom_node_id));
        }
        commands.extend(gradients(above));
        if with_border && layered {
            commands.extend(self.border_commands(dom_node_id, &areas, collapsed));
        }
        commands
    }

    /// The background colour (or the brush that stands in for it) over the colour's clip box,
    /// and, with `with_border`, the element's border over it. Clipped to the border box, one rect
    /// carries both; clipped inside it, the colour follows the inner radii and the border comes
    /// on a rect of its own. A collapsed cell gets no border here: the table's border overlay
    /// paints it.
    fn background_color_commands(
        &self,
        node_id: NodeId,
        areas: &BackgroundAreas,
        brush: Brush,
        collapsed: bool,
        with_border: bool,
    ) -> Vec<PaintCommand> {
        let clip = self
            .layer_list
            .layout_tree
            .render_tree
            .doc
            .computed_style(node_id)
            .background
            .clip;
        let r = Rectangle::new(areas.clip(clip))
            .with_background(brush)
            .with_blend_mode(self.mix_blend_mode(node_id));
        if with_border && clip == BackgroundBox::BorderBox && !collapsed {
            return vec![PaintCommand::rectangle(
                self.decorate_with_border_and_radius(node_id, r),
            )];
        }
        let mut commands = vec![PaintCommand::rectangle(
            self.round_background_layer(node_id, r, areas, collapsed),
        )];
        if with_border {
            commands.extend(self.border_commands(node_id, areas, collapsed));
        }
        commands
    }

    /// The element's border alone, over its backgrounds. None for a collapsed cell or table part,
    /// whose border the table's cells and border overlay paint.
    fn border_commands(&self, node_id: NodeId, areas: &BackgroundAreas, collapsed: bool) -> Option<PaintCommand> {
        let painted_here = !collapsed && !self.is_collapsed_table_part(node_id);
        (painted_here && self.has_border(node_id)).then(|| {
            PaintCommand::rectangle(self.decorate_with_border_and_radius(node_id, Rectangle::new(areas.border)))
        })
    }

    /// A background layer's rect, rounded as the box it is clipped to: the border box's radii, or
    /// inside it the inner radii (css-backgrounds-3 §5.3). It carries no border; that is painted
    /// once, over every layer.
    fn round_background_layer(
        &self,
        node_id: NodeId,
        r: Rectangle,
        areas: &BackgroundAreas,
        collapsed: bool,
    ) -> Rectangle {
        if collapsed || self.is_collapsed_table_part(node_id) {
            return r;
        }
        let style = self.layer_list.layout_tree.render_tree.doc.computed_style(node_id);
        let [tl, tr, br, bl] = inner_radii(&style.border, areas.border, r.rect());
        if [tl, tr, br, bl].iter().any(|radius| radius.x > 0.0 || radius.y > 0.0) {
            r.with_radius_tlrb(tl, tr, br, bl)
        } else {
            r
        }
    }

    /// Paints an image's `alt` text inside its box. `icon_offset_x` is the width taken by a
    /// broken-image icon at the top-left (0 if none), so the text starts past it.
    fn image_alt_command(
        &self,
        node_id: NodeId,
        alt: &str,
        border_box: Rect,
        icon_offset_x: f64,
    ) -> Option<PaintCommand> {
        const PAD: f64 = 3.0;
        let x = border_box.x + icon_offset_x + PAD;
        let y = border_box.y + PAD;
        let width = border_box.width - icon_offset_x - PAD * 2.0;
        let height = border_box.height - PAD * 2.0;
        if width <= 1.0 || height <= 1.0 {
            return None;
        }
        let rect = Rect::new(x, y, width, height);

        let font_info = self.alt_font_info(node_id);
        let brush = self.get_brush(node_id, |style| style.inherited.color, Brush::solid(Color::BLACK));
        let shaped = self.shape_text(alt, &font_info, rect.width, rect.width);
        Some(PaintCommand::text(Text::new(
            rect, alt, &font_info, brush, rect.width, shaped,
        )))
    }

    /// Minimal [`FontInfo`] for `alt` text: the element's computed family/size, start-aligned and
    /// undecorated, matching how browsers render the placeholder label.
    fn alt_font_info(&self, node_id: NodeId) -> FontInfo {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let style = doc.computed_style(node_id);
        let size = f64::from(style.inherited.font_size);
        let family = style.inherited.font_family.to_string();
        FontInfo {
            family,
            size,
            weight: 400,
            width: 100,
            slant: 0,
            line_height: None,
            letter_spacing: 0.0,
            alignment: FontAlignment::Start,
            underline: false,
            line_through: false,
            word_break: WordBreak::Normal,
            overflow_wrap: OverflowWrap::Normal,
        }
    }

    fn generate_wireframe_commands(&self, layout_element: &LayoutElementNode) -> Vec<PaintCommand> {
        let mut commands = Vec::new();

        let border = Border::new(
            1.0,
            BorderStyle::Solid,
            [
                Brush::Solid(Color::RED),
                Brush::Solid(Color::RED),
                Brush::Solid(Color::RED),
                Brush::Solid(Color::RED),
            ],
        );
        let r = Rectangle::new(layout_element.box_model.border_box).with_border(border);
        commands.push(PaintCommand::rectangle(r));

        commands
    }

    fn generate_boxmodel_commands(&self, layout_element: &LayoutElementNode) -> Vec<PaintCommand> {
        let mut commands = Vec::new();

        let brush = Brush::Solid(Color::YELLOW);
        let r = Rectangle::new(layout_element.box_model.margin_box).with_background(brush);
        commands.push(PaintCommand::rectangle(r));

        let brush = Brush::Solid(Color::GREEN);
        let r = Rectangle::new(layout_element.box_model.padding_box).with_background(brush);
        commands.push(PaintCommand::rectangle(r));

        let brush = Brush::Solid(Color::CYAN);
        let r = Rectangle::new(layout_element.box_model.content_box).with_background(brush);
        commands.push(PaintCommand::rectangle(r));

        commands
    }

    /// Overlays a colored 1px border for table-related display roles (debug only).
    fn generate_table_debug_commands(
        &self,
        layout_element: &LayoutElementNode,
        dom_node_id: NodeId,
    ) -> Vec<PaintCommand> {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let color = match doc.computed_style(dom_node_id).declared_display() {
            Some(Display::Table | Display::InlineTable) => Color::from_rgb8(255, 0, 0),
            Some(Display::TableCell) => Color::from_rgb8(0, 180, 0),
            Some(Display::TableRow) => Color::from_rgb8(0, 0, 255),
            Some(Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup) => {
                Color::from_rgb8(160, 0, 200)
            }
            Some(Display::TableCaption) => Color::from_rgb8(255, 140, 0),
            _ => return Vec::new(),
        };
        let border = Border::new(
            1.0,
            BorderStyle::Solid,
            [
                Brush::Solid(color.clone()),
                Brush::Solid(color.clone()),
                Brush::Solid(color.clone()),
                Brush::Solid(color),
            ],
        );
        let r = Rectangle::new(layout_element.box_model.border_box).with_border(border);
        vec![PaintCommand::rectangle(r)]
    }

    /// Paint commands for an element's CSS `background-image`, sized and placed in its
    /// `background-origin` box and shown in its `background-clip` box.
    /// Raster images are blitted via `Brush::image`; SVGs go through the SVG paint path
    /// (e.g. HN's `triangle.svg` votearrow), which `Brush::image` cannot render.
    fn background_media_commands(
        &self,
        bg: BackgroundMedia,
        layout_element: &LayoutElementNode,
        dom_node_id: NodeId,
    ) -> Vec<PaintCommand> {
        let areas = BackgroundAreas::of(layout_element, self.scale);
        // An SVG that could not be rasterized has no tile to place, and is stretched over the
        // border box.
        let (origin, clip) = match bg {
            BackgroundMedia::Image { layout, .. } => (layout.origin, layout.clip),
            BackgroundMedia::Svg(_) => (BackgroundBox::BorderBox, BackgroundBox::BorderBox),
        };
        match self.background_media_at(bg, areas.origin(origin), areas.clip(clip), dom_node_id) {
            None => Vec::new(),
            Some(PaintCommand::Rectangle(r)) => {
                let collapsed = layout_element.collapsed_borders.is_some();
                vec![PaintCommand::rectangle(self.round_background_layer(
                    dom_node_id,
                    r,
                    &areas,
                    collapsed,
                ))]
            }
            Some(command) => vec![command],
        }
    }

    /// `dom_node_id`'s `background-image` laid out over `origin` and shown in `clip`, without
    /// its border.
    fn background_media_at(
        &self,
        bg: BackgroundMedia,
        origin: Rect,
        clip: Rect,
        dom_node_id: NodeId,
    ) -> Option<PaintCommand> {
        match bg {
            BackgroundMedia::Image {
                media_id,
                natural,
                layout,
            } => {
                // Finalize the tile geometry now that the box is known (cover/contain need it).
                let tiling = match compute_bg_tiling(natural, &layout, origin, clip) {
                    Some(None) => return None,
                    Some(tiling) => tiling,
                    None => None,
                };
                let r = Rectangle::new(clip)
                    .with_background(Brush::image_tiled(media_id, tiling))
                    .with_blend_mode(self.mix_blend_mode(dom_node_id));
                Some(PaintCommand::rectangle(r))
            }
            BackgroundMedia::Svg(media_id) => Some(PaintCommand::svg(media_id, Rectangle::new(clip))),
        }
    }

    /// The backgrounds of the column group, column, row group and row under a table cell, back to
    /// front. A colour fills the cell; images are laid out over the part's box and show only inside
    /// the cell (css-tables-3 §5.3.2).
    fn table_layer_commands(&self, cell: &LayoutElementNode) -> Vec<PaintCommand> {
        let unsnapped = cell.box_model.border_box;
        let cell_box = snap_to_pixels(unsnapped, self.scale);
        let mut commands = Vec::new();
        for layer in &cell.table_layers {
            let area = snap_to_pixels(
                Rect::new(
                    unsnapped.x + layer.rect.x,
                    unsnapped.y + layer.rect.y,
                    layer.rect.width,
                    layer.rect.height,
                ),
                self.scale,
            );
            // A part paints as if it had no border or padding: its layers are placed over its box.
            let (brush, overlays) = self.background_fill(layer.dom_node_id, &BackgroundAreas::uniform(area));
            let mut overlays: Vec<Gradient> = overlays.into_iter().map(|layer| layer.gradient).collect();
            // A lone gradient comes back as the base brush, in place of the colour; here the
            // gradient covers the part and the colour the cell, so they are painted apart.
            let color = match brush {
                Brush::Gradient(gradient) => {
                    overlays.push(gradient);
                    let transparent = Brush::solid(Color::TRANSPARENT);
                    self.get_brush(layer.dom_node_id, |style| style.background.color, transparent)
                }
                brush => brush,
            };
            let media = layer
                .layout_id
                .and_then(|id| self.layer_list.layout_tree.get_node_by_id(id))
                .and_then(|part| part.background_media);
            let transparent = matches!(&color, Brush::Solid(c) if c.a() == 0.0);
            if transparent && overlays.is_empty() && media.is_none() {
                continue;
            }
            let blend = self.mix_blend_mode(layer.dom_node_id);
            commands.push(PaintCommand::PushClip(cell_box));
            if !transparent {
                commands.push(PaintCommand::rectangle(
                    Rectangle::new(cell_box).with_background(color).with_blend_mode(blend),
                ));
            }
            if let Some(bg) = media {
                commands.extend(self.background_media_at(bg, area, area, layer.dom_node_id));
            }
            for gradient in overlays.into_iter().rev() {
                commands.push(PaintCommand::rectangle(
                    Rectangle::new(area)
                        .with_background(Brush::gradient(gradient))
                        .with_blend_mode(blend),
                ));
            }
            commands.push(PaintCommand::PopClip);
        }
        commands
    }

    /// A table row or row group. Its background shows only under its cells, which paint it, and
    /// its border has no effect in the separated borders model (CSS 2.1 §17.5.1, §17.6.1).
    fn is_table_track_group(&self, dom_node_id: NodeId) -> bool {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        matches!(
            doc.computed_style(dom_node_id).declared_display(),
            Some(Display::TableRow | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup)
        )
    }

    /// An empty cell under `empty-cells: hide` is not rendered, as if it were `visibility:
    /// hidden`, in the separated-borders model only (css-tables-3 §5.2, §5.3.2). It is empty when
    /// nothing in it is in flow or floated; whitespace counts only where `white-space` keeps it.
    /// The borders model is the table's: past the rows and row groups, the table element, or the
    /// parent an anonymous table inherits from.
    fn is_hidden_empty_cell(&self, dom_node_id: NodeId) -> bool {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let style = doc.computed_style(dom_node_id);
        if style.declared_display() != Some(Display::TableCell) || style.inherited.empty_cells != EmptyCells::Hide {
            return false;
        }
        let mut table = doc.parent(dom_node_id);
        while let Some(id) = table.filter(|&id| self.is_table_track_group(id)) {
            table = doc.parent(id);
        }
        if table.is_some_and(|id| doc.computed_style(id).inherited.border_collapse == BorderCollapse::Collapse) {
            return false;
        }
        doc.children(dom_node_id).into_iter().all(|child| {
            let child_style = doc.computed_style(child);
            let out_of_flow = child_style.has(Prop::Position)
                && matches!(child_style.box_group.position, Position::Absolute | Position::Fixed);
            out_of_flow || doc.generates_no_table_box(child)
        })
    }

    fn generate_element_commands(&self, layout_element: &LayoutElementNode, dom_node_id: NodeId) -> Vec<PaintCommand> {
        let mut commands = Vec::new();
        let hidden_cell =
            matches!(layout_element.context, ElementContext::None) && self.is_hidden_empty_cell(dom_node_id);

        // A run of text has no box of its own to cast a shadow, the popup is not the select, and
        // the table's border overlay paints its cells' borders, not the table.
        let (outer_shadows, mut inset_shadows) = match layout_element.context {
            ElementContext::Text(_) | ElementContext::SelectPopup(_) | ElementContext::TableBorderOverlay(_) => {
                (None, None)
            }
            _ if hidden_cell => (None, None),
            _ => self.shadow_commands(layout_element, dom_node_id),
        };
        commands.extend(outer_shadows);

        // CSS background-image. For plain block elements (`None` context) it is painted just
        // after the background-color in that branch below (correct CSS layering). For
        // replaced/text content we paint it first so the element's own content stays on top.
        let bg_media = layout_element.background_media;
        if let Some(bg) = bg_media {
            if !matches!(layout_element.context, ElementContext::None) {
                commands.extend(self.background_media_commands(bg, layout_element, dom_node_id));
            }
        }

        match &layout_element.context {
            ElementContext::Text(ctx) => {
                // A text node's own style inherits `color` from its style parent, which is not
                // its box parent when that is a `display: contents` element or a slot.
                let brush = self.get_brush(dom_node_id, |style| style.inherited.color, Brush::solid(Color::BLACK));
                let brush = self.apply_opacity(dom_node_id, brush);

                let r = layout_element.box_model.content_box;
                let avail_w = if ctx.available_width > 0.0 {
                    ctx.available_width
                } else {
                    1_000_000_000.0
                };
                let shaped = self.shape_text(&ctx.text, &ctx.font_info, r.width, avail_w);
                // The ellipsis marks a line cut at the edge. A run that wrapped onto several lines
                // and is still too wide has a word that overflows one of them; cutting it as if it
                // were one line would drop every line after the first.
                let one_line = shaped.height <= shaped.line_height * 1.5;
                let cut = text_overflow::ellipsis_edge(&self.layer_list.layout_tree, layout_element)
                    .filter(|_| one_line)
                    .map_or(text_overflow::Cut::Whole, |edge| {
                        text_overflow::cut(&ctx.text, r.x, r.width, edge, |text| self.advance(text, &ctx.font_info))
                    });
                let shadows = self.text_shadows(dom_node_id);
                match cut {
                    text_overflow::Cut::Whole => {
                        let t = Text::new(r, &ctx.text, &ctx.font_info, brush, avail_w, shaped)
                            .with_decoration(self.text_decoration(dom_node_id));
                        commands.push(PaintCommand::text(t.with_shadows(shadows)));
                    }
                    text_overflow::Cut::Hidden => {}
                    text_overflow::Cut::Ellipsis(text) => {
                        let shaped = self.shape_text(&text, &ctx.font_info, r.width, avail_w);
                        let t = Text::new(r, &text, &ctx.font_info, brush, avail_w, shaped)
                            .with_decoration(self.text_decoration(dom_node_id));
                        commands.push(PaintCommand::text(t.with_shadows(shadows)));
                    }
                }
            }
            ElementContext::Svg(svg_ctx) => {
                let border_box = snap_to_pixels(layout_element.box_model.border_box, self.scale);
                commands.extend(inset_shadows.take());
                commands.push(PaintCommand::svg(svg_ctx.media_id, Rectangle::new(border_box)));
                // The SVG painter doesn't draw the element's CSS border/radius, so emit it as a
                // separate border-only rectangle painted on top of the icon (e.g. the HN logo's
                // `border:1px white solid`).
                if self.has_border(dom_node_id) {
                    let r = self.decorate_with_border_and_radius(dom_node_id, Rectangle::new(border_box));
                    commands.push(PaintCommand::rectangle(r));
                }
            }
            ElementContext::Image(image_ctx) => {
                let border_box = snap_to_pixels(layout_element.box_model.border_box, self.scale);
                let blend = self.mix_blend_mode(dom_node_id);

                // CSS paints background-color behind the (possibly transparent) replaced content,
                // e.g. a transparent PNG on `<img style="background:#3a7">` shows green through.
                // The image paints its own border, over the image.
                commands.extend(self.background_commands(layout_element, dom_node_id, None, false));

                // An inset shadow sits over the background and under the image.
                commands.extend(inset_shadows.take());

                // Any `object-fit` but `fill` sizes the image into the content box by its own
                // aspect ratio and anchors it at `object-position`; `fill` stretches it to the box
                // as below.
                let style = self.layer_list.layout_tree.render_tree.doc.computed_style(dom_node_id);
                let fit = style.box_group.object_fit;
                if !image_ctx.placeholder && fit != ObjectFit::Fill {
                    let natural = (image_ctx.dimension.width as f32, image_ctx.dimension.height as f32);
                    let position = style.box_group.object_position;
                    let content_box = snap_to_pixels(layout_element.box_model.content_box, self.scale);
                    if let Some(tiling) = object_fit_placement(natural, content_box, fit, position) {
                        // The rectangle is the whole content box, rounded by its inner radii; the
                        // image is one non-repeating tile in it, and backends paint a tile only
                        // where it lies. So a `contain` image leaves its letterbox empty, a `cover`
                        // one is cropped, and any part of the image under a rounded corner follows
                        // the curve, whether or not the image reaches the other edges.
                        let mut r = Rectangle::new(content_box)
                            .with_background(Brush::image_tiled(image_ctx.media_id, Some(tiling)))
                            .with_blend_mode(blend);
                        let [tl, tr, br, bl] = inner_radii(&style.border, border_box, content_box);
                        if [tl, tr, br, bl].iter().any(|radius| radius.x > 0.0 || radius.y > 0.0) {
                            r = r.with_radius_tlrb(tl, tr, br, bl);
                        }
                        commands.push(PaintCommand::rectangle(r));
                    }
                    if self.has_border(dom_node_id) {
                        let border_r = self.decorate_with_border_and_radius(dom_node_id, Rectangle::new(border_box));
                        commands.push(PaintCommand::rectangle(border_r));
                    }
                } else {
                    let brush = Brush::image(image_ctx.media_id);
                    // A broken-image placeholder is drawn at its natural icon size in the top-left of
                    // the reserved box (like Firefox) rather than stretched to fill it.
                    let draw_box = if image_ctx.placeholder {
                        let iw = (image_ctx.dimension.width).min(border_box.width);
                        let ih = (image_ctx.dimension.height).min(border_box.height);
                        Rect::new(border_box.x, border_box.y, iw, ih)
                    } else {
                        border_box
                    };
                    let r = Rectangle::new(draw_box).with_background(brush).with_blend_mode(blend);
                    // The border/radius belongs to the element box, not the shrunk icon rect.
                    let border_target = if image_ctx.placeholder { border_box } else { draw_box };
                    let border_r = self.decorate_with_border_and_radius(dom_node_id, Rectangle::new(border_target));
                    if image_ctx.placeholder {
                        commands.push(PaintCommand::rectangle(r));
                        // Emit the element border separately so it frames the full reserved box.
                        if self.has_border(dom_node_id) {
                            commands.push(PaintCommand::rectangle(border_r));
                        }
                    } else {
                        let r = self.decorate_with_border_and_radius(dom_node_id, r);
                        commands.push(PaintCommand::rectangle(r));
                    }
                }

                // Browsers show `alt` inside the box when the image renders nothing visible. For a
                // placeholder it sits right of the broken-image icon, else at the box's top-left.
                if let Some(alt) = &image_ctx.alt {
                    let icon_w = if image_ctx.placeholder {
                        image_ctx.dimension.width.min(border_box.width)
                    } else {
                        0.0
                    };
                    if let Some(cmd) = self.image_alt_command(dom_node_id, alt, border_box, icon_w) {
                        commands.push(cmd);
                    }
                }
            }
            ElementContext::FormControl(fc) => {
                // The control's chrome - its background and border - comes first; an inset shadow
                // goes over that and under the value, the caret and the icons.
                commands.extend(self.background_commands(layout_element, dom_node_id, None, true));
                commands.extend(inset_shadows.take());
                commands.extend(self.form_control_commands(fc, layout_element, dom_node_id));
            }
            ElementContext::SelectPopup(popup) => {
                commands.extend(self.select_popup_commands(popup, layout_element));
            }
            // Rows and row groups paint nothing themselves: their backgrounds go under the cells and,
            // under collapse, their borders join the cells' conflict resolution.
            ElementContext::None if self.is_table_track_group(dom_node_id) => {}
            ElementContext::None if hidden_cell => {}
            ElementContext::None => {
                commands.extend(self.table_layer_commands(layout_element));
                commands.extend(self.background_commands(layout_element, dom_node_id, bg_media, true));
            }
            // Collapsed borders of a whole table, painted in front of its content, in cell
            // paint order.
            ElementContext::TableBorderOverlay(cells) => {
                for &cell_id in cells {
                    let Some(cell) = self.layer_list.layout_tree.get_node_by_id(cell_id) else {
                        continue;
                    };
                    // A cell with no visible track left paints none of its borders.
                    if matches!(cell.cell_clip, Some(gosub_lattice::CellClip::Whole { .. })) {
                        continue;
                    }
                    let border_box = cell.box_model.border_box;
                    // A transformed cell, or one in a transformed row group or row, takes its
                    // borders with it; the overlay is placed as the part it paints for.
                    let transform = clip::transform_below(&self.layer_list.layout_tree, cell_id, layout_element.parent);
                    if let Some(transform) = transform {
                        commands.push(PaintCommand::PushTransform(transform));
                    }
                    if let Some(ref cb) = cell.collapsed_borders {
                        commands.extend(self.collapsed_cell_border_commands(border_box, cb));
                    }
                    // A row paints its empty slots as if they were cells.
                    for slot in &cell.collapsed_slots {
                        let slot_box = Rect::new(border_box.x + slot.x, border_box.y, slot.width, border_box.height);
                        commands.extend(self.collapsed_cell_border_commands(slot_box, &slot.paint));
                    }
                    if transform.is_some() {
                        commands.push(PaintCommand::PopTransform);
                    }
                }
            }
        }

        commands.extend(inset_shadows);

        // Text runs don't carry an outline; the owning element does. The popup shares the select's
        // node but isn't the select, and the border overlay shares the table's.
        if !hidden_cell
            && !matches!(
                layout_element.context,
                ElementContext::Text(_) | ElementContext::SelectPopup(_) | ElementContext::TableBorderOverlay(_)
            )
        {
            if let Some(cmd) = self.outline_command(layout_element, dom_node_id) {
                commands.push(cmd);
            }
        }

        commands
    }

    /// CSS `box-shadow`, as two shadow-only rectangles: the outer shadows, painted before
    /// anything else of the element, and the inset ones, painted over its backgrounds and under
    /// its content. An inset shadow stays inside the padding box, so painting it after the
    /// border does not cover the border.
    fn shadow_commands(
        &self,
        layout_element: &LayoutElementNode,
        dom_node_id: NodeId,
    ) -> (Option<PaintCommand>, Option<PaintCommand>) {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let style = doc.computed_style(dom_node_id);
        if style.background.shadows.is_empty() {
            return (None, None);
        }

        let bb = snap_to_pixels(layout_element.box_model.border_box, self.scale);
        let border = &style.border;
        let radii = used::border_radii(border, bb.width, bb.height);
        let border_box = RoundedRect::new(bb, radii.map(|(x, y)| Radius::new_double(x, y)));

        // The padding box's corners are the border box's, less the border on either side of them.
        // The border is the laid-out one: a collapsed table or cell has half the resolved border
        // on each side, not its own `border-width`.
        let edges = layout_element.box_model.border;
        let (top, right, bottom, left) = (edges.top, edges.right, edges.bottom, edges.left);
        let padding_rect = Rect::new(
            bb.x + left,
            bb.y + top,
            (bb.width - left - right).max(0.0),
            (bb.height - top - bottom).max(0.0),
        );
        let [tl, tr, br, bl] = radii;
        let inner = |(x, y): (f64, f64), side_x: f64, side_y: f64| {
            Radius::new_double((x - side_x).max(0.0), (y - side_y).max(0.0))
        };
        let padding_box = RoundedRect::new(
            padding_rect,
            [
                inner(tl, left, top),
                inner(tr, right, top),
                inner(br, right, bottom),
                inner(bl, left, bottom),
            ],
        );

        let (mut outer, mut inset) = (Vec::new(), Vec::new());
        for shadow in style.background.shadows.iter() {
            let c = shadow.color;
            let Brush::Solid(color) =
                self.apply_opacity(dom_node_id, Brush::solid(Color::from_rgba8(c.r, c.g, c.b, c.a)))
            else {
                continue;
            };
            let offset = (f64::from(shadow.offset_x), f64::from(shadow.offset_y));
            let (blur, spread) = (f64::from(shadow.blur), f64::from(shadow.spread));
            if shadow.inset {
                inset.push(Shadow::inset(padding_box, offset, blur, spread, color));
            } else if let Some(shadow) = Shadow::outer(border_box, offset, blur, spread, color) {
                outer.push(shadow);
            }
        }
        let command = |shadows: Vec<Shadow>| {
            (!shadows.is_empty()).then(|| PaintCommand::rectangle(Rectangle::new(bb).with_shadows(shadows)))
        };
        (command(outer), command(inset))
    }

    /// CSS `outline`: a border-only rectangle around the border box, inflated by offset + width,
    /// following the element's corner radii. Takes no layout space.
    fn outline_command(&self, layout_element: &LayoutElementNode, dom_node_id: NodeId) -> Option<PaintCommand> {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let outline = doc.computed_style(dom_node_id).outline.clone();
        let width = f64::from(outline.width);
        if width <= 0.0 {
            return None;
        }
        if !outline.style.is_visible() {
            return None;
        }
        let style = css_border_style_to_paint(&outline.style);
        let offset = f64::from(outline.offset);
        // A negative offset pulls the ring inside the border box.
        let grow = offset + width;

        let bb = snap_to_pixels(layout_element.box_model.border_box, self.scale);
        let ring = Rect::new(bb.x - grow, bb.y - grow, bb.width + grow * 2.0, bb.height + grow * 2.0);
        if ring.width <= 0.0 || ring.height <= 0.0 {
            return None;
        }

        let brush = self.get_brush(dom_node_id, |style| style.outline.color, Brush::solid(Color::BLACK));
        let border = Border::new(
            width as f32,
            style,
            [brush.clone(), brush.clone(), brush.clone(), brush],
        );
        let mut r = Rectangle::new(ring).with_border(border);

        // The ring follows the border box's corners, each radius grown by the distance the ring
        // sits outside it (css-ui-4 §4.3); a square corner stays square.
        let border = &doc.computed_style(dom_node_id).border;
        let grown = |length: f64| if length > 0.0 { length + grow } else { 0.0 };
        let [tl, tr, br, bl] = used::border_radii(border, bb.width, bb.height).map(|(x, y)| Radius {
            x: grown(x),
            y: grown(y),
        });
        if [tl, tr, br, bl].iter().any(|radius| radius.x > 0.0 || radius.y > 0.0) {
            r = r.with_radius_tlrb(tl, tr, br, bl);
        }
        Some(PaintCommand::rectangle(r))
    }

    /// An open `<select>` dropdown per the design guide: shadowed white box, 30px rows, light
    /// hover / solid keyboard-active highlight, checkmark on the committed value, muted group
    /// labels and disabled options, scrollbar when needed.
    fn select_popup_commands(
        &self,
        popup: &ElementContextSelectPopup,
        layout_element: &LayoutElementNode,
    ) -> Vec<PaintCommand> {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let bb = layout_element.box_model.border_box;
        let mb = layout_element.box_model.margin_box;
        let inner = layout_element.box_model.content_box;
        let mut commands = Vec::new();

        let theme = crate::common::theme::select_theme();
        if let Some(shadow) = popup.shadow {
            commands.push(PaintCommand::svg(shadow, Rectangle::new(mb)));
        }
        let border = Brush::solid(theme.popup_border.clone());
        commands.push(PaintCommand::rectangle(
            Rectangle::new(bb)
                .with_background(Brush::solid(theme.popup_bg.clone()))
                .with_border(Border::new(
                    1.0,
                    BorderStyle::Solid,
                    [border.clone(), border.clone(), border.clone(), border],
                ))
                .with_radius(Radius::new(6.0)),
        ));

        let open = doc.interaction().open_select();
        let (hovered, active, first) = open.map_or((None, None, 0), |o| (o.hover, o.active, o.first_row));
        let chosen = doc.selected_option(popup.select);
        let bar_w = popup.scrollbar_width();
        let mut ink_font = popup.font_info.clone();
        ink_font.alignment = FontAlignment::Start;

        for (i, row) in popup.rows.iter().enumerate().skip(first).take(popup.visible_rows) {
            let rect = Rect::new(
                inner.x,
                inner.y + (i - first) as f64 * popup.row_height,
                inner.width - bar_w,
                popup.row_height,
            );
            let (label, is_group, disabled, is_chosen) = match row {
                PopupRow::Group { label } => (label, true, false, false),
                PopupRow::Option {
                    label,
                    disabled,
                    node_id,
                } => (label, false, *disabled, Some(*node_id) == chosen),
            };
            let selectable = row.selectable();
            let is_active = selectable && active == Some(i);
            let is_hover = selectable && !is_active && hovered == Some(i);
            if is_active || is_hover {
                let bg = if is_active {
                    theme.active_bg.clone()
                } else {
                    theme.hover_bg.clone()
                };
                commands.push(PaintCommand::rectangle(
                    Rectangle::new(rect)
                        .with_background(Brush::solid(bg))
                        .with_radius(Radius::new(4.0)),
                ));
            }
            let color = if is_active {
                theme.active_text.clone()
            } else if is_group {
                theme.group_text.clone()
            } else if disabled {
                theme.disabled_text.clone()
            } else {
                theme.text.clone()
            };
            let text = if is_group {
                format!("\u{2014} {label} \u{2014}")
            } else {
                label.clone()
            };
            let text_rect = Rect::new(
                rect.x + 10.0,
                rect.y + 6.0,
                (rect.width - 20.0 - 24.0).max(1.0),
                rect.height - 12.0,
            );
            let shaped = self.shape_text(&text, &ink_font, text_rect.width, 1_000_000_000.0);
            commands.push(PaintCommand::text(Text::new(
                text_rect,
                &text,
                &ink_font,
                Brush::solid(color),
                1_000_000_000.0,
                shaped,
            )));
            if is_chosen && !is_active {
                if let Some(check) = popup.check {
                    let s = 16.0;
                    commands.push(PaintCommand::svg(
                        check,
                        Rectangle::new(Rect::new(
                            rect.x + rect.width - 10.0 - s,
                            rect.y + (rect.height - s) / 2.0,
                            s,
                            s,
                        )),
                    ));
                }
            }
        }

        if let Some((track, thumb)) = popup.scrollbar(inner, first) {
            commands.push(PaintCommand::rectangle(
                Rectangle::new(track).with_background(Brush::solid(theme.scrollbar_track.clone())),
            ));
            commands.push(PaintCommand::rectangle(
                Rectangle::new(thumb)
                    .with_background(Brush::solid(theme.scrollbar_thumb.clone()))
                    .with_radius(Radius::new(4.0)),
            ));
        }
        commands
    }

    /// A native form control's widget state, over its CSS chrome, composed from rectangles and
    /// shaped text.
    fn form_control_commands(
        &self,
        fc: &ElementContextFormControl,
        layout_element: &LayoutElementNode,
        dom_node_id: NodeId,
    ) -> Vec<PaintCommand> {
        let content_box = layout_element.box_model.content_box;
        let blend = self.mix_blend_mode(dom_node_id);
        let mut commands = Vec::new();

        // Solid fill respecting the element's opacity.
        let fill = |c: Color| self.apply_opacity(dom_node_id, Brush::solid(c));
        // Gosub blue, matching the checkbox/radio artwork.
        let accent = if fc.disabled {
            Color::from_rgb8(0xb0, 0xb0, 0xb0)
        } else {
            Color::from_rgb8(0x23, 0x82, 0xeb)
        };
        let track_gray = Color::from_rgb8(0xe6, 0xe6, 0xe6);
        // One line of text, vertically centered in the content box.
        let line_rect = |inset_x: f64| {
            let h = fc.font_info.line_height_px().max(fc.font_info.size);
            Rect::new(
                content_box.x + inset_x,
                content_box.y + ((content_box.height - h) / 2.0).max(0.0),
                (content_box.width - inset_x * 2.0).max(1.0),
                h,
            )
        };
        let css_text_brush = || {
            self.apply_opacity(
                dom_node_id,
                self.get_brush(dom_node_id, |style| style.inherited.color, Brush::solid(Color::BLACK)),
            )
        };

        match &fc.control {
            FormControl::TextField {
                value: initial_value,
                placeholder,
                masked,
                multiline,
                grip,
                ..
            } => {
                if let Some(grip) = grip {
                    let pb = layout_element.box_model.padding_box;
                    let g = 12.0_f64.min(pb.width).min(pb.height);
                    commands.push(PaintCommand::svg(
                        *grip,
                        Rectangle::new(Rect::new(pb.x + pb.width - g - 1.0, pb.y + pb.height - g - 1.0, g, g)),
                    ));
                }
                // The typed value/caret/selection are read here, not at layout, so typing is
                // paint-only.
                let doc = &self.layer_list.layout_tree.render_tree.doc;
                let ix = doc.interaction();
                let focused = ix.is_focused(dom_node_id);
                let state = ix
                    .control_edit_state(dom_node_id)
                    .cloned()
                    .unwrap_or_else(|| ControlEditState::new(initial_value.clone(), initial_value.chars().count()));
                let value = state.value.clone();
                // A date/time kind holds an ISO string and shows it the way its placeholder
                // promised (`dd-mm-yyyy`); it is picked, not typed, so it has no caret.
                let shown = doc
                    .attribute(dom_node_id, "type")
                    .and_then(|ty| text_field::display_value(&ty, &value));
                let picked = shown.is_some();
                let caret = if picked { None } else { focused.then_some(state.caret) };
                let selection = if focused && !picked { state.selection() } else { None };
                let is_placeholder = value.is_empty();
                let mut text = if is_placeholder {
                    placeholder.clone()
                } else if *masked {
                    "\u{2022}".repeat(value.chars().count())
                } else {
                    shown.unwrap_or_else(|| value.clone())
                };
                let brush = if is_placeholder {
                    fill(Color::from_rgb8(0x75, 0x75, 0x75))
                } else {
                    css_text_brush()
                };
                let theme = crate::common::theme::select_theme();
                let selection_brush = Brush::solid(theme.selection_bg.clone());
                let inset_x = text_field::inset_x(content_box.width);
                let mut rect = if *multiline {
                    Rect::new(
                        content_box.x + inset_x,
                        content_box.y,
                        (content_box.width - inset_x * 2.0).max(1.0),
                        content_box.height.max(fc.font_info.line_height_px()),
                    )
                } else {
                    line_rect(inset_x)
                };
                let avail = if *multiline { rect.width } else { 1_000_000_000.0 };
                let line_h = fc.font_info.line_height_px().max(fc.font_info.size);
                // No caret index into a placeholder; it sits at the start.
                let mut caret = caret.map(|c| if is_placeholder { 0 } else { c.min(text.chars().count()) });

                // Nothing clips a control's own text, so cut it to what fits (see `text_field`).
                let mut caret_pos: Option<(f64, f64)> = None;
                let mut rows_to_draw: Vec<(String, f64)> = Vec::new();
                let mut highlights: Vec<Rect> = Vec::new();
                if let Some(fs) = &self.font_system {
                    let mut fs = fs.lock();
                    if *multiline {
                        // Visual rows (greedy wrap) drawn one by one; the window is the stored
                        // scroll row, nudged so the caret stays in view.
                        let area = text_field::area_layout(&mut *fs, &text, &fc.font_info, content_box);
                        rect = area.text;
                        let caret_row = caret.map(|c| text_field::row_of_caret(&area.rows, c));
                        let first = match caret_row {
                            Some(r) => area.first_showing(state.scroll, r),
                            None => area.clamp_first(state.scroll),
                        };
                        for (i, row) in area.rows.iter().enumerate().skip(first).take(area.rows_fit) {
                            let dy = (i - first) as f64 * line_h;
                            let rt = text_field::row_text(&text, row);
                            if let Some((x0, x1)) = selection
                                .and_then(|sel| text_field::selection_in_row(&mut *fs, &text, row, sel, &fc.font_info))
                            {
                                let x1 = x1.min(rect.width);
                                highlights.push(Rect::new(rect.x + x0, rect.y + dy, (x1 - x0).max(0.0), line_h));
                            }
                            if !rt.is_empty() {
                                rows_to_draw.push((rt, dy));
                            }
                        }
                        if let (Some(c), Some(caret_row)) = (caret, caret_row) {
                            let row = &area.rows[caret_row];
                            let rt = text_field::row_text(&text, row);
                            let x = text_field::x_in_row(&mut *fs, &rt, c - row.start, &fc.font_info);
                            caret_pos = Some((x.min(rect.width), (caret_row - first) as f64 * line_h));
                        }
                        if let (Some(track), Some(thumb)) = (area.track, area.thumb(first)) {
                            commands.push(PaintCommand::rectangle(
                                Rectangle::new(track).with_background(Brush::solid(theme.scrollbar_track.clone())),
                            ));
                            commands.push(PaintCommand::rectangle(
                                Rectangle::new(thumb)
                                    .with_background(Brush::solid(theme.scrollbar_thumb.clone()))
                                    .with_radius(Radius::new(3.0)),
                            ));
                        }
                        text.clear();
                    } else {
                        let (start, end) =
                            text_field::single_line_window(&mut *fs, &text, caret, &fc.font_info, rect.width);
                        text = text.chars().skip(start).take(end - start).collect();
                        caret = caret.map(|c| c.saturating_sub(start).min(text.chars().count()));
                        if let Some((s, e)) = selection {
                            let row = text_field::Row {
                                start,
                                end,
                                hard_end: true,
                            };
                            let shown = text.chars().count();
                            let sel = (s.clamp(start, start + shown), e.clamp(start, start + shown));
                            // The window's text is `text` itself (already cut), so index it from 0.
                            let local = text_field::Row {
                                start: 0,
                                end: shown,
                                hard_end: row.hard_end,
                            };
                            if let Some((x0, x1)) = text_field::selection_in_row(
                                &mut *fs,
                                &text,
                                &local,
                                (sel.0 - start, sel.1 - start),
                                &fc.font_info,
                            ) {
                                let x1 = x1.min(rect.width);
                                highlights.push(Rect::new(rect.x + x0, rect.y, (x1 - x0).max(0.0), line_h));
                            }
                        }
                        if let Some(c) = caret {
                            caret_pos = Some(text_field::caret_offset(&mut *fs, &text, c, &fc.font_info, avail));
                        }
                    }
                }
                for hl in highlights {
                    if hl.width > 0.0 {
                        commands.push(PaintCommand::rectangle(
                            Rectangle::new(hl).with_background(selection_brush.clone()),
                        ));
                    }
                }
                for (row_text, dy) in rows_to_draw {
                    let row_rect = Rect::new(rect.x, rect.y + dy, rect.width, line_h);
                    let shaped = self.shape_text(&row_text, &fc.font_info, row_rect.width, 1_000_000_000.0);
                    commands.push(PaintCommand::text(Text::new(
                        row_rect,
                        &row_text,
                        &fc.font_info,
                        brush.clone(),
                        1_000_000_000.0,
                        shaped,
                    )));
                }

                if !text.is_empty() {
                    let shaped = self.shape_text(&text, &fc.font_info, rect.width, avail);
                    commands.push(PaintCommand::text(Text::new(
                        rect,
                        &text,
                        &fc.font_info,
                        brush,
                        avail,
                        shaped,
                    )));
                }
                if let Some((cx, cy)) = caret_pos {
                    let caret_rect = Rect::new((rect.x + cx).min(rect.x + rect.width - 1.0), rect.y + cy, 1.0, line_h);
                    commands.push(PaintCommand::rectangle(
                        Rectangle::new(caret_rect)
                            .with_background(css_text_brush())
                            .with_blend_mode(blend),
                    ));
                }
            }
            FormControl::Button { label } => {
                if label.is_empty() {
                    return commands;
                }
                let mut font_info = fc.font_info.clone();
                font_info.alignment = FontAlignment::Center;
                let rect = line_rect(0.0);
                let shaped = self.shape_text(label, &font_info, rect.width, rect.width);
                commands.push(PaintCommand::text(Text::new(
                    rect,
                    label,
                    &font_info,
                    css_text_brush(),
                    rect.width,
                    shaped,
                )));
            }
            FormControl::Select { label, chevron } => {
                // Label in the content area; chevron centred in the 28px arrow area at the right
                // (the padding the UA sheet reserves for it).
                let pb = layout_element.box_model.padding_box;
                let arrow_w = 28.0_f64.min(pb.width / 2.0);
                if !label.is_empty() {
                    let rect = line_rect(0.0);
                    let shaped = self.shape_text(label, &fc.font_info, rect.width, 1_000_000_000.0);
                    commands.push(PaintCommand::text(Text::new(
                        rect,
                        label,
                        &fc.font_info,
                        css_text_brush(),
                        1_000_000_000.0,
                        shaped,
                    )));
                }
                if let Some(chevron) = chevron {
                    let s = 16.0_f64.min(pb.height);
                    commands.push(PaintCommand::svg(
                        *chevron,
                        Rectangle::new(Rect::new(
                            pb.x + pb.width - arrow_w + (arrow_w - s) / 2.0,
                            pb.y + (pb.height - s) / 2.0,
                            s,
                            s,
                        )),
                    ));
                }
            }
            FormControl::Checkbox(icons) | FormControl::Radio(icons) => {
                let doc = &self.layer_list.layout_tree.render_tree.doc;
                let icon = icons.pick(doc.is_checked(dom_node_id), fc.disabled);
                let side = content_box.width.min(content_box.height).max(1.0);
                let box_rect = Rect::new(
                    content_box.x + (content_box.width - side) / 2.0,
                    content_box.y + (content_box.height - side) / 2.0,
                    side,
                    side,
                );
                commands.push(PaintCommand::svg(icon, Rectangle::new(box_rect)));
            }
            FormControl::Range { min, max, fraction } => {
                let live = self
                    .layer_list
                    .layout_tree
                    .render_tree
                    .doc
                    .interaction()
                    .control_edit_state(dom_node_id)
                    .and_then(|s| parse_floating_point_number(&s.value))
                    .map(|v| fraction_between(v, *min, *max).clamp(0.0, 1.0));
                let fraction = &live.unwrap_or(*fraction);
                let cy = content_box.y + content_box.height / 2.0;
                let track_h = 4.0_f64.min(content_box.height);
                let track = Rect::new(content_box.x, cy - track_h / 2.0, content_box.width.max(1.0), track_h);
                commands.push(PaintCommand::rectangle(
                    Rectangle::new(track)
                        .with_background(fill(track_gray))
                        .with_radius(Radius::new(track_h / 2.0))
                        .with_blend_mode(blend),
                ));
                let active_w = track.width * fraction;
                if active_w > 0.5 {
                    commands.push(PaintCommand::rectangle(
                        Rectangle::new(Rect::new(track.x, track.y, active_w, track_h))
                            .with_background(fill(accent.clone()))
                            .with_radius(Radius::new(track_h / 2.0))
                            .with_blend_mode(blend),
                    ));
                }
                let d = 12.0_f64.min(content_box.height);
                let thumb_x = content_box.x + (content_box.width - d).max(0.0) * fraction;
                commands.push(PaintCommand::rectangle(
                    Rectangle::new(Rect::new(thumb_x, cy - d / 2.0, d, d))
                        .with_background(fill(accent.clone()))
                        .with_radius(Radius::new(d / 2.0))
                        .with_blend_mode(blend),
                ));
            }
            FormControl::Progress { fraction } => {
                let radius = Radius::new(content_box.height / 2.0);
                commands.push(PaintCommand::rectangle(
                    Rectangle::new(content_box)
                        .with_background(fill(track_gray))
                        .with_radius(radius)
                        .with_blend_mode(blend),
                ));
                let bar = match fraction {
                    Some(f) => Rect::new(content_box.x, content_box.y, content_box.width * f, content_box.height),
                    // Static stand-in for the animated indeterminate bar.
                    None => Rect::new(
                        content_box.x + content_box.width * 0.3,
                        content_box.y,
                        content_box.width * 0.4,
                        content_box.height,
                    ),
                };
                if bar.width > 0.5 {
                    commands.push(PaintCommand::rectangle(
                        Rectangle::new(bar)
                            .with_background(fill(accent.clone()))
                            .with_radius(radius)
                            .with_blend_mode(blend),
                    ));
                }
            }
            FormControl::Meter { fraction, level } => {
                let radius = Radius::new(content_box.height / 2.0);
                commands.push(PaintCommand::rectangle(
                    Rectangle::new(content_box)
                        .with_background(fill(track_gray))
                        .with_radius(radius)
                        .with_blend_mode(blend),
                ));
                let color = match level {
                    MeterLevel::Optimum => Color::from_rgb8(0x10, 0x7c, 0x10),
                    MeterLevel::Suboptimum => Color::from_rgb8(0xff, 0xb9, 0x00),
                    MeterLevel::Critical => Color::from_rgb8(0xd8, 0x3b, 0x01),
                };
                let bar_w = content_box.width * fraction;
                if bar_w > 0.5 {
                    commands.push(PaintCommand::rectangle(
                        Rectangle::new(Rect::new(content_box.x, content_box.y, bar_w, content_box.height))
                            .with_background(fill(color))
                            .with_radius(radius)
                            .with_blend_mode(blend),
                    ));
                }
            }
            FormControl::ColorSwatch { value } => {
                // What the picker chose lives on the document, like typed text; the markup
                // value is only the default. Unparsable is black, per value sanitisation.
                let ix = self.layer_list.layout_tree.render_tree.doc.interaction();
                let live = ix.control_edit_state(dom_node_id).map(|s| s.value.clone());
                let color = Color::try_from_css(live.as_deref().unwrap_or(value)).unwrap_or(Color::BLACK);
                commands.push(PaintCommand::rectangle(
                    Rectangle::new(content_box)
                        .with_background(fill(color))
                        .with_blend_mode(blend),
                ));
            }
        }

        commands
    }

    fn has_border(&self, dom_node_id: NodeId) -> bool {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let border = &doc.computed_style(dom_node_id).border;
        border.top_width != 0.0 || border.right_width != 0.0 || border.bottom_width != 0.0 || border.left_width != 0.0
    }

    /// A collapsed cell's share of its table's borders: a strip per edge segment and a quarter
    /// joint per corner, each in the style of the border that won it. Every coordinate is a grid
    /// line and half a border, snapped by [`snap_collapsed`], so the two cells of a boundary
    /// abut without a seam.
    fn collapsed_cell_border_commands(&self, border_box: Rect, cb: &CollapsedCellBorders) -> Vec<PaintCommand> {
        let doc = &self.layer_list.layout_tree.render_tree.doc;
        let snap = |line: f64, half: f64| snap_collapsed(line, half, self.scale);
        let (x0, y0) = (border_box.x, border_box.y);
        let (x1, y1) = (x0 + border_box.width, y0 + border_box.height);
        let zero = EdgeSegment {
            start: 0.0,
            end: 0.0,
            width: 0.0,
            outset: 0.0,
            owner: None,
        };
        let first = |e: Side| cb.edges[e as usize].first().copied().unwrap_or(zero);
        let last = |e: Side| cb.edges[e as usize].last().copied().unwrap_or(zero);

        let mut commands = Vec::new();
        let mut paint = |owner: Option<BorderOwner<NodeId>>, left: f64, top: f64, right: f64, bottom: f64| {
            let Some(owner) = owner else { return };
            if right <= left || bottom <= top {
                return;
            }
            let style = doc.computed_style(owner.node);
            let (color_of, css_style): (ColorOf, CssBorderStyle) = match owner.side {
                Side::Top => (|s| s.border.top_color, style.border.top_style),
                Side::Right => (|s| s.border.right_color, style.border.right_style),
                Side::Bottom => (|s| s.border.bottom_color, style.border.bottom_style),
                Side::Left => (|s| s.border.left_color, style.border.left_style),
            };
            let brush = self.get_brush(owner.node, color_of, Brush::solid(Color::BLACK));
            // One side of the rect carries the whole strip, so the style draws along it.
            let thickness = match owner.side {
                Side::Top | Side::Bottom => bottom - top,
                Side::Left | Side::Right => right - left,
            } as f32;
            let mut widths = [0.0; 4];
            widths[owner.side as usize] = thickness;
            let border = Border::new_per_side(
                widths,
                std::array::from_fn(|_| css_border_style_to_paint(&css_style)),
                std::array::from_fn(|_| brush.clone()),
            );
            let r = Rectangle::new(Rect::new(left, top, right - left, bottom - top)).with_border(border);
            commands.push(PaintCommand::rectangle(r));
        };

        let (t0, tn) = (first(Side::Top), last(Side::Top));
        let (r0, rn) = (first(Side::Right), last(Side::Right));
        let (b0, bn) = (first(Side::Bottom), last(Side::Bottom));
        let (l0, ln) = (first(Side::Left), last(Side::Left));

        // A corner whose joint went to the strip next to it, and that reaches out exactly as far
        // as that strip, is painted as part of it.
        let [tl, tr, br, bl] = cb.corners;
        let [[tl_x, tl_y], [tr_x, tr_y], [br_x, br_y], [bl_x, bl_y]] = cb.corner_outsets;
        let (tl_h, tr_h, br_h, bl_h) = (
            tl == t0.owner && tl_y == t0.outset,
            tr == tn.owner && tr_y == tn.outset,
            br == bn.owner && br_y == bn.outset,
            bl == b0.owner && bl_y == b0.outset,
        );
        let (tl_v, tr_v, br_v, bl_v) = (
            !tl_h && tl == l0.owner && tl_x == l0.outset,
            !tr_h && tr == r0.owner && tr_x == r0.outset,
            !br_h && br == rn.owner && br_x == rn.outset,
            !bl_h && bl == ln.owner && bl_x == ln.outset,
        );

        let n = cb.edges[Side::Top as usize].len();
        for (i, s) in cb.edges[Side::Top as usize].iter().enumerate() {
            let from = match i {
                0 if tl_h => snap(x0, -tl_x),
                0 => snap(x0, l0.width),
                _ => snap(x0 + s.start, 0.0),
            };
            let to = match i + 1 == n {
                true if tr_h => snap(x1, tr_x),
                true => snap(x1, -r0.width),
                false => snap(x0 + s.end, 0.0),
            };
            paint(s.owner, from, snap(y0, -s.outset), to, snap(y0, s.width));
        }
        let n = cb.edges[Side::Bottom as usize].len();
        for (i, s) in cb.edges[Side::Bottom as usize].iter().enumerate() {
            let from = match i {
                0 if bl_h => snap(x0, -bl_x),
                0 => snap(x0, ln.width),
                _ => snap(x0 + s.start, 0.0),
            };
            let to = match i + 1 == n {
                true if br_h => snap(x1, br_x),
                true => snap(x1, -rn.width),
                false => snap(x0 + s.end, 0.0),
            };
            paint(s.owner, from, snap(y1, -s.width), to, snap(y1, s.outset));
        }
        let n = cb.edges[Side::Left as usize].len();
        for (i, s) in cb.edges[Side::Left as usize].iter().enumerate() {
            let from = match i {
                0 if tl_v => snap(y0, -tl_y),
                0 => snap(y0, t0.width),
                _ => snap(y0 + s.start, 0.0),
            };
            let to = match i + 1 == n {
                true if bl_v => snap(y1, bl_y),
                true => snap(y1, -b0.width),
                false => snap(y0 + s.end, 0.0),
            };
            paint(s.owner, snap(x0, -s.outset), from, snap(x0, s.width), to);
        }
        let n = cb.edges[Side::Right as usize].len();
        for (i, s) in cb.edges[Side::Right as usize].iter().enumerate() {
            let from = match i {
                0 if tr_v => snap(y0, -tr_y),
                0 => snap(y0, tn.width),
                _ => snap(y0 + s.start, 0.0),
            };
            let to = match i + 1 == n {
                true if br_v => snap(y1, br_y),
                true => snap(y1, -bn.width),
                false => snap(y0 + s.end, 0.0),
            };
            paint(s.owner, snap(x1, -s.width), from, snap(x1, s.outset), to);
        }

        if !tl_h && !tl_v {
            paint(
                tl,
                snap(x0, -tl_x),
                snap(y0, -tl_y),
                snap(x0, l0.width),
                snap(y0, t0.width),
            );
        }
        if !tr_h && !tr_v {
            paint(
                tr,
                snap(x1, -r0.width),
                snap(y0, -tr_y),
                snap(x1, tr_x),
                snap(y0, tn.width),
            );
        }
        if !br_h && !br_v {
            paint(
                br,
                snap(x1, -rn.width),
                snap(y1, -bn.width),
                snap(x1, br_x),
                snap(y1, br_y),
            );
        }
        if !bl_h && !bl_v {
            paint(
                bl,
                snap(x0, -bl_x),
                snap(y1, -b0.width),
                snap(x0, ln.width),
                snap(y1, bl_y),
            );
        }

        commands
    }

    /// Under collapse the cells paint every border of the table, whoever's border won each
    /// segment: the table, its rows, row groups and columns paint none of their own.
    fn is_collapsed_table_part(&self, dom_node_id: NodeId) -> bool {
        let style = self.layer_list.layout_tree.render_tree.doc.computed_style(dom_node_id);
        matches!(
            style.declared_display(),
            Some(
                Display::Table
                    | Display::InlineTable
                    | Display::TableRow
                    | Display::TableRowGroup
                    | Display::TableHeaderGroup
                    | Display::TableFooterGroup
                    | Display::TableColumn
                    | Display::TableColumnGroup
            )
        ) && style.inherited.border_collapse == BorderCollapse::Collapse
    }

    /// Apply the element's computed CSS border and border-radius to `r`. Shared by block,
    /// image and SVG elements so replaced elements (`<img>`) get their borders too.
    fn decorate_with_border_and_radius(&self, dom_node_id: NodeId, mut r: Rectangle) -> Rectangle {
        let doc = &self.layer_list.layout_tree.render_tree.doc;

        if self.is_collapsed_table_part(dom_node_id) {
            return r;
        }
        let element_style = doc.computed_style(dom_node_id);

        let css_border = &element_style.border;
        let border_top_width = css_border.top_width;
        let border_right_width = css_border.right_width;
        let border_bottom_width = css_border.bottom_width;
        let border_left_width = css_border.left_width;

        if border_top_width != 0.0
            || border_right_width != 0.0
            || border_bottom_width != 0.0
            || border_left_width != 0.0
        {
            let border_top_color =
                self.get_brush(dom_node_id, |style| style.border.top_color, Brush::solid(Color::BLACK));
            let border_right_color = self.get_brush(
                dom_node_id,
                |style| style.border.right_color,
                Brush::solid(Color::BLACK),
            );
            let border_bottom_color = self.get_brush(
                dom_node_id,
                |style| style.border.bottom_color,
                Brush::solid(Color::BLACK),
            );
            let border_left_color =
                self.get_brush(dom_node_id, |style| style.border.left_color, Brush::solid(Color::BLACK));

            let border = Border::new_per_side(
                [
                    border_top_width,
                    border_right_width,
                    border_bottom_width,
                    border_left_width,
                ],
                [
                    css_border_style_to_paint(&css_border.top_style),
                    css_border_style_to_paint(&css_border.right_style),
                    css_border_style_to_paint(&css_border.bottom_style),
                    css_border_style_to_paint(&css_border.left_style),
                ],
                [
                    border_top_color,
                    border_right_color,
                    border_bottom_color,
                    border_left_color,
                ],
            );
            r = r.with_border(border);
        }

        let rect = r.rect();
        let [tl, tr, br, bl] = used::border_radii(css_border, rect.width, rect.height).map(|(x, y)| Radius { x, y });
        if [tl, tr, br, bl].iter().any(|radius| radius.x > 0.0 || radius.y > 0.0) {
            r = r.with_radius_tlrb(tl, tr, br, bl);
        }

        r
    }
}

fn css_border_style_to_paint(s: &CssBorderStyle) -> BorderStyle {
    match s {
        CssBorderStyle::Solid => BorderStyle::Solid,
        CssBorderStyle::Dashed => BorderStyle::Dashed,
        CssBorderStyle::Dotted => BorderStyle::Dotted,
        CssBorderStyle::Double => BorderStyle::Double,
        CssBorderStyle::Groove => BorderStyle::Groove,
        CssBorderStyle::Ridge => BorderStyle::Ridge,
        CssBorderStyle::Inset => BorderStyle::Inset,
        CssBorderStyle::Outset => BorderStyle::Outset,
        CssBorderStyle::Hidden => BorderStyle::Hidden,
        CssBorderStyle::None => BorderStyle::None,
    }
}

/// Where `object-fit` and `object-position` put an image of `natural` size in `content`: one
/// non-repeating tile, positioned against the content box. It may hang over the box's edges
/// (`cover`, or `none` with a large image); painting is limited to the box and to the tile.
/// `None` when there is no box or no natural size to fit by.
fn object_fit_placement(
    natural: (f32, f32),
    content: Rect,
    fit: ObjectFit,
    position: (Anchor, Anchor),
) -> Option<Tiling> {
    let (nw, nh) = natural;
    let (cw, ch) = (content.width as f32, content.height as f32);
    if nw <= 0.0 || nh <= 0.0 || cw <= 0.0 || ch <= 0.0 {
        return None;
    }
    let contain = (cw / nw).min(ch / nh);
    let (w, h) = match fit {
        ObjectFit::Fill => (cw, ch),
        ObjectFit::Contain => (nw * contain, nh * contain),
        ObjectFit::Cover => {
            let s = (cw / nw).max(ch / nh);
            (nw * s, nh * s)
        }
        ObjectFit::None => (nw, nh),
        ObjectFit::ScaleDown => {
            let s = contain.min(1.0);
            (nw * s, nh * s)
        }
    };
    Some(Tiling {
        tile_size: (w, h),
        position: (anchor_px(position.0, cw, w), anchor_px(position.1, ch, h)),
        repeat: (false, false),
    })
}

/// The corner radii of the content box: the border box's radii less the border and padding on
/// each side, never below zero (css-backgrounds-3 §5.2).
fn inner_radii(border: &gosub_interface::style::BorderGroup, border_box: Rect, content: Rect) -> [Radius; 4] {
    let left = content.x - border_box.x;
    let top = content.y - border_box.y;
    let right = (border_box.x + border_box.width) - (content.x + content.width);
    let bottom = (border_box.y + border_box.height) - (content.y + content.height);
    let [tl, tr, br, bl] = used::border_radii(border, border_box.width, border_box.height);
    let inner = |(x, y): (f64, f64), dx: f64, dy: f64| Radius {
        x: (x - dx).max(0.0),
        y: (y - dy).max(0.0),
    };
    [
        inner(tl, left, top),
        inner(tr, right, top),
        inner(br, right, bottom),
        inner(bl, left, bottom),
    ]
}

/// Where an [`Anchor`] puts the start edge of something `extent` long in a box `box_extent` long.
#[expect(clippy::cast_possible_truncation, reason = "paint geometry is f32")]
fn anchor_px(anchor: Anchor, box_extent: f32, extent: f32) -> f32 {
    used::anchor(anchor, f64::from(box_extent), f64::from(extent)) as f32
}

/// The size `background-size` gives one tile in a positioning area of `area`, for an image of
/// `natural` size, or `None` for a gradient, which has neither a size nor a ratio of its own
/// (css-backgrounds-3 §3.9). An `auto` beside a length keeps the image's ratio; with no ratio to
/// keep it is the area's extent.
#[expect(clippy::cast_possible_truncation, reason = "paint geometry is f32")]
fn used_bg_size(size: BackgroundSize, natural: Option<(f32, f32)>, area: (f32, f32)) -> (f32, f32) {
    let natural = natural.filter(|&(w, h)| w > 0.0 && h > 0.0);
    let scaled = |pick: fn(f32, f32) -> f32| match natural {
        Some((nw, nh)) => {
            let scale = pick(area.0 / nw, area.1 / nh);
            (nw * scale, nh * scale)
        }
        None => area,
    };
    match size {
        BackgroundSize::Contain => scaled(f32::min),
        BackgroundSize::Cover => scaled(f32::max),
        BackgroundSize::Explicit(width, height) => {
            let width = used::length_auto(width, f64::from(area.0)).map(|w| w as f32);
            let height = used::length_auto(height, f64::from(area.1)).map(|h| h as f32);
            match (width, height, natural) {
                (Some(w), Some(h), _) => (w, h),
                (Some(w), None, Some((nw, nh))) => (w, w * nh / nw),
                (None, Some(h), Some((nw, nh))) => (h * nw / nh, h),
                (None, None, Some(natural)) => natural,
                (Some(w), None, None) => (w, area.1),
                (None, Some(h), None) => (area.0, h),
                (None, None, None) => area,
            }
        }
    }
}

/// Places one tile of `tile_size` by a layer's position and repeat, in a box of `area`.
fn tiling(tile: &BackgroundTile, tile_size: (f32, f32), area: (f32, f32)) -> Tiling {
    let repeats = |repeat: BackgroundRepeat| repeat != BackgroundRepeat::NoRepeat;
    Tiling {
        tile_size,
        position: (
            anchor_px(tile.position.0, area.0, tile_size.0),
            anchor_px(tile.position.1, area.1, tile_size.1),
        ),
        repeat: (repeats(tile.repeat.0), repeats(tile.repeat.1)),
    }
}

/// `tiling`, placed in `origin`, as an offset from the start of `clip`, the rect it is painted in.
#[expect(clippy::cast_possible_truncation, reason = "paint geometry is f32")]
fn tiling_in(mut tiling: Tiling, origin: Rect, clip: Rect) -> Tiling {
    tiling.position.0 += (origin.x - clip.x) as f32;
    tiling.position.1 += (origin.y - clip.y) as f32;
    tiling
}

/// Resolves a raster background layer into a [`Tiling`], now that the box is known: sized and
/// placed in `origin`, painted in `clip`. `space` and `round` tile like `repeat`. `None` when
/// the image has no natural size, so it is stretched over `clip`; `Some(None)` when its tile is
/// empty, so nothing is painted. An empty `origin` still places a tile: a `height: 0` box with a
/// border shows its image in the border (css-backgrounds-3 §3.9).
#[expect(clippy::cast_possible_truncation, reason = "paint geometry is f32")]
fn compute_bg_tiling(natural: (f32, f32), tile: &BackgroundTile, origin: Rect, clip: Rect) -> Option<Option<Tiling>> {
    let (nw, nh) = natural;
    if nw <= 0.0 || nh <= 0.0 {
        return None;
    }
    let (box_w, box_h) = (origin.width as f32, origin.height as f32);
    let (tw, th) = used_bg_size(tile.size, Some(natural), (box_w, box_h));
    if tw <= 0.0 || th <= 0.0 {
        return Some(None);
    }
    Some(Some(tiling_in(tiling(tile, (tw, th), (box_w, box_h)), origin, clip)))
}

/// A gradient layer as the painter draws it: its stops placed along the line, and a tiling, sized
/// and placed in `origin` and painted in `clip`, unless one tile would be the whole of `clip`
/// anyway.
#[expect(clippy::cast_possible_truncation, reason = "paint geometry is f32")]
fn gradient_layer(gradient: &CssLinearGradient, tile: &BackgroundTile, origin: Rect, clip: Rect) -> Option<Gradient> {
    let stops = gradient_stops(gradient);
    if stops.len() < 2 {
        return None;
    }
    let area = (origin.width as f32, origin.height as f32);
    let (tw, th) = used_bg_size(tile.size, None, area);
    let placed = (tw > 0.0 && th > 0.0).then(|| tiling_in(tiling(tile, (tw, th), area), origin, clip));
    let clip_size = (clip.width as f32, clip.height as f32);
    let fills_the_box = |t: &Tiling| t.tile_size == clip_size && t.position == (0.0, 0.0);
    Some(Gradient::Linear(LinearGradient {
        angle_deg: gradient.angle_deg,
        stops,
        tiling: placed.filter(|t| !fills_the_box(t)),
    }))
}

/// A gradient `background-image` layer, ready to paint over `area`, its clip box.
struct GradientLayer {
    area: Rect,
    gradient: Gradient,
    /// Listed before the `url()` layer, so painted over its image (css-backgrounds-3 §2.1).
    above_image: bool,
}

/// The three boxes `background-origin` and `background-clip` choose from. As clip areas they are
/// snapped to device pixels edge by edge, as the boxes painted beside them are. As positioning
/// areas they are the snapped border box less the unsnapped border and padding, so an image
/// placed against the border edge from inside lands on it.
#[derive(Clone, Copy)]
struct BackgroundAreas {
    border: Rect,
    padding: Rect,
    content: Rect,
    padding_origin: Rect,
    content_origin: Rect,
}

impl BackgroundAreas {
    /// An element's boxes. A collapsed cell's border is its half of each collapsed border, and a
    /// collapsed table's the outer half of its own, so their padding boxes are inside those.
    fn of(element: &LayoutElementNode, scale: f64) -> Self {
        let bm = &element.box_model;
        let border = snap_to_pixels(bm.border_box, scale);
        let from_border = |inner: Rect| {
            let left = inner.x - bm.border_box.x;
            let top = inner.y - bm.border_box.y;
            let right = (bm.border_box.x + bm.border_box.width) - (inner.x + inner.width);
            let bottom = (bm.border_box.y + bm.border_box.height) - (inner.y + inner.height);
            Rect::new(
                border.x + left,
                border.y + top,
                (border.width - left - right).max(0.0),
                (border.height - top - bottom).max(0.0),
            )
        };
        Self {
            border,
            padding: snap_to_pixels(bm.padding_box, scale),
            content: snap_to_pixels(bm.content_box, scale),
            padding_origin: from_border(bm.padding_box),
            content_origin: from_border(bm.content_box),
        }
    }

    /// One rect for all three, for a box that has no border or padding to place by.
    fn uniform(area: Rect) -> Self {
        Self {
            border: area,
            padding: area,
            content: area,
            padding_origin: area,
            content_origin: area,
        }
    }

    /// The painting area `which` names.
    fn clip(&self, which: BackgroundBox) -> Rect {
        match which {
            BackgroundBox::BorderBox => self.border,
            BackgroundBox::PaddingBox => self.padding,
            BackgroundBox::ContentBox => self.content,
        }
    }

    /// The positioning area `which` names.
    fn origin(&self, which: BackgroundBox) -> Rect {
        match which {
            BackgroundBox::BorderBox => self.border,
            BackgroundBox::PaddingBox => self.padding_origin,
            BackgroundBox::ContentBox => self.content_origin,
        }
    }
}

/// A gradient's stops with every position settled (css-images-3 §3.5.3): the first at 0 and the
/// last at 1 when left out, the ones between spread evenly across each gap, and none before the
/// one ahead of it.
#[expect(clippy::cast_precision_loss, reason = "a handful of stops")]
fn gradient_stops(gradient: &CssLinearGradient) -> Vec<ColorStop> {
    let mut offsets: Vec<Option<f32>> = gradient.stops.iter().map(|stop| stop.position).collect();
    let n = offsets.len();
    if n < 2 {
        return Vec::new();
    }
    if let Some(first) = offsets.first_mut() {
        first.get_or_insert(0.0);
    }
    if let Some(last) = offsets.last_mut() {
        last.get_or_insert(1.0);
    }
    let mut i = 1;
    while i < n {
        if offsets[i].is_some() {
            i += 1;
            continue;
        }
        let start = i - 1;
        let mut end = i;
        while end < n && offsets[end].is_none() {
            end += 1;
        }
        let a = offsets[start].unwrap_or(0.0);
        let b = offsets.get(end).copied().flatten().unwrap_or(1.0);
        let steps = (end - start) as f32;
        for (k, slot) in offsets.iter_mut().enumerate().take(end).skip(start + 1) {
            *slot = Some(a + (b - a) * ((k - start) as f32) / steps);
        }
        i = end;
    }
    let mut running = 0.0_f32;
    gradient
        .stops
        .iter()
        .zip(offsets)
        .map(|(stop, offset)| {
            let offset = offset.unwrap_or(0.0).clamp(0.0, 1.0).max(running);
            running = offset;
            ColorStop {
                offset,
                color: Color::from_rgba8(stop.color.r, stop.color.g, stop.color.b, stop.color.a),
            }
        })
        .collect()
}

/// `line` moved by `half` a collapsed border, in whole device pixels. The border snaps whole as
/// a border width does (css-values-4): at least one device pixel, else floored. The side before
/// the line takes the odd pixel, as the top-left cell does in css-tables-3 §5.3.3.1.
fn snap_collapsed(line: f64, half: f64, dpr: f64) -> f64 {
    let line = (line * dpr).round();
    let full = 2.0 * half.abs() * dpr;
    let full = if full > 0.0 && full < 1.0 { 1.0 } else { full.floor() };
    let after = (full / 2.0).floor();
    if half > 0.0 {
        (line + after) / dpr
    } else {
        (line - (full - after)) / dpr
    }
}

#[cfg(test)]
mod collapsed_snap_tests {
    use super::snap_collapsed;

    /// Both halves of a thin border used to round onto the line and paint nothing.
    #[test]
    fn a_thin_border_keeps_a_device_pixel() {
        for line in [10.0, 10.25, 10.5] {
            let (before, after) = (snap_collapsed(line, -0.25, 1.0), snap_collapsed(line, 0.25, 1.0));
            let at = snap_collapsed(line, 0.0, 1.0);
            assert_eq!((at - before, after - at), (1.0, 0.0), "at {line}");
        }
        // A hairline on a 2x display: half a CSS pixel, one device pixel.
        assert_eq!(snap_collapsed(10.0, -0.25, 2.0), 9.5);
        assert_eq!(snap_collapsed(10.0, 0.25, 2.0), 10.0);
    }

    /// A border floors to whole device pixels and the side before the line takes the odd one.
    #[test]
    fn a_border_splits_at_the_line() {
        assert_eq!(snap_collapsed(10.0, -1.5, 1.0), 8.0);
        assert_eq!(snap_collapsed(10.0, 1.5, 1.0), 11.0);
        assert_eq!(snap_collapsed(10.0, -1.4, 1.0), 9.0);
        assert_eq!(snap_collapsed(10.0, 1.4, 1.0), 11.0);
        assert_eq!(snap_collapsed(10.0, -1.4, 2.0), 8.5);
        assert_eq!(snap_collapsed(10.0, 1.4, 2.0), 11.0);
    }
}

/// `r` with its edges on the pixel grid of `scale` device px per CSS px, as browsers paint a box:
/// two boxes that share a fractional edge then meet on one pixel, and what is behind them does
/// not show through.
fn snap_to_pixels(r: Rect, scale: f64) -> Rect {
    let snap = |v: f64| (v * scale).round() / scale;
    let (x, y) = (snap(r.x), snap(r.y));
    Rect::new(x, y, snap(r.x + r.width) - x, snap(r.y + r.height) - y)
}

#[cfg(test)]
mod snap_tests {
    use super::snap_to_pixels;
    use crate::common::geo::Rect;

    /// Each edge rounds on its own, so boxes that share an edge still share it.
    #[test]
    fn edges_round_to_whole_pixels() {
        let a = snap_to_pixels(Rect::new(8.0, 0.0, 3.6, 20.0), 1.0);
        let b = snap_to_pixels(Rect::new(11.6, 0.0, 3.6, 20.0), 1.0);
        assert_eq!((a.x, a.width), (8.0, 4.0));
        assert_eq!((b.x, b.width), (12.0, 3.0));
        assert_eq!(snap_to_pixels(Rect::new(8.0, 27.0, 100.2, 100.0), 1.0).width, 100.0);
        assert_eq!(snap_to_pixels(Rect::new(8.0, 27.0, 100.8, 100.0), 1.0).width, 101.0);
    }
}

#[cfg(test)]
mod background_size_tests {
    use super::used_bg_size;
    use gosub_interface::style::{BackgroundSize, LengthPercentageAuto as Lpa};

    /// One length is the width, and the height keeps the image's ratio; with no ratio, as for a
    /// gradient, it is the area's height.
    #[test]
    fn an_auto_height_keeps_the_ratio() {
        let size = BackgroundSize::Explicit(Lpa::Px(20.0), Lpa::Auto);
        assert_eq!(used_bg_size(size, Some((100.0, 50.0)), (300.0, 300.0)), (20.0, 10.0));
        assert_eq!(used_bg_size(size, None, (300.0, 120.0)), (20.0, 120.0));
    }

    /// A percentage size is of the positioning area. It used to fall back to filling the box.
    #[test]
    fn a_percentage_size_is_of_the_area() {
        let size = BackgroundSize::Explicit(Lpa::Percent(50.0), Lpa::Percent(50.0));
        assert_eq!(used_bg_size(size, Some((10.0, 10.0)), (200.0, 100.0)), (100.0, 50.0));
    }

    #[test]
    fn cover_and_contain_keep_the_ratio() {
        assert_eq!(
            used_bg_size(BackgroundSize::Contain, Some((100.0, 50.0)), (200.0, 200.0)),
            (200.0, 100.0)
        );
        assert_eq!(
            used_bg_size(BackgroundSize::Cover, Some((100.0, 50.0)), (200.0, 200.0)),
            (400.0, 200.0)
        );
    }
}
