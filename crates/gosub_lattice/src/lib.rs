mod collapse;
pub mod compute;
pub mod geo;
pub mod grid;
pub mod mock;
pub mod model;
pub mod sizing;
mod tests;
pub mod types;

pub use compute::{compute_table_layout, compute_table_layout_within};
pub use types::{
    BorderCollapse, BorderOwner, BorderStyle, BoxEdges, CellClip, CellLayer, CellLayout, CollapsedPaint, CssLength,
    CssProp, EdgeSegment, EmptySlotPaint, Side, TableRole, TableSizing, VerticalAlign,
};

use std::fmt::Debug;
use std::hash::Hash;

/// Adapter trait that `gosub_lattice` uses to read from and write to an external layout tree.
///
/// The implementor (e.g. `gosub_render_pipeline`'s `PipelineTableTree`) translates between the
/// engine's internal representations and the flat types expected here.
pub trait TableTree {
    type NodeId: Copy + Clone + Eq + Hash + Debug;

    /// Returns the children of `id` in document order.
    fn children(&self, id: Self::NodeId) -> Vec<Self::NodeId>;

    /// CSS table display role of `id`.
    fn table_role(&self, id: Self::NodeId) -> TableRole;

    /// CSS length value for a given property on `id`.
    fn css_length(&self, id: Self::NodeId, prop: CssProp) -> CssLength;

    /// Returns an HTML attribute parsed as `usize` (used for `colspan`, `rowspan`).
    fn attr_usize(&self, id: Self::NodeId, attr: &str) -> Option<usize>;

    /// Writes the computed layout for `id` back to the tree.
    fn set_layout(&mut self, id: Self::NodeId, layout: CellLayout);

    /// Lay out the children of the cell `id` given its available inner content
    /// width (border-box width minus the cell's own border and padding).
    ///
    /// The implementor should run the normal layout engine on the cell's
    /// subtree (e.g. block/flex layout via Taffy) and return the actual
    /// content height the children occupy.
    ///
    /// For mock/test trees that carry no real child content, returning `0.0`
    /// is correct - explicit CSS `height` on the cell will still be respected
    /// by the row-height algorithm.
    fn layout_cell(&mut self, id: Self::NodeId, available_width: f64) -> f64;

    /// Lay out the children of cell `id` again now that its inner height is known, so the
    /// percentage heights of its children can resolve against it (css-tables-3 §3.10.6, second
    /// pass). Called once per cell as it is placed, after `layout_cell`. Returns the new content
    /// height, or `None` when the cell was not laid out again.
    fn layout_cell_at_height(&mut self, _id: Self::NodeId, _inner_width: f64, _inner_height: f64) -> Option<f64> {
        None
    }

    /// Returns the natural (pre-pass) border-box width of cell `id` as
    /// measured by the layout engine in a prior pass (e.g. Taffy).  Used to
    /// distribute auto column widths proportionally to content width rather
    /// than equally.  Return `0.0` for mock/test trees.
    /// Intrinsic (content-driven) border-box widths of cell `id` as measured
    /// by the layout engine: `(min_content, max_content)`. Min-content is the
    /// narrowest the cell can get without overflowing (longest word, widest
    /// replaced box); max-content is its width with no wrapping at all. Takes
    /// `&mut self` because implementors typically have to run layout passes to
    /// measure. Return `(0.0, 0.0)` for mock/test trees with no real content.
    fn cell_intrinsic_widths(&mut self, _id: Self::NodeId) -> (f64, f64) {
        (0.0, 0.0)
    }

    /// Whether `cell_intrinsic_widths` returns REAL measurements. When true, an
    /// all-zero result means the content genuinely has no width (empty cells) and the
    /// table shrinks to fit per CSS 2 §17.5.2.2; when false (mock/test trees using the
    /// default stub), zero means "no information" and auto tables fill the available
    /// width instead of collapsing.
    fn measures_intrinsics(&self) -> bool {
        false
    }

    /// Distance from the top of cell `id`'s BORDER box to the baseline of its first
    /// in-flow line box, measured after `layout_cell` has run for the cell. `None`
    /// when the cell has no line box (empty cells align top).
    fn cell_baseline(&mut self, _id: Self::NodeId) -> Option<f64> {
        None
    }

    /// `vertical-align` for cell `id`, resolved through the cascade (including
    /// the HTML rendering-spec pattern of `inherit` on cells picking up
    /// `middle` from the row/section) by the implementor.
    fn vertical_align(&self, _id: Self::NodeId) -> types::VerticalAlign {
        types::VerticalAlign::Top
    }

    /// `border-style` of one side of `id`. Under `border-collapse` it decides conflicts between
    /// equally wide borders, and `hidden` (which computes to a zero width) wins outright.
    fn border_style(&self, _id: Self::NodeId, _side: Side) -> BorderStyle {
        BorderStyle::Solid
    }

    /// Under `border-collapse`, gives the implementor cell `id`'s LAYOUT
    /// border - half the widest resolved boundary per edge, since collapsed
    /// borders are centered on the grid lines - BEFORE any measurement
    /// happens. Implementors backed by a layout engine should override the
    /// cell's border widths in the engine's style so content sits where the
    /// collapse geometry says.
    fn set_collapsed_cell_borders(&mut self, _id: Self::NodeId, _layout: types::BoxEdges) {}

    /// The padding of cell or caption `id` in px, given before the cell is measured. A cell's
    /// percentages are of the grid's width (its columns and the gutters between them), a
    /// caption's of the table's border box. The widths passed to [`TableTree::layout_cell`] and
    /// [`TableTree::layout_cell_at_height`] are what is left inside it, so an implementor that
    /// lays the content out with a layout engine uses these edges rather than resolving the
    /// percentages itself.
    fn set_cell_padding(&mut self, _id: Self::NodeId, _padding: types::BoxEdges) {}

    /// Under `border-collapse`, the widest outer half of the collapsed border on each side of
    /// table `id`: the part of its border box outside the grid lines, where the table's padding
    /// box ends (css-tables-3 §3.6.2). Called once, before any cell is placed.
    fn set_collapsed_table_borders(&mut self, _id: Self::NodeId, _halves: types::BoxEdges) {}

    /// Under `border-collapse`, how cell `id` paints its share of the table's borders. Called
    /// once the cell is placed, after [`TableTree::set_layout`].
    fn set_collapsed_cell_paint(&mut self, _id: Self::NodeId, _paint: CollapsedPaint<Self::NodeId>) {}

    /// Under `border-collapse`, the slots of row `id` that no cell covers and how the row
    /// paints their share of the table's borders. Called after [`TableTree::set_layout`] for
    /// the row, only for rows with such slots.
    fn set_collapsed_row_paint(&mut self, _id: Self::NodeId, _slots: Vec<EmptySlotPaint<Self::NodeId>>) {}

    /// The background layers under cell `id`, back to front: the column group, column, row group
    /// and row it originates in, those that have a node (css-tables-3 §5.3.2).
    fn set_cell_layers(&mut self, _id: Self::NodeId, _layers: Vec<types::CellLayer<Self::NodeId>>) {}

    /// Cell `id` spans a `visibility: collapse` row or column, and is clipped as `clip` says.
    /// Called once the cell is placed, only for such cells.
    fn set_cell_clip(&mut self, _id: Self::NodeId, _clip: CellClip) {}
}
