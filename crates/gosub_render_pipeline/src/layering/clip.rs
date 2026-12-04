//! Where each element may paint.
//!
//! A box whose `overflow` is not `visible` clips its descendants to its padding box (CSS Overflow
//! 3, §3). Those clips follow the containing block chain, not the DOM: an absolutely positioned box
//! escapes a clipping ancestor that sits below its containing block, and a fixed box escapes them
//! all. `clip` and `clip-path: inset()` clip the box itself and everything under it, fixed boxes
//! included.
//!
//! A `transform` moves the box and everything under it, its clips with it. Layout leaves boxes
//! where flow put them, so what stands between an element and the page is a chain: from the page
//! inwards, the clips of each coordinate space and the transforms that lead from one to the next.

use crate::common::document::node::{NodeId as DomNodeId, NodeType};
use crate::common::document::pipeline_doc::PipelineDocument;
use crate::common::geo::Rect;
use crate::layouter::scroll_extent::{clips, viewport_overflow_node};
use crate::layouter::taffy::is_atomic_tag;
use crate::layouter::{ElementContext, LayoutElementId, LayoutElementNode, LayoutTree};
use gosub_interface::affine::Affine;
use gosub_interface::style::{ComputedStyle, Display, Float, Position, Prop};
use gosub_interface::used::{self, length};
use gosub_lattice::CellClip;
use std::collections::HashMap;
use std::sync::Arc;

/// Stands in for "no edge" on an axis that does not clip.
pub(crate) const FAR: f64 = 1e9;

/// The overlap of `a` and `b`, empty (zero-sized) when they do not overlap.
pub fn intersect(a: Rect, b: Rect) -> Rect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = (a.x + a.width).min(b.x + b.width);
    let bottom = (a.y + a.height).min(b.y + b.height);
    Rect::new(x, y, (right - x).max(0.0), (bottom - y).max(0.0))
}

/// Both clips; `None` is no clip.
fn and(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (Some(a), Some(b)) => Some(intersect(a, b)),
        (a, b) => a.or(b),
    }
}

/// One step from the page towards an element's own coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// Clip to this rect, in the coordinates the steps before it leave.
    Clip(Rect),
    /// Map the coordinates after it into those before it.
    Transform(Affine),
}

/// Where an element may paint and how its coordinates map to the page: `steps` from the page
/// inwards, then `clip` in the element's own coordinates. The default is the page itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Placement {
    pub steps: Arc<[Step]>,
    pub clip: Option<Rect>,
}

impl Placement {
    /// Clipped to `rect` too, in the current coordinates.
    pub(crate) fn and(&self, rect: Option<Rect>) -> Self {
        Self {
            steps: Arc::clone(&self.steps),
            clip: and(self.clip, rect),
        }
    }

    /// Everything after this in coordinates `transform` maps into the current ones.
    pub(crate) fn then(&self, transform: Affine) -> Self {
        let steps: Vec<Step> = self
            .steps
            .iter()
            .copied()
            .chain(self.clip.map(Step::Clip))
            .chain([Step::Transform(transform)])
            .collect();
        Self {
            steps: Arc::from(steps),
            clip: None,
        }
    }

    fn is_page(&self) -> bool {
        self.steps.is_empty() && self.clip.is_none()
    }

    /// The transforms composed: own coordinates to page coordinates.
    #[must_use]
    pub fn transform(&self) -> Option<Affine> {
        self.steps
            .iter()
            .filter_map(|step| match step {
                Step::Transform(m) => Some(*m),
                Step::Clip(_) => None,
            })
            .reduce(Affine::then)
    }

    /// The point (x, y) of the page in the element's own coordinates, or `None` when a clip on
    /// the way cuts it off or a transform flattens the plane.
    #[must_use]
    pub fn to_local(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let (mut x, mut y) = (x, y);
        for step in self.steps.iter() {
            match step {
                Step::Clip(rect) if !rect.contains(x, y) => return None,
                Step::Clip(_) => {}
                Step::Transform(m) => (x, y) = m.invert()?.apply(x, y),
            }
        }
        self.clip.is_none_or(|clip| clip.contains(x, y)).then_some((x, y))
    }

    /// The page area `rect`, in the element's own coordinates, covers: the bounding box of where
    /// its transforms take it, inside the bounding box of every clip on the way. `None` when a
    /// clip leaves nothing of it.
    #[must_use]
    pub fn page_bounds(&self, rect: Rect) -> Option<Rect> {
        self.map_out(rect, |rect, clip| {
            let rect = intersect(rect, clip);
            (rect.width > 0.0 && rect.height > 0.0).then_some(rect)
        })
    }

    /// As [`Self::page_bounds`], but a clip only stops `rect` at its edges, axis by axis: a box
    /// wholly past a clip on one axis still reaches as far as it does on the other. What the
    /// scroll extent counts.
    #[must_use]
    pub(crate) fn page_reach(&self, rect: Rect) -> Rect {
        let clamp = |rect: Rect, clip: Rect| {
            let (left, right) = (clip.x, clip.x + clip.width);
            let (top, bottom) = (clip.y, clip.y + clip.height);
            let x = rect.x.max(left).min(right);
            let y = rect.y.max(top).min(bottom);
            let x2 = (rect.x + rect.width).max(left).min(right);
            let y2 = (rect.y + rect.height).max(top).min(bottom);
            Some(Rect::new(x, y, x2 - x, y2 - y))
        };
        // Clamping never drops the box, so `map_out` always has one.
        self.map_out(rect, clamp).unwrap_or(rect)
    }

    /// `rect` taken out to the page, through each clip by `cut` and through each run of
    /// transforms between two clips at once: the bounding box of a bounding box is bigger than
    /// the box, so nested rotations that cancel out would grow it.
    fn map_out(&self, rect: Rect, cut: impl Fn(Rect, Rect) -> Option<Rect>) -> Option<Rect> {
        let through = |m: Affine, r: Rect| {
            let (x, y, width, height) = m.bounds(r.x, r.y, r.width, r.height);
            Rect::new(x, y, width, height)
        };
        let mut bounds = match self.clip {
            Some(clip) => cut(rect, clip)?,
            None => rect,
        };
        let mut pending: Option<Affine> = None;
        for step in self.steps.iter().rev() {
            match *step {
                Step::Transform(m) => pending = Some(pending.map_or(m, |inner| m.then(inner))),
                Step::Clip(clip) => {
                    if let Some(m) = pending.take() {
                        bounds = through(m, bounds);
                    }
                    bounds = cut(bounds, clip)?;
                }
            }
        }
        Some(pending.map_or(bounds, |m| through(m, bounds)))
    }

    /// Whether a transform on the way flattens the plane: the element and everything under it is
    /// not displayed (css-transforms-1 §10).
    #[must_use]
    pub fn is_flat(&self) -> bool {
        self.steps.iter().any(|step| match step {
            Step::Transform(m) => m.invert().is_none(),
            Step::Clip(_) => false,
        })
    }

    /// Whether nothing is shown: a clip on the way leaves nothing, or a transform flattens the
    /// plane.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.is_flat()
            || self
                .steps
                .iter()
                .filter_map(|step| match step {
                    Step::Clip(rect) => Some(rect),
                    Step::Transform(_) => None,
                })
                .chain(self.clip.as_ref())
                .any(|rect| rect.width <= 0.0 || rect.height <= 0.0)
    }
}

/// What clips a box placed under some element, by how the box is positioned.
#[derive(Clone, Default)]
struct Clips {
    /// An in-flow, relative or sticky box.
    flow: Placement,
    /// An absolutely positioned box: only what clips at or above its containing block.
    abs: Placement,
    /// A fixed box: only `clip` and `clip-path`.
    fixed: Placement,
}

impl Clips {
    fn then(&self, transform: Affine) -> Self {
        Self {
            flow: self.flow.then(transform),
            abs: self.abs.then(transform),
            fixed: self.fixed.then(transform),
        }
    }
}

/// The transform of a box, if it is one that can be transformed: not an inline box, a table
/// column or a column group (css-transforms-1 §2, "transformable element"). In the coordinates
/// the box is laid out in. `None` for the later parts of a box laid out as several elements (a
/// table's border overlay): they move with the first part's transform.
pub(crate) fn own_transform(tree: &LayoutTree, el: &LayoutElementNode, style: &ComputedStyle) -> Option<Affine> {
    let parent = el.parent.and_then(|parent| tree.get_node_by_id(parent));
    let column = style.has(Prop::Display)
        && matches!(
            style.box_group.display,
            Display::TableColumn | Display::TableColumnGroup
        );
    let later_part = matches!(el.context, ElementContext::TableBorderOverlay(_))
        || parent.is_some_and(|parent| parent.dom_node_id == el.dom_node_id);
    if column || later_part || is_inline_box(tree, el, style) {
        return None;
    }
    let b = reference_box(tree, el);
    used::transform(&style.box_group, (b.x, b.y, b.width, b.height))
}

/// Whether `el` is an inline box: `display: inline`, not replaced, and not made block-level by
/// being positioned out of flow, floated, or a flex or grid item (css-display-3 §2.7).
fn is_inline_box(tree: &LayoutTree, el: &LayoutElementNode, style: &ComputedStyle) -> bool {
    let doc = tree.render_tree.doc.as_ref();
    if style.box_group.display != Display::Inline || is_atomic(doc, el.dom_node_id) {
        return false;
    }
    let out_of_flow =
        style.has(Prop::Position) && matches!(style.box_group.position, Position::Absolute | Position::Fixed);
    let floated = style.has(Prop::Float) && style.box_group.float != Float::None;
    let item = el
        .parent
        .and_then(|parent| tree.get_node_by_id(parent))
        .is_some_and(|parent| {
            matches!(
                doc.computed_style(parent.dom_node_id).box_group.display,
                Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
            )
        });
    !(out_of_flow || floated || item)
}

/// Whether `id` is a replaced element or a form control: an atomic inline when `display:
/// inline`, laid out as one box whatever its content, loaded or not.
fn is_atomic(doc: &dyn PipelineDocument, id: DomNodeId) -> bool {
    doc.get_node_by_id(id)
        .is_some_and(|node| matches!(&node.node_type, NodeType::Element(data) if is_atomic_tag(&data.tag_name)))
}

/// The box percentages and the origin of a transform refer to: the border box, or for a table
/// the table wrapper box, which takes its captions in too. A table's transform moves the wrapper
/// box (WPT css-transforms/transform-table-*).
fn reference_box(tree: &LayoutTree, el: &LayoutElementNode) -> Rect {
    let doc = tree.render_tree.doc.as_ref();
    let mut b = el.box_model.border_box;
    let style = doc.computed_style(el.dom_node_id);
    if !(style.has(Prop::Display) && matches!(style.box_group.display, Display::Table | Display::InlineTable)) {
        return b;
    }
    for child in el.children.iter().filter_map(|&id| tree.get_node_by_id(id)) {
        let child_style = doc.computed_style(child.dom_node_id);
        if child_style.has(Prop::Display) && child_style.box_group.display == Display::TableCaption {
            let m = child.box_model.margin_box;
            let (left, top) = (b.x.min(m.x), b.y.min(m.y));
            let right = (b.x + b.width).max(m.x + m.width);
            let bottom = (b.y + b.height).max(m.y + m.height);
            b = Rect::new(left, top, right - left, bottom - top);
        }
    }
    b
}

/// The transforms of `id` and its ancestors composed: its layout coordinates to the page's. For
/// layout, which has no [`Placement`]s yet.
pub(crate) fn page_transform(tree: &LayoutTree, id: LayoutElementId) -> Option<Affine> {
    transform_below(tree, id, None)
}

/// The transforms of `id` and its ancestors below `top` composed, `top`'s own left out. Up to
/// the page when `top` is `None`.
pub(crate) fn transform_below(tree: &LayoutTree, id: LayoutElementId, top: Option<LayoutElementId>) -> Option<Affine> {
    let doc = tree.render_tree.doc.as_ref();
    let mut transform: Option<Affine> = None;
    let mut current = tree.get_node_by_id(id);
    while let Some(el) = current.filter(|el| Some(el.id) != top) {
        if let Some(own) = own_transform(tree, el, &doc.computed_style(el.dom_node_id)) {
            transform = Some(transform.map_or(own, |inner| own.then(inner)));
        }
        current = el.parent.and_then(|parent| tree.get_node_by_id(parent));
    }
    transform
}

/// The placement of every element that is clipped or transformed.
pub fn paint_clips(tree: &LayoutTree) -> HashMap<LayoutElementId, Placement> {
    let doc = tree.render_tree.doc.as_ref();
    let viewport = viewport_overflow_node(doc);
    let mut out = HashMap::new();

    let mut stack = vec![(tree.root_id, Clips::default())];
    while let Some((id, clips_here)) = stack.pop() {
        let Some(el) = tree.get_node_by_id(id) else {
            continue;
        };
        // A table's collapsed borders are clipped and moved as the table is, also the part a row
        // or cell with a layer of its own paints. The overlay carries the table's DOM node.
        if matches!(el.context, ElementContext::TableBorderOverlay(_)) {
            let mut table = el.parent.and_then(|parent| tree.get_node_by_id(parent));
            while let Some(parent) = table {
                if parent.dom_node_id == el.dom_node_id {
                    break;
                }
                table = parent.parent.and_then(|parent| tree.get_node_by_id(parent));
            }
            let Some(table) = table else {
                continue;
            };
            let mut placement: Placement = out.get(&table.id).cloned().unwrap_or_default();
            // A row or cell moved out of a table that clips its overflow is cut off at the table,
            // its borders with it. The edge is the table's border box: the table's own borders
            // are its border, not its overflow.
            if el.parent != Some(table.id) {
                let (clip_x, clip_y) = clips(doc, table.dom_node_id);
                if clip_x || clip_y {
                    let b = table.box_model.border_box;
                    let (x, width) = if clip_x { (b.x, b.width) } else { (-FAR, 2.0 * FAR) };
                    let (y, height) = if clip_y { (b.y, b.height) } else { (-FAR, 2.0 * FAR) };
                    placement = placement.and(Some(Rect::new(x, y, width, height)));
                }
            }
            // Inside that clip, the part's borders move with its transform and those of the row
            // group or row it is in, as its background does.
            if let Some(transform) = el.parent.and_then(|part| transform_below(tree, part, Some(table.id))) {
                placement = placement.then(transform);
            }
            if !placement.is_page() {
                out.insert(id, placement);
            }
            continue;
        }
        let style = doc.computed_style(el.dom_node_id);
        let position = if style.has(Prop::Position) {
            style.box_group.position
        } else {
            Position::Static
        };
        let shape = shape_clip(el.box_model.border_box, &style, position);
        // A table cell spanning a `visibility: collapse` track clips its content to its border
        // box, and one left with no visible track paints nothing (css-tables-3 §5.4.1).
        let b = el.box_model.border_box;
        let (shape, cell_clip) = match el.cell_clip {
            Some(CellClip::Whole { .. }) => (and(shape, Some(Rect::new(b.x, b.y, 0.0, 0.0))), None),
            Some(CellClip::Content { .. }) => (shape, Some(b)),
            None => (shape, None),
        };
        // The box's own paint and everything under it move with its transform; its own `clip` and
        // `clip-path` and the `overflow` clip move with it.
        let clips_here = match own_transform(tree, el, &style) {
            Some(transform) => clips_here.then(transform),
            None => clips_here,
        };
        let own = match position {
            Position::Fixed => &clips_here.fixed,
            Position::Absolute => &clips_here.abs,
            _ => &clips_here.flow,
        }
        .and(shape);
        if !own.is_page() {
            out.insert(id, own.clone());
        }

        // The box the window takes its overflow from clips nothing itself, and an inline box
        // has no overflow to clip (§3 "applies to block containers, flex and grid containers").
        // A positioned or floated one is blockified.
        let floated = style.has(Prop::Float) && style.box_group.float != Float::None;
        let inline = style.has(Prop::Display)
            && style.box_group.display == Display::Inline
            && !matches!(position, Position::Absolute | Position::Fixed)
            && !floated;
        let (clip_x, clip_y) = if Some(el.dom_node_id) == viewport || inline {
            (false, false)
        } else {
            clips(doc, el.dom_node_id)
        };
        let overflow = (clip_x || clip_y).then(|| {
            let p = el.box_model.padding_box;
            let (x, width) = if clip_x { (p.x, p.width) } else { (-FAR, 2.0 * FAR) };
            let (y, height) = if clip_y { (p.y, p.height) } else { (-FAR, 2.0 * FAR) };
            Rect::new(x, y, width, height)
        });
        let under_with = |overflow: Option<Rect>| {
            let inner = own.and(overflow);
            Clips {
                flow: inner.clone(),
                // A positioned box is the containing block of the absolutely positioned boxes
                // under it.
                abs: if position == Position::Static {
                    clips_here.abs.and(shape)
                } else {
                    inner
                },
                fixed: clips_here.fixed.and(shape),
            }
        };
        let under = under_with(and(overflow, cell_clip));
        // A table's `overflow` clips its grid, not its captions (css-tables-3 §3.6.1). A caption
        // anywhere else, a generated one under a block say, is clipped as usual.
        let table =
            style.has(Prop::Display) && matches!(style.box_group.display, Display::Table | Display::InlineTable);
        let under_caption = under_with(None);

        for &child_id in &el.children {
            let child = tree.get_node_by_id(child_id);
            let caption = table
                && child.is_some_and(|child| {
                    let style = doc.computed_style(child.dom_node_id);
                    style.has(Prop::Display) && style.box_group.display == Display::TableCaption
                });
            let clips = if caption { under_caption.clone() } else { under.clone() };
            stack.push((child_id, clips));
        }
    }
    out
}

/// What the box's own `clip` and `clip-path` leave of it, from its border box.
fn shape_clip(border_box: Rect, style: &ComputedStyle, position: Position) -> Option<Rect> {
    let b = border_box;
    let rect = style
        .box_group
        .clip
        .filter(|_| style.has(Prop::Clip) && matches!(position, Position::Absolute | Position::Fixed))
        .map(|[top, right, bottom, left]| {
            let x = b.x + left.map_or(0.0, f64::from);
            let y = b.y + top.map_or(0.0, f64::from);
            let right = b.x + right.map_or(b.width, f64::from);
            let bottom = b.y + bottom.map_or(b.height, f64::from);
            Rect::new(x, y, (right - x).max(0.0), (bottom - y).max(0.0))
        });
    let path = style
        .box_group
        .clip_path
        .filter(|_| style.has(Prop::ClipPath))
        .map(|[top, right, bottom, left]| {
            let (top, bottom) = (length(top, b.height), length(bottom, b.height));
            let (left, right) = (length(left, b.width), length(right, b.width));
            Rect::new(
                b.x + left,
                b.y + top,
                (b.width - left - right).max(0.0),
                (b.height - top - bottom).max(0.0),
            )
        });
    and(rect, path)
}
