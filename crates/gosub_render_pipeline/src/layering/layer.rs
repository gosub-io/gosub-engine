use crate::common::document::node::NodeId;
use crate::common::geo::Rect;
use crate::layering::clip::{paint_clips, Placement};
use crate::layouter::{ElementContext, LayoutElementId, LayoutElementNode, LayoutTree};
use crate::render::backend::{StickyConstraint, TileAnchor};
use gosub_interface::style::{ComputedStyle, Display, Float, LengthPercentageAuto, Position, Prop, ZIndex};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::ops::{AddAssign, ControlFlow};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayerId(u64);

impl LayerId {
    pub const fn new(val: u64) -> Self {
        Self(val)
    }
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

impl AddAssign<u64> for LayerId {
    fn add_assign(&mut self, rhs: u64) {
        self.0 += rhs;
    }
}

impl std::fmt::Display for LayerId {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "LayerId({})", self.0)
    }
}

#[derive(Clone)]
pub struct Layer {
    pub layer_id: LayerId,
    /// Stacking order (from the promoting element's `z-index`). The layer list is sorted by this
    /// so higher-`z-index` layers composite in front.
    pub order: isize,
    /// Group opacity: tiles rasterize normally and the compositor fades them as a unit.
    pub opacity: f32,
    /// How the layer responds to scroll - `Fixed` layers composite without the scroll offset.
    pub anchor: TileAnchor,
    pub elements: Vec<LayoutElementId>,
}

impl Layer {
    pub fn new(layer_id: LayerId, order: isize) -> Layer {
        Layer {
            layer_id,
            order,
            opacity: 1.0,
            anchor: TileAnchor::Scroll,
            elements: Vec::new(),
        }
    }

    fn add_element(&mut self, element_id: LayoutElementId) {
        self.elements.push(element_id);
    }
}

impl std::fmt::Debug for Layer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Layer").field("elements", &self.elements).finish()
    }
}

/// A list of layers that is returned by the pipeline stage
pub struct LayerList {
    pub layout_tree: Arc<LayoutTree>,
    /// Sorted by stacking order; the compositor and hit-test both walk this.
    pub layer_ids: RwLock<Vec<LayerId>>,
    pub layers: RwLock<HashMap<LayerId, Layer>>,
    next_layer_id: RwLock<LayerId>,
    /// DOM nodes that must NOT get per-element opacity: their layer is faded once at composite
    /// time, so applying it twice would darken them. See [`LayerList::is_opacity_grouped`].
    opacity_group_nodes: RwLock<HashSet<NodeId>>,
    /// Where each element may paint and how it maps to the page, for those something clips or
    /// transforms. See [`crate::layering::clip`].
    clips: HashMap<LayoutElementId, Placement>,
}

impl std::fmt::Debug for LayerList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayerList")
            .field("layout_tree", &self.layout_tree)
            .field("layers", &self.layers)
            .finish()
    }
}

impl Clone for LayerList {
    fn clone(&self) -> Self {
        Self {
            layout_tree: Arc::clone(&self.layout_tree),
            layer_ids: RwLock::new(self.layer_ids.read().clone()),
            layers: RwLock::new(self.layers.read().clone()),
            next_layer_id: RwLock::new(*self.next_layer_id.read()),
            opacity_group_nodes: RwLock::new(self.opacity_group_nodes.read().clone()),
            clips: self.clips.clone(),
        }
    }
}

impl LayerList {
    /// Build the layer list over `layout_tree`.
    ///
    /// Takes the tree already shared so the caller can keep its own handle on it - the engine
    /// retains one across frames to recompute geometry without rebuilding the taffy tree.
    pub fn new(layout_tree: Arc<LayoutTree>) -> LayerList {
        let clips = paint_clips(&layout_tree);
        let mut layer_list = LayerList {
            layout_tree,
            layers: RwLock::new(HashMap::new()),
            layer_ids: RwLock::new(Vec::new()),
            next_layer_id: RwLock::new(LayerId::new(0)),
            opacity_group_nodes: RwLock::new(HashSet::new()),
            clips,
        };

        layer_list.generate_layers();
        layer_list
    }

    /// @TODO: This must be done through rstar!
    /// Topmost element at the given viewport coordinates. Element boxes are in page space, so a
    /// scrolling layer is hit-tested at `viewport + scroll`, a `fixed` layer at the raw viewport.
    pub fn find_element_at(&self, vp_x: f64, vp_y: f64, scroll_x: f64, scroll_y: f64) -> Option<LayoutElementId> {
        let mut hit = None;
        self.walk_hit_targets(Some((vp_x, vp_y, scroll_x, scroll_y)), |target| {
            if self.is_visible(target.dom_node_id) {
                hit = Some(target.element);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        hit
    }

    /// Every box a point can hit, topmost first, hidden or not: the order
    /// [`Self::find_element_at`] tries them in, so the first that [contains](HitTarget::contains)
    /// a point and [is visible](Self::is_visible) is the one it finds. Whether a box is hidden is
    /// left to the hit: a paint-only repaint restyles boxes on the same list.
    pub fn hit_targets(&self) -> Vec<HitTarget> {
        let mut targets = Vec::new();
        self.walk_hit_targets(None, |target| {
            targets.push(HitTarget {
                element: target.element,
                node: target.dom_node_id,
                anchor: target.anchor,
                placement: target.placement.cloned(),
                margin_box: target.margin_box,
            });
            ControlFlow::Continue(())
        });
        targets
    }

    /// A hidden box is not a hit target; the point falls through to whatever is under it
    /// (css-ui-4 §5.1 via `visibility`). Reads the computed style, so asked only when needed.
    pub fn is_visible(&self, node: NodeId) -> bool {
        self.layout_tree.render_tree.doc.computed_style(node).is_visible()
    }

    /// The boxes a point may hit, topmost first, visible or not; with `at` (viewport x, y,
    /// scroll x, y) only those under that point. The collapsed-border overlay is left out.
    fn walk_hit_targets(
        &self,
        at: Option<(f64, f64, f64, f64)>,
        mut f: impl FnMut(HitTargetRef<'_>) -> ControlFlow<()>,
    ) {
        let layers = self.layers.read();
        // This assumes that the layers are ordered from top to bottom
        for layer_id in self.layer_ids.read().iter().rev() {
            let Some(layer) = layers.get(layer_id) else {
                continue;
            };
            // The point on the page as this layer sees it.
            let on_page = at
                .map(|(vp_x, vp_y, scroll_x, scroll_y)| viewport_to_page(layer.anchor, vp_x, vp_y, scroll_x, scroll_y));
            for element_id in layer.elements.iter().rev() {
                let Some(layout_element) = self.layout_tree.get_node_by_id(*element_id) else {
                    log::warn!("Layout element {:?} not found during hit test", element_id);
                    continue;
                };
                // The collapsed-border overlay is a paint phase, not content - never a hit target.
                if matches!(
                    layout_element.context,
                    crate::layouter::ElementContext::TableBorderOverlay(_)
                ) {
                    continue;
                }
                let placement = self.placement(*element_id);
                let margin_box = layout_element.box_model.margin_box;
                if let Some((x, y)) = on_page {
                    if !on_box(placement, margin_box, x, y) {
                        continue;
                    }
                }
                let target = HitTargetRef {
                    element: *element_id,
                    anchor: layer.anchor,
                    placement,
                    margin_box,
                    dom_node_id: layout_element.dom_node_id,
                };
                if f(target).is_break() {
                    return;
                }
            }
        }
    }

    /// Sticky constraint for a `position: sticky` element, else `None`. The cage should be the
    /// containing block's content box; we approximate it with the parent's, as there are no
    /// sub-scroll-containers yet. A root sticky element gets a zero-slack cage and never sticks.
    fn sticky_constraint(&self, el: &LayoutElementNode) -> Option<StickyConstraint> {
        let doc = &self.layout_tree.render_tree.doc;

        let style = doc.computed_style(el.dom_node_id);
        if style.box_group.position != Position::Sticky {
            return None;
        }

        // Physical `top`/`left` are the logical insets in this writing mode.
        let inset_top = read_px(&style, Prop::InsetBlockStart, style.inset.block_start);
        let inset_left = read_px(&style, Prop::InsetInlineStart, style.inset.inline_start);

        let natural = el.box_model.margin_box;
        let cage = el
            .parent
            .and_then(|pid| self.layout_tree.get_node_by_id(pid))
            .map(|p| p.box_model.content_box)
            .unwrap_or(natural);

        Some(StickyConstraint {
            inset_top,
            inset_left,
            natural_x: natural.x,
            natural_y: natural.y,
            natural_w: natural.width,
            natural_h: natural.height,
            cage_x: cage.x,
            cage_y: cage.y,
            cage_w: cage.width,
            cage_h: cage.height,
        })
    }

    /// Creates a new fully-opaque, scroll-anchored layer at the given order and returns its id.
    pub fn new_layer(&self, order: isize) -> LayerId {
        self.new_promoted_layer(order, 1.0, TileAnchor::Scroll)
    }

    pub fn new_promoted_layer(&self, order: isize, opacity: f32, anchor: TileAnchor) -> LayerId {
        let mut layer = Layer::new(self.next_layer_id(), order);
        layer.opacity = opacity;
        layer.anchor = anchor;
        let layer_id = layer.layer_id;
        self.layer_ids.write().push(layer_id);
        self.layers.write().insert(layer_id, layer);

        layer_id
    }

    /// The clips and transforms between `element_id` and the page, or `None` when there are none.
    pub fn placement(&self, element_id: LayoutElementId) -> Option<&Placement> {
        self.clips.get(&element_id)
    }

    /// Where `rect`, in `element_id`'s layout coordinates, is on the page once its transforms and
    /// its ancestors' are applied: the bounding box, for a rotated or skewed one. Clips are not
    /// applied.
    pub fn to_page(&self, element_id: LayoutElementId, rect: Rect) -> Rect {
        match self.placement(element_id).and_then(Placement::transform) {
            Some(transform) => {
                let (x, y, width, height) = transform.bounds(rect.x, rect.y, rect.width, rect.height);
                Rect::new(x, y, width, height)
            }
            None => rect,
        }
    }

    /// A page point in `element_id`'s layout coordinates, or `None` when it is clipped off.
    pub fn to_local(&self, element_id: LayoutElementId, x: f64, y: f64) -> Option<(f64, f64)> {
        self.placement(element_id)
            .map_or(Some((x, y)), |placement| placement.to_local(x, y))
    }

    /// Viewport point (`vp_x`, `vp_y`) on the page, as the layer `element_id` paints in sees it:
    /// a fixed layer does not scroll. Then [`Self::to_layout`] or [`Self::to_local`] takes it on.
    pub fn page_point(
        &self,
        element_id: LayoutElementId,
        vp_x: f64,
        vp_y: f64,
        scroll_x: f64,
        scroll_y: f64,
    ) -> (f64, f64) {
        let anchor = self
            .layers
            .read()
            .values()
            .find(|layer| layer.elements.contains(&element_id))
            .map_or(TileAnchor::Scroll, |layer| layer.anchor);
        viewport_to_page(anchor, vp_x, vp_y, scroll_x, scroll_y)
    }

    /// A page point in `element_id`'s layout coordinates, clipped off or not: for a drag, which
    /// follows the pointer outside the element. `None` when a transform flattens the plane.
    pub fn to_layout(&self, element_id: LayoutElementId, x: f64, y: f64) -> Option<(f64, f64)> {
        match self.placement(element_id).and_then(Placement::transform) {
            Some(transform) => transform.invert().map(|inverse| inverse.apply(x, y)),
            None => Some((x, y)),
        }
    }

    /// Group opacity for a layer; 1.0 if the layer is unknown.
    pub fn layer_opacity(&self, layer_id: LayerId) -> f32 {
        self.layers.read().get(&layer_id).map(|l| l.opacity).unwrap_or(1.0)
    }

    /// Scroll anchor for a layer; `Scroll` if the layer is unknown.
    pub fn layer_anchor(&self, layer_id: LayerId) -> TileAnchor {
        self.layers.read().get(&layer_id).map(|l| l.anchor).unwrap_or_default()
    }

    /// True when this DOM node's paint must skip per-element opacity because it belongs to an
    /// opacity compositing group (the whole layer is faded once at composite time instead).
    pub fn is_opacity_grouped(&self, node_id: NodeId) -> bool {
        self.opacity_group_nodes.read().contains(&node_id)
    }

    fn add_to_layer(&self, layer_id: LayerId, element_id: LayoutElementId) {
        if let Some(mut layers) = self.get_layer_mut(layer_id) {
            if let Some(layer) = layers.get_mut(&layer_id) {
                layer.add_element(element_id);
            } else {
                log::warn!("Layer {} not found in HashMap", layer_id);
            }
        }
    }

    fn get_layer_mut(&self, layer_id: LayerId) -> Option<parking_lot::RwLockWriteGuard<'_, HashMap<LayerId, Layer>>> {
        let layers = self.layers.write();
        if layers.contains_key(&layer_id) {
            Some(layers)
        } else {
            None
        }
    }

    fn generate_layers(&mut self) {
        self.layers.write().clear();

        let root_id = self.layout_tree.root_id;
        let default_layer_id = self.new_layer(0);

        self.traverse(default_layer_id, root_id, false, false, 0);

        // An open <select> dropdown floats above everything.
        if let Some(popup) = self.layout_tree.popup {
            let layer_id = self.new_layer(isize::MAX);
            self.add_to_layer(layer_id, popup);
        }

        // Composite order = stacking order. Sort layers by their `order` (z-index level); the sort is
        // stable, so layers at the same level keep DOM/creation order (the correct tie-break for
        // equal z-index). The compositor and hit-test both walk `layer_ids` in this order.
        let layers = self.layers.read();
        self.layer_ids
            .write()
            .sort_by_key(|id| layers.get(id).map(|l| l.order).unwrap_or(0));

        if std::env::var("LATTICE_DEBUG_LAYERS").is_ok() {
            for id in self.layer_ids.read().iter() {
                let Some(l) = layers.get(id) else { continue };
                eprintln!("layer {} order={}", id, l.order);
                for &eid in &l.elements {
                    let Some(el) = self.layout_tree.get_node_by_id(eid) else {
                        continue;
                    };
                    let doc = &self.layout_tree.render_tree.doc;
                    let tag = doc.tag_name(el.dom_node_id).unwrap_or_default();
                    let b = el.box_model.border_box;
                    let ctx = match &el.context {
                        crate::layouter::ElementContext::None => "none",
                        crate::layouter::ElementContext::Text(_) => "text",
                        crate::layouter::ElementContext::Image(_) => "image",
                        crate::layouter::ElementContext::Svg(_) => "svg",
                        crate::layouter::ElementContext::TableBorderOverlay(_) => "overlay",
                        crate::layouter::ElementContext::FormControl(_) => "control",
                        crate::layouter::ElementContext::SelectPopup(_) => "popup",
                    };
                    eprintln!(
                        "  el {:?} dom={:?} <{}> ctx={} border_box=({},{} {}x{})",
                        eid, el.dom_node_id, tag, ctx, b.x, b.y, b.width, b.height
                    );
                }
            }
        }
    }

    /// Walk the layout tree assigning each element to a layer. An element is *promoted* to its own
    /// layer (with its subtree) for a compositing reason (`opacity < 1`, `position: fixed`/`sticky`)
    /// even when nested, or once for a positioned `z-index`, which only re-levels its subtree.
    ///
    /// `in_promoted_group`: inside such a subtree, where images deliberately do NOT get their own
    /// layer so they move/fade with the group. `group_faded`: the enclosing layer has `opacity < 1`,
    /// which gates the per-element opacity skip. `inherited_order`: the enclosing stacking level.
    fn traverse(
        &self,
        layer_id: LayerId,
        layout_element_node_id: LayoutElementId,
        in_promoted_group: bool,
        group_faded: bool,
        inherited_order: isize,
    ) {
        let Some(layout_element) = self.layout_tree.get_node_by_id(layout_element_node_id) else {
            return;
        };
        let doc = &self.layout_tree.render_tree.doc;

        // The collapsed-border overlay is a paint phase of its table, not a real element. It
        // shares the table's DOM node, so style-driven promotion (position/opacity/fixed) would
        // re-promote it into a layer of its own - painting it out of order with respect to its
        // table. It joins the layer of its parent, the table or a row group, row or cell with a
        // layer of its own.
        if matches!(
            layout_element.context,
            crate::layouter::ElementContext::TableBorderOverlay(_)
        ) {
            self.add_border_overlay(layer_id, layout_element);
            return;
        }

        // OWN (non-inherited) styles only: descendants inherit the group through the layer and
        // must not each re-promote.
        let style = doc.computed_style(layout_element.dom_node_id);
        let own_opacity = if style.has(Prop::Opacity) {
            style.box_group.opacity
        } else {
            1.0
        };
        let is_fixed = style.has(Prop::Position) && style.box_group.position == Position::Fixed;
        // Sticky promotes like `fixed`, but its offset is resolved from scroll at composite time.
        let sticky = self.sticky_constraint(layout_element);

        // `z-index` only takes effect on positioned elements; `auto`/non-positioned stays at 0.
        let is_positioned = style.has(Prop::Position)
            && matches!(
                style.box_group.position,
                Position::Relative | Position::Absolute | Position::Fixed | Position::Sticky
            );
        let z_index: Option<isize> = match (is_positioned, style.box_group.z_index) {
            (true, ZIndex::Index(index)) if style.has(Prop::ZIndex) => Some(index as isize),
            _ => None,
        };
        // Stacking level for this element; the layer list is sorted by it after traversal, since
        // DOM order alone would put a `z-index: 0` layer on top of a `z-index: 1` one.
        let order = z_index.unwrap_or(inherited_order);

        // A compositing reason forces a layer even when nested, so the effect is not swallowed by
        // the parent layer; a plain `z-index` promotes once and otherwise carries `order` downward.
        let compositing = own_opacity < 1.0 || is_fixed || sticky.is_some();
        if compositing || (z_index.is_some() && !in_promoted_group) {
            let layer_opacity = own_opacity.clamp(0.0, 1.0);
            // Opacity is realised via `layer_opacity` regardless of the anchor, so a
            // sticky+opacity element still composes correctly.
            let anchor = if let Some(c) = sticky {
                TileAnchor::Sticky(c)
            } else if is_fixed {
                TileAnchor::Fixed
            } else {
                TileAnchor::Scroll
            };
            let group_layer_id = self.new_promoted_layer(order, layer_opacity, anchor);
            self.add_to_layer(group_layer_id, layout_element.id);
            let faded = layer_opacity < 1.0;
            // Only a faded layer risks double-darkening, so only then skip per-element opacity.
            if faded {
                self.opacity_group_nodes.write().insert(layout_element.dom_node_id);
            }
            for &child_id in &layout_element.children {
                self.traverse(group_layer_id, child_id, true, faded, order);
            }
            return;
        }

        // Positioned elements with `z-index: auto` paint after ALL in-flow content of their
        // stacking context (CSS 2.1 Appendix E step 8). A fresh layer at the same stacking level
        // achieves this: the stable sort keeps creation order, so it composites after the
        // enclosing layer, which holds both earlier and later in-flow siblings. Inside a
        // promoted group the split would break group compositing, so the subtree stays put.
        //
        // Inline-tables get the same treatment for a related reason: as atomic inline-level
        // content they paint in Appendix E step 7, after in-flow block borders (step 4) -
        // including an enclosing table's collapsed borders (w3c/csswg-drafts#11570). Painting
        // strictly in DOM order would put a following block sibling's border on top of them.
        let is_inline_table = style.has(Prop::Display) && style.box_group.display == Display::InlineTable;
        if (is_positioned && z_index.is_none() || is_inline_table) && !in_promoted_group {
            let positioned_layer_id = self.new_layer(order);
            self.add_to_layer(positioned_layer_id, layout_element.id);
            for &child_id in &layout_element.children {
                self.traverse(positioned_layer_id, child_id, in_promoted_group, group_faded, order);
            }
            return;
        }

        let is_image = doc
            .tag_name(layout_element.dom_node_id)
            .map(|tag| tag.eq_ignore_ascii_case("img"))
            .unwrap_or(false);

        if is_image && !in_promoted_group {
            let image_layer_id = self.new_layer(order);
            self.add_to_layer(image_layer_id, layout_element.id);
        } else {
            self.add_to_layer(layer_id, layout_element.id);
            // In a faded group, an element with no own opacity relies entirely on the layer fade.
            // One that declares its own keeps applying it per-element - an approximation.
            if in_promoted_group && group_faded && own_opacity >= 1.0 {
                self.opacity_group_nodes.write().insert(layout_element.dom_node_id);
            }
        }

        for &child_id in &layout_element.children {
            self.traverse(layer_id, child_id, in_promoted_group, group_faded, order);
        }
    }

    /// Adds a collapsed-border overlay in its paint phase. It is its parent's last child, so the
    /// parent's subtree ends the layer. Of that subtree, the block boxes stay before the overlay
    /// and paint under the borders, and the floats and inline content move after it and paint
    /// over them, keeping their order (CSS 2 Appendix E). An inner table's overlay is placed
    /// first; the outer one keeps the order it leaves.
    fn add_border_overlay(&self, layer_id: LayerId, overlay: &LayoutElementNode) {
        let mut layers = self.layers.write();
        let Some(layer) = layers.get_mut(&layer_id) else {
            return;
        };
        let elements = &mut layer.elements;
        let start = overlay
            .parent
            .and_then(|owner| elements.iter().rposition(|&id| id == owner));
        let Some(start) = start else {
            elements.push(overlay.id);
            return;
        };
        let subtree = elements.split_off(start + 1);
        let mut known = HashMap::with_capacity(subtree.len() + 1);
        known.insert(elements[start], false);
        let mut inline = Vec::new();
        for id in subtree {
            if self.is_inline_content(id, &mut known) {
                inline.push(id);
            } else {
                elements.push(id);
            }
        }
        elements.push(overlay.id);
        elements.extend(inline);
    }

    /// Whether `id` paints with the inline content of the subtree it is in: it is text, replaced
    /// content or a form control, or it is or sits in an inline-level or floated box. `known`
    /// holds the answers so far, and `false` for the subtree's root; a box with no `display` of
    /// its own is inline.
    fn is_inline_content(&self, id: LayoutElementId, known: &mut HashMap<LayoutElementId, bool>) -> bool {
        if let Some(&inline) = known.get(&id) {
            return inline;
        }
        let Some(el) = self.layout_tree.get_node_by_id(id) else {
            return false;
        };
        let own = match el.context {
            ElementContext::None => {
                let style = self.layout_tree.render_tree.doc.computed_style(el.dom_node_id);
                let inline_level = matches!(
                    style.declared_display(),
                    None | Some(
                        Display::Inline
                            | Display::InlineBlock
                            | Display::InlineFlex
                            | Display::InlineGrid
                            | Display::InlineTable
                    )
                );
                inline_level || style.has(Prop::Float) && style.box_group.float != Float::None
            }
            ElementContext::TableBorderOverlay(_) => false,
            _ => true,
        };
        let inline = own || el.parent.is_some_and(|parent| self.is_inline_content(parent, known));
        known.insert(id, inline);
        inline
    }

    fn next_layer_id(&self) -> LayerId {
        let mut nid = self.next_layer_id.write();
        let id = *nid;
        *nid += 1;
        id
    }
}

/// A declared inset as px. `None` for `auto` and for a percentage - a percentage inset on a
/// sticky element is not resolved here yet, so it sticks to nothing.
fn read_px(style: &ComputedStyle, prop: Prop, inset: LengthPercentageAuto) -> Option<f64> {
    if !style.has(prop) {
        return None;
    }
    inset.to_px().map(f64::from)
}

/// A box a point can hit, as [`LayerList::hit_targets`] lists them.
#[derive(Clone, Debug)]
pub struct HitTarget {
    pub element: LayoutElementId,
    /// The node laid out into the box: a pseudo-element's own id for a generated box.
    pub node: NodeId,
    /// How the box's layer moves with the scroll.
    pub anchor: TileAnchor,
    /// The clips and transforms between the page and the box; `None` is the page itself.
    pub placement: Option<Placement>,
    /// In the box's own coordinates.
    pub margin_box: Rect,
}

impl HitTarget {
    /// Whether viewport point (`vp_x`, `vp_y`) at scroll (`scroll_x`, `scroll_y`) is on the box:
    /// inside its margin box, past its clips and through its transforms.
    pub fn contains(&self, vp_x: f64, vp_y: f64, scroll_x: f64, scroll_y: f64) -> bool {
        let (x, y) = viewport_to_page(self.anchor, vp_x, vp_y, scroll_x, scroll_y);
        on_box(self.placement.as_ref(), self.margin_box, x, y)
    }
}

/// A [`HitTarget`] borrowed from its list, for a hit test on the list itself.
struct HitTargetRef<'a> {
    element: LayoutElementId,
    anchor: TileAnchor,
    placement: Option<&'a Placement>,
    margin_box: Rect,
    dom_node_id: NodeId,
}

/// Whether page point (`x`, `y`) is inside `margin_box` once past the clips and transforms of
/// `placement` (`None` is the page itself).
fn on_box(placement: Option<&Placement>, margin_box: Rect, x: f64, y: f64) -> bool {
    placement
        .map_or(Some((x, y)), |placement| placement.to_local(x, y))
        .is_some_and(|(x, y)| margin_box.contains(x, y))
}

/// A viewport point in the page coordinates of a layer anchored by `anchor`: the composite
/// mapping `vp = page - scroll + sticky_offset` inverted.
fn viewport_to_page(anchor: TileAnchor, vp_x: f64, vp_y: f64, scroll_x: f64, scroll_y: f64) -> (f64, f64) {
    match anchor {
        TileAnchor::Fixed => (vp_x, vp_y),
        TileAnchor::Scroll => (vp_x + scroll_x, vp_y + scroll_y),
        TileAnchor::Sticky(c) => {
            let (dx, dy) = c.offset(scroll_x, scroll_y);
            (vp_x + scroll_x - dx, vp_y + scroll_y - dy)
        }
    }
}
