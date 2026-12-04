/// A simple in-memory table tree used for testing and console rendering.
///
/// Build a table with [`MockTable`], call [`MockTable::render`] to get an ASCII
/// diagram, or [`MockTable::into_tree`] to get the raw [`MockTree`] and run
/// `compute_table_layout` yourself.
use std::collections::HashMap;

use crate::compute::compute_table_layout;
use crate::grid::{build_section_grid, PlacedCell, SectionGrid};
use crate::model::{build_model, RowGroup};
use crate::types::{
    BorderStyle, BoxEdges, CellClip, CellLayout, CollapsedPaint, CssLength, CssProp, EmptySlotPaint, Side, TableRole,
    VerticalAlign,
};
use crate::TableTree;

// MockCell - a single cell specification used by the builder

/// Cell specification used with [`MockTable`].
#[derive(Clone)]
pub struct MockCell {
    pub label: String,
    pub colspan: usize,
    pub rowspan: usize,
    /// Explicit pixel width, if any.
    pub width: Option<f64>,
    /// Explicit percentage width, if any (wins over `width`).
    pub width_pct: Option<f64>,
    /// Explicit pixel height, if any.
    pub height: Option<f64>,
    /// Uniform border width on all sides.
    pub border: f64,
    /// Per-side border width and style, overriding `border` (`[top, right, bottom, left]`).
    pub border_sides: [Option<(f64, BorderStyle)>; 4],
    /// Uniform padding on all sides.
    pub padding: f64,
    /// Max-content border-box width reported via `cell_intrinsic_widths`.
    pub content_width: f64,
    /// First-line baseline offset reported via `cell_baseline`.
    pub baseline: Option<f64>,
    /// Min-content border-box width reported via `cell_intrinsic_widths`.
    pub min_content_width: f64,
    /// Content height reported by `layout_cell` (as if children were laid out).
    pub content_height: f64,
    /// `vertical-align` for the cell.
    pub valign: VerticalAlign,
    /// `box-sizing: border-box`.
    pub border_box: bool,
}

impl MockCell {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            colspan: 1,
            rowspan: 1,
            width: None,
            width_pct: None,
            height: None,
            border: 0.0,
            border_sides: [None; 4],
            padding: 1.0,
            content_width: 0.0,
            min_content_width: 0.0,
            content_height: 0.0,
            valign: VerticalAlign::Top,
            baseline: None,
            border_box: false,
        }
    }

    pub fn colspan(mut self, n: usize) -> Self {
        self.colspan = n;
        self
    }
    pub fn rowspan(mut self, n: usize) -> Self {
        self.rowspan = n;
        self
    }
    pub fn width(mut self, w: f64) -> Self {
        self.width = Some(w);
        self
    }
    pub fn width_pct(mut self, p: f64) -> Self {
        self.width_pct = Some(p);
        self
    }
    pub fn height(mut self, h: f64) -> Self {
        self.height = Some(h);
        self
    }
    pub fn border(mut self, b: f64) -> Self {
        self.border = b;
        self
    }
    /// Width and style of one side's border.
    pub fn border_side(mut self, side: Side, width: f64, style: BorderStyle) -> Self {
        self.border_sides[side as usize] = Some((width, style));
        self
    }

    pub fn padding(mut self, p: f64) -> Self {
        self.padding = p;
        self
    }
    pub fn content_width(mut self, w: f64) -> Self {
        self.content_width = w;
        self
    }
    pub fn min_content_width(mut self, w: f64) -> Self {
        self.min_content_width = w;
        self
    }
    pub fn content_height(mut self, h: f64) -> Self {
        self.content_height = h;
        self
    }
    pub fn baseline(mut self, b: f64) -> Self {
        self.baseline = Some(b);
        self
    }

    pub fn valign(mut self, v: VerticalAlign) -> Self {
        self.valign = v;
        self
    }

    pub fn border_box(mut self) -> Self {
        self.border_box = true;
        self
    }
}

/// Shorthand: `cell("label")`.
pub fn cell(label: impl Into<String>) -> MockCell {
    MockCell::new(label)
}

// MockTable - fluent builder

#[derive(Default)]
pub struct MockTable {
    available_width: f64,
    /// Explicit CSS `width` on the table element; `None` = auto (shrink-to-fit).
    table_width: Option<f64>,
    /// Explicit CSS `height` on the table element.
    table_height: Option<f64>,
    border_spacing_x: f64,
    border_spacing_y: f64,
    fixed_layout: bool,
    collapse: bool,
    /// Caption content height and whether it sits at the bottom.
    caption: Option<(f64, bool)>,
    /// Margin on every side of the caption.
    caption_margin: f64,
    /// One entry per `<col>` element: its explicit width, or `None` for auto.
    cols: Vec<Option<f64>>,
    /// The `<col>` elements sit directly in the table, with no `<colgroup>`.
    bare_cols: bool,
    header_rows: Vec<Vec<MockCell>>,
    body_rows: Vec<Vec<MockCell>>,
    footer_rows: Vec<Vec<MockCell>>,
}

impl MockTable {
    pub fn new(available_width: f64) -> Self {
        Self {
            available_width,
            border_spacing_x: 1.0,
            border_spacing_y: 0.0,
            ..Default::default()
        }
    }

    pub fn spacing(mut self, x: f64, y: f64) -> Self {
        self.border_spacing_x = x;
        self.border_spacing_y = y;
        self
    }

    /// Explicit CSS `width` on the table element.
    pub fn width(mut self, w: f64) -> Self {
        self.table_width = Some(w);
        self
    }

    /// Explicit CSS `height` on the table element.
    pub fn height(mut self, h: f64) -> Self {
        self.table_height = Some(h);
        self
    }

    /// `table-layout: fixed`.
    pub fn fixed(mut self) -> Self {
        self.fixed_layout = true;
        self
    }

    /// `border-collapse: collapse`.
    pub fn collapse(mut self) -> Self {
        self.collapse = true;
        self
    }

    /// Add a caption with the given content height; `bottom` = `caption-side: bottom`.
    pub fn caption(mut self, content_height: f64, bottom: bool) -> Self {
        self.caption = Some((content_height, bottom));
        self
    }

    /// Give the caption a margin on every side.
    pub fn caption_margin(mut self, margin: f64) -> Self {
        self.caption_margin = margin;
        self
    }

    /// Append a `<col>` element with an optional explicit width.
    pub fn col(mut self, width: Option<f64>) -> Self {
        self.cols.push(width);
        self
    }

    /// Put the `<col>` elements directly in the table instead of in a `<colgroup>`.
    pub fn bare_cols(mut self) -> Self {
        self.bare_cols = true;
        self
    }

    pub fn header_row(mut self, cells: Vec<MockCell>) -> Self {
        self.header_rows.push(cells);
        self
    }

    pub fn body_row(mut self, cells: Vec<MockCell>) -> Self {
        self.body_rows.push(cells);
        self
    }

    pub fn footer_row(mut self, cells: Vec<MockCell>) -> Self {
        self.footer_rows.push(cells);
        self
    }

    /// Build a [`MockTree`], run layout, then produce an ASCII table string.
    pub fn render(self) -> String {
        let available_width = self.available_width;
        let (mut tree, root) = self.into_tree();
        let _ = compute_table_layout(&mut tree, root, available_width, None);
        render_tree(&tree, root)
    }

    /// Convert into a raw [`MockTree`] (root NodeId is returned alongside).
    pub fn into_tree(self) -> (MockTree, u32) {
        let mut tree = MockTree::new(self.border_spacing_x, self.border_spacing_y);
        tree.fixed_layout = self.fixed_layout;
        tree.collapse = self.collapse;
        let root = tree.alloc(
            TableRole::Table,
            None,
            1,
            1,
            self.table_width,
            self.table_height,
            0.0,
            0.0,
        );

        if let Some((content_height, bottom)) = self.caption {
            let cap = tree.alloc(TableRole::Caption, Some("caption".into()), 1, 1, None, None, 0.0, 0.0);
            if let Some(node) = tree.nodes.get_mut(&cap) {
                node.content_height = content_height;
                node.margin = self.caption_margin;
            }
            tree.caption_bottom = bottom;
            tree.add_child(root, cap);
        }

        if !self.cols.is_empty() {
            let parent = if self.bare_cols {
                root
            } else {
                let cg = tree.alloc(TableRole::ColumnGroup, None, 1, 1, None, None, 0.0, 0.0);
                tree.add_child(root, cg);
                cg
            };
            for width in self.cols {
                let col = tree.alloc(TableRole::Column, None, 1, 1, width, None, 0.0, 0.0);
                tree.add_child(parent, col);
            }
        }

        if !self.header_rows.is_empty() {
            let hg = tree.alloc(TableRole::HeaderGroup, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(root, hg);
            for row_cells in self.header_rows {
                let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
                tree.add_child(hg, row);
                for mc in row_cells {
                    let cell_id = tree.alloc_cell(mc);
                    tree.add_child(row, cell_id);
                }
            }
        }

        if !self.body_rows.is_empty() {
            let bg = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(root, bg);
            for row_cells in self.body_rows {
                let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
                tree.add_child(bg, row);
                for mc in row_cells {
                    let cell_id = tree.alloc_cell(mc);
                    tree.add_child(row, cell_id);
                }
            }
        }

        if !self.footer_rows.is_empty() {
            let fg = tree.alloc(TableRole::FooterGroup, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(root, fg);
            for row_cells in self.footer_rows {
                let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
                tree.add_child(fg, row);
                for mc in row_cells {
                    let cell_id = tree.alloc_cell(mc);
                    tree.add_child(row, cell_id);
                }
            }
        }

        (tree, root)
    }
}

// MockTree - the in-memory node tree

struct MockNode {
    role: TableRole,
    label: Option<String>,
    colspan: usize,
    rowspan: usize,
    children: Vec<u32>,
    layout: Option<CellLayout>,
    width: Option<f64>,
    width_pct: Option<f64>,
    height: Option<f64>,
    height_pct: Option<f64>,
    min_height: Option<CssLength>,
    max_height: Option<CssLength>,
    border: f64,
    border_sides: [Option<(f64, BorderStyle)>; 4],
    collapsed_paint: Option<CollapsedPaint<u32>>,
    empty_slots: Vec<EmptySlotPaint<u32>>,
    padding: f64,
    /// Per-side percentage padding, overriding `padding` (`[top, right, bottom, left]`).
    padding_pct: [Option<f64>; 4],
    content_width: f64,
    min_content_width: f64,
    content_height: f64,
    valign: VerticalAlign,
    baseline: Option<f64>,
    border_box: bool,
    margin: f64,
    /// `visibility: collapse`, reported via the Px(1.0) sentinel.
    collapsed: bool,
}

impl MockNode {
    /// `none` and `hidden` compute to a zero width, as they do in CSS.
    fn border_width(&self, side: Side) -> f64 {
        match self.border_sides[side as usize] {
            Some((_, BorderStyle::None | BorderStyle::Hidden)) => 0.0,
            Some((width, _)) => width,
            None => self.border,
        }
    }
}

pub struct MockTree {
    nodes: HashMap<u32, MockNode>,
    next_id: u32,
    border_spacing_x: f64,
    border_spacing_y: f64,
    /// `table-layout: fixed`, reported for the table node via the Px(1.0) sentinel.
    pub fixed_layout: bool,
    /// `border-collapse: collapse`, reported via the Px(1.0) sentinel.
    pub collapse: bool,
    /// `caption-side: bottom` on the caption node, via the Px(1.0) sentinel.
    pub caption_bottom: bool,
    /// `box-sizing: border-box` on the table node, via the Px(1.0) sentinel.
    pub border_box: bool,
    /// What `set_cell_layers` reported, per cell.
    pub cell_layers: HashMap<u32, Vec<crate::types::CellLayer<u32>>>,
    /// What `set_collapsed_table_borders` reported, per table.
    pub collapsed_table_borders: HashMap<u32, BoxEdges>,
    /// What `set_cell_clip` reported, per cell.
    pub cell_clips: HashMap<u32, CellClip>,
    /// What `set_cell_padding` reported, per cell and caption.
    pub cell_padding: HashMap<u32, BoxEdges>,
    /// The width `layout_cell` was last called with, per cell and caption.
    pub measured_widths: HashMap<u32, f64>,
}

impl MockTree {
    pub fn new(border_spacing_x: f64, border_spacing_y: f64) -> Self {
        Self {
            nodes: HashMap::new(),
            next_id: 0,
            border_spacing_x,
            border_spacing_y,
            fixed_layout: false,
            collapse: false,
            caption_bottom: false,
            border_box: false,
            cell_layers: HashMap::new(),
            collapsed_table_borders: HashMap::new(),
            cell_clips: HashMap::new(),
            cell_padding: HashMap::new(),
            measured_widths: HashMap::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn alloc(
        &mut self,
        role: TableRole,
        label: Option<String>,
        colspan: usize,
        rowspan: usize,
        width: Option<f64>,
        height: Option<f64>,
        border: f64,
        padding: f64,
    ) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.nodes.insert(
            id,
            MockNode {
                role,
                label,
                colspan,
                rowspan,
                children: Vec::new(),
                layout: None,
                width,
                width_pct: None,
                height,
                height_pct: None,
                min_height: None,
                max_height: None,
                border,
                border_sides: [None; 4],
                collapsed_paint: None,
                empty_slots: Vec::new(),
                padding,
                padding_pct: [None; 4],
                content_width: 0.0,
                min_content_width: 0.0,
                content_height: 0.0,
                valign: VerticalAlign::Top,
                baseline: None,
                border_box: false,
                margin: 0.0,
                collapsed: false,
            },
        );
        id
    }

    /// Allocate a cell node from a [`MockCell`] spec.
    pub fn alloc_cell(&mut self, mc: MockCell) -> u32 {
        let id = self.alloc(
            TableRole::Cell,
            Some(mc.label),
            mc.colspan,
            mc.rowspan,
            mc.width,
            mc.height,
            mc.border,
            mc.padding,
        );
        if let Some(node) = self.nodes.get_mut(&id) {
            node.width_pct = mc.width_pct;
            node.content_width = mc.content_width;
            node.min_content_width = mc.min_content_width;
            node.content_height = mc.content_height;
            node.valign = mc.valign;
            node.baseline = mc.baseline;
            node.border_box = mc.border_box;
            node.border_sides = mc.border_sides;
        }
        id
    }

    /// Give a node a pixel `height`.
    pub fn set_height(&mut self, id: u32, h: f64) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.height = Some(h);
        }
    }

    /// Give a node a percentage `height`, which wins over a pixel one.
    pub fn set_height_pct(&mut self, id: u32, p: f64) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.height_pct = Some(p);
        }
    }

    /// Give any node a percentage `width`, which wins over a pixel one.
    pub fn set_width_pct(&mut self, id: u32, p: f64) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.width_pct = Some(p);
        }
    }

    /// `box-sizing: border-box` on any node.
    pub fn set_border_box(&mut self, id: u32) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.border_box = true;
        }
    }

    /// A percentage padding on one side of any node, which wins over its pixel padding.
    pub fn set_padding_pct(&mut self, id: u32, side: Side, p: f64) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.padding_pct[side as usize] = Some(p);
        }
    }

    /// Give a node a `min-height`.
    pub fn set_min_height(&mut self, id: u32, h: CssLength) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.min_height = Some(h);
        }
    }

    /// Give a node a `max-height`.
    pub fn set_max_height(&mut self, id: u32, h: CssLength) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.max_height = Some(h);
        }
    }

    /// Give a node `visibility: collapse`.
    pub fn set_collapsed(&mut self, id: u32) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.collapsed = true;
        }
    }

    /// Width and style of one side's border on any node.
    pub fn set_border(&mut self, id: u32, side: Side, width: f64, style: BorderStyle) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.border_sides[side as usize] = Some((width, style));
        }
    }

    /// What `compute_table_layout` told collapsed cell `id` to paint.
    pub fn collapsed_paint(&self, id: u32) -> Option<&CollapsedPaint<u32>> {
        self.nodes.get(&id)?.collapsed_paint.as_ref()
    }

    /// The empty slots `compute_table_layout` told collapsed row `id` to paint.
    pub fn empty_slots(&self, id: u32) -> &[EmptySlotPaint<u32>] {
        self.nodes.get(&id).map_or(&[], |n| &n.empty_slots)
    }

    pub fn add_child(&mut self, parent: u32, child: u32) {
        if let Some(node) = self.nodes.get_mut(&parent) {
            node.children.push(child);
        }
    }

    pub fn layout(&self, id: u32) -> Option<&CellLayout> {
        self.nodes.get(&id)?.layout.as_ref()
    }

    /// `id`'s position relative to the table: its own position plus every ancestor's below the
    /// table. Layouts are written relative to the DOM parent.
    pub fn position_in_table(&self, id: u32) -> crate::geo::Point {
        let mut pos = crate::geo::Point::ZERO;
        let mut node = Some(id);
        while let Some(current) = node {
            if self.nodes.get(&current).is_some_and(|n| n.role == TableRole::Table) {
                break;
            }
            if let Some(layout) = self.layout(current) {
                pos.x += layout.position.x;
                pos.y += layout.position.y;
            }
            node = self
                .nodes
                .iter()
                .find(|(_, n)| n.children.contains(&current))
                .map(|(&parent, _)| parent);
        }
        pos
    }

    pub fn label(&self, id: u32) -> Option<&str> {
        self.nodes.get(&id)?.label.as_deref()
    }

    /// Returns all node IDs whose role matches `role`, sorted by ID (= allocation order).
    pub fn nodes_with_role(&self, role: TableRole) -> Vec<u32> {
        let mut ids: Vec<u32> = self
            .nodes
            .iter()
            .filter(|(_, n)| n.role == role)
            .map(|(&id, _)| id)
            .collect();
        ids.sort_unstable();
        ids
    }
}

impl TableTree for MockTree {
    type NodeId = u32;

    fn children(&self, id: u32) -> Vec<u32> {
        self.nodes.get(&id).map(|n| n.children.clone()).unwrap_or_default()
    }

    fn table_role(&self, id: u32) -> TableRole {
        self.nodes.get(&id).map(|n| n.role).unwrap_or(TableRole::Other)
    }

    fn css_length(&self, id: u32, prop: CssProp) -> CssLength {
        let Some(node) = self.nodes.get(&id) else {
            return CssLength::Auto;
        };
        match prop {
            CssProp::Width => node
                .width_pct
                .map(CssLength::Percent)
                .or(node.width.map(CssLength::Px))
                .unwrap_or(CssLength::Auto),
            CssProp::Height => node
                .height_pct
                .map(CssLength::Percent)
                .or(node.height.map(CssLength::Px))
                .unwrap_or(CssLength::Auto),
            CssProp::MinHeight => node.min_height.unwrap_or(CssLength::Auto),
            CssProp::MaxHeight => node.max_height.unwrap_or(CssLength::Auto),
            CssProp::BorderTopWidth => CssLength::Px(node.border_width(Side::Top)),
            CssProp::BorderRightWidth => CssLength::Px(node.border_width(Side::Right)),
            CssProp::BorderBottomWidth => CssLength::Px(node.border_width(Side::Bottom)),
            CssProp::BorderLeftWidth => CssLength::Px(node.border_width(Side::Left)),
            CssProp::PaddingTop | CssProp::PaddingRight | CssProp::PaddingBottom | CssProp::PaddingLeft => {
                let side = match prop {
                    CssProp::PaddingTop => Side::Top,
                    CssProp::PaddingRight => Side::Right,
                    CssProp::PaddingBottom => Side::Bottom,
                    _ => Side::Left,
                };
                node.padding_pct[side as usize].map_or(CssLength::Px(node.padding), CssLength::Percent)
            }
            CssProp::MarginTop | CssProp::MarginRight | CssProp::MarginBottom | CssProp::MarginLeft => {
                CssLength::Px(node.margin)
            }
            CssProp::BorderSpacingX => CssLength::Px(self.border_spacing_x),
            CssProp::BorderSpacingY => CssLength::Px(self.border_spacing_y),
            CssProp::TableLayout if node.role == TableRole::Table && self.fixed_layout => CssLength::Px(1.0),
            CssProp::BorderCollapse if node.role == TableRole::Table && self.collapse => CssLength::Px(1.0),
            CssProp::CaptionSide if node.role == TableRole::Caption && self.caption_bottom => CssLength::Px(1.0),
            CssProp::BoxSizing if node.role == TableRole::Table && self.border_box => CssLength::Px(1.0),
            CssProp::BoxSizing if node.border_box => CssLength::Px(1.0),
            CssProp::Visibility if node.collapsed => CssLength::Px(1.0),
            _ => CssLength::Auto,
        }
    }

    fn attr_usize(&self, id: u32, attr: &str) -> Option<usize> {
        let node = self.nodes.get(&id)?;
        match attr {
            "colspan" => Some(node.colspan),
            "rowspan" => Some(node.rowspan),
            // A column or column group's `span` is held in `colspan`.
            "span" if matches!(node.role, TableRole::Column | TableRole::ColumnGroup) => Some(node.colspan),
            _ => None,
        }
    }

    fn set_layout(&mut self, id: u32, layout: CellLayout) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.layout = Some(layout);
        }
    }

    fn set_cell_layers(&mut self, id: u32, layers: Vec<crate::types::CellLayer<u32>>) {
        self.cell_layers.insert(id, layers);
    }

    fn set_cell_clip(&mut self, id: u32, clip: CellClip) {
        self.cell_clips.insert(id, clip);
    }

    fn layout_cell(&mut self, id: u32, available_width: f64) -> f64 {
        self.measured_widths.insert(id, available_width);
        // MockTree carries no real child content; a cell's `content_height`
        // spec field stands in for the height its children would occupy.
        // Cells without one (the default 0.0) are driven by explicit CSS
        // `height` instead (see rows.rs).
        self.nodes.get(&id).map(|n| n.content_height).unwrap_or(0.0)
    }

    fn cell_intrinsic_widths(&mut self, id: u32) -> (f64, f64) {
        self.nodes
            .get(&id)
            .map(|n| (n.min_content_width, n.content_width.max(n.min_content_width)))
            .unwrap_or((0.0, 0.0))
    }

    fn vertical_align(&self, id: u32) -> VerticalAlign {
        self.nodes.get(&id).map(|n| n.valign).unwrap_or_default()
    }

    fn cell_baseline(&mut self, id: u32) -> Option<f64> {
        self.nodes.get(&id).and_then(|n| n.baseline)
    }

    fn border_style(&self, id: u32, side: Side) -> BorderStyle {
        self.nodes
            .get(&id)
            .and_then(|n| n.border_sides[side as usize])
            .map_or(BorderStyle::Solid, |(_, style)| style)
    }

    fn set_collapsed_cell_paint(&mut self, id: u32, paint: CollapsedPaint<u32>) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.collapsed_paint = Some(paint);
        }
    }

    fn set_collapsed_table_borders(&mut self, id: u32, halves: BoxEdges) {
        self.collapsed_table_borders.insert(id, halves);
    }

    fn set_cell_padding(&mut self, id: u32, padding: BoxEdges) {
        self.cell_padding.insert(id, padding);
    }

    fn set_collapsed_row_paint(&mut self, id: u32, slots: Vec<EmptySlotPaint<u32>>) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.empty_slots = slots;
        }
    }
}

// ASCII renderer

/// Render the table stored in `tree` as an ASCII-art string.
///
/// Requires that `compute_table_layout` has already been called on the tree.
pub fn render_tree(tree: &MockTree, root: u32) -> String {
    let model = build_model(tree, root);

    let header_grids: Vec<SectionGrid<u32>> = model
        .header_groups
        .iter()
        .map(|g| build_section_grid(&g.rows))
        .collect();
    let body_grids: Vec<SectionGrid<u32>> = model.row_groups.iter().map(|g| build_section_grid(&g.rows)).collect();
    let footer_grids: Vec<SectionGrid<u32>> = model
        .footer_groups
        .iter()
        .map(|g| build_section_grid(&g.rows))
        .collect();

    let n_cols = header_grids
        .iter()
        .chain(body_grids.iter())
        .chain(footer_grids.iter())
        .map(|g| g.n_cols)
        .max()
        .unwrap_or(0);

    if n_cols == 0 {
        return String::from("(empty table)");
    }

    // Determine character width for each column from computed layouts.
    // Use the first single-column cell found for each column.
    let mut col_char_w: Vec<usize> = vec![0; n_cols];

    for grids in [&header_grids, &body_grids, &footer_grids] {
        for grid in grids {
            for cell in grid.cells() {
                if cell.colspan == 1 {
                    if let Some(layout) = tree.layout(cell.node) {
                        let w = layout.size.width.round() as usize;
                        if col_char_w[cell.col] < w {
                            col_char_w[cell.col] = w;
                        }
                    }
                }
            }
        }
    }
    // Fallback: ensure every column is at least 5 chars.
    for w in &mut col_char_w {
        if *w == 0 {
            *w = 5;
        }
    }

    let mut out = String::new();

    #[allow(clippy::type_complexity)]
    let sections: &[(&[RowGroup<u32>], &[SectionGrid<u32>], SectionKind)] = &[
        (&model.header_groups, &header_grids, SectionKind::Header),
        (&model.row_groups, &body_grids, SectionKind::Body),
        (&model.footer_groups, &footer_grids, SectionKind::Footer),
    ];

    // Draw the very first top border once, then each row only draws its bottom.
    // The bottom of the last row in a section doubles as the visual separator to the
    // next section - so we never get a double-line between sections.
    let no_spans = vec![false; n_cols];
    let first_non_empty = sections.iter().find(|(g, _, _)| !g.is_empty());
    if let Some((_, grids, _)) = first_non_empty {
        if let Some(grid) = grids.first() {
            out.push_str(&h_border(&col_char_w, n_cols, '=', &no_spans, 0, grid));
            out.push('\n');
        }
    }

    for (groups, grids, kind) in sections {
        if groups.is_empty() {
            continue;
        }

        for (_group, grid) in groups.iter().zip(grids.iter()) {
            for row_idx in 0..grid.n_rows {
                // Content row.
                out.push_str(&content_row(tree, grid, row_idx, &col_char_w, n_cols));
                out.push('\n');

                // Bottom border: '=' at section edges (last row of group), '-' between rows.
                let is_last_row = row_idx == grid.n_rows - 1;
                let bottom_ch = if is_last_row || *kind != SectionKind::Body {
                    '='
                } else {
                    '-'
                };
                // Which columns have a rowspan cell crossing this bottom border.
                let row_spanned = grid.cols_spanned_at_boundary(row_idx);
                out.push_str(&h_border(&col_char_w, n_cols, bottom_ch, &row_spanned, row_idx, grid));
                out.push('\n');
            }
        }
    }

    out
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum SectionKind {
    Header,
    Body,
    Footer,
}

/// Draw a horizontal border line, correctly handling both colspan (no `+` inside
/// a spanning cell horizontally) and rowspan (no `---` where a cell continues
/// vertically into the next row).
///
/// `row_spanned[c]` = `true` means column `c` has a rowspan cell that crosses
/// this boundary - so the separator for that column is spaces, not dashes.
fn h_border(
    col_char_w: &[usize],
    n_cols: usize,
    fill: char,
    col_spanned: &[bool], // rowspan through this boundary, per column
    colspan_row: usize,   // row index to read colspan info from
    grid: &SectionGrid<u32>,
) -> String {
    // Which columns have NO internal right wall due to colspan.
    let mut no_right_wall: Vec<bool> = vec![false; n_cols];
    for cell in grid.cells_in_row(colspan_row) {
        for c in cell.col..cell.col + cell.colspan.saturating_sub(1) {
            if c < no_right_wall.len() {
                no_right_wall[c] = true;
            }
        }
    }

    // Junction character between column `left` and column `right` (right = left+1).
    // Also used for the leftmost (+0) and rightmost (+n_cols) junctions.
    let junction = |pos: usize| -> char {
        let left_spanned = pos > 0 && col_spanned.get(pos - 1).copied().unwrap_or(false);
        let right_spanned = pos < n_cols && col_spanned.get(pos).copied().unwrap_or(false);

        if pos == 0 {
            // Leftmost edge
            if right_spanned {
                '|'
            } else {
                '+'
            }
        } else if pos == n_cols {
            // Rightmost edge - always a real corner
            '+'
        } else if left_spanned && right_spanned {
            // Both neighbours are spanning cells -> vertical wall between them
            '|'
        } else if no_right_wall.get(pos - 1).copied().unwrap_or(false) {
            // Inside a colspan - suppress the junction
            if left_spanned || right_spanned {
                ' '
            } else {
                fill
            }
        } else {
            '+'
        }
    };

    let mut s = String::new();
    s.push(junction(0));
    for col in 0..n_cols {
        let w = col_char_w.get(col).copied().unwrap_or(5);
        let f = if col_spanned.get(col).copied().unwrap_or(false) {
            ' '
        } else {
            fill
        };
        s.extend(std::iter::repeat_n(f, w));
        s.push(junction(col + 1));
    }
    s
}

/// Draw one content row (cells and their labels).
fn content_row(
    tree: &MockTree,
    grid: &SectionGrid<u32>,
    row_idx: usize,
    col_char_w: &[usize],
    n_cols: usize,
) -> String {
    // Map col -> placed cell for cells that START in this row.
    let mut cell_at: HashMap<usize, &PlacedCell<u32>> = HashMap::new();
    for cell in grid.cells_in_row(row_idx) {
        cell_at.insert(cell.col, cell);
    }

    let mut s = String::from("|");
    let mut col = 0;

    while col < n_cols {
        if let Some(placed) = cell_at.get(&col) {
            let colspan = placed.colspan;
            // Total character width = sum of column widths + internal '|'s consumed.
            let inner_w: usize =
                col_char_w.get(col..col + colspan).unwrap_or(&[]).iter().sum::<usize>() + colspan.saturating_sub(1);
            let label = tree.label(placed.node).unwrap_or("");
            s.push_str(&pad_center(label, inner_w));
            s.push('|');
            col += colspan;
        } else {
            // Column occupied by a rowspan cell that started in an earlier row.
            // Show as blank - the cell's wall on the right is `|` as usual.
            let w = col_char_w.get(col).copied().unwrap_or(5);
            s.extend(std::iter::repeat_n(' ', w));
            s.push('|');
            col += 1;
        }
    }

    s
}

fn pad_center(text: &str, width: usize) -> String {
    if text.len() >= width {
        return text[..width].to_string();
    }
    let total_pad = width - text.len();
    let left = total_pad / 2;
    let right = total_pad - left;
    format!("{}{}{}", " ".repeat(left), text, " ".repeat(right))
}
