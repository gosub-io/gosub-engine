use gosub_lattice::{
    BoxEdges, CellClip, CellLayer, CellLayout, CssLength, CssProp, Side, TableRole, TableTree, VerticalAlign,
};

use crate::common::document::node::{NodeId as DomNodeId, NodeType};
use crate::common::document::pipeline_doc::PipelineDocument;
use crate::common::geo::{Coordinate, Dimension, Rect};
use crate::layouter::abspos;
use crate::layouter::box_model::{BoxModel, Edges};
use crate::layouter::float::{float_side, position_is_out_of_flow};
use crate::layouter::taffy::{CellHeight, TaffyLayouter, MAX_LAYOUT_DEPTH};
use crate::layouter::{
    CollapsedCellBorders, CollapsedSlot, ElementContext, LayoutElementId, LayoutElementNode, LayoutTree, TableLayer,
};
use gosub_interface::style::{Display, LengthPercentage, LengthPercentageAuto, Position, Prop};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Adapter that bridges `gosub_lattice`'s `TableTree` with the render pipeline's
/// `LayoutTree`/`PipelineDocument`. Layout results are staged in `pending` and
/// converted to absolute `BoxModel`s by `apply_positions()` after
/// `compute_table_layout` returns.
pub struct PipelineTableTree<'a> {
    doc: &'a dyn PipelineDocument,
    layouter: &'a mut TaffyLayouter,
    layout_tree: &'a mut LayoutTree,
    dom_to_layout: &'a HashMap<DomNodeId, LayoutElementId>,
    /// Relative CellLayouts written by `compute_table_layout`.
    pending: HashMap<DomNodeId, CellLayout>,
    /// How each cell of a `border-collapse` table paints its borders; holds exactly the
    /// collapsed cells.
    collapsed_paint: HashMap<DomNodeId, CollapsedCellBorders>,
    /// Rows of a `border-collapse` table with slots no cell covers.
    collapsed_slots: HashMap<DomNodeId, Vec<CollapsedSlot>>,
    /// Cells spanning a `visibility: collapse` track, and how they are clipped.
    clips: HashMap<DomNodeId, CellClip>,
    /// Under `border-collapse`, the border each cell takes up in layout, as lattice reported it:
    /// half of each resolved edge. The arena keeps the CSS border until the cell is laid out
    /// again, so this is the one that matches the width lattice hands to `layout_cell`.
    collapsed_cell_borders: HashMap<DomNodeId, BoxEdges>,
    /// Cells whose subtree was re-laid-out via `relayout_cell` this pass. Only
    /// these get the `content_offset_y` vertical-align shift: their children
    /// are freshly anchored at the cell top, so the shift applies exactly once.
    relaid: HashSet<DomNodeId>,
    /// Per cell, the background layers lattice reported, positioned relative to the table.
    layers: HashMap<DomNodeId, Vec<CellLayer<DomNodeId>>>,
    /// Under `border-collapse`, the table's outer border halves, as lattice reported them.
    collapsed_table_borders: Option<BoxEdges>,
    /// Per cell and caption, its padding as lattice resolved it: percentages are of the table,
    /// which the cell's own re-layout cannot resolve against.
    cell_padding: HashMap<DomNodeId, BoxEdges>,
    /// Memo for `subtree_contains_table`: `layout_cell` asks per cell per pass, and each
    /// walk re-materializes anonymous wrappers, so uncached it is superlinear in table size.
    contains_table_cache: RefCell<HashMap<DomNodeId, bool>>,
    /// The table being laid out and the width lattice takes its percentages of, for a `calc()`
    /// size of the table's own. `None` until a layout sets it.
    table_width_basis: Option<(DomNodeId, f64)>,
}

impl<'a> PipelineTableTree<'a> {
    pub fn new(
        doc: &'a dyn PipelineDocument,
        layouter: &'a mut TaffyLayouter,
        layout_tree: &'a mut LayoutTree,
        dom_to_layout: &'a HashMap<DomNodeId, LayoutElementId>,
    ) -> Self {
        Self {
            doc,
            layouter,
            layout_tree,
            dom_to_layout,
            pending: HashMap::new(),
            collapsed_paint: HashMap::new(),
            collapsed_slots: HashMap::new(),
            clips: HashMap::new(),
            collapsed_cell_borders: HashMap::new(),
            relaid: HashSet::new(),
            layers: HashMap::new(),
            collapsed_table_borders: None,
            cell_padding: HashMap::new(),
            contains_table_cache: RefCell::new(HashMap::new()),
            table_width_basis: None,
        }
    }

    /// Whether percentage heights under the cell resolve against it: its own `height` is a
    /// length, or its table's is a length or a percentage (css-tables-3 §3.10.6).
    fn percent_heights_resolve(&self, id: DomNodeId) -> bool {
        matches!(self.css_length(id, CssProp::Height), CssLength::Px(_)) || {
            let mut cur = self.doc.parent(id);
            while let Some(node) = cur.filter(|&node| self.table_role(node) != TableRole::Table) {
                cur = self.doc.parent(node);
            }
            cur.is_some_and(|table| !matches!(self.css_length(table, CssProp::Height), CssLength::Auto))
        }
    }

    /// True when the DOM subtree under `id` contains a `display: table` node.
    /// Such cells keep the first-pass height approximation: re-running taffy on
    /// them would clobber the box models lattice computed for the inner table.
    fn subtree_contains_table(&self, id: DomNodeId) -> bool {
        self.subtree_contains_table_bounded(id, 0).0
    }

    /// `(contains a table, gave up on depth)`.
    ///
    /// This walks the DOM, not the layout tree, so the layout depth cap does not bound it on its
    /// own - the same hole `collect_tables_preorder` closes, and a cell holding 20,000 nested
    /// elements reached it here. It stops at [`MAX_LAYOUT_DEPTH`] for the same reason: every
    /// level of the DOM path to a box is a level of the layout tree too, so a table deeper than
    /// the cap has no layout box, and the caller's nested-table branch would find no height for
    /// it either.
    ///
    /// A truncated answer is *not* cached. The bound is on depth below the node being asked
    /// about, so the same node can be reached at different depths from different cells; caching
    /// a `false` that only means "did not look far enough" would hand it to a shallower caller
    /// that would have looked deep enough.
    fn subtree_contains_table_bounded(&self, id: DomNodeId, depth: usize) -> (bool, bool) {
        if let Some(&hit) = self.contains_table_cache.borrow().get(&id) {
            return (hit, false);
        }
        if depth >= MAX_LAYOUT_DEPTH {
            return (false, true);
        }

        let mut hit = false;
        let mut truncated = false;
        for &child in self.doc.children(id).iter() {
            if is_table_box(self.doc, child) {
                hit = true;
                break;
            }
            let (child_hit, child_truncated) = self.subtree_contains_table_bounded(child, depth + 1);
            truncated |= child_truncated;
            if child_hit {
                hit = true;
                break;
            }
        }

        if !truncated {
            self.contains_table_cache.borrow_mut().insert(id, hit);
        }
        (hit, truncated)
    }

    /// Sum of the border-box heights of the nested tables directly contained in a cell (not
    /// counting tables nested deeper inside those). Zero if the cell holds no table. This lets
    /// a table cell grow to contain a nested table whose height lattice computes in a later pass.
    /// One side of a table's padding as its layout box has it, for the padding properties of a
    /// table node; `None` for anything else.
    fn resolved_table_padding(&self, id: DomNodeId, prop: CssProp) -> Option<f64> {
        if !matches!(
            prop,
            CssProp::PaddingTop | CssProp::PaddingRight | CssProp::PaddingBottom | CssProp::PaddingLeft
        ) || !is_table_box(self.doc, id)
        {
            return None;
        }
        let padding = self
            .dom_to_layout
            .get(&id)
            .and_then(|layout_id| self.layout_tree.arena.get(layout_id))?
            .box_model
            .padding;
        Some(match prop {
            CssProp::PaddingTop => padding.top,
            CssProp::PaddingRight => padding.right,
            CssProp::PaddingBottom => padding.bottom,
            _ => padding.left,
        })
    }

    /// The padding of cell or caption `id` as lattice resolved it, which it does before measuring
    /// it. The padding of the box the first pass laid out stands in only for a node lattice did
    /// not hand one, which does not happen for a table it lays out.
    fn cell_padding(&self, id: DomNodeId, bm: &BoxModel) -> BoxEdges {
        self.cell_padding.get(&id).copied().unwrap_or(BoxEdges {
            top: bm.padding.top,
            right: bm.padding.right,
            bottom: bm.padding.bottom,
            left: bm.padding.left,
        })
    }

    /// The table's own `width`, `min-width` or `max-width` when it is a `calc()`, resolved against
    /// the width lattice takes the table's percentages of. Lattice has no form for a `calc()`.
    fn resolved_table_calc_size(&self, id: DomNodeId, prop: CssProp) -> Option<f64> {
        let (table, basis) = self.table_width_basis.filter(|&(table, _)| table == id)?;
        let size = &self.doc.computed_style(table).size;
        let value = match prop {
            CssProp::Width => size.width,
            CssProp::MinWidth => size.min_width,
            CssProp::MaxWidth => size.max_width,
            _ => return None,
        };
        match value {
            LengthPercentageAuto::Calc { .. } => gosub_interface::used::length_auto(value, basis),
            _ => None,
        }
    }

    fn nested_table_height(&self, cell_layout_id: LayoutElementId) -> f32 {
        let Some(el) = self.layout_tree.arena.get(&cell_layout_id) else {
            return 0.0;
        };
        let mut total = 0.0;
        for &child_id in &el.children {
            let Some(child) = self.layout_tree.arena.get(&child_id) else {
                continue;
            };
            let is_table = is_table_box(self.doc, child.dom_node_id);
            if is_table {
                // Self-contained nested table - stop here, don't double-count its inner tables.
                // MARGIN box: the table's margins are part of the content extent it occupies
                // in the cell (negative margins can collapse it out entirely).
                total += child.box_model.margin_box.height.max(0.0) as f32;
            } else {
                // The table may be wrapped (e.g. in an anonymous box); keep descending.
                total += self.nested_table_height(child_id);
            }
        }
        total
    }

    /// Convert pending relative positions to absolute `BoxModel`s in the arena.
    /// Must be called after `compute_table_layout` returns, with the `table_width` it returned:
    /// the arena still holds the table's previous size.
    pub fn apply_positions(
        &mut self,
        table_dom_id: DomNodeId,
        table_width: f64,
        border_corrected: &mut HashSet<DomNodeId>,
    ) {
        // Under border-collapse the grid (incl. the perimeter border halves) starts at
        // the table's BORDER box origin - the table's own border joined the conflict
        // inside lattice and no longer insets the content. The box model read here is
        // still the taffy first-pass one, whose border/padding would inset wrongly.
        let collapse = borders_collapse(self.doc, table_dom_id);
        let table_bm = self
            .dom_to_layout
            .get(&table_dom_id)
            .and_then(|id| self.layout_tree.arena.get(id))
            .map(|e| e.box_model);
        let table_abs = table_bm
            .map(|bm| {
                let b = if collapse { bm.border_box } else { bm.content_box };
                Coordinate::new(b.x, b.y)
            })
            .unwrap_or(Coordinate::ZERO);
        // A caption's containing block is the table wrapper, as wide as the table's border box;
        // the grid's parts are in the grid. Under collapse lattice's width already is the border box.
        let own_edges_x = table_bm.filter(|_| !collapse).map_or(0.0, |bm| {
            bm.border.left + bm.border.right + bm.padding.left + bm.padding.right
        });
        let inset_basis = InsetBasis {
            grid_width: table_width,
            caption_width: table_width + own_edges_x,
        };

        let pending = std::mem::take(&mut self.pending);
        apply_recursive(
            self.doc,
            table_dom_id,
            table_abs,
            Coordinate::ZERO,
            inset_basis,
            &pending,
            &self.collapsed_paint,
            &self.collapsed_slots,
            &self.clips,
            &self.relaid,
            border_corrected,
            self.dom_to_layout,
            self.layouter,
            &mut self.layout_tree.arena,
        );

        // The layers are table-relative; each cell keeps them relative to its own border box.
        for (cell, layers) in std::mem::take(&mut self.layers) {
            let Some(element) = self
                .dom_to_layout
                .get(&cell)
                .and_then(|id| self.layout_tree.arena.get_mut(id))
            else {
                continue;
            };
            let origin = element.box_model.border_box;
            element.table_layers = layers
                .into_iter()
                .map(|layer| TableLayer {
                    dom_node_id: layer.node,
                    layout_id: self.dom_to_layout.get(&layer.node).copied(),
                    rect: Rect::new(
                        table_abs.x + layer.position.x - origin.x,
                        table_abs.y + layer.position.y - origin.y,
                        layer.size.width,
                        layer.size.height,
                    ),
                })
                .collect();
        }
    }
}

/// How far `position: relative` moves a table part from where the table put it: captions, cells,
/// rows and row groups move, a row taking the cells that start in it along (css-position-3
/// §3.4). `left` wins over `right` and `top` over `bottom`.
///
/// Percentages resolve against the containing block (CSS 2 §9.3.2): horizontally the grid's
/// width, or for a caption the table wrapper's (CSS 2 §17.4). Vertically they behave as `auto`:
/// neither the grid's height nor the wrapper's is definite for the parts inside.
fn relative_shift(doc: &dyn PipelineDocument, id: DomNodeId, basis: InsetBasis) -> Coordinate {
    let style = doc.computed_style(id);
    if !style.has(Prop::Position) || style.box_group.position != Position::Relative {
        return Coordinate::ZERO;
    }
    let width = if style.box_group.display == Display::TableCaption {
        basis.caption_width
    } else {
        basis.grid_width
    };
    let side = |value, basis: Option<f64>| match (value, basis) {
        (LengthPercentageAuto::Percent(_) | LengthPercentageAuto::Calc { .. }, None) => None,
        (value, basis) => gosub_interface::used::length_auto(value, basis.unwrap_or(0.0)),
    };
    let inset = &style.inset;
    let x = side(inset.inline_start, Some(width)).or_else(|| side(inset.inline_end, Some(width)).map(|r| -r));
    let y = side(inset.block_start, None).or_else(|| side(inset.block_end, None).map(|b| -b));
    Coordinate::new(x.unwrap_or(0.0), y.unwrap_or(0.0))
}

/// What the percentages of a table part's `position: relative` insets resolve against.
#[derive(Clone, Copy)]
struct InsetBasis {
    grid_width: f64,
    caption_width: f64,
}

#[allow(clippy::too_many_arguments)]
fn apply_recursive(
    doc: &dyn PipelineDocument,
    id: DomNodeId,
    parent_abs: Coordinate,
    // Translation to apply to non-pending children. For nodes inside a
    // lattice-repositioned cell this is (new_cell_abs - old_cell_abs), plus
    // the cell's vertical-align shift when its subtree was re-anchored.
    offset: Coordinate,
    inset_basis: InsetBasis,
    pending: &HashMap<DomNodeId, CellLayout>,
    collapsed_paint: &HashMap<DomNodeId, CollapsedCellBorders>,
    collapsed_slots: &HashMap<DomNodeId, Vec<CollapsedSlot>>,
    clips: &HashMap<DomNodeId, CellClip>,
    relaid: &HashSet<DomNodeId>,
    // Cells whose skipped-relayout subtree already received the raw-vs-collapsed border
    // shift; the correction is a one-time conversion, not a per-pass translation.
    border_corrected: &mut HashSet<DomNodeId>,
    dom_to_layout: &HashMap<DomNodeId, LayoutElementId>,
    // For the word boxes of text split into words, which `dom_to_layout` does not hold.
    layouter: &TaffyLayouter,
    arena: &mut HashMap<LayoutElementId, LayoutElementNode>,
) {
    // Iterative, because this walks the DOM rather than the layout tree and so is not bounded by
    // the layout depth cap: a cell holding 20,000 nested elements overflowed the stack here, and
    // on a successful table layout the subtree is walked a second time. Unlike the other DOM
    // walks in this file it cannot simply stop at the cap - a pending cell can sit at a shallow
    // depth underneath a deep subtree, and its position still has to be applied.
    //
    // Children are pushed in reverse so they pop in document order, which keeps the traversal -
    // and every box it writes - identical to the recursion this replaces.
    let mut stack = vec![(id, parent_abs, offset)];
    while let Some((id, parent_abs, offset)) = stack.pop() {
        for child_id in doc.children(id).into_iter().rev() {
            match pending.get(&child_id) {
                None => {
                    // Non-table-structure node: shift it by the accumulated translation
                    // so it stays correctly positioned relative to its parent cell.
                    let mapped = dom_to_layout.get(&child_id).copied();
                    for layout_id in mapped.iter().chain(layouter.text_words(child_id)) {
                        if let Some(element) = arena.get_mut(layout_id) {
                            translate_box_model(&mut element.box_model, offset);
                        }
                    }
                    stack.push((child_id, parent_abs, offset));
                }
                Some(cell_layout) => {
                    let shift = relative_shift(doc, child_id, inset_basis);
                    let abs = Coordinate::new(
                        parent_abs.x + cell_layout.position.x + shift.x,
                        parent_abs.y + cell_layout.position.y + shift.y,
                    );
                    // Read old position before overwriting so we can compute the
                    // translation needed for non-pending children of this cell.
                    let old_box = dom_to_layout
                        .get(&child_id)
                        .and_then(|&lid| arena.get(&lid))
                        .map(|el| el.box_model);
                    let old_abs = old_box
                        .map(|bm| Coordinate::new(bm.border_box.x, bm.border_box.y))
                        .unwrap_or(abs);
                    if let Some(&layout_id) = dom_to_layout.get(&child_id) {
                        if let Some(element) = arena.get_mut(&layout_id) {
                            element.box_model = cell_layout_to_box_model(cell_layout, abs);
                            element.collapsed_borders = collapsed_paint.get(&child_id).cloned();
                            element.collapsed_slots = collapsed_slots.get(&child_id).cloned().unwrap_or_default();
                            element.cell_clip = clips.get(&child_id).copied();
                        }
                    }
                    // vertical-align: only cells whose subtree was re-anchored at the
                    // cell top this pass get the shift, so it applies exactly once.
                    let valign_shift = if relaid.contains(&child_id) {
                        cell_layout.content_offset_y
                    } else {
                        0.0
                    };
                    // Skipped-relayout collapsed cells (nested-table guard): their children were
                    // positioned by the FIRST taffy pass with the raw CSS border widths, but the
                    // collapse geometry replaced those with half the resolved boundary. Shift the
                    // subtree by the difference so content sits at the collapsed content origin.
                    // Rows are in `pending` too but never collapsed cells; `collapsed_paint` is the
                    // exact "collapsed cell" predicate.
                    let border_delta = if !relaid.contains(&child_id)
                        && collapsed_paint.contains_key(&child_id)
                        && border_corrected.insert(child_id)
                    {
                        let child_border = &doc.computed_style(child_id).border;
                        let raw_left = f64::from(child_border.left_width);
                        let raw_top = f64::from(child_border.top_width);
                        let dl = cell_layout.border.left - raw_left;
                        let dt = cell_layout.border.top - raw_top;
                        if dl != 0.0 || dt != 0.0 {
                            Coordinate::new(dl, dt)
                        } else {
                            Coordinate::ZERO
                        }
                    } else {
                        Coordinate::ZERO
                    };
                    // Likewise the padding: the content of a cell that was not laid out again sits
                    // inside the padding of the box it replaces, which for a percentage is not
                    // what lattice resolved against the table.
                    let padding_delta = match old_box {
                        Some(bm)
                            if !relaid.contains(&child_id)
                                && matches!(table_role(doc, child_id), TableRole::Cell | TableRole::Caption) =>
                        {
                            Coordinate::new(
                                cell_layout.padding.left - bm.padding.left,
                                cell_layout.padding.top - bm.padding.top,
                            )
                        }
                        _ => Coordinate::ZERO,
                    };
                    let child_offset = Coordinate::new(
                        abs.x - old_abs.x + border_delta.x + padding_delta.x,
                        abs.y - old_abs.y + valign_shift + border_delta.y + padding_delta.y,
                    );
                    stack.push((child_id, abs, child_offset));
                }
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// How many boxes the table passes moved on this thread. Tests use it to check that the
    /// work grows with the size of the page and not with its square.
    pub(crate) static TRANSLATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn translate_box_model(bm: &mut BoxModel, offset: Coordinate) {
    if offset.x == 0.0 && offset.y == 0.0 {
        return;
    }
    #[cfg(test)]
    TRANSLATIONS.with(|n| n.set(n.get() + 1));
    bm.border_box.x += offset.x;
    bm.border_box.y += offset.y;
    bm.padding_box.x += offset.x;
    bm.padding_box.y += offset.y;
    bm.content_box.x += offset.x;
    bm.content_box.y += offset.y;
    bm.margin_box.x += offset.x;
    bm.margin_box.y += offset.y;
}

fn cell_layout_to_box_model(layout: &CellLayout, abs: Coordinate) -> BoxModel {
    let border_box = Rect::new(abs.x, abs.y, layout.size.width, layout.size.height);
    let mut bm = BoxModel::new(
        border_box,
        Edges {
            top: layout.padding.top,
            right: layout.padding.right,
            bottom: layout.padding.bottom,
            left: layout.padding.left,
        },
        Edges {
            top: layout.border.top,
            right: layout.border.right,
            bottom: layout.border.bottom,
            left: layout.border.left,
        },
        Edges {
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        },
    );
    // Percentage padding is of the table, so it can be wider than the cell: the content box is
    // then empty, as the cell's content was measured, not negative.
    bm.content_box.width = bm.content_box.width.max(0.0);
    bm.content_box.height = bm.content_box.height.max(0.0);
    bm
}

impl TableTree for PipelineTableTree<'_> {
    type NodeId = DomNodeId;

    /// The DOM children, less what generates no box among the table's parts.
    ///
    /// Every child of a table, row group or row that is not itself a table part is laid out as
    /// an anonymous cell, so the indentation between rows, a comment or a hidden `<input>` would
    /// each make a row of their own. CSS 2 §17.2.1 treats them as `display: none`. A cell's
    /// children are its content and are left alone.
    fn children(&self, id: DomNodeId) -> Vec<DomNodeId> {
        let children = self.doc.children(id);
        match self.table_role(id) {
            TableRole::Table
            | TableRole::RowGroup
            | TableRole::HeaderGroup
            | TableRole::FooterGroup
            | TableRole::Row => children
                .into_iter()
                .filter(|&child| !self.doc.generates_no_table_box(child))
                .collect(),
            _ => children,
        }
    }

    fn table_role(&self, id: DomNodeId) -> TableRole {
        table_role(self.doc, id)
    }

    fn css_length(&self, id: DomNodeId, prop: CssProp) -> CssLength {
        // The table's own padding is what the grid gets wrapped in afterwards, and that comes
        // from the table's box as taffy resolved it. Lattice places the grid and the caption
        // inside and outside of it, so it is handed the same resolved pixels rather than a
        // percentage to resolve on its own and maybe differently.
        if let Some(side) = self.resolved_table_padding(id, prop) {
            return CssLength::Px(side);
        }
        if let Some(size) = self.resolved_table_calc_size(id, prop) {
            return CssLength::Px(size);
        }
        let style = self.doc.computed_style(id);
        let (size, border, padding, margin) = (&style.size, &style.border, &style.padding, &style.margin);
        // A `calc()` mixing a length and a percentage is laid out as though it were not declared,
        // as it is by taffy (see `CssTaffyConverter::lpa`): the lengths read here are paddings and
        // margins, unset at 0, and sizes, unset at `auto`. The table's own width, min-width and
        // max-width are the exception, resolved above.
        let length = |value: LengthPercentage| match value {
            LengthPercentage::Px(px) => CssLength::Px(f64::from(px)),
            LengthPercentage::Percent(pct) => CssLength::Percent(f64::from(pct)),
            LengthPercentage::Calc { .. } => CssLength::Px(0.0),
        };
        let length_auto = |value: LengthPercentageAuto| match value {
            LengthPercentageAuto::Px(px) => CssLength::Px(f64::from(px)),
            LengthPercentageAuto::Percent(pct) => CssLength::Percent(f64::from(pct)),
            LengthPercentageAuto::Auto | LengthPercentageAuto::Calc { .. } => CssLength::Auto,
        };
        let margin_length = |value: LengthPercentageAuto| match value {
            LengthPercentageAuto::Calc { .. } => CssLength::Px(0.0),
            value => length_auto(value),
        };
        match prop {
            CssProp::Width => length_auto(size.width),
            CssProp::Height => length_auto(size.height),
            CssProp::MinWidth => length_auto(size.min_width),
            CssProp::MinHeight => length_auto(size.min_height),
            CssProp::MaxWidth => length_auto(size.max_width),
            CssProp::MaxHeight => length_auto(size.max_height),
            CssProp::BorderTopWidth => CssLength::Px(f64::from(border.top_width)),
            CssProp::BorderRightWidth => CssLength::Px(f64::from(border.right_width)),
            CssProp::BorderBottomWidth => CssLength::Px(f64::from(border.bottom_width)),
            CssProp::BorderLeftWidth => CssLength::Px(f64::from(border.left_width)),
            CssProp::PaddingTop => length(padding.top),
            CssProp::PaddingRight => length(padding.right),
            CssProp::PaddingBottom => length(padding.bottom),
            CssProp::PaddingLeft => length(padding.left),
            CssProp::MarginTop => margin_length(margin.top),
            CssProp::MarginRight => margin_length(margin.right),
            CssProp::MarginBottom => margin_length(margin.bottom),
            CssProp::MarginLeft => margin_length(margin.left),
            // border-spacing is inherited, so the computed value carries the cascade down to
            // the user-agent default (`table { border-spacing: 2px }`).
            CssProp::BorderSpacingX => CssLength::Px(f64::from(style.inherited.border_spacing_x)),
            CssProp::BorderSpacingY => CssLength::Px(f64::from(style.inherited.border_spacing_y)),
            // Px(1.0) is the lattice sentinel for `table-layout: fixed`.
            CssProp::TableLayout => match style.box_group.table_layout {
                gosub_interface::style::TableLayout::Fixed => CssLength::Px(1.0),
                gosub_interface::style::TableLayout::Auto => CssLength::Auto,
            },
            // Px(1.0) = `border-collapse: collapse` (inherited, so it walks up).
            CssProp::BorderCollapse => match style.inherited.border_collapse {
                gosub_interface::style::BorderCollapse::Collapse => CssLength::Px(1.0),
                gosub_interface::style::BorderCollapse::Separate => CssLength::Auto,
            },
            // Px(1.0) = `caption-side: bottom`.
            CssProp::CaptionSide => match style.inherited.caption_side {
                gosub_interface::style::CaptionSide::Bottom => CssLength::Px(1.0),
                gosub_interface::style::CaptionSide::Top => CssLength::Auto,
            },
            // Px(1.0) = `box-sizing: border-box`.
            CssProp::BoxSizing => match style.box_group.box_sizing {
                gosub_interface::style::BoxSizing::BorderBox => CssLength::Px(1.0),
                gosub_interface::style::BoxSizing::ContentBox => CssLength::Auto,
            },
            // Resolved by the dedicated trait method, not css_length.
            CssProp::VerticalAlign => CssLength::Auto,
            // Px(1.0) = `visibility: collapse`.
            CssProp::Visibility => match style.inherited.visibility {
                gosub_interface::style::Visibility::Collapse => CssLength::Px(1.0),
                _ => CssLength::Auto,
            },
        }
    }

    fn attr_usize(&self, id: DomNodeId, attr: &str) -> Option<usize> {
        let node = self.doc.get_node_by_id(id)?;
        match &node.node_type {
            NodeType::Element(data) => data.attributes.get(attr)?.parse::<usize>().ok(),
            _ => None,
        }
    }

    fn set_layout(&mut self, id: DomNodeId, layout: CellLayout) {
        self.pending.insert(id, layout);
    }

    fn set_cell_clip(&mut self, id: DomNodeId, clip: CellClip) {
        self.clips.insert(id, clip);
    }

    fn set_cell_layers(&mut self, id: DomNodeId, layers: Vec<CellLayer<DomNodeId>>) {
        self.layers.insert(id, layers);
    }

    fn set_collapsed_cell_borders(&mut self, id: DomNodeId, layout: BoxEdges) {
        self.collapsed_cell_borders.insert(id, layout);
        if let Some(&layout_id) = self.dom_to_layout.get(&id) {
            self.layouter.set_cell_borders(layout_id, layout);
        }
    }

    fn set_collapsed_table_borders(&mut self, _id: DomNodeId, halves: BoxEdges) {
        self.collapsed_table_borders = Some(halves);
    }

    fn set_cell_padding(&mut self, id: DomNodeId, padding: BoxEdges) {
        self.cell_padding.insert(id, padding);
    }

    fn set_collapsed_cell_paint(&mut self, id: DomNodeId, paint: CollapsedCellBorders) {
        self.collapsed_paint.insert(id, paint);
    }

    fn set_collapsed_row_paint(&mut self, id: DomNodeId, slots: Vec<CollapsedSlot>) {
        self.collapsed_slots.insert(id, slots);
    }

    fn border_style(&self, id: DomNodeId, side: Side) -> gosub_lattice::BorderStyle {
        use gosub_interface::style::BorderStyle as Css;
        use gosub_lattice::BorderStyle as Lattice;
        let border = &self.doc.computed_style(id).border;
        let style = match side {
            Side::Top => border.top_style,
            Side::Right => border.right_style,
            Side::Bottom => border.bottom_style,
            Side::Left => border.left_style,
        };
        match style {
            Css::None => Lattice::None,
            Css::Hidden => Lattice::Hidden,
            Css::Solid => Lattice::Solid,
            Css::Dashed => Lattice::Dashed,
            Css::Dotted => Lattice::Dotted,
            Css::Double => Lattice::Double,
            Css::Groove => Lattice::Groove,
            Css::Ridge => Lattice::Ridge,
            Css::Inset => Lattice::Inset,
            Css::Outset => Lattice::Outset,
        }
    }

    fn layout_cell(&mut self, id: DomNodeId, available_width: f64) -> f64 {
        let Some(&layout_id) = self.dom_to_layout.get(&id) else {
            return 0.0;
        };

        // Cells hosting a nested table re-use the first-pass height instead of
        // re-laying-out: the nested table's real height is only known after
        // lattice lays it out, and the second (bottom-up) pass in
        // `post_process_tables` propagates it up here.
        if self.subtree_contains_table(id) {
            if let Some(element) = self.layout_tree.arena.get(&layout_id) {
                let taffy_h = element.box_model.content_box.height;
                return taffy_h.max(f64::from(self.nested_table_height(layout_id)));
            }
            return 0.0;
        }

        // Re-run taffy on the cell subtree at the lattice column width so the
        // content (wrapping, alignment, stacked blocks) is laid out against the
        // real cell geometry instead of the first pass's equal-share width.
        // `available_width` is the inner (content) width; taffy sizes the cell's
        // border box, so add the cell's own border and padding back. Under
        // collapse that is the border lattice took off, not the CSS one the
        // arena may still hold.
        let Some(bm) = self.layout_tree.arena.get(&layout_id).map(|el| el.box_model) else {
            return 0.0;
        };
        let collapsed = self.collapsed_cell_borders.get(&id).map(|b| b.left + b.right);
        let padding = self.cell_padding(id, &bm);
        let extras = collapsed.unwrap_or(bm.border.left + bm.border.right) + padding.left + padding.right;
        let height = CellHeight::Measure {
            specified: self.percent_heights_resolve(id),
        };
        if let Some(content_h) = self.layouter.relayout_cell(
            self.layout_tree,
            layout_id,
            (available_width + extras) as f32,
            padding,
            height,
        ) {
            self.relaid.insert(id);
            return f64::from(content_h);
        }

        // Fallback: the content height from the taffy first pass.
        self.layout_tree
            .arena
            .get(&layout_id)
            .map(|el| el.box_model.content_box.height)
            .unwrap_or(0.0)
    }

    /// Only a cell with a percentage height under it that resolves is laid out again: in flow,
    /// when its own `height` or its table's counts as specified (css-tables-3 §3.10.6), and
    /// absolutely positioned, always.
    fn layout_cell_at_height(&mut self, id: DomNodeId, inner_width: f64, inner_height: f64) -> Option<f64> {
        if !self.relaid.contains(&id) {
            return None;
        }
        let &layout_id = self.dom_to_layout.get(&id)?;
        let specified = self.percent_heights_resolve(id);
        let percent = |value: LengthPercentageAuto| matches!(value, LengthPercentageAuto::Percent(_));
        let has_percent_child = self.doc.children(id).into_iter().any(|child| {
            let style = self.doc.computed_style(child);
            percent(style.size.height) || percent(style.size.min_height) || percent(style.size.max_height)
        });
        let (in_flow, out_of_flow) = self.layouter.percent_heights_under_cell(self.layout_tree, layout_id);
        if !(specified && (has_percent_child || in_flow)) && !out_of_flow {
            return None;
        }

        let bm = self.layout_tree.arena.get(&layout_id)?.box_model;
        let padding = self.cell_padding(id, &bm);
        let width = inner_width + bm.border.left + bm.border.right + padding.left + padding.right;
        let height = inner_height + bm.border.top + bm.border.bottom + padding.top + padding.bottom;
        self.layouter
            .relayout_cell(
                self.layout_tree,
                layout_id,
                width as f32,
                padding,
                CellHeight::Final {
                    height: height as f32,
                    specified,
                },
            )
            .map(f64::from)
    }

    /// The cell's own `vertical-align`; see the free function of the same name.
    fn vertical_align(&self, id: DomNodeId) -> VerticalAlign {
        vertical_align(self.doc, id)
    }

    fn cell_baseline(&mut self, id: DomNodeId) -> Option<f64> {
        let &layout_id = self.dom_to_layout.get(&id)?;
        let cell_top = self.layout_tree.arena.get(&layout_id)?.box_model.border_box.y;
        Some(first_line_baseline(self.layouter, self.layout_tree, self.doc, layout_id)? - cell_top)
    }

    fn cell_intrinsic_widths(&mut self, id: DomNodeId) -> (f64, f64) {
        let Some(&layout_id) = self.dom_to_layout.get(&id) else {
            if std::env::var("LATTICE_DEBUG").is_ok() {
                eprintln!("lattice-dbg: cell {:?} NOT in dom_to_layout", id);
            }
            return (0.0, 0.0);
        };
        // Max-content is taffy's answer at unlimited width. Min-content is the widest
        // unbreakable run under the cell, measured from the laid-out boxes: taffy's own
        // min-content pass, back when an inline-block was laid out as a non-wrapping flex
        // row, could not break between its items and reported Wikipedia's comma-separated
        // infobox lists as one unbreakable 1100px run. Both are border-box widths, so the walk - which only sees
        // content - gets the cell's own padding and border added back. A percentage padding adds
        // nothing to an intrinsic width (css-sizing-3 section 5.2.1), as in lattice.
        let max = f64::from(self.layouter.measure_max_content_width(layout_id).unwrap_or(0.0));
        let padding = self.css_length(id, CssProp::PaddingLeft).px_or(0.0)
            + self.css_length(id, CssProp::PaddingRight).px_or(0.0);
        let extras = self
            .layout_tree
            .arena
            .get(&layout_id)
            .map(|el| el.box_model.border.left + el.box_model.border.right + padding)
            .unwrap_or(0.0);
        let min = f64::from(subtree_min_content_width(
            self.doc,
            self.layout_tree,
            self.layouter,
            layout_id,
            true,
        )) + extras;
        let w = (min, max.max(min));
        if std::env::var("LATTICE_DEBUG").is_ok() {
            eprintln!("lattice-dbg: cell {:?} intrinsics={:?}", id, w);
        }
        w
    }

    // Taffy genuinely measures: all-zero intrinsics mean truly empty cells, which
    // shrink to fit rather than triggering the mock-tree fill-available fallback.
    fn measures_intrinsics(&self) -> bool {
        true
    }
}

/// Widest unbreakable run of content in a layout subtree - its min-content width.
///
/// Text contributes its longest word, measured unconstrained: that is the narrowest a text box
/// can be without the shaper breaking inside a word. Under `white-space: nowrap` the whole run
/// is unbreakable. A replaced element contributes its whole border-box width, since an image has
/// no break opportunities at all, and so does a box the author gave an explicit px width. The
/// laid-out boxes cannot answer this on their own - a text box carries the width it was
/// allotted, which may be anything from one word to the whole run - so the words are re-measured
/// through the same font system the layouter used. `root` is the cell itself, whose own box
/// never counts (it is what is being sized).
fn subtree_min_content_width(
    doc: &dyn PipelineDocument,
    layout_tree: &LayoutTree,
    layouter: &mut TaffyLayouter,
    id: LayoutElementId,
    root: bool,
) -> f32 {
    let Some(el) = layout_tree.arena.get(&id) else {
        return 0.0;
    };
    match &el.context {
        ElementContext::Text(text_ctx) => {
            if text_ctx.no_wrap {
                return layouter.word_width(&text_ctx.text, &text_ctx.font_info);
            }
            text_ctx
                .text
                .split_ascii_whitespace()
                .map(|run| layouter.min_content_word_width(run, &text_ctx.font_info))
                .fold(0.0_f32, f32::max)
        }
        // A form control, like an image, is as wide as its box and has no break opportunities.
        ElementContext::Image(_)
        | ElementContext::Svg(_)
        | ElementContext::FormControl(_)
        | ElementContext::SelectPopup(_) => el.box_model.border_box.width as f32,
        ElementContext::TableBorderOverlay(_) => 0.0,
        ElementContext::None => {
            let from_children = el
                .children
                .iter()
                .map(|&cid| subtree_min_content_width(doc, layout_tree, layouter, cid, false))
                .fold(0.0_f32, f32::max);
            if root {
                return from_children;
            }
            // An explicit width is as unbreakable as an image: the box is that wide whatever its
            // content, and wider content overflows it (css-sizing-3 §5.2).
            let style = doc.computed_style(el.dom_node_id);
            if style.has(Prop::Width) && style.size.width.to_px().is_some() {
                el.box_model.border_box.width as f32
            } else {
                from_children
            }
        }
    }
}

/// Post-process all `display: table` nodes in the layout tree after the
/// Taffy first pass. Correct positions are written back via `gosub_lattice`.
/// Needs the layouter itself (not just the mapping) so cells can be re-laid-out
/// at their final lattice widths via `relayout_cell`.
/// `viewport` is the initial containing block: a root table fits in its width, and a percentage
/// height at the root is taken of its height.
pub fn post_process_tables(layouter: &mut TaffyLayouter, layout_tree: &mut LayoutTree, viewport: Option<Dimension>) {
    // Clone the mapping so `layouter` can be borrowed mutably per table below.
    let dom_to_layout = layouter.dom_to_layout_mapping().clone();
    // Clone the doc Arc up front so we don't hold a borrow on layout_tree
    // when we later pass it mutably to PipelineTableTree.
    let doc: Arc<dyn PipelineDocument> = Arc::clone(&layout_tree.render_tree.doc);

    // Collect table nodes in pre-order DOM traversal so outer tables are always
    // processed before any nested tables they contain. This is required so that
    // when we process an inner table, the parent cell's box model has already
    // been updated by the outer table's apply_positions call.
    let mut table_nodes: Vec<(DomNodeId, LayoutElementId)> = Vec::new();
    if let Some(root_dom_id) = doc.root() {
        collect_tables_preorder(&*doc, root_dom_id, &dom_to_layout, &mut table_nodes, 0);
    }

    log::info!("lattice: post_process_tables found {} table node(s)", table_nodes.len());

    // A tree laid out again (`relayout`, or the replay for a static position the floats moved)
    // still has the border overlays of the last pass. They go, found by what they are rather than
    // where they hang; this pass adds new ones at the end.
    let stale: Vec<(LayoutElementId, Option<LayoutElementId>)> = layout_tree
        .arena
        .values()
        .filter(|el| matches!(el.context, ElementContext::TableBorderOverlay(_)))
        .map(|el| (el.id, el.parent))
        .collect();
    for (id, parent) in stale {
        layout_tree.arena.remove(&id);
        if let Some(parent_el) = parent.and_then(|p| layout_tree.arena.get_mut(&p)) {
            parent_el.children.retain(|&child| child != id);
        }
    }

    // Two passes. Pass 1 is pre-order (outer->inner): it establishes column widths, which flow
    // top-down (a nested table reads its width from its already-sized parent cell). Pass 2 is
    // post-order (inner->outer): each table is re-laid-out *after* the tables nested inside its
    // cells, so an outer cell's height now reflects its nested table's true height - height
    // flows bottom-up. A single reverse pass propagates through any table-nesting depth.
    // A nested table's surrounding geometry is owned by its outer table, so
    // only top-level tables push the document flow around when they resize.
    let table_dom_ids: HashSet<DomNodeId> = table_nodes.iter().map(|&(d, _)| d).collect();
    // One-time raw-vs-collapsed border corrections for skipped-relayout cells,
    // persistent across both passes (see apply_recursive).
    let mut border_corrected: HashSet<DomNodeId> = HashSet::new();
    let mut flow_shifts = FlowShifts::default();
    // Per collapsed table, the outer halves of its collapsed border, from the last pass.
    let mut collapsed_halves: HashMap<LayoutElementId, Edges> = HashMap::new();
    let is_nested = |dom_id: DomNodeId| -> bool {
        let mut cur = doc.parent(dom_id);
        while let Some(p) = cur {
            if table_dom_ids.contains(&p) {
                return true;
            }
            cur = doc.parent(p);
        }
        false
    };
    let nested: HashSet<DomNodeId> = table_nodes.iter().map(|&(d, _)| d).filter(|&d| is_nested(d)).collect();
    // Per table, its own content width as the first pass found it, before lattice wrote its
    // width back (see `lay_out_one_table`).
    let mut own_widths: HashMap<LayoutElementId, f64> = HashMap::new();

    for pass in 0..2 {
        let order: Vec<(DomNodeId, LayoutElementId)> = if pass == 0 {
            table_nodes.clone()
        } else {
            table_nodes.iter().rev().copied().collect()
        };
        for (table_dom_id, table_layout_id) in order {
            lay_out_one_table(
                &*doc,
                layouter,
                layout_tree,
                &dom_to_layout,
                table_dom_id,
                table_layout_id,
                nested.contains(&table_dom_id),
                viewport,
                &mut border_corrected,
                &mut flow_shifts,
                &mut collapsed_halves,
                &mut own_widths,
            );
        }
    }
    // Before the overlays below, which copy the table boxes.
    let viewport_height = viewport.map(|v| v.height as f32);
    flow_shifts.apply(
        layout_tree,
        |el| {
            if !height_applies(&*doc, el.dom_node_id) {
                return Some((0.0, f64::INFINITY));
            }
            if layouter.keeps_its_height(el.id, el.box_model.content_box.height, viewport_height) {
                return None;
            }
            let bm = &el.box_model;
            let edges = bm.padding.top + bm.padding.bottom + bm.border.top + bm.border.bottom;
            Some(layouter.content_height_limits(el.id, edges, viewport_height))
        },
        |el, width| layouter.bottom_margin(el.id, width),
    );

    // A caption sits outside the table box, in the wrapper box around it (CSS 2 §17.4), so the
    // table's border and background go round the grid alone. Until here the table's box has
    // been that wrapper - the space the flow around it makes room for, and the origin both table
    // passes place the grid from - so it is split only now. The caption's band moves into the
    // table's margin, which leaves the margin box, and with it the table's place in its flow,
    // as it was. Lattice already put the caption out past the table's border and padding.
    for &(table_dom_id, table_layout_id) in &table_nodes {
        let Some(caption) = doc
            .children(table_dom_id)
            .into_iter()
            .find(|&child| is_caption_box(&*doc, child))
        else {
            continue;
        };
        let Some(table_width) = layout_tree
            .arena
            .get(&table_layout_id)
            .map(|el| el.box_model.border_box.width)
        else {
            continue;
        };
        // The caption's band is its margin box: lattice keeps the margins inside the wrapper,
        // resolved against its width. A `calc()` margin is not declared, as in `css_length`.
        let margin = &doc.computed_style(caption).margin;
        let margin_y = |side| match side {
            LengthPercentageAuto::Calc { .. } => 0.0,
            side => gosub_interface::used::length_auto(side, table_width).unwrap_or(0.0),
        };
        let Some(band) = dom_to_layout
            .get(&caption)
            .and_then(|id| layout_tree.arena.get(id))
            .map(|el| el.box_model.border_box.height + margin_y(margin.top) + margin_y(margin.bottom))
        else {
            continue;
        };
        let bottom = doc.computed_style(caption).inherited.caption_side == gosub_interface::style::CaptionSide::Bottom;
        let (above, below) = if bottom { (0.0, band) } else { (band, 0.0) };
        let Some(table_el) = layout_tree.arena.get_mut(&table_layout_id) else {
            continue;
        };
        let bm = table_el.box_model;
        let bb = bm.border_box;
        let mut margin = bm.margin;
        margin.top += above;
        margin.bottom += below;
        table_el.box_model = BoxModel::new(
            Rect::new(bb.x, bb.y + above, bb.width, (bb.height - band).max(0.0)),
            bm.padding,
            bm.border,
            margin,
        );
    }

    // The outer halves of a collapsed table's border are its border: its padding box ends at
    // the grid lines. Set only now, after both passes, which read a table's box as the first
    // pass left it: as a fallback width from its content box, and as the containing block of an
    // absolutely positioned table, where `abspos_table_widths` takes the halves off itself.
    for (table_layout_id, halves) in collapsed_halves {
        if let Some(el) = layout_tree.arena.get_mut(&table_layout_id) {
            let bm = el.box_model;
            el.box_model = BoxModel::new(bm.border_box, bm.padding, halves, bm.margin);
        }
    }

    // Collapsed borders paint over the block backgrounds of the table's content and under its
    // inline content (css-tables collapsed-border-paint-phase-001/002, w3c/csswg-drafts#11570).
    // A synthetic overlay element paints them, and the layer list moves it into that phase. The
    // cells render the borders (css-tables-3 §5.3.3.1), so a row group, row or cell in a layer
    // of its own paints those of the cells under it: they get an overlay as its last child, or
    // its layer would cover them.
    for (table_dom_id, table_layout_id) in table_nodes {
        let collapse = borders_collapse(&*doc, table_dom_id);
        if !collapse {
            continue;
        }
        let mut cells: Vec<LayoutElementId> = Vec::new();
        collect_collapsed_cells(layout_tree, table_layout_id, &mut cells);
        let mut owners: Vec<(LayoutElementId, Vec<LayoutElementId>)> = Vec::new();
        let mut owner_index: HashMap<LayoutElementId, usize> = HashMap::new();
        for cell in cells {
            let owner = layer_owner(layout_tree, cell, table_layout_id);
            let index = *owner_index.entry(owner).or_insert_with(|| {
                owners.push((owner, Vec::new()));
                owners.len() - 1
            });
            owners[index].1.push(cell);
        }
        let Some(table_el) = layout_tree.arena.get(&table_layout_id) else {
            continue;
        };
        let (bm, render_node_id) = (table_el.box_model, table_el.render_node_id);
        for (owner, cells) in owners {
            // The tiler places an element by its box; an overlay under a part covers that part's
            // strips only, not the whole table, wherever `position: relative` moved the part.
            let box_model = match strip_bounds(layout_tree, &cells) {
                Some(bounds) if owner != table_layout_id => {
                    BoxModel::new(bounds, Edges::ZERO, Edges::ZERO, Edges::ZERO)
                }
                _ => bm,
            };
            let overlay_id = layout_tree.next_node_id();
            layout_tree.arena.insert(
                overlay_id,
                LayoutElementNode {
                    id: overlay_id,
                    dom_node_id: table_dom_id,
                    render_node_id,
                    parent: Some(owner),
                    box_model,
                    children: vec![],
                    context: crate::layouter::ElementContext::TableBorderOverlay(cells),
                    background_media: None,
                    collapsed_borders: None,
                    table_layers: Vec::new(),
                    collapsed_slots: Vec::new(),
                    cell_clip: None,
                },
            );
            if let Some(owner_el) = layout_tree.arena.get_mut(&owner) {
                owner_el.children.push(overlay_id);
            }
        }
    }
}

/// The box that paints `cell`'s collapsed borders: the nearest of the cell and the boxes between
/// it and `table` that is positioned or translucent, else `table`. Outside a promoted group
/// (`LayerList::traverse`) those are the table parts with a layer of their own; inside one they
/// share the group's layer, and their overlay paints there, after their subtree.
fn layer_owner(layout_tree: &LayoutTree, cell: LayoutElementId, table: LayoutElementId) -> LayoutElementId {
    let doc = &*layout_tree.render_tree.doc;
    let mut id = cell;
    while id != table {
        let Some(el) = layout_tree.arena.get(&id) else {
            break;
        };
        let style = doc.computed_style(el.dom_node_id);
        let positioned = style.has(Prop::Position) && style.box_group.position != Position::Static;
        let translucent = style.has(Prop::Opacity) && style.box_group.opacity < 1.0;
        if positioned || translucent {
            return id;
        }
        let Some(parent) = el.parent else {
            break;
        };
        id = parent;
    }
    table
}

/// Where the collapsed-border strips of `cells` can paint: their border boxes, each grown by
/// the furthest one of its strips or joints reaches out of it, and a pixel for snapping.
fn strip_bounds(layout_tree: &LayoutTree, cells: &[LayoutElementId]) -> Option<Rect> {
    let mut bounds: Option<(f64, f64, f64, f64)> = None;
    let mut add = |rect: Rect, paint: &CollapsedCellBorders| {
        let reach = paint
            .edges
            .iter()
            .flatten()
            .map(|segment| segment.outset)
            .chain(paint.corner_outsets.iter().flatten().copied())
            .fold(0.0, f64::max)
            + 1.0;
        let (x0, y0) = (rect.x - reach, rect.y - reach);
        let (x1, y1) = (rect.x + rect.width + reach, rect.y + rect.height + reach);
        bounds = Some(match bounds {
            None => (x0, y0, x1, y1),
            Some((a, b, c, d)) => (a.min(x0), b.min(y0), c.max(x1), d.max(y1)),
        });
    };
    for &id in cells {
        let Some(el) = layout_tree.arena.get(&id) else {
            continue;
        };
        let bb = el.box_model.border_box;
        if let Some(paint) = &el.collapsed_borders {
            add(bb, paint);
        }
        for slot in &el.collapsed_slots {
            add(Rect::new(bb.x + slot.x, bb.y, slot.width, bb.height), &slot.paint);
        }
    }
    bounds.map(|(x0, y0, x1, y1)| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

/// DFS-collect (in paint order) the layout elements under `id` that carry collapsed
/// borders: cells, and rows with empty slots. Nested collapsed tables collect their own overlay, so recursion stops at
/// inner `display: table` boundaries.
fn collect_collapsed_cells(layout_tree: &LayoutTree, id: LayoutElementId, out: &mut Vec<LayoutElementId>) {
    let Some(el) = layout_tree.arena.get(&id) else { return };
    for &child_id in &el.children {
        let Some(child) = layout_tree.arena.get(&child_id) else {
            continue;
        };
        if child.collapsed_borders.is_some() || !child.collapsed_slots.is_empty() {
            out.push(child_id);
        }
        let child_is_table = is_table_box(&*layout_tree.render_tree.doc, child.dom_node_id);
        if !child_is_table {
            collect_collapsed_cells(layout_tree, child_id, out);
        }
    }
}

/// Run lattice for a single table node and write the computed cell positions and the table's
/// own size back into the layout tree.
#[allow(clippy::too_many_arguments)]
fn lay_out_one_table(
    doc: &dyn PipelineDocument,
    layouter: &mut TaffyLayouter,
    layout_tree: &mut LayoutTree,
    dom_to_layout: &HashMap<DomNodeId, LayoutElementId>,
    table_dom_id: DomNodeId,
    table_layout_id: LayoutElementId,
    is_nested: bool,
    viewport: Option<Dimension>,
    border_corrected: &mut HashSet<DomNodeId>,
    flow_shifts: &mut FlowShifts,
    collapsed_halves: &mut HashMap<LayoutElementId, Edges>,
    own_widths: &mut HashMap<LayoutElementId, f64>,
) {
    // Use the parent element's content width as available_width. For nested
    // tables the parent is a table cell whose box model was already updated
    // by the outer table's apply_positions call, giving us the correct width.
    // A root element table fits in the initial containing block, the viewport. Otherwise fall
    // back to the table's own Taffy-computed width.
    //
    // An absolutely-positioned table is the exception: see `abspos_table_widths`.
    let table_style = doc.computed_style(table_dom_id);
    let table_is_abs = table_style.has(Prop::Position)
        && matches!(table_style.box_group.position, Position::Absolute | Position::Fixed);
    // The table's own width is the one taffy gave it, on both passes: lattice writes its width
    // back after the first, and with collapsed columns that is narrower than what it laid the
    // columns out in, so taking it again would squeeze them.
    let own = *own_widths.entry(table_layout_id).or_insert_with(|| {
        layout_tree
            .arena
            .get(&table_layout_id)
            .map(|e| e.box_model.content_box.width)
            .unwrap_or(0.0)
    });
    let viewport_width = viewport.map(|v| v.width);
    let static_offset = layouter.table_static_offset(table_dom_id);
    let abspos_widths = table_is_abs
        .then(|| {
            abspos_table_widths(
                doc,
                layout_tree,
                table_dom_id,
                table_layout_id,
                viewport_width,
                collapsed_halves,
                static_offset,
            )
        })
        .flatten();
    let (available_width, width_limit) = if let Some((available, limit, used_offset)) = abspos_widths {
        if let Some(offset) = used_offset {
            layouter.record_table_static_offset(table_dom_id, offset);
        }
        (available, limit)
    } else {
        let width = if doc.html_node_id() == Some(table_dom_id) {
            viewport_width.unwrap_or(own)
        } else {
            doc.parent(table_dom_id)
                .and_then(|p| dom_to_layout.get(&p))
                .and_then(|&pid| layout_tree.arena.get(&pid))
                .map(|el| match el.cell_clip {
                    // A cell in or spanning a collapsed track keeps the width it was laid out at,
                    // so a table in it neither reflows nor moves (css-tables-3 §3.11, §5.4.1).
                    Some(clip) => {
                        let bm = &el.box_model;
                        let edges = bm.padding.left + bm.padding.right + bm.border.left + bm.border.right;
                        (clip.laid_out().width - edges).max(0.0)
                    }
                    None => el.box_model.content_box.width,
                })
                .unwrap_or(own)
        };
        (width, width)
    };

    let available_height = percent_height_basis(
        doc,
        layout_tree,
        dom_to_layout,
        table_dom_id,
        table_is_abs,
        viewport.map(|v| v.height),
    );

    let old_box = layout_tree.arena.get(&table_layout_id).map(|e| e.box_model.border_box);

    let mut tree = PipelineTableTree::new(doc, layouter, layout_tree, dom_to_layout);
    tree.table_width_basis = Some((table_dom_id, available_width));

    match gosub_lattice::compute_table_layout_within(
        &mut tree,
        table_dom_id,
        available_width,
        width_limit,
        available_height,
    ) {
        Ok((table_width, table_height)) => {
            tree.apply_positions(table_dom_id, table_width, border_corrected);
            if let Some(halves) = tree.collapsed_table_borders {
                let halves = Edges {
                    top: halves.top,
                    right: halves.right,
                    bottom: halves.bottom,
                    left: halves.left,
                };
                collapsed_halves.insert(table_layout_id, halves);
            }
            // Write back both dimensions so deeply-nested tables can read the
            // correct width from this table's box model via their parent lookup.
            // Lattice returns the GRID extents (content box); the table's own border
            // and padding wrap around them to form the border box - without this a
            // `border-bottom: 100px` table collapsed to its (possibly zero) grid.
            // Under border-collapse the table has no padding and its border joined the
            // perimeter conflict inside lattice (the resolved halves are part of the
            // returned extents), so nothing wraps around the grid.
            let collapse = borders_collapse(doc, table_dom_id);
            if let Some(el) = layout_tree.arena.get_mut(&table_layout_id) {
                let bb = el.box_model.border_box;
                let (border, padding) = if collapse {
                    (Edges::ZERO, Edges::ZERO)
                } else {
                    (el.box_model.border, el.box_model.padding)
                };
                let bw = table_width + border.left + border.right + padding.left + padding.right;
                let bh = table_height + border.top + border.bottom + padding.top + padding.bottom;
                el.box_model = BoxModel::new(Rect::new(bb.x, bb.y, bw, bh), padding, border, el.box_model.margin);
            }
            // The first taffy pass only approximated the table's height; when
            // lattice's real height differs, the rest of the document flow
            // still sits at the old positions. Shift everything below the
            // table down (or up) by the delta and grow the ancestor chain, so
            // following siblings and the page height stay correct. Nested
            // tables skip this - the outer table's own lattice pass owns the
            // geometry around them.
            //
            // A float or an absolutely positioned table is out of flow: what follows it in
            // the source is laid out beside or behind it, not after it, so its height must
            // not push anything down. Wikipedia's infobox and its thumbnails are floated
            // tables, and absorbing their growth shoved the whole article body 400px down.
            let table_is_out_of_flow = table_is_abs || float_side(doc, table_dom_id).is_some();
            if !is_nested && !table_is_out_of_flow {
                if let Some(old) = old_box {
                    let new_h = layout_tree
                        .arena
                        .get(&table_layout_id)
                        .map(|e| e.box_model.border_box.height)
                        .unwrap_or(table_height);
                    let delta = new_h - old.height;
                    if std::env::var("LATTICE_DEBUG").is_ok() {
                        eprintln!(
                            "lattice-dbg: shift table {:?} old_h={} new_h={} delta={}",
                            table_dom_id, old.height, new_h, delta
                        );
                    }
                    if delta.abs() > 0.5 {
                        flow_shifts.record(table_layout_id, old.y + old.height, delta);
                    }
                }
            }
        }
        Err(e) => {
            log::warn!("lattice: table layout failed for node {:?}: {:?}", table_dom_id, e);
        }
    }
}

/// The widths an absolutely positioned table is laid out with: what its percentages resolve
/// against, its containing block's width, and the border-box width it shrinks to fit in, that
/// block less its insets and margins (CSS 2 §10.3.7). An `auto` inset counts as 0, or as the
/// static position when both are `auto`. A table never stretches between its insets. The insets
/// never leave more room than the containing block has, so a negative inset does not widen it
/// (css-tables WPT absolute-tables-008 to 011, tentative); the margins come off after that.
///
/// The static position is `static_offset` when a pass replays it, else read from the table's
/// box; the offset used is returned with the widths. The table's own width from the first taffy
/// pass is no use here: it already has any percentage resolved, and lattice would resolve it
/// again.
fn abspos_table_widths(
    doc: &dyn PipelineDocument,
    layout_tree: &LayoutTree,
    table_dom_id: DomNodeId,
    table_layout_id: LayoutElementId,
    viewport_width: Option<f64>,
    collapsed_halves: &HashMap<LayoutElementId, Edges>,
    static_offset: Option<f64>,
) -> Option<(f64, f64, Option<f64>)> {
    let table = layout_tree.arena.get(&table_layout_id)?;
    let cb = abspos_table_containing_block(
        doc,
        layout_tree,
        table_dom_id,
        table_layout_id,
        viewport_width,
        collapsed_halves,
    )?;
    let style = doc.computed_style(table_dom_id);
    let length = |value| gosub_interface::used::length_auto(value, cb.width);
    let (left, right) = (length(style.inset.inline_start), length(style.inset.inline_end));
    let (start, used_offset) = match (left, right) {
        (Some(left), _) => (left, None),
        (None, Some(_)) => (0.0, None),
        (None, None) => {
            let offset = static_offset.unwrap_or(table.box_model.margin_box.x - cb.x);
            (offset, Some(offset))
        }
    };
    let end = right.unwrap_or(0.0);
    let margins = length(style.margin.left).unwrap_or(0.0) + length(style.margin.right).unwrap_or(0.0);
    let limit = (cb.width - start - end).min(cb.width) - margins;
    Some((cb.width, limit.max(0.0), used_offset))
}

/// The containing block of the absolutely positioned or fixed table `table_layout_id`: the padding
/// box of its nearest positioned ancestor, or the initial containing block, of which only the
/// width is known here.
fn abspos_table_containing_block(
    doc: &dyn PipelineDocument,
    layout_tree: &LayoutTree,
    table_dom_id: DomNodeId,
    table_layout_id: LayoutElementId,
    viewport_width: Option<f64>,
    collapsed_halves: &HashMap<LayoutElementId, Edges>,
) -> Option<Rect> {
    // `fixed` is measured from the viewport, never from an ancestor.
    let ancestor = (doc.computed_style(table_dom_id).box_group.position != Position::Fixed)
        .then(|| abspos::positioned_ancestor(layout_tree, doc, table_layout_id))
        .flatten();
    Some(match ancestor {
        Some(id) => {
            // A collapsed table's border halves become its border only after both table passes;
            // until then its padding box still holds them.
            let pb = abspos::padding_box(layout_tree.arena.get(&id)?);
            let halves = collapsed_halves.get(&id).copied().unwrap_or(Edges::ZERO);
            Rect::new(
                pb.x + halves.left,
                pb.y,
                pb.width - halves.left - halves.right,
                pb.height,
            )
        }
        None => {
            let width = viewport_width.unwrap_or_else(|| {
                layout_tree
                    .arena
                    .get(&layout_tree.root_id)
                    .map_or(0.0, |root| root.box_model.margin_box.width)
            });
            Rect::new(0.0, 0.0, width, 0.0)
        }
    })
}

/// The tables among `used` whose static offset, now that floats and absolutely positioned boxes
/// are placed, is not the one the table pass laid them out with, and their settled offsets. The
/// table pass runs before the float pass, which can still move a table's static position.
pub(crate) fn moved_static_offsets(
    layout_tree: &LayoutTree,
    dom_to_layout: &HashMap<DomNodeId, LayoutElementId>,
    used: &HashMap<DomNodeId, f64>,
    viewport_width: Option<f64>,
) -> HashMap<DomNodeId, f64> {
    let doc = Arc::clone(&layout_tree.render_tree.doc);
    used.iter()
        .filter_map(|(&dom_id, &used)| {
            let layout_id = *dom_to_layout.get(&dom_id)?;
            let cb =
                abspos_table_containing_block(&*doc, layout_tree, dom_id, layout_id, viewport_width, &HashMap::new())?;
            let settled = layout_tree.arena.get(&layout_id)?.box_model.margin_box.x - cb.x;
            ((settled - used).abs() > 0.5).then_some((dom_id, settled))
        })
        .collect()
}

/// The flow shifts caused by tables whose real height differs from the first taffy pass.
///
/// A table that changes height moves what follows it in its flow, and its ancestors grow to
/// hold it. What follows is decided level by level, from the table up: in each ancestor, the
/// children that start at or below the old bottom of the in-flow child that grew move by that
/// growth, and the ancestor itself grows by as much as its lowest in-flow child bottom moved.
/// So a table in one column of a flex row moves what is under it in that column, not the
/// column beside it, and the row grows only if that column was the tallest. An ancestor whose
/// height is definite does not grow or shrink at all (CSS 2 §10.6.3): what is inside still
/// moves, and overflows it.
///
/// Applying each shift as it happened scanned and moved the whole arena once per table, so a
/// page of many tables was quadratic. 10,000 sibling tables took 19 s. The shifts are recorded
/// here instead and applied in one pass at the end, working in unshifted coordinates
/// throughout: nothing the table passes read depends on where another table sits, and a table
/// and its cells are placed relative to the table's own box.
///
/// A table that resizes in both passes, as one holding a nested table does, is recorded once:
/// against its original bottom, with both changes added up.
#[derive(Default)]
struct FlowShifts {
    /// Per resized table: its original bottom and its total change in height.
    tables: HashMap<LayoutElementId, (f64, f64)>,
}

impl FlowShifts {
    /// Record that `table` grew by `delta` (negative: shrank) from a bottom at `old_bottom`.
    fn record(&mut self, table: LayoutElementId, old_bottom: f64, delta: f64) {
        self.tables
            .entry(table)
            .and_modify(|(_, total)| *total += delta)
            .or_insert((old_bottom, delta));
    }

    /// `height_limits` gives an ancestor's `min-height` and `max-height` as content heights, or
    /// `None` when its height is definite. `bottom_margin` gives a box's own bottom margin, with a
    /// percentage of the width it is passed, and whether its style lets that collapse with its last
    /// child's (CSS 2 §8.3.1); its padding, border and `min-height` are checked here.
    fn apply(
        self,
        layout_tree: &mut LayoutTree,
        height_limits: impl Fn(&LayoutElementNode) -> Option<(f64, f64)>,
        bottom_margin: impl Fn(&LayoutElementNode, f64) -> (f64, bool),
    ) {
        if self.tables.is_empty() {
            return;
        }
        // An element at `y` is below a bottom at `threshold` when `y >= threshold - 0.5`.
        let below = |threshold: f64, y: f64| y >= threshold - 0.5;
        let bottom = |el: &LayoutElementNode| el.box_model.border_box.y + el.box_model.border_box.height;
        let doc = Arc::clone(&layout_tree.render_tree.doc);
        let is_in_flow = |el: &LayoutElementNode| !position_is_out_of_flow(&*doc, el.dom_node_id);
        // The bottom margin of `el` and whether it can collapse with its last child's. A
        // percentage is of the width of its containing block (§8.3), in block flow its parent's
        // content box.
        let own_margin = |tree: &LayoutTree, el: &LayoutElementNode| {
            let width = el
                .parent
                .and_then(|parent| tree.arena.get(&parent))
                .map_or(0.0, |parent| parent.box_model.content_box.width);
            bottom_margin(el, width)
        };
        // Whether the bottom margin of the last in-flow child of `el` stays inside it, where its
        // content height ends below it (§10.6.3).
        let keeps_margin_in = |tree: &LayoutTree, el: &LayoutElementNode| {
            let bm = &el.box_model;
            bm.padding.bottom > 0.0 || bm.border.bottom > 0.0 || !own_margin(tree, el).1 || height_limits(el).is_none()
        };
        // Whether that margin stops at `el` instead of collapsing on with its own: also where its
        // `min-height` decides its height. The margin is then below its content, not in it.
        // `growth` is what the flow shifts add to its height.
        let stops_margin = |tree: &LayoutTree, el: &LayoutElementNode, growth: f64| {
            let height = el.box_model.content_box.height + growth;
            keeps_margin_in(tree, el) || height_limits(el).is_some_and(|(min, _)| min > 0.0 && height <= min + 0.5)
        };
        let last_in_flow = |tree: &LayoutTree, el: &LayoutElementNode| {
            el.children
                .iter()
                .rev()
                .find(|&c| tree.arena.get(c).is_some_and(is_in_flow))
                .copied()
        };
        // The margin below the border box of `id`: its own bottom margin, collapsed with those of
        // the last children it adjoins (§8.3.1): the largest positive one plus the most negative
        // one. Before the flow shifts, or after them with the growth in `grown`.
        let margin_below =
            |tree: &LayoutTree, id: LayoutElementId, grown: Option<&HashMap<LayoutElementId, (f64, f64)>>| {
                let (mut positive, mut negative) = (0.0_f64, 0.0_f64);
                let mut cur = tree.arena.get(&id);
                while let Some(el) = cur {
                    let (own, _) = own_margin(tree, el);
                    positive = positive.max(own);
                    negative = negative.min(own);
                    let growth = grown
                        .and_then(|grown| grown.get(&el.id))
                        .map_or(0.0, |&(_, growth)| growth);
                    if stops_margin(tree, el, growth) {
                        break;
                    }
                    cur = last_in_flow(tree, el).and_then(|c| tree.arena.get(&c));
                }
                positive + negative
            };

        // Growth and old bottom of every element that grew: the tables, then their ancestors.
        // A table's box already holds its new height, so its old bottom is the recorded one.
        let mut grown: HashMap<LayoutElementId, (f64, f64)> = self
            .tables
            .iter()
            .map(|(&id, &(old_bottom, delta))| (id, (old_bottom, delta)))
            .collect();

        // The ancestors to resolve, deepest first, so every child's growth is known by the time
        // its parent is resolved.
        let mut depth: HashMap<LayoutElementId, usize> = HashMap::new();
        for &table in self.tables.keys() {
            let mut chain = Vec::new();
            let mut cur = layout_tree.arena.get(&table).and_then(|el| el.parent);
            while let Some(id) = cur {
                if depth.contains_key(&id) {
                    break;
                }
                chain.push(id);
                cur = layout_tree.arena.get(&id).and_then(|el| el.parent);
            }
            let base = cur.and_then(|id| depth.get(&id)).map_or(0, |&d| d + 1);
            for (i, &id) in chain.iter().rev().enumerate() {
                depth.insert(id, base + i);
            }
        }
        let mut ancestors: Vec<LayoutElementId> = depth.keys().copied().collect();
        ancestors.sort_by_key(|id| std::cmp::Reverse(depth[id]));

        // How far each child moves within its parent.
        let mut moved: HashMap<LayoutElementId, f64> = HashMap::new();
        // The absolutely positioned ancestors whose height comes from their insets, deepest first.
        let mut inset_sized: Vec<LayoutElementId> = Vec::new();
        for parent in ancestors {
            let children = layout_tree
                .arena
                .get(&parent)
                .map(|el| el.children.clone())
                .unwrap_or_default();

            // An absolutely positioned or fixed child is out of the flow: it does not size its
            // parent (CSS 2 §10.6.3), and its later siblings do not move when it grows or shrinks
            // (§9.6). It still moves with what is above it.
            let mut shifts: Vec<(f64, f64, LayoutElementId)> = children
                .iter()
                .filter(|&c| layout_tree.arena.get(c).is_some_and(is_in_flow))
                .filter_map(|&c| grown.get(&c).map(|&(old_bottom, growth)| (old_bottom, growth, c)))
                .collect();
            shifts.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut prefix = Vec::with_capacity(shifts.len() + 1);
            prefix.push(0.0);
            for &(_, growth, _) in &shifts {
                prefix.push(prefix[prefix.len() - 1] + growth);
            }

            // The parent's content ends at the margin edge of its last in-flow child where that
            // margin stays inside it. The layout gives that margin collapsed already; it changes
            // where a box in the chain moves to or off its `min-height`.
            let (last, old_margin, new_margin) = match layout_tree.arena.get(&parent) {
                Some(el) if keeps_margin_in(layout_tree, el) => match last_in_flow(layout_tree, el) {
                    // An empty last child in block flow, which margins collapse through, already
                    // sits below the margins before it; its own adds nothing measured from here.
                    Some(last)
                        if layout_tree.arena.get(&last).is_some_and(|el| {
                            let bm = &el.box_model;
                            bm.border_box.height == 0.0
                                && bm.padding.top + bm.padding.bottom == 0.0
                                && own_margin(layout_tree, el).1
                        }) =>
                    {
                        (Some(last), 0.0, 0.0)
                    }
                    Some(last) => {
                        let old = layout_tree
                            .arena
                            .get(&last)
                            .map_or(0.0, |el| el.box_model.margin.bottom);
                        let change =
                            margin_below(layout_tree, last, Some(&grown)) - margin_below(layout_tree, last, None);
                        (Some(last), old, old + change)
                    }
                    None => (None, 0.0, 0.0),
                },
                _ => (None, 0.0, 0.0),
            };
            let mut old_lowest = f64::NEG_INFINITY;
            let mut new_lowest = f64::NEG_INFINITY;
            for &child in &children {
                let Some(el) = layout_tree.arena.get(&child) else {
                    continue;
                };
                let y = el.box_model.border_box.y;
                let (old_bottom, growth) = grown.get(&child).copied().unwrap_or((bottom(el), 0.0));
                let in_flow = is_in_flow(el);
                let mut offset = prefix[shifts.partition_point(|&(threshold, _, _)| below(threshold, y))];
                // A child never moves for its own growth, which a zero-height one would.
                if in_flow && growth != 0.0 && below(old_bottom, y) {
                    offset -= growth;
                }
                if offset != 0.0 {
                    moved.insert(child, offset);
                }
                if in_flow {
                    let (old_margin, new_margin) = if last == Some(child) {
                        (old_margin, new_margin)
                    } else {
                        (0.0, 0.0)
                    };
                    old_lowest = old_lowest.max(old_bottom + old_margin);
                    new_lowest = new_lowest.max(old_bottom + new_margin + growth + offset);
                }
            }

            if let Some(el) = layout_tree.arena.get(&parent) {
                if sized_by_insets(&*doc, el.dom_node_id) {
                    // Its containing block decides its height; that block is resolved later.
                    inset_sized.push(parent);
                    grown.insert(parent, (bottom(el), 0.0));
                    continue;
                }
                let growth = match height_limits(el) {
                    Some((min, max)) if old_lowest.is_finite() => {
                        // The height its content asks for, which `min-height` and `max-height`
                        // then bound (CSS 2 §10.7). Where the box sat at one of them, its content
                        // did not decide its height, so that is measured from its lowest child.
                        let content = &el.box_model.content_box;
                        let at_limit = content.height <= min + 0.5 || content.height >= max - 0.5;
                        let asked = if at_limit {
                            old_lowest - content.y
                        } else {
                            content.height
                        };
                        let asked = (asked + new_lowest - old_lowest).max(0.0);
                        asked.min(max).max(min) - content.height
                    }
                    _ => 0.0,
                };
                grown.insert(parent, (bottom(el), growth));
            }
        }

        // A box sized by its insets takes its height from its containing block (CSS 2 §10.6.4).
        // Taffy stretches it between them in its parent, with the insets rebased onto the parent
        // where that is not the containing block (see `abspos::post_process_abspos`), so it
        // follows its parent. Outer ones first, as one can be the parent of another.
        for &id in inset_sized.iter().rev() {
            let Some(el) = layout_tree.arena.get(&id) else {
                continue;
            };
            let Some((parent, parent_growth)) = el
                .parent
                .and_then(|parent| Some((layout_tree.arena.get(&parent)?, grown.get(&parent)?.1)))
            else {
                continue;
            };
            if parent_growth == 0.0 {
                continue;
            }
            let bm = &el.box_model;
            let edges = bm.padding.top + bm.padding.bottom + bm.border.top + bm.border.bottom;
            let style = doc.computed_style(el.dom_node_id);
            let parent_is_cb = style.box_group.position != Position::Fixed
                && abspos::positioned_ancestor(layout_tree, &*doc, id) == Some(parent.id);
            let (content, (min, max)) = if parent_is_cb {
                // Its border box is the parent's padding box less the insets and margins, which
                // can be percentages of it. So can its `min-height` and `max-height` (§10.7),
                // which `height_limits` drops while the parent's height is auto.
                let cb = abspos::padding_box(parent);
                let height = cb.height + parent_growth;
                let inset = |value| gosub_interface::used::length_auto(value, height).unwrap_or(0.0);
                let margin = |value| gosub_interface::used::length_auto(value, cb.width).unwrap_or(0.0);
                let limit = |value| {
                    gosub_interface::used::length_auto(value, height).map(|limit| {
                        if style.box_group.box_sizing == gosub_interface::style::BoxSizing::BorderBox {
                            (limit - edges).max(0.0)
                        } else {
                            limit
                        }
                    })
                };
                let content = height
                    - inset(style.inset.block_start)
                    - inset(style.inset.block_end)
                    - margin(style.margin.top)
                    - margin(style.margin.bottom)
                    - edges;
                let limits = (
                    limit(style.size.min_height).unwrap_or(0.0),
                    limit(style.size.max_height).unwrap_or(f64::INFINITY),
                );
                (content, limits)
            } else {
                let limits = height_limits(el).unwrap_or((0.0, f64::INFINITY));
                (bm.content_box.height + parent_growth, limits)
            };
            let growth = content.min(max).max(min).max(0.0) - bm.content_box.height;
            grown.insert(id, (bottom(el), growth));
        }

        // One walk from the root: every element moves with everything above it.
        let mut visited: HashSet<LayoutElementId> = HashSet::new();
        let mut stack = vec![(
            layout_tree.root_id,
            moved.get(&layout_tree.root_id).copied().unwrap_or(0.0),
        )];
        while let Some((id, offset)) = stack.pop() {
            if !visited.insert(id) {
                continue;
            }
            let Some(el) = layout_tree.arena.get_mut(&id) else {
                continue;
            };
            translate_box_model(&mut el.box_model, Coordinate::new(0.0, offset));
            if !self.tables.contains_key(&id) {
                if let Some(&(_, growth)) = grown.get(&id) {
                    el.box_model.border_box.height += growth;
                    el.box_model.padding_box.height += growth;
                    el.box_model.content_box.height += growth;
                    el.box_model.margin_box.height += growth;
                }
            }
            for &child in &el.children {
                stack.push((child, offset + moved.get(&child).copied().unwrap_or(0.0)));
            }
        }

        // Elements outside the tree (the open `<select>` popup) keep the plain rule: moved by
        // every table whose old bottom they sit below.
        let mut by_bottom: Vec<(f64, f64)> = self.tables.values().copied().collect();
        by_bottom.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut prefix = Vec::with_capacity(by_bottom.len() + 1);
        prefix.push(0.0);
        for &(_, delta) in &by_bottom {
            prefix.push(prefix[prefix.len() - 1] + delta);
        }
        for (id, el) in layout_tree.arena.iter_mut() {
            if visited.contains(id) {
                continue;
            }
            let y = el.box_model.border_box.y;
            let offset = prefix[by_bottom.partition_point(|&(threshold, _)| below(threshold, y))];
            translate_box_model(&mut el.box_model, Coordinate::new(0.0, offset));
        }
    }
}

/// Pre-order DFS that collects all `display: table` nodes into `out`, parents first.
///
/// This walks the DOM, not the layout tree, so the layout depth cap does not bound it on its
/// own: a document nesting 20,000 elements overflowed the stack here. It stops at
/// [`MAX_LAYOUT_DEPTH`] instead. Nothing is lost by that - every level of the DOM path to a box
/// is a level of the layout tree too, so a node deeper than the cap has no layout box and would
/// never have been collected.
fn collect_tables_preorder(
    doc: &dyn PipelineDocument,
    id: DomNodeId,
    dom_to_layout: &HashMap<DomNodeId, LayoutElementId>,
    out: &mut Vec<(DomNodeId, LayoutElementId)>,
    depth: usize,
) {
    if is_table_box(doc, id) {
        if let Some(&layout_id) = dom_to_layout.get(&id) {
            out.push((id, layout_id));
        }
    }
    if depth > MAX_LAYOUT_DEPTH {
        return;
    }
    for child in doc.children(id) {
        collect_tables_preorder(doc, child, dom_to_layout, out, depth + 1);
    }
}

/// The height a percentage `height`, `min-height` or `max-height` on table `table` is of
/// (CSS 2 §10.5), or `None` when they count as `auto`. An in-flow table measures from its
/// containing block's content box, but only when that block's height does not depend on its
/// content.
///
/// A table in a table cell gets `None`: the cell's height is the outer table's to settle, and
/// whether it is definite is a table rule (css-tables-3 §3.10.6), not this one.
///
/// So does an absolutely positioned table, although CSS resolves its percentage against its
/// containing block whatever that is sized by. That block's height is only final once the flow
/// shifts of the tables around it are applied, after this pass.
fn percent_height_basis(
    doc: &dyn PipelineDocument,
    layout_tree: &LayoutTree,
    dom_to_layout: &HashMap<DomNodeId, LayoutElementId>,
    table: DomNodeId,
    table_is_abs: bool,
    viewport_height: Option<f64>,
) -> Option<f64> {
    if table_is_abs {
        return None;
    }
    let box_model = |id| {
        dom_to_layout
            .get(&id)
            .and_then(|lid| layout_tree.arena.get(lid))
            .map(|el| &el.box_model)
    };
    if doc.html_node_id() == Some(table) {
        return viewport_height;
    }
    // The containing block is the nearest block container (CSS 2 §10.1). An inline box is not
    // one, and `height` does not apply to it. A floated or absolutely positioned inline, or one
    // that is a flex or grid item, is blockified (CSS 2 §9.7, css-display-3 §2.7) and is one.
    // An element with `display: contents` never shows up here: the document splices it away.
    let has_no_block_box = |node| {
        doc.computed_style(node).box_group.display == Display::Inline
            && float_side(doc, node).is_none()
            && !position_is_out_of_flow(doc, node)
            && !doc.parent(node).is_some_and(|parent| {
                matches!(
                    doc.computed_style(parent).box_group.display,
                    Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
                )
            })
    };
    let block_container = |mut node| {
        while has_no_block_box(node) {
            node = doc.parent(node)?;
        }
        Some(node)
    };
    let container = block_container(doc.parent(table)?)?;
    // Walk up while the height is a percentage: it is definite once a length is reached, or the
    // root when there is a viewport to take it of. Not at an `auto` height or a table part, nor at
    // an absolutely positioned box with a percentage height, for the same reason as an absolutely
    // positioned table.
    let mut node = container;
    loop {
        if table_role(doc, node) != TableRole::Other {
            return None;
        }
        match doc.computed_style(node).size.height {
            LengthPercentageAuto::Px(_) => break,
            LengthPercentageAuto::Percent(_) if doc.html_node_id() == Some(node) => {
                viewport_height?;
                break;
            }
            LengthPercentageAuto::Percent(_) if position_is_out_of_flow(doc, node) => return None,
            LengthPercentageAuto::Percent(_) => node = block_container(doc.parent(node)?)?,
            LengthPercentageAuto::Auto | LengthPercentageAuto::Calc { .. } => return None,
        }
    }
    box_model(container).map(|b| b.content_box.height)
}

/// Whether the element's own cascade made it a table box.
fn is_table_box(doc: &dyn PipelineDocument, id: DomNodeId) -> bool {
    let style = doc.computed_style(id);
    style.has(Prop::Display) && matches!(style.box_group.display, Display::Table | Display::InlineTable)
}

fn is_caption_box(doc: &dyn PipelineDocument, id: DomNodeId) -> bool {
    let style = doc.computed_style(id);
    style.has(Prop::Display) && style.box_group.display == Display::TableCaption
}

/// Whether `height` applies to the box: to every box but a non-replaced inline one (CSS 2
/// §10.6.1). A box that holds a table is never replaced. An inline element that floats, is
/// absolutely positioned, or is a flex or grid item is blockified (CSS 2 §9.7, css-flexbox §4,
/// css-grid §6.1), so its box is not inline.
fn height_applies(doc: &dyn PipelineDocument, id: DomNodeId) -> bool {
    let style = doc.computed_style(id);
    let inline = !style.has(Prop::Display) || style.box_group.display == Display::Inline;
    let blockified = || {
        float_side(doc, id).is_some()
            || position_is_out_of_flow(doc, id)
            || doc.parent(id).is_some_and(|parent| {
                let style = doc.computed_style(parent);
                style.has(Prop::Display)
                    && matches!(
                        style.box_group.display,
                        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
                    )
            })
    };
    !inline || blockified()
}

/// Whether `id` is an absolutely positioned or fixed box with `height: auto` between a `top` and
/// a `bottom`, whose height then comes from its containing block (CSS 2 §10.6.4).
fn sized_by_insets(doc: &dyn PipelineDocument, id: DomNodeId) -> bool {
    let style = doc.computed_style(id);
    position_is_out_of_flow(doc, id)
        && style.size.height == LengthPercentageAuto::Auto
        && style.inset.block_start != LengthPercentageAuto::Auto
        && style.inset.block_end != LengthPercentageAuto::Auto
}

/// Whether a table collapses its borders. Inherited, so the computed value is the answer
/// wherever it is asked.
fn borders_collapse(doc: &dyn PipelineDocument, id: DomNodeId) -> bool {
    doc.computed_style(id).inherited.border_collapse == gosub_interface::style::BorderCollapse::Collapse
}

/// What `id` is in a table (css-tables-3 §2.1), by its computed `display`.
fn table_role(doc: &dyn PipelineDocument, id: DomNodeId) -> TableRole {
    let style = doc.computed_style(id);
    if !style.has(Prop::Display) {
        return TableRole::Other;
    }
    match style.box_group.display {
        Display::Table | Display::InlineTable => TableRole::Table,
        Display::TableCaption => TableRole::Caption,
        Display::TableColumnGroup => TableRole::ColumnGroup,
        Display::TableColumn => TableRole::Column,
        Display::TableRowGroup => TableRole::RowGroup,
        Display::TableHeaderGroup => TableRole::HeaderGroup,
        Display::TableFooterGroup => TableRole::FooterGroup,
        Display::TableRow => TableRole::Row,
        Display::TableCell => TableRole::Cell,
        _ => TableRole::Other,
    }
}

/// The first row of table `id` in the order lattice lays the rows out: the first header group
/// goes to the top and the first footer group to the bottom, the other groups and bare rows stay
/// in source order (css-tables-3 §3.2). Not the topmost box: `position: relative` moves a row on
/// screen and leaves it where it was in the table. `None` for a table without a row.
///
/// The document already wraps what is not a table part in anonymous rows and cells, so those
/// are found like any other.
fn first_row(doc: &dyn PipelineDocument, id: DomNodeId) -> Option<DomNodeId> {
    // What lattice gets as the children (see `PipelineTableTree::children`).
    let children = |id: DomNodeId| {
        doc.children(id)
            .into_iter()
            .filter(|&child| !doc.generates_no_table_box(child))
    };
    let first_row_of = |group: DomNodeId| children(group).find(|&child| table_role(doc, child) == TableRole::Row);
    let (mut header, mut body, mut footer) = (None, None, None);
    for child in children(id) {
        match table_role(doc, child) {
            TableRole::HeaderGroup if header.is_none() => header = Some(first_row_of(child)),
            TableRole::FooterGroup if footer.is_none() => footer = Some(first_row_of(child)),
            TableRole::Row if body.is_none() => body = Some(Some(child)),
            TableRole::RowGroup | TableRole::HeaderGroup | TableRole::FooterGroup if body.is_none() => {
                body = first_row_of(child).map(Some);
            }
            _ => {}
        }
    }
    [header, body, footer].into_iter().flatten().flatten().next()
}

/// Whether table `id` has a first baseline: that of its first row, which a row only has from its
/// cells (css-tables-3 §3.10.2). A table without a row, or whose first row has no cell, has none.
pub(super) fn has_first_baseline(doc: &dyn PipelineDocument, id: DomNodeId) -> bool {
    first_row(doc, id).is_some_and(|row| {
        doc.children(row)
            .into_iter()
            .any(|child| !doc.generates_no_table_box(child) && table_role(doc, child) == TableRole::Cell)
    })
}

/// A cell's `vertical-align` as lattice reads it: the cell's own computed value, since the
/// property does not inherit (CSS 2 §10.8.1). An HTML `<td>` gets its row's `middle`: the
/// user-agent sheet gives it `vertical-align: inherit`, which the cascade resolves.
fn vertical_align(doc: &dyn PipelineDocument, id: DomNodeId) -> VerticalAlign {
    use gosub_interface::style::VerticalAlign as CssVerticalAlign;
    let style = doc.computed_style(id);
    // Nothing declared, an anonymous cell included: the initial value. A length or a percentage
    // is not recorded in the style either, and is the baseline too (CSS 2 §17.5.3).
    if !style.has(Prop::VerticalAlign) {
        return VerticalAlign::Baseline;
    }
    match style.box_group.vertical_align {
        CssVerticalAlign::Top => VerticalAlign::Top,
        CssVerticalAlign::Middle => VerticalAlign::Middle,
        CssVerticalAlign::Bottom => VerticalAlign::Bottom,
        // CSS 2 §17.5.3: any other value behaves as baseline.
        CssVerticalAlign::Baseline
        | CssVerticalAlign::TextTop
        | CssVerticalAlign::TextBottom
        | CssVerticalAlign::Sub
        | CssVerticalAlign::Super
        | CssVerticalAlign::Other => VerticalAlign::Baseline,
    }
}

/// What the first line under a cell starts with, in tree order.
enum FirstLine {
    /// A `<br>` before any text: the line is blank, and its block is the one given.
    Break(DomNodeId),
    /// Text, or something else on the line; the first text gives the baseline.
    Content,
}

/// What the first line in `block`'s subtree starts with, if anything.
///
/// A blank line is only reported where its top is known to be the top of `block`'s content and
/// its height the strut's: the `<br>` is reached through nothing but white space, `display:
/// contents`, and inlines and blocks that hold it, each inline in the block's own font. Anything
/// else before it (an image, an empty box, a float, a nested table, an inline in another font)
/// answers `Content`, which leaves the baseline to the first text as before. So does nesting
/// deeper than layout goes (`MAX_LAYOUT_DEPTH`).
fn first_line_start(doc: &dyn PipelineDocument, node: DomNodeId, block: DomNodeId, depth: usize) -> Option<FirstLine> {
    if depth >= MAX_LAYOUT_DEPTH {
        return Some(FirstLine::Content);
    }
    for child in doc.children(node) {
        let Some(dom) = doc.get_node_by_id(child) else { continue };
        match &dom.node_type {
            NodeType::Text(text) if text.trim_matches(|c: char| c.is_ascii_whitespace()).is_empty() => {}
            NodeType::Text(_) => return Some(FirstLine::Content),
            NodeType::Element(data) if data.tag_name.eq_ignore_ascii_case("br") => {
                // One that is not displayed breaks nothing.
                if doc.computed_style(child).box_group.display != Display::None {
                    return Some(FirstLine::Break(block));
                }
            }
            NodeType::Element(_) => {
                let style = doc.computed_style(child);
                let display = style.box_group.display;
                // Out of flow, it is not on any line.
                if display == Display::None || position_is_out_of_flow(doc, child) {
                    continue;
                }
                if float_side(doc, child).is_some() || is_table_box(doc, child) {
                    return Some(FirstLine::Content);
                }
                let inner = match display {
                    Display::Contents => first_line_start(doc, child, block, depth + 1),
                    Display::Inline if same_font(doc, child, block) => first_line_start(doc, child, block, depth + 1),
                    Display::Block | Display::FlowRoot => first_line_start(doc, child, child, depth + 1),
                    _ => return Some(FirstLine::Content),
                };
                match inner {
                    Some(start) => return Some(start),
                    // An empty inline or block can still take room on the line or above it.
                    None if display != Display::Contents => return Some(FirstLine::Content),
                    None => {}
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether inline `id` sets its line in `block`'s font size and line height, so a line it
/// holds alone is as tall as the block's strut.
fn same_font(doc: &dyn PipelineDocument, id: DomNodeId, block: DomNodeId) -> bool {
    let (own, outer) = (doc.computed_style(id), doc.computed_style(block));
    own.inherited.font_size == outer.inherited.font_size && own.inherited.line_height == outer.inherited.line_height
}

/// The baseline of the first line in cell `id`'s subtree, in page coordinates: its first text,
/// in tree order, or the strut's of a line a `<br>` leaves blank (CSS 2 §10.8.1). Nested tables
/// are left out; their baselines do not propagate.
fn first_line_baseline(
    layouter: &TaffyLayouter,
    layout_tree: &LayoutTree,
    doc: &dyn PipelineDocument,
    id: LayoutElementId,
) -> Option<f64> {
    let cell = layout_tree.arena.get(&id)?;
    if let Some(FirstLine::Break(block)) = first_line_start(doc, cell.dom_node_id, cell.dom_node_id, 0) {
        // The blank line starts at the top of its block's content.
        let top = if block == cell.dom_node_id {
            cell.box_model.content_box.y
        } else {
            let block = layouter.dom_to_layout_mapping().get(&block)?;
            layout_tree.arena.get(block)?.box_model.content_box.y
        };
        return Some(top + f64::from(layouter.strut_ascent(doc, block)?));
    }
    fn first_text(tree: &LayoutTree, id: LayoutElementId, doc: &dyn PipelineDocument) -> Option<LayoutElementId> {
        let el = tree.arena.get(&id)?;
        if matches!(el.context, ElementContext::Text(_)) {
            return Some(id);
        }
        if is_table_box(doc, el.dom_node_id) {
            return None;
        }
        el.children.iter().find_map(|&c| first_text(tree, c, doc))
    }
    let text_el = layout_tree.arena.get(&first_text(layout_tree, id, doc)?)?;
    let ElementContext::Text(ref ctx) = text_el.context else {
        return None;
    };
    let ascent = layouter.first_line_ascent(&ctx.text, &ctx.font_info)?;
    Some(text_el.box_model.content_box.y + f64::from(ascent))
}

/// The first baseline of `table` as lattice placed it, in page coordinates: that of its first
/// row (css-tables-3 §3.10.2; the caption takes no part). A row's baseline is that of its cells
/// aligned on the baseline, or with none of those, the bottom content edge of its lowest cell.
/// `None` for a table without a first baseline (see [`has_first_baseline`]).
pub(super) fn table_first_baseline(
    layouter: &TaffyLayouter,
    layout_tree: &LayoutTree,
    table: LayoutElementId,
) -> Option<f64> {
    let doc = &*layout_tree.render_tree.doc;
    let table = layout_tree.arena.get(&table)?.dom_node_id;
    let row = layouter.dom_to_layout_mapping().get(&first_row(doc, table)?)?;
    let row = layout_tree.arena.get(row)?;
    let mut baseline: Option<f64> = None;
    let mut lowest: Option<f64> = None;
    for cell in row.children.iter().filter_map(|id| layout_tree.arena.get(id)) {
        if table_role(doc, cell.dom_node_id) != TableRole::Cell {
            continue;
        }
        let content = cell.box_model.content_box;
        let bottom = content.y + content.height;
        lowest = Some(lowest.map_or(bottom, |b| b.max(bottom)));
        if vertical_align(doc, cell.dom_node_id) == VerticalAlign::Baseline {
            let cell_baseline = first_line_baseline(layouter, layout_tree, doc, cell.id).unwrap_or(bottom);
            baseline = Some(baseline.map_or(cell_baseline, |b| b.max(cell_baseline)));
        }
    }
    baseline.or(lowest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::document::pipeline_doc::GosubDocumentAdapter;
    use gosub_css3::system::Css3System;
    use gosub_html5::document::document_impl::DocumentImpl;
    use gosub_html5::parser::Html5Parser;
    use gosub_interface::config::ModuleConfiguration;
    use gosub_interface::css3::CssSystem as _;
    use gosub_interface::document::Document as _;

    #[derive(Clone, Debug, PartialEq)]
    struct Config;

    impl ModuleConfiguration for Config {
        type CssSystem = Css3System;
        type Document = DocumentImpl<Self>;
        type HtmlParser = Html5Parser<'static, Self>;
    }

    /// The walk for a blank first line goes no deeper than layout does: a `<br>` nested past
    /// `MAX_LAYOUT_DEPTH` blocks is not taken for the cell's first line.
    #[test]
    fn the_blank_line_walk_stops_where_layout_does() {
        let nested = |depth: usize| {
            let html = format!(
                r#"<table><tr><td id="cell">{}<br>first{}</td></tr></table>"#,
                "<div>".repeat(depth),
                "</div>".repeat(depth)
            );
            let mut doc = gosub_html5::html_compile::<Config>(&html);
            doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
            let cell = doc.node_by_named_id("cell").expect("the cell");
            let a = GosubDocumentAdapter::<Config>::new(std::sync::Arc::new(doc));
            first_line_start(&a, cell, cell, 0)
        };
        assert!(matches!(nested(3), Some(FirstLine::Break(_))));
        assert!(matches!(nested(MAX_LAYOUT_DEPTH + 10), Some(FirstLine::Content)));
    }

    /// The width of `#child` and the content width of `#cell` after one more table pass, with
    /// `#cell`'s box in the arena given back its CSS border, as the first taffy pass leaves it.
    fn widths_after_one_table_pass(html: &str) -> (f64, f64) {
        use crate::layouter::CanLayout as _;

        let mut doc = gosub_html5::html_compile::<Config>(html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        let table = doc.node_by_named_id("table").expect("the table");
        let cell = doc.node_by_named_id("cell").expect("the cell");
        let child = doc.node_by_named_id("child").expect("the child");
        let adapter: Arc<dyn PipelineDocument> = Arc::new(GosubDocumentAdapter::<Config>::new(Arc::new(doc)));
        let mut render_tree = crate::rendertree_builder::tree::RenderTree::new(Arc::clone(&adapter));
        render_tree.parse().expect("render tree");
        let mut layouter = TaffyLayouter::new();
        let viewport = crate::common::geo::Dimension::new(800.0, 600.0);
        let mut tree = layouter.layout(render_tree, Some(viewport), 1.0);

        let dom_to_layout = layouter.dom_to_layout_mapping().clone();
        let border = &adapter.computed_style(cell).border;
        let raw = Edges {
            top: f64::from(border.top_width),
            right: f64::from(border.right_width),
            bottom: f64::from(border.bottom_width),
            left: f64::from(border.left_width),
        };
        let el = tree.arena.get_mut(&dom_to_layout[&cell]).expect("the cell box");
        let bm = el.box_model;
        el.box_model = BoxModel::new(bm.border_box, bm.padding, raw, bm.margin);

        lay_out_one_table(
            &*adapter,
            &mut layouter,
            &mut tree,
            &dom_to_layout,
            table,
            dom_to_layout[&table],
            false,
            Some(viewport),
            &mut HashSet::new(),
            &mut FlowShifts::default(),
            &mut HashMap::new(),
            &mut HashMap::new(),
        );
        let box_model = |id| tree.arena[&dom_to_layout[&id]].box_model;
        (box_model(child).border_box.width, box_model(cell).content_box.width)
    }

    fn assert_child_fills_cell(cell_style: &str, table_style: &str, row: &str) {
        let html = format!(
            r#"<table id="table" style="width: 300px; {table_style}"><tr><td id="cell" {cell_style}><div id="child">x</div></td>{row}</tr></table>"#
        );
        let (child, content) = widths_after_one_table_pass(&html);
        assert!(
            (child - content).abs() < 0.01,
            "{cell_style} / {table_style}: child {child}, cell content {content}"
        );
    }

    #[test]
    fn a_collapsed_border_box_cell_lays_out_its_content_at_its_content_width() {
        let collapse = "border-collapse: collapse";
        assert_child_fills_cell(
            r#"style="border: 10px solid; box-sizing: border-box""#,
            collapse,
            "<td>y</td>",
        );
        assert_child_fills_cell(
            r#"style="border: 10px solid; box-sizing: border-box; padding: 7px""#,
            collapse,
            "<td>y</td>",
        );
    }

    #[test]
    fn a_collapsed_content_box_cell_lays_out_its_content_at_its_content_width() {
        let collapse = "border-collapse: collapse";
        assert_child_fills_cell(r#"style="border: 10px solid""#, collapse, "<td>y</td>");
        assert_child_fills_cell(r#"style="border: 10px solid; padding: 7px""#, collapse, "<td>y</td>");
        // The shared edge goes to the wider border, so the cell's halves are not its own.
        assert_child_fills_cell(
            r#"style="border: 10px solid""#,
            collapse,
            r#"<td style="border: 40px solid">y</td>"#,
        );
        // A table border wider than the cell's wins the outer edges.
        assert_child_fills_cell(
            r#"style="border: 4px solid""#,
            "border-collapse: collapse; border: 20px solid",
            "<td>y</td>",
        );
    }

    #[test]
    fn a_collapsed_spanning_cell_lays_out_its_content_at_its_content_width() {
        let html = r#"<table id="table" style="width: 300px; border-collapse: collapse">
            <tr><td id="cell" colspan="2" style="border: 10px solid; box-sizing: border-box"><div id="child">x</div></td></tr>
            <tr><td>a</td><td style="border: 30px solid">b</td></tr></table>"#;
        let (child, content) = widths_after_one_table_pass(html);
        assert!((child - content).abs() < 0.01, "child {child}, cell content {content}");
    }

    #[test]
    fn a_separate_border_cell_lays_out_its_content_at_its_content_width() {
        assert_child_fills_cell(
            r#"style="border: 10px solid; box-sizing: border-box; padding: 7px""#,
            "",
            "<td>y</td>",
        );
        assert_child_fills_cell(r#"style="border: 10px solid; padding: 7px""#, "", "<td>y</td>");
    }
}
