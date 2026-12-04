//! Where each element may paint.
//!
//! A box whose `overflow` is not `visible` clips its descendants to its padding box (CSS Overflow
//! 3, §3). Those clips follow the containing block chain, not the DOM: an absolutely positioned box
//! escapes a clipping ancestor that sits below its containing block, and a fixed box escapes them
//! all. `clip` and `clip-path: inset()` clip the box itself and everything under it, fixed boxes
//! included.

use crate::common::geo::Rect;
use crate::layouter::scroll_extent::{clips, viewport_overflow_node};
use crate::layouter::{ElementContext, LayoutElementId, LayoutTree};
use gosub_interface::style::{ComputedStyle, Display, Float, Position, Prop};
use gosub_interface::used::length;
use gosub_lattice::CellClip;
use std::collections::HashMap;

/// Stands in for "no edge" on an axis that does not clip.
const FAR: f64 = 1e9;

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

/// What clips a box placed under some element, by how the box is positioned.
#[derive(Clone, Copy, Default)]
struct Clips {
    /// An in-flow, relative or sticky box.
    flow: Option<Rect>,
    /// An absolutely positioned box: only what clips at or above its containing block.
    abs: Option<Rect>,
    /// A fixed box: only `clip` and `clip-path`.
    fixed: Option<Rect>,
}

/// The clip of every element that has one, in page coordinates.
pub fn paint_clips(tree: &LayoutTree) -> HashMap<LayoutElementId, Rect> {
    let doc = tree.render_tree.doc.as_ref();
    let viewport = viewport_overflow_node(doc);
    let mut out = HashMap::new();

    let mut stack = vec![(tree.root_id, Clips::default())];
    while let Some((id, clips_here)) = stack.pop() {
        let Some(el) = tree.get_node_by_id(id) else {
            continue;
        };
        // A table's collapsed borders are clipped as the table is, also the part a row or cell
        // with a layer of its own paints. The overlay carries the table's DOM node.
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
            let mut clip = out.get(&table.id).copied();
            // A row or cell moved out of a table that clips its overflow is cut off at the table,
            // its borders with it. The edge is the table's border box: the table's own borders
            // are its border, not its overflow.
            if el.parent != Some(table.id) {
                let (clip_x, clip_y) = clips(doc, table.dom_node_id);
                if clip_x || clip_y {
                    let b = table.box_model.border_box;
                    let (x, width) = if clip_x { (b.x, b.width) } else { (-FAR, 2.0 * FAR) };
                    let (y, height) = if clip_y { (b.y, b.height) } else { (-FAR, 2.0 * FAR) };
                    clip = and(clip, Some(Rect::new(x, y, width, height)));
                }
            }
            if let Some(rect) = clip {
                out.insert(id, rect);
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
        let own = and(
            match position {
                Position::Fixed => clips_here.fixed,
                Position::Absolute => clips_here.abs,
                _ => clips_here.flow,
            },
            shape,
        );
        if let Some(rect) = own {
            out.insert(id, rect);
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
            let inner = and(own, overflow);
            Clips {
                flow: inner,
                // A positioned box is the containing block of the absolutely positioned boxes
                // under it.
                abs: if position == Position::Static {
                    and(clips_here.abs, shape)
                } else {
                    inner
                },
                fixed: and(clips_here.fixed, shape),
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
            let clips = if caption { under_caption } else { under };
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
