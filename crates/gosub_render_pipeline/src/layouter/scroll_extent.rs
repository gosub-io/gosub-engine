//! How far the page scrolls: the viewport's scrollable overflow (CSS Overflow 3, §2.2).
//!
//! The page is not the root element's box. A root with `height: 100%` is exactly one window
//! tall, and a body taller than that overflows it: the overflow is still the page, and the
//! window scrolls over it. Taking the root's box as the page made that content unreachable -
//! nothing past the first window drew, and nothing scrolled to it.
//!
//! The extent is the root's margin box grown by the border box of every box under it, with
//! four exceptions:
//! - a box that clips (`overflow` other than `visible`) adds its own box, not what it clips -
//!   on the axis it clips: `overflow-x: clip` beside a visible `overflow-y` still lets a tall
//!   child make the page taller;
//! - a `position: fixed` box sits in the window, not on the page, and adds nothing;
//! - a box with no area (zero width or height) adds nothing of its own;
//! - the root's `overflow`, or the body's when the root's is `visible`, is the window's, and that
//!   box itself then clips nothing (§3.3). A window that is `hidden` or `clip` on an axis does
//!   not scroll past the root's box on it; `auto` and `scroll` still scroll over everything.
//!
//! Only the far edges count: the page starts at the origin, and overflow above or left of it is
//! out of reach in any browser.

use crate::common::document::node::NodeId as DomNodeId;
use crate::common::document::pipeline_doc::PipelineDocument;
use crate::common::geo::{Dimension, Rect};
use crate::layering::clip::{own_transform, Placement, FAR};
use crate::layouter::{ElementContext, LayoutTree};
use gosub_interface::style::{Overflow, Position, Prop};

/// `id`'s `overflow` on each axis, as computed: `visible` beside a value that scrolls or hides
/// becomes `auto` (CSS Overflow 3, §3.1), so only `visible` beside `visible` or `clip` stays.
pub(crate) fn overflow(doc: &dyn PipelineDocument, id: DomNodeId) -> (Overflow, Overflow) {
    let style = doc.computed_style(id);
    let x = if style.has(Prop::OverflowX) {
        style.box_group.overflow_x
    } else {
        Overflow::Visible
    };
    let y = if style.has(Prop::OverflowY) {
        style.box_group.overflow_y
    } else {
        Overflow::Visible
    };
    let scrolls = |v| !matches!(v, Overflow::Visible | Overflow::Clip);
    match (x, y) {
        (Overflow::Visible, y) if scrolls(y) => (Overflow::Auto, y),
        (x, Overflow::Visible) if scrolls(x) => (x, Overflow::Auto),
        both => both,
    }
}

/// Whether `id`'s box clips what overflows it, horizontally and vertically.
pub(crate) fn clips(doc: &dyn PipelineDocument, id: DomNodeId) -> (bool, bool) {
    let (x, y) = overflow(doc, id);
    (x != Overflow::Visible, y != Overflow::Visible)
}

fn is_fixed(doc: &dyn PipelineDocument, id: DomNodeId) -> bool {
    let style = doc.computed_style(id);
    style.has(Prop::Position) && style.box_group.position == Position::Fixed
}

/// The box whose `overflow` the window takes: the root's, or the body's when the root's is
/// `visible` (§3.3). That box itself clips nothing.
pub(crate) fn viewport_overflow_node(doc: &dyn PipelineDocument) -> Option<DomNodeId> {
    let visible = (Overflow::Visible, Overflow::Visible);
    match doc.html_node_id() {
        Some(id) if overflow(doc, id) != visible => Some(id),
        _ => doc.body_node_id(),
    }
}

/// The size of the page the window scrolls over, measured from the origin.
pub fn scrollable_extent(layout_tree: &LayoutTree) -> Dimension {
    let Some(root) = layout_tree.get_node_by_id(layout_tree.root_id) else {
        return layout_tree.root_dimension;
    };
    // The root's own transform moves the root and everything under it.
    let doc = layout_tree.render_tree.doc.as_ref();
    let root_placement = match own_transform(layout_tree, root, &doc.computed_style(root.dom_node_id)) {
        Some(own) => Placement::default().then(own),
        None => Placement::default(),
    };
    let root_box = root_placement.page_reach(root.box_model.margin_box);
    let mut right = root_box.x + root_box.width;
    let mut bottom = root_box.y + root_box.height;

    // The window takes the root's `overflow`, or the body's when the root's is `visible`, and the
    // box it came from clips nothing itself. The window then stops at the root's box on an axis
    // it hides or clips; `auto` and `scroll` scroll over the overflow.
    let visible = (Overflow::Visible, Overflow::Visible);
    let propagated = viewport_overflow_node(doc);
    let (window_x, window_y) = propagated.map_or(visible, |id| overflow(doc, id));
    let stops = |v| matches!(v, Overflow::Hidden | Overflow::Clip);
    let (window_x, window_y) = (stops(window_x), stops(window_y));

    // Each box with the clips and transforms above it, as paint places it: a box counts by the
    // bounding box of how far it reaches inside its clips, where its transforms put it. A box
    // that clips one axis clips its subtree to its padding box on that axis only, so a box wholly
    // past that clip still counts on the other axis.
    if window_x && window_y {
        return Dimension::new(right.max(0.0), bottom.max(0.0));
    }
    let mut stack: Vec<_> = root.children.iter().map(|&id| (id, root_placement.clone())).collect();
    while let Some((id, above)) = stack.pop() {
        let Some(el) = layout_tree.get_node_by_id(id) else {
            continue;
        };
        if is_fixed(doc, el.dom_node_id) {
            continue;
        }
        // A collapsed-border overlay adds nothing: its box is padded for snapping and would add a
        // pixel. What its strips paint lies on its table and cells, except the outer half of
        // the border of a cell moved off the table, which is ink, not scrollable overflow.
        if matches!(el.context, ElementContext::TableBorderOverlay(_)) {
            continue;
        }
        let placement = match own_transform(layout_tree, el, &doc.computed_style(el.dom_node_id)) {
            Some(own) => above.then(own),
            None => above,
        };
        // A box whose transform flattens the plane is not shown, nor is anything under it.
        if placement.is_flat() {
            continue;
        }
        // A box with no area adds nothing of its own, though what overflows it still does.
        let b = el.box_model.border_box;
        if b.width > 0.0 && b.height > 0.0 {
            // On an axis where a clip stopped it at the clip's edge it has no extent left and adds
            // nothing: that edge is the clipping box's own, which counts if the box has area. A
            // turn other than a quarter gives such a stopped box extent on both axes again; only
            // a clipping box with no area lets that show.
            let shown = placement.page_reach(b);
            if !window_x && shown.width > 0.0 {
                right = right.max(shown.x + shown.width);
            }
            if !window_y && shown.height > 0.0 {
                bottom = bottom.max(shown.y + shown.height);
            }
        }
        // A table cell spanning a `visibility: collapse` track clips what is in it to its border
        // box, or hides it all (css-tables-3 §5.4.1).
        if el.cell_clip.is_some() {
            continue;
        }
        let (clips_x, clips_y) = if Some(el.dom_node_id) == propagated {
            (false, false)
        } else {
            clips(doc, el.dom_node_id)
        };
        // Clipped on both axes, the subtree shows inside the box, which is already counted.
        if clips_x && clips_y {
            continue;
        }
        let placement = if clips_x || clips_y {
            let p = el.box_model.padding_box;
            let (x, width) = if clips_x { (p.x, p.width) } else { (-FAR, 2.0 * FAR) };
            let (y, height) = if clips_y { (p.y, p.height) } else { (-FAR, 2.0 * FAR) };
            placement.and(Some(Rect::new(x, y, width, height)))
        } else {
            placement
        };
        stack.extend(el.children.iter().map(|&child| (child, placement.clone())));
    }

    Dimension::new(right.max(0.0), bottom.max(0.0))
}
