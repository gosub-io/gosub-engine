//! Integration tests for `compute_table_layout`.
//!
//! Each test builds a table via `MockTable`, runs the layout algorithm, then
//! asserts exact positions and sizes.  All coordinates follow the CSS model:
//!   - group position is relative to the table
//!   - row position is relative to its group
//!   - cell position is relative to its row
//!
//! Naming convention: `cell_ids[N]` returns cells in document (allocation) order.

#[cfg(test)]
mod layout_tests {
    use crate::compute::{compute_table_layout, compute_table_layout_within};
    use crate::mock::{cell, MockCell, MockTable, MockTree};
    use crate::types::{BorderStyle, Side, TableRole};

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.01
    }

    macro_rules! assert_approx {
        ($a:expr, $b:expr, $msg:literal) => {
            assert!(approx($a, $b), "{}: expected {}, got {}", $msg, $b, $a);
        };
    }

    // 1. Basic geometry: 2x2 body-only table, no spacing, no border/padding
    #[test]
    fn basic_2x2_positions() {
        // 100px wide, 2 equal auto columns = 50px each, two rows with explicit heights.
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("A").height(20.0).padding(0.0),
                cell("B").height(30.0).padding(0.0),
            ])
            .body_row(vec![
                cell("C").height(15.0).padding(0.0),
                cell("D").height(10.0).padding(0.0),
            ])
            .into_tree();

        let (w, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout must succeed");

        // Table size
        assert_approx!(w, 100.0, "table width");
        assert_approx!(h, 45.0, "table height (30 + 15 rows, no spacing)");

        // Row heights: max per-row across cells.
        let rows = tree.nodes_with_role(TableRole::Row);
        assert_eq!(rows.len(), 2);
        let r0 = tree.layout(rows[0]).expect("row0 layout");
        let r1 = tree.layout(rows[1]).expect("row1 layout");
        assert_approx!(r0.size.height, 30.0, "row0 height = max(20,30)");
        assert_approx!(r1.size.height, 15.0, "row1 height = max(15,10)");

        // Row positions (relative to group, spacing_y=0).
        assert_approx!(r0.position.y, 0.0, "row0 y");
        assert_approx!(r1.position.y, 30.0, "row1 y");

        // Cell positions (relative to their row, spacing_x=0).
        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_eq!(cells.len(), 4);
        let (ca, cb, cc, cd) = (cells[0], cells[1], cells[2], cells[3]);

        let la = tree.layout(ca).expect("cell A");
        assert_approx!(la.position.x, 0.0, "A x");
        assert_approx!(la.position.y, 0.0, "A y");
        assert_approx!(la.size.width, 50.0, "A width");
        assert_approx!(la.size.height, 30.0, "A height = row height");

        let lb = tree.layout(cb).expect("cell B");
        assert_approx!(lb.position.x, 50.0, "B x");
        assert_approx!(lb.size.height, 30.0, "B height = row height");

        let lc = tree.layout(cc).expect("cell C");
        assert_approx!(lc.position.x, 0.0, "C x");
        assert_approx!(lc.size.height, 15.0, "C height = row height");

        let ld = tree.layout(cd).expect("cell D");
        assert_approx!(ld.position.x, 50.0, "D x");
        assert_approx!(ld.size.height, 15.0, "D height = row height");
    }

    // 2. Border-spacing shifts column x-offsets
    #[test]
    fn spacing_shifts_cell_x() {
        // spacing_x=4: gutters are 4px on each side and between columns.
        // 3 gutters for 2 columns -> 12px consumed. 100-12 = 88 for content -> 44px each.
        // col_x[0] = 4, col_x[1] = 4+44+4 = 52.
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(4.0, 0.0)
            .body_row(vec![
                cell("L").height(10.0).padding(0.0),
                cell("R").height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let ll = tree.layout(cells[0]).expect("left cell");
        let lr = tree.layout(cells[1]).expect("right cell");

        assert_approx!(tree.position_in_table(cells[0]).x, 4.0, "left cell x (first gutter)");
        assert_approx!(ll.size.width, 44.0, "left cell width");
        assert_approx!(tree.position_in_table(cells[1]).x, 52.0, "right cell x");
        assert_approx!(lr.size.width, 44.0, "right cell width");
    }

    // 3. Explicit column width + auto remainder
    #[test]
    fn explicit_column_width() {
        // First row: cell with explicit width=30px.
        // Second column: auto -> gets (100 - 30) = 70px.
        // spacing = 0.
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("Narrow").width(30.0).height(10.0).padding(0.0),
                cell("Wide").height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let l0 = tree.layout(cells[0]).expect("narrow cell");
        let l1 = tree.layout(cells[1]).expect("wide cell");

        assert_approx!(l0.size.width, 30.0, "explicit-width col");
        assert_approx!(l1.size.width, 70.0, "auto col gets remainder");
        assert_approx!(l0.position.x, 0.0, "col0 x");
        assert_approx!(l1.position.x, 30.0, "col1 x");
    }

    // 4. Rowspan: cell spans 2 rows, gets combined height
    #[test]
    fn rowspan_cell_height() {
        // Row0: spanning cell (rowspan=2) + regular cell h=20
        // Row1: just a regular cell h=30 (spanning cell occupies col0)
        // Row heights: row0 = max(h_span_content=0, 20) = 20
        //              row1 = 30
        // Spanning cell height = 20 + 30 = 50.
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("Span").rowspan(2).padding(0.0),
                cell("R0C1").height(20.0).padding(0.0),
            ])
            .body_row(vec![cell("R1C1").height(30.0).padding(0.0)])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        // cells[0] = Span, cells[1] = R0C1, cells[2] = R1C1
        let span_layout = tree.layout(cells[0]).expect("span cell");
        assert_approx!(span_layout.size.height, 50.0, "rowspan=2 height = 20+30");
        assert_approx!(span_layout.size.width, 50.0, "span col width");
        assert_approx!(span_layout.position.x, 0.0, "span at col 0");
    }

    // 5. Colspan: cell spans 2 columns, gets combined width
    #[test]
    fn colspan_cell_width() {
        // Row0: header has 2 cells -> 2 columns each 50px
        // Row1: colspan=2 spanning cell -> width = 50+50 = 100px
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("A").height(10.0).padding(0.0),
                cell("B").height(10.0).padding(0.0),
            ])
            .body_row(vec![cell("Wide").colspan(2).height(10.0).padding(0.0)])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        // cells[0]=A, cells[1]=B, cells[2]=Wide
        let wide = tree.layout(cells[2]).expect("wide cell");
        assert_approx!(wide.size.width, 100.0, "colspan=2 gets full width");
        assert_approx!(wide.position.x, 0.0, "colspan cell starts at col 0");
    }

    // 6. thead + tbody + tfoot: sections stack vertically
    #[test]
    fn thead_tbody_tfoot_stack() {
        // Each section has 1 row with 1 cell of height=10.
        // No spacing. Total height = 30.
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .header_row(vec![cell("H").height(10.0).padding(0.0)])
            .body_row(vec![cell("B").height(10.0).padding(0.0)])
            .footer_row(vec![cell("F").height(10.0).padding(0.0)])
            .into_tree();

        let (_, total_h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        assert_approx!(total_h, 30.0, "three sections of 10px each");

        // Groups should stack at y=0, y=10, y=20 (header first, then body, footer).
        let groups: Vec<u32> = {
            let mut v = tree.nodes_with_role(TableRole::HeaderGroup);
            v.extend(tree.nodes_with_role(TableRole::RowGroup));
            v.extend(tree.nodes_with_role(TableRole::FooterGroup));
            v
        };
        assert_eq!(groups.len(), 3);

        let g0 = tree.layout(groups[0]).expect("header group");
        let g1 = tree.layout(groups[1]).expect("body group");
        let g2 = tree.layout(groups[2]).expect("footer group");

        assert_approx!(g0.position.y, 0.0, "header group y");
        assert_approx!(g1.position.y, 10.0, "body group y");
        assert_approx!(g2.position.y, 20.0, "footer group y");
    }

    // 7. Border + padding widen the effective cell box
    #[test]
    fn border_and_padding_in_cell_layout() {
        // Cell with border=1, padding=2 on every side.
        // The CellLayout.border and .padding fields should reflect those values.
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .body_row(vec![cell("Bordered").height(20.0).border(1.0).padding(2.0)])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let l = tree.layout(cells[0]).expect("cell layout");

        assert_approx!(l.border.top, 1.0, "border top");
        assert_approx!(l.border.right, 1.0, "border right");
        assert_approx!(l.padding.left, 2.0, "padding left");
        assert_approx!(l.padding.bottom, 2.0, "padding bottom");
    }

    // 8. Empty table returns (0, 0) without panicking
    #[test]
    fn empty_table_returns_zero() {
        let (mut tree, root) = MockTable::new(100.0).into_tree();
        let (w, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("empty table must not fail");
        assert_approx!(w, 0.0, "empty table width");
        assert_approx!(h, 0.0, "empty table height");
    }

    // 9. Vertical border-spacing: one gutter above the first row, one between
    //    rows, one below the last - never doubled at group boundaries.
    #[test]
    fn vertical_spacing_gutters() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 5.0)
            .body_row(vec![cell("A").height(10.0).padding(0.0)])
            .body_row(vec![cell("B").height(20.0).padding(0.0)])
            .into_tree();

        let (_, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert_approx!(h, 45.0, "5 + 10 + 5 + 20 + 5");

        let groups = tree.nodes_with_role(TableRole::RowGroup);
        let g = tree.layout(groups[0]).expect("group layout");
        assert_approx!(g.position.y, 5.0, "group starts below the top gutter");
        assert_approx!(g.size.height, 35.0, "10 + 5 + 20 (internal gutter only)");

        let rows = tree.nodes_with_role(TableRole::Row);
        let r0 = tree.layout(rows[0]).expect("row0");
        let r1 = tree.layout(rows[1]).expect("row1");
        assert_approx!(r0.position.y, 0.0, "row0 at group top");
        assert_approx!(r1.position.y, 15.0, "row1 after row0 + gutter");
    }

    // 10. Vertical spacing across group boundaries: exactly one gutter between
    //     the last row of one section and the first row of the next.
    #[test]
    fn vertical_spacing_between_sections() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 5.0)
            .header_row(vec![cell("H").height(10.0).padding(0.0)])
            .body_row(vec![cell("B").height(10.0).padding(0.0)])
            .into_tree();

        let (_, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert_approx!(h, 35.0, "5 + 10 + 5 + 10 + 5");

        let hg = tree.nodes_with_role(TableRole::HeaderGroup);
        let bg = tree.nodes_with_role(TableRole::RowGroup);
        assert_approx!(tree.layout(hg[0]).expect("hg").position.y, 5.0, "header group y");
        assert_approx!(
            tree.layout(bg[0]).expect("bg").position.y,
            20.0,
            "body group y = 5 + 10 + 5"
        );
    }

    // 11. A colspan cell covers the horizontal gutters between its columns.
    #[test]
    fn colspan_covers_gutter() {
        // spacing_x=4 -> available = 100 - 3*4 = 88 -> two 44px columns.
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(4.0, 0.0)
            .body_row(vec![
                cell("A").height(10.0).padding(0.0),
                cell("B").height(10.0).padding(0.0),
            ])
            .body_row(vec![cell("Wide").colspan(2).height(10.0).padding(0.0)])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let wide = tree.layout(cells[2]).expect("wide cell");
        assert_approx!(wide.size.width, 92.0, "44 + 4 (gutter) + 44");
        assert_approx!(tree.position_in_table(cells[2]).x, 4.0, "starts after the first gutter");
    }

    // A cell paints the column group, column, row group and row it originates in, back to front,
    // each positioned against its own box: columns over the full grid height, rows and groups
    // over the columns but not the gutters around them (css-tables-3 §5.3.2).
    #[test]
    fn cell_layers_are_its_column_and_row_boxes() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(4.0, 2.0)
            .col(None)
            .col(None)
            .body_row(vec![
                cell("a").height(10.0).padding(0.0),
                cell("b").height(10.0).padding(0.0),
            ])
            .body_row(vec![
                cell("c").height(20.0).padding(0.0),
                cell("d").height(20.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let colgroup = tree.nodes_with_role(TableRole::ColumnGroup)[0];
        let cols = tree.nodes_with_role(TableRole::Column);
        let group = tree.nodes_with_role(TableRole::RowGroup)[0];
        let rows = tree.nodes_with_role(TableRole::Row);
        let cells = tree.nodes_with_role(TableRole::Cell);

        // Columns are (100 - 3 * 4) / 2 = 44 wide at x 4 and 52; rows 10 and 20 tall at y 2 and 14.
        let d = &tree.cell_layers[&cells[3]];
        let nodes: Vec<u32> = d.iter().map(|l| l.node).collect();
        assert_eq!(nodes, vec![colgroup, cols[1], group, rows[1]], "back to front");
        let boxes: Vec<(f64, f64, f64, f64)> = d
            .iter()
            .map(|l| (l.position.x, l.position.y, l.size.width, l.size.height))
            .collect();
        assert_eq!(boxes[0], (4.0, 2.0, 92.0, 32.0), "column group: both columns, all rows");
        assert_eq!(boxes[1], (52.0, 2.0, 44.0, 32.0), "column: its own column, all rows");
        assert_eq!(boxes[2], (4.0, 2.0, 92.0, 32.0), "row group: the columns, its rows");
        assert_eq!(boxes[3], (4.0, 14.0, 92.0, 20.0), "row: the columns, its own height");

        // The row group's own box is the same one, not the full table width.
        let gl = tree.layout(group).expect("group");
        assert_approx!(gl.position.x, 4.0, "group starts at the first column");
        assert_approx!(gl.size.width, 92.0, "group spans the columns");
        assert_approx!(tree.position_in_table(cells[3]).x, 52.0, "cell d stays in column 1");
    }

    // Bare <col>s sit in an anonymous column group, which has no box to paint.
    #[test]
    fn cell_layers_skip_the_anonymous_column_group() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(4.0, 2.0)
            .col(None)
            .col(None)
            .bare_cols()
            .body_row(vec![
                cell("a").height(10.0).padding(0.0),
                cell("b").height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cols = tree.nodes_with_role(TableRole::Column);
        let group = tree.nodes_with_role(TableRole::RowGroup)[0];
        let row = tree.nodes_with_role(TableRole::Row)[0];
        let cells = tree.nodes_with_role(TableRole::Cell);

        let b = &tree.cell_layers[&cells[1]];
        let nodes: Vec<u32> = b.iter().map(|l| l.node).collect();
        assert_eq!(nodes, vec![cols[1], group, row], "no column group layer");
        assert_eq!(
            (b[0].position.x, b[0].size.width),
            (52.0, 44.0),
            "column: its own column"
        );
    }

    // 12. A rowspan cell covers the vertical gutters between its rows.
    #[test]
    fn rowspan_covers_gutter() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 6.0)
            .body_row(vec![
                cell("Span").rowspan(2).padding(0.0),
                cell("R0").height(20.0).padding(0.0),
            ])
            .body_row(vec![cell("R1").height(30.0).padding(0.0)])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let span = tree.layout(cells[0]).expect("span cell");
        assert_approx!(span.size.height, 56.0, "20 + 6 (gutter) + 30");
    }

    // 13. Sections render header -> body -> footer regardless of source order.
    #[test]
    fn sections_reordered_from_source_order() {
        use crate::mock::MockTree;

        // Source order: footer, body, header - like <tfoot> before <tbody> in HTML.
        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 0.0, 0.0);
        for (role, label, h) in [
            (TableRole::FooterGroup, "F", 30.0),
            (TableRole::RowGroup, "B", 20.0),
            (TableRole::HeaderGroup, "H", 10.0),
        ] {
            let group = tree.alloc(role, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(root, group);
            let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(group, row);
            let c = tree.alloc_cell(cell(label).height(h).padding(0.0));
            tree.add_child(row, c);
        }

        let (_, total_h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert_approx!(total_h, 60.0, "10 + 20 + 30");

        let hg = tree.nodes_with_role(TableRole::HeaderGroup);
        let bg = tree.nodes_with_role(TableRole::RowGroup);
        let fg = tree.nodes_with_role(TableRole::FooterGroup);
        assert_approx!(tree.layout(hg[0]).expect("header").position.y, 0.0, "header first");
        assert_approx!(tree.layout(bg[0]).expect("body").position.y, 10.0, "body second");
        assert_approx!(tree.layout(fg[0]).expect("footer").position.y, 30.0, "footer last");
    }

    // Only the first thead and tfoot move; a second one stays where it is in the source
    // (css-tables-3 §3.2, WPT css-tables row-group-order).
    #[test]
    fn only_the_first_header_and_footer_groups_move() {
        use crate::mock::MockTree;

        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 0.0, 0.0);
        let mut groups = Vec::new();
        for (role, label) in [
            (TableRole::RowGroup, "B1"),
            (TableRole::HeaderGroup, "H1"),
            (TableRole::FooterGroup, "F1"),
            (TableRole::HeaderGroup, "H2"),
            (TableRole::FooterGroup, "F2"),
            (TableRole::RowGroup, "B2"),
        ] {
            let group = tree.alloc(role, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(root, group);
            let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(group, row);
            let c = tree.alloc_cell(cell(label).height(10.0).padding(0.0));
            tree.add_child(row, c);
            groups.push((label, group));
        }

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        groups.sort_by(|a, b| {
            let y = |group| tree.layout(group).expect("laid out").position.y;
            y(a.1).total_cmp(&y(b.1))
        });
        let order: Vec<_> = groups.iter().map(|(label, _)| *label).collect();
        assert_eq!(order, ["H1", "B1", "H2", "F2", "B2", "F1"]);
    }

    // 14. Anonymous fixup: a bare row directly under the table gets an
    //     anonymous body group (CSS 2.1 §17.2.1).
    #[test]
    fn anonymous_group_for_bare_row() {
        use crate::mock::MockTree;

        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 0.0, 0.0);
        let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, row);
        for label in ["A", "B"] {
            let c = tree.alloc_cell(cell(label).height(10.0).padding(0.0));
            tree.add_child(row, c);
        }

        let (w, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert_approx!(w, 100.0, "table width");
        assert_approx!(h, 10.0, "row height");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let lb = tree.layout(cells[1]).expect("cell B laid out");
        assert_approx!(lb.size.width, 50.0, "two equal auto columns");
        assert_approx!(lb.position.x, 50.0, "second column x");
        assert!(tree.layout(row).is_some(), "the real row node gets a layout");
    }

    // 15. Anonymous fixup: a bare cell directly under a row group gets an
    //     anonymous row.
    #[test]
    fn anonymous_row_for_bare_cell() {
        use crate::mock::MockTree;

        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 0.0, 0.0);
        let group = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, group);
        let c = tree.alloc_cell(cell("Bare").height(12.0).padding(0.0));
        tree.add_child(group, c);

        let (_, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert_approx!(h, 12.0, "cell height drives the table");

        let l = tree.layout(c).expect("bare cell laid out");
        assert_approx!(l.size.width, 100.0, "single column takes full width");
    }

    // A first row made only of spanning cells says nothing about individual columns, so the
    // column scan must look past it. Wikipedia's infobox opens with a `colspan=2` title; stopping
    // there learned no content widths at all and every column fell back to an equal share, which
    // gave the narrow label column half the box and left the values overflowing it.
    #[test]
    fn a_spanning_first_row_does_not_hide_the_column_widths() {
        use crate::mock::MockTree;

        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 0.0, 0.0);
        let group = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, group);

        let title_row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(group, title_row);
        let title = tree.alloc_cell(cell("title").colspan(2).height(10.0).padding(0.0));
        tree.add_child(title_row, title);

        let data_row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(group, data_row);
        let label = tree.alloc_cell(cell("label").content_width(60.0).height(10.0).padding(0.0));
        tree.add_child(data_row, label);
        let value = tree.alloc_cell(cell("value").content_width(240.0).height(10.0).padding(0.0));
        tree.add_child(data_row, value);

        compute_table_layout(&mut tree, root, 300.0, None).expect("layout");

        let label_w = tree.layout(label).expect("label laid out").size.width;
        let value_w = tree.layout(value).expect("value laid out").size.width;
        assert!(
            value_w > label_w * 2.0,
            "the second row's content widths must decide the split, not an equal share: {label_w} vs {value_w}"
        );
        assert_approx!(label_w + value_w, 300.0, "the columns still fill the table");
    }

    // An explicit `width` is a floor of its own, but it cannot pull a column below the widest word
    // in it - `used width = max(specified, min-content)`. Clamping only to the width the cell
    // already has misses that, since in the pipeline that is the width pinned by the last pass.
    #[test]
    fn an_explicit_width_still_respects_min_content() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("narrow")
                    .width(30.0)
                    .content_width(30.0)
                    .min_content_width(90.0)
                    .height(10.0)
                    .padding(0.0),
                cell("rest").content_width(200.0).height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 400.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let narrow = tree.layout(cells[0]).expect("narrow laid out").size.width;
        assert_approx!(narrow, 90.0, "the explicit 30px cannot cut off a 90px word");
    }

    // A column may not be shrunk below the width of its widest unbreakable word: below that the
    // shaper has to break *inside* a word, which browsers do not do, so the content spills out of
    // the cell instead. Wikipedia's dialect table gave the "Windows" column 73px for an 87px word.
    #[test]
    fn a_column_is_never_narrower_than_its_min_content() {
        // Two content columns wanting 300px between them in a 200px table. The plain proportional
        // split gives the narrow one 50px, which is less than the 80px word it holds.
        let (mut tree, root) = MockTable::new(200.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("wide")
                    .content_width(300.0)
                    .min_content_width(60.0)
                    .height(10.0)
                    .padding(0.0),
                cell("word")
                    .content_width(100.0)
                    .min_content_width(80.0)
                    .height(10.0)
                    .padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 200.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let wide = tree.layout(cells[0]).expect("wide laid out").size.width;
        let word = tree.layout(cells[1]).expect("word laid out").size.width;
        assert!(word >= 80.0, "the column keeps its longest word: {word}");
        assert!(wide >= 60.0, "and so does the other one: {wide}");
        assert_approx!(wide + word, 200.0, "the columns still fill the table");
    }

    // A narrow structural column is handed its min-content floor like any other, so the budget the
    // content columns share has to reserve that floor too. Reserving only the visibility floor
    // counted the difference twice and the columns together came out wider than the table.
    #[test]
    fn a_narrow_columns_floor_comes_out_of_the_budget() {
        let (mut tree, root) = MockTable::new(200.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                // Narrow by content, but holding a word far wider than the 14px floor.
                cell("rank")
                    .content_width(10.0)
                    .min_content_width(100.0)
                    .height(10.0)
                    .padding(0.0),
                cell("body").content_width(200.0).height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 200.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let rank = tree.layout(cells[0]).expect("rank laid out").size.width;
        let body = tree.layout(cells[1]).expect("body laid out").size.width;
        assert_approx!(rank, 100.0, "the narrow column keeps its longest word");
        assert_approx!(rank + body, 200.0, "and the columns still add up to the table");
    }

    // When the floors alone do not fit, every column takes its min-content and the table overflows
    // - the same thing a browser does, and better than breaking words to fit.
    #[test]
    fn columns_take_their_floor_when_it_does_not_fit() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("a")
                    .content_width(200.0)
                    .min_content_width(90.0)
                    .height(10.0)
                    .padding(0.0),
                cell("b")
                    .content_width(200.0)
                    .min_content_width(90.0)
                    .height(10.0)
                    .padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        for c in &cells {
            let w = tree.layout(*c).expect("cell laid out").size.width;
            assert_approx!(w, 90.0, "each column takes its min-content");
        }
    }

    // A table with room to spare still shares the surplus proportionally, exactly as before the
    // floor existed - the floor must not flatten a split that already fits.
    #[test]
    fn the_floor_does_not_disturb_a_table_with_room_to_spare() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("a")
                    .content_width(100.0)
                    .min_content_width(50.0)
                    .height(10.0)
                    .padding(0.0),
                cell("b")
                    .content_width(300.0)
                    .min_content_width(50.0)
                    .height(10.0)
                    .padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 400.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let a = tree.layout(cells[0]).expect("a laid out").size.width;
        let b = tree.layout(cells[1]).expect("b laid out").size.width;
        assert_approx!(a, 100.0, "column a takes what it asked for");
        assert_approx!(b, 300.0, "column b takes what it asked for");
    }

    // A column is only described by the rows it appears in, so every row has to be scanned.
    // Wikipedia's dialect table heads seven columns in its first row and introduces the last two
    // in a *second* header row, under a `colspan=2` title; reading only the first row left those
    // two measuring nothing and they collapsed to the 14px narrow floor with their content
    // hanging out to the right.
    #[test]
    fn columns_introduced_in_a_later_row_are_measured() {
        let (mut tree, root) = MockTable::new(300.0)
            .spacing(0.0, 0.0)
            .header_row(vec![
                cell("plain").rowspan(2).content_width(80.0).height(10.0).padding(0.0),
                cell("group").colspan(2).height(10.0).padding(0.0),
            ])
            .header_row(vec![
                cell("sub-a").content_width(110.0).height(10.0).padding(0.0),
                cell("sub-b").content_width(90.0).height(10.0).padding(0.0),
            ])
            .body_row(vec![
                cell("x").height(10.0).padding(0.0),
                cell("y").height(10.0).padding(0.0),
                cell("z").height(10.0).padding(0.0),
            ])
            .into_tree();

        let (table_width, _) = compute_table_layout(&mut tree, root, 300.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let sub_a = tree.layout(cells[2]).expect("sub-a laid out").size.width;
        let sub_b = tree.layout(cells[3]).expect("sub-b laid out").size.width;
        assert!(
            sub_a > 50.0 && sub_b > 50.0,
            "the second header row's columns must take their content widths, not the narrow floor: {sub_a} and {sub_b}"
        );
        assert!(
            sub_a > sub_b,
            "and they share space proportionally to that content: {sub_a} vs {sub_b}"
        );
        // An auto-width table shrinks to its max-content width (CSS 2.1 §17.5.2.2), so the
        // columns fill *that*, not the 300px on offer.
        assert_approx!(
            tree.layout(cells[0]).expect("plain laid out").size.width + sub_a + sub_b,
            table_width,
            "the columns still fill the table"
        );
    }

    // 16. Rowspan never escapes its section: a rowspan=3 in a 1-row header is
    //     clamped and does not reach into the body rows.
    #[test]
    fn rowspan_clamped_to_section() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .header_row(vec![cell("H").rowspan(3).height(10.0).padding(0.0)])
            .body_row(vec![cell("B").height(30.0).padding(0.0)])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let h_cell = tree.layout(cells[0]).expect("header cell");
        assert_approx!(h_cell.size.height, 10.0, "clamped to the header's single row");
    }

    // Spans never cross a section boundary: a tbody cell spanning past the
    // last body row (here via HTML's rowspan=0, "rest of the row group") is
    // clipped at the end of the body - the footer keeps its own row.
    #[test]
    fn body_span_never_reaches_footer() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .header_row(vec![
                cell("H1").height(10.0).padding(0.0),
                cell("H2").height(10.0).padding(0.0),
            ])
            .body_row(vec![
                cell("B1").rowspan(0).height(10.0).padding(0.0),
                cell("B2").height(10.0).padding(0.0),
            ])
            .body_row(vec![cell("B3").height(10.0).padding(0.0)])
            .footer_row(vec![
                cell("F1").height(10.0).padding(0.0),
                cell("F2").height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        // Alloc order: H1 H2 B1 B2 B3 F1 F2.
        let cells = tree.nodes_with_role(TableRole::Cell);
        let spanner = tree.layout(cells[2]).expect("B1");
        assert_approx!(spanner.size.height, 20.0, "spans both body rows, not the footer");
        // B3 sits in column 1 because the spanner still occupies column 0.
        let b3 = tree.layout(cells[4]).expect("B3");
        assert!(b3.position.x > 0.0, "B3 pushed out of the spanned column");

        let fg = tree.nodes_with_role(TableRole::FooterGroup);
        assert_approx!(
            tree.layout(fg[0]).expect("footer").position.y,
            30.0,
            "footer right below header(10) + body(20), unaffected by the span"
        );
    }

    // 17. Auto columns share space proportionally to their natural content width.
    #[test]
    fn proportional_content_width_distribution() {
        // Both columns are "content" columns (natural >= 50px threshold).
        let (mut tree, root) = MockTable::new(200.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("A").content_width(60.0).height(10.0).padding(0.0),
                cell("B").content_width(140.0).height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 200.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[0]).expect("A").size.width, 60.0, "200 * 60/200");
        assert_approx!(tree.layout(cells[1]).expect("B").size.width, 140.0, "200 * 140/200");
    }

    // 18. Auto table width shrinks to fit its content: columns get their
    //     max-content width and the table is only as wide as their sum.
    #[test]
    fn shrink_to_fit_auto_table() {
        let (mut tree, root) = MockTable::new(200.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("rank").content_width(20.0).height(10.0).padding(0.0),
                cell("story").content_width(100.0).height(10.0).padding(0.0),
            ])
            .into_tree();

        let (table_w, _) = compute_table_layout(&mut tree, root, 200.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[0]).expect("rank").size.width, 20.0, "max-content col");
        assert_approx!(
            tree.layout(cells[1]).expect("story").size.width,
            100.0,
            "max-content col"
        );
        assert_approx!(table_w, 120.0, "table shrinks to content");
    }

    // 19. Space beyond every column's max-content width goes to auto columns
    //     proportionally to their max-content width.
    #[test]
    fn extra_space_distributed_by_content() {
        let (mut tree, root) = MockTable::new(300.0)
            .width(210.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("dot").content_width(5.0).height(10.0).padding(0.0),
                cell("text").content_width(100.0).height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 300.0, None).expect("layout");

        // Extra = 210 - 105, split 5:100 over the two columns.
        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[0]).expect("dot").size.width, 10.0, "5 + 105 * 5/105");
        assert_approx!(
            tree.layout(cells[1]).expect("text").size.width,
            200.0,
            "100 + 105 * 100/105"
        );
    }

    // 20. An explicit CSS width cannot shrink a column below its content's
    //     min-content width (used width = max(specified, min-content)).
    #[test]
    fn explicit_width_clamped_to_content() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("img")
                    .width(18.0)
                    .min_content_width(20.0)
                    .content_width(20.0)
                    .height(10.0)
                    .padding(0.0),
                cell("rest").height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(
            tree.layout(cells[0]).expect("img").size.width,
            20.0,
            "width:18 clamped up to 20px content"
        );
        assert_approx!(
            tree.layout(cells[1]).expect("rest").size.width,
            80.0,
            "auto col gets remainder"
        );
    }

    // 21. Explicit CSS height is a minimum: taller content grows the row.
    #[test]
    fn explicit_height_is_minimum() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .body_row(vec![cell("tall").height(10.0).content_height(30.0).padding(0.0)])
            .into_tree();

        let (_, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert_approx!(h, 30.0, "content height 30 wins over explicit 10");
    }

    // 22. Content height comes from layout_cell and gets border + padding added.
    #[test]
    fn content_height_plus_border_padding() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .body_row(vec![cell("boxed").content_height(10.0).border(1.0).padding(2.0)])
            .into_tree();

        let (_, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert_approx!(h, 16.0, "10 content + 2*1 border + 2*2 padding");
    }

    // 23. Nested tables: lattice treats a nested table as opaque cell content -
    //     the host's `layout_cell` recurses (as the pipeline's post_process_tables
    //     does). This exercises the cooperation contract: the outer column width
    //     flows *down* as the inner table's available width, and the inner
    //     table's computed height flows back *up* into the outer row height.
    #[test]
    fn nested_table_via_layout_cell() {
        use crate::mock::MockTree;
        use crate::types::{CellLayout, CssLength, CssProp};
        use crate::TableTree;

        /// Delegates everything to `outer`, except that laying out `host_cell`
        /// runs a full table layout on `inner` - a table inside a table.
        struct NestedTree {
            outer: MockTree,
            inner: MockTree,
            inner_root: u32,
            host_cell: u32,
            inner_size: Option<(f64, f64)>,
        }

        impl TableTree for NestedTree {
            type NodeId = u32;

            fn children(&self, id: u32) -> Vec<u32> {
                self.outer.children(id)
            }
            fn table_role(&self, id: u32) -> crate::types::TableRole {
                self.outer.table_role(id)
            }
            fn css_length(&self, id: u32, prop: CssProp) -> CssLength {
                self.outer.css_length(id, prop)
            }
            fn attr_usize(&self, id: u32, attr: &str) -> Option<usize> {
                self.outer.attr_usize(id, attr)
            }
            fn set_layout(&mut self, id: u32, layout: CellLayout) {
                self.outer.set_layout(id, layout);
            }
            fn cell_intrinsic_widths(&mut self, id: u32) -> (f64, f64) {
                self.outer.cell_intrinsic_widths(id)
            }

            fn layout_cell(&mut self, id: u32, available_width: f64) -> f64 {
                if id == self.host_cell {
                    let (w, h) = compute_table_layout(&mut self.inner, self.inner_root, available_width, None)
                        .expect("inner layout");
                    self.inner_size = Some((w, h));
                    h
                } else {
                    self.outer.layout_cell(id, available_width)
                }
            }
        }

        // Outer: 200px wide, one row, two auto columns (100px each).
        let (outer, outer_root) = MockTable::new(200.0)
            .spacing(0.0, 0.0)
            .body_row(vec![cell("host").padding(0.0), cell("plain").height(10.0).padding(0.0)])
            .into_tree();
        let host_cell = outer.nodes_with_role(TableRole::Cell)[0];

        // Inner: two columns x two rows, heights 15 and 25.
        let (inner, inner_root) = MockTable::new(0.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("a").height(15.0).padding(0.0),
                cell("b").height(15.0).padding(0.0),
            ])
            .body_row(vec![
                cell("c").height(25.0).padding(0.0),
                cell("d").height(25.0).padding(0.0),
            ])
            .into_tree();

        let mut tree = NestedTree {
            outer,
            inner,
            inner_root,
            host_cell,
            inner_size: None,
        };

        let (_, outer_h) = compute_table_layout(&mut tree, outer_root, 200.0, None).expect("outer layout");

        // Width flowed down: the inner table was laid out at the host column's width.
        let (inner_w, inner_h) = tree.inner_size.expect("inner table was laid out");
        assert_approx!(inner_w, 100.0, "inner table width = outer column width");
        assert_approx!(inner_h, 40.0, "inner table height = 15 + 25");

        // Inner columns split the host cell's width, not the outer table's.
        let inner_cells = tree.inner.nodes_with_role(TableRole::Cell);
        let ia = tree.inner.layout(inner_cells[0]).expect("inner cell a");
        assert_approx!(ia.size.width, 50.0, "inner column = 100 / 2");

        // Height flowed up: the outer row grew to hold the inner table.
        assert_approx!(outer_h, 40.0, "outer row height = inner table height");
        let host_layout = tree.outer.layout(host_cell).expect("host cell");
        assert_approx!(host_layout.size.height, 40.0, "host cell height");
    }

    // A column's min-content width overrides even the table's explicit width:
    // the table overflows rather than clipping unbreakable content.
    #[test]
    fn min_content_overrides_table_width() {
        let (mut tree, root) = MockTable::new(200.0)
            .width(50.0)
            .spacing(0.0, 0.0)
            .body_row(vec![cell("longword")
                .min_content_width(80.0)
                .content_width(80.0)
                .height(10.0)
                .padding(0.0)])
            .into_tree();

        let (table_w, _) = compute_table_layout(&mut tree, root, 200.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(
            tree.layout(cells[0]).expect("cell").size.width,
            80.0,
            "min-content floor"
        );
        assert_approx!(table_w, 80.0, "table overflows its specified 50px");
    }

    // Explicit widths on cells in ANY row claim the column, not just row 1.
    #[test]
    fn explicit_width_on_later_row() {
        let (mut tree, root) = MockTable::new(300.0)
            .width(300.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("a").height(10.0).padding(0.0),
                cell("b").height(10.0).padding(0.0),
            ])
            .body_row(vec![
                cell("c").width(120.0).height(10.0).padding(0.0),
                cell("d").height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 300.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(
            tree.layout(cells[0]).expect("a").size.width,
            120.0,
            "row-2 width wins the column"
        );
        assert_approx!(
            tree.layout(cells[1]).expect("b").size.width,
            180.0,
            "auto col gets the rest"
        );
    }

    // A colspan cell's min-content requirement distributes over its columns,
    // weighted by their max-content widths.
    #[test]
    fn colspan_min_content_distributes() {
        let (mut tree, root) = MockTable::new(200.0)
            .width(200.0)
            .spacing(0.0, 0.0)
            .body_row(vec![cell("span")
                .colspan(2)
                .min_content_width(100.0)
                .content_width(100.0)
                .height(10.0)
                .padding(0.0)])
            .body_row(vec![
                cell("a").content_width(10.0).height(10.0).padding(0.0),
                cell("b").content_width(30.0).height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 200.0, None).expect("layout");

        // Deficit 100 splits 10:30 -> col mins 25/75; extra follows the same weights.
        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(
            tree.layout(cells[1]).expect("a").size.width,
            50.0,
            "col 0 = 25 + extra share"
        );
        assert_approx!(
            tree.layout(cells[2]).expect("b").size.width,
            150.0,
            "col 1 = 75 + extra share"
        );
    }

    // Fixed layout: widths come from the first row only; later rows are ignored.
    #[test]
    fn fixed_layout_widths_from_first_row() {
        let (mut tree, root) = MockTable::new(600.0)
            .width(600.0)
            .spacing(0.0, 0.0)
            .fixed()
            .body_row(vec![
                cell("a").width(150.0).padding(0.0),
                cell("b").padding(0.0),
                cell("c").padding(0.0),
            ])
            .body_row(vec![
                cell("d").padding(0.0),
                cell("e").width(900.0).padding(0.0), // row 2: must be ignored
                cell("f").padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 600.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[0]).unwrap().size.width, 150.0, "explicit col");
        assert_approx!(
            tree.layout(cells[1]).unwrap().size.width,
            225.0,
            "auto col = (600-150)/2"
        );
        assert_approx!(
            tree.layout(cells[2]).unwrap().size.width,
            225.0,
            "auto col = (600-150)/2"
        );
        assert_approx!(tree.layout(cells[4]).unwrap().size.width, 225.0, "row-2 width ignored");
    }

    // Fixed layout: a width narrower than the columns and their spacing grows to fit them
    // (CSS 2 §17.5.2.1, WPT separated-border-model-004c).
    #[test]
    fn fixed_layout_width_floors_at_columns_and_spacing() {
        let (mut tree, root) = MockTable::new(600.0)
            .width(70.0)
            .spacing(20.0, 0.0)
            .fixed()
            .body_row(vec![
                cell("a").width(20.0).padding(0.0),
                cell("b").width(20.0).padding(0.0),
            ])
            .into_tree();

        let (w, _) = compute_table_layout(&mut tree, root, 600.0, None).expect("layout");

        assert_approx!(w, 100.0, "20 + 20 + 20 + 20 + 20");
        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(
            tree.layout(cells[1]).unwrap().position.x,
            40.0,
            "after the gap, row-relative"
        );
    }

    // Fixed layout: a first-row cell's width property is its CONTENT width;
    // the column gets the border-box (width + padding + border), per the
    // www-style clarification of CSS 2 §17.5.2.1 (WPT fixed-table-layout-003*).
    #[test]
    fn fixed_layout_cell_width_includes_padding_and_border() {
        let (mut tree, root) = MockTable::new(400.0)
            .width(400.0)
            .spacing(0.0, 0.0)
            .fixed()
            .body_row(vec![
                cell("a").padding(0.0),
                cell("b").width(80.0).padding(60.0),
                cell("c").padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 400.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[1]).unwrap().size.width, 200.0, "80 + 2*60 padding");
        assert_approx!(tree.layout(cells[0]).unwrap().size.width, 100.0, "(400-200)/2");
        assert_approx!(tree.layout(cells[2]).unwrap().size.width, 100.0, "(400-200)/2");
    }

    // Auto layout: a cell's width is its content width; the column gets the border box
    // (CSS 2 §17.5.2.2). A percentage is the column's share of the table, which widens so the
    // other columns fit in the rest: (110 + 80) / 75%.
    #[test]
    fn auto_layout_cell_width_includes_padding_and_border() {
        let (mut tree, root) = MockTable::new(600.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("a").width(80.0).padding(10.0).border(5.0).content_width(10.0),
                cell("b")
                    .width(80.0)
                    .padding(10.0)
                    .border(5.0)
                    .border_box()
                    .content_width(10.0),
                cell("c").width_pct(25.0).padding(10.0).content_width(10.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 400.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let w = |i: usize| tree.layout(cells[i]).unwrap().size.width;
        assert_approx!(w(0), 110.0, "80 + 2*10 padding + 2*5 border");
        assert_approx!(w(1), 80.0, "border-box already counts the edges");
        assert_approx!(w(2), 190.0 / 0.75 * 0.25, "25% of the widened table");
    }

    // Fixed layout: `box-sizing: border-box` on a first-row cell counts its edges once.
    #[test]
    fn fixed_layout_border_box_cell_width() {
        let (mut tree, root) = MockTable::new(400.0)
            .width(400.0)
            .spacing(0.0, 0.0)
            .fixed()
            .body_row(vec![
                cell("a").padding(0.0),
                cell("b").width(200.0).padding(60.0).border_box(),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 400.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[1]).unwrap().size.width, 200.0, "edges inside the 200");
        assert_approx!(tree.layout(cells[0]).unwrap().size.width, 200.0, "the rest");
    }

    // Fixed layout: a border-box width below the cell's edges floors at the edges.
    #[test]
    fn fixed_layout_border_box_width_floors_at_edges() {
        let (mut tree, root) = MockTable::new(400.0)
            .width(400.0)
            .spacing(0.0, 0.0)
            .fixed()
            .body_row(vec![
                cell("a").padding(0.0),
                cell("b").width(80.0).padding(60.0).border(5.0).border_box(),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 400.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[1]).unwrap().size.width, 130.0, "edges, not 80");
        assert_approx!(tree.layout(cells[0]).unwrap().size.width, 270.0, "the rest");
    }

    // Fixed layout: percentage widths resolve against the table width MINUS
    // the border-spacing gutters (WPT fixed-table-layout-017..020).
    #[test]
    fn fixed_layout_percentage_resolves_minus_spacing() {
        let (mut tree, root) = MockTable::new(220.0)
            .width(220.0)
            .spacing(10.0, 0.0)
            .fixed()
            .body_row(vec![cell("a").width_pct(40.0).padding(0.0), cell("b").padding(0.0)])
            .into_tree();

        compute_table_layout(&mut tree, root, 220.0, None).expect("layout");

        // available = 220 - 3 gutters * 10 = 190
        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[0]).unwrap().size.width, 76.0, "40% of 190");
        assert_approx!(tree.layout(cells[1]).unwrap().size.width, 114.0, "the rest");
    }

    // Fixed layout: <col> widths claim columns before the first row's cells,
    // and content widths play no part.
    #[test]
    fn fixed_layout_col_widths_and_equal_split() {
        let (mut tree, root) = MockTable::new(600.0)
            .width(600.0)
            .spacing(0.0, 0.0)
            .fixed()
            .col(Some(100.0))
            .col(None)
            .col(None)
            .body_row(vec![
                cell("a").padding(0.0),
                cell("b").content_width(500.0).padding(0.0), // content must be ignored
                cell("c").padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 600.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[0]).unwrap().size.width, 100.0, "col-element width");
        assert_approx!(
            tree.layout(cells[1]).unwrap().size.width,
            250.0,
            "auto col = (600-100)/2"
        );
        assert_approx!(
            tree.layout(cells[2]).unwrap().size.width,
            250.0,
            "auto col = (600-100)/2"
        );
    }

    // `table-layout: fixed` with `width: auto` uses the auto algorithm: the table
    // shrinks to its content instead of filling the containing block (CSS 2 §17.5.2).
    #[test]
    fn fixed_layout_with_auto_width_uses_auto_algorithm() {
        let (mut tree, root) = MockTable::new(600.0)
            .spacing(0.0, 0.0)
            .fixed()
            .body_row(vec![
                cell("a").content_width(50.0).padding(0.0),
                cell("b").content_width(70.0).padding(0.0),
            ])
            .body_row(vec![
                cell("c").padding(0.0),
                cell("d").content_width(90.0).padding(0.0), // row 2 counts in auto layout
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 600.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[0]).unwrap().size.width, 50.0, "content width");
        assert_approx!(
            tree.layout(cells[1]).unwrap().size.width,
            90.0,
            "widest cell in the column"
        );
    }

    // A `<col>` directly in the table gets an anonymous column group and still sets its
    // column's width (CSS 2.1 §17.2.1).
    #[test]
    fn bare_col_widths_count() {
        let (mut tree, root) = MockTable::new(600.0)
            .width(600.0)
            .spacing(0.0, 0.0)
            .fixed()
            .col(Some(100.0))
            .col(None)
            .col(Some(200.0))
            .bare_cols()
            .body_row(vec![
                cell("a").padding(0.0),
                cell("b").padding(0.0),
                cell("c").padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 600.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let w = |i: usize| tree.layout(cells[i]).unwrap().size.width;
        assert_approx!(w(0), 100.0, "first bare col");
        assert_approx!(w(1), 300.0, "auto col takes the rest");
        assert_approx!(w(2), 200.0, "third bare col");
    }

    // Fixed layout: a colspan cell's width divides evenly over its columns.
    #[test]
    fn fixed_layout_colspan_divides_width() {
        let (mut tree, root) = MockTable::new(400.0)
            .width(400.0)
            .spacing(0.0, 0.0)
            .fixed()
            .body_row(vec![
                cell("ab").width(200.0).colspan(2).padding(0.0),
                cell("c").padding(0.0),
            ])
            .body_row(vec![
                cell("d").padding(0.0),
                cell("e").padding(0.0),
                cell("f").padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 400.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(
            tree.layout(cells[0]).unwrap().size.width,
            200.0,
            "colspan cell keeps its width"
        );
        assert_approx!(
            tree.layout(cells[1]).unwrap().size.width,
            200.0,
            "third col gets remainder"
        );
        assert_approx!(tree.layout(cells[2]).unwrap().size.width, 100.0, "spanned col = 200/2");
        assert_approx!(tree.layout(cells[3]).unwrap().size.width, 100.0, "spanned col = 200/2");
    }

    // Rowspan: a tall spanning cell distributes its height deficit equally
    // over the rows it spans.
    #[test]
    fn rowspan_distributes_height_to_rows() {
        // Rows 0/1 have 10px cells; the spanner needs 50px over both rows.
        // Deficit = 50 - 20 = 30 -> each row grows by 15 -> rows 25/25.
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("Span").rowspan(2).content_height(50.0).padding(0.0),
                cell("R0C1").height(10.0).padding(0.0),
            ])
            .body_row(vec![cell("R1C1").height(10.0).padding(0.0)])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[0]).unwrap().size.height, 50.0, "spanner height");
        assert_approx!(
            tree.layout(cells[1]).unwrap().size.height,
            25.0,
            "row 0 grew by half the deficit"
        );
        assert_approx!(
            tree.layout(cells[2]).unwrap().size.height,
            25.0,
            "row 1 grew by half the deficit"
        );
    }

    // Rowspan distribution counts the border-spacing gutter the spanner covers.
    #[test]
    fn rowspan_distribution_counts_spacing() {
        // Rows are 10px each with a 10px gutter between: the spanner already
        // has 30px available, so a 30px spanner adds nothing.
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 10.0)
            .body_row(vec![
                cell("Span").rowspan(2).content_height(30.0).padding(0.0),
                cell("R0C1").height(10.0).padding(0.0),
            ])
            .body_row(vec![cell("R1C1").height(10.0).padding(0.0)])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[1]).unwrap().size.height, 10.0, "row 0 unchanged");
        assert_approx!(tree.layout(cells[2]).unwrap().size.height, 10.0, "row 1 unchanged");
        assert_approx!(
            tree.layout(cells[0]).unwrap().size.height,
            30.0,
            "spanner = 10 + 10 + 10 gutter"
        );
    }

    // vertical-align: middle and bottom shift the cell's children within the
    // free space; top leaves them at the content-box top.
    #[test]
    fn vertical_align_offsets() {
        use crate::types::VerticalAlign;

        // The 40px cell drives the row; the 10px-content cells align within it.
        let (mut tree, root) = MockTable::new(300.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("tall").content_height(40.0).padding(0.0),
                cell("top").content_height(10.0).padding(0.0),
                cell("mid")
                    .content_height(10.0)
                    .valign(VerticalAlign::Middle)
                    .padding(0.0),
                cell("bot")
                    .content_height(10.0)
                    .valign(VerticalAlign::Bottom)
                    .padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 300.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[1]).unwrap().content_offset_y, 0.0, "top offset");
        assert_approx!(
            tree.layout(cells[2]).unwrap().content_offset_y,
            15.0,
            "middle = (40-10)/2"
        );
        assert_approx!(tree.layout(cells[3]).unwrap().content_offset_y, 30.0, "bottom = 40-10");
        assert_approx!(
            tree.layout(cells[0]).unwrap().content_offset_y,
            0.0,
            "row driver has no free space"
        );
    }

    // vertical-align accounts for the cell's own padding: free space is
    // measured inside the content box.
    #[test]
    fn vertical_align_respects_padding() {
        use crate::types::VerticalAlign;

        // Row is driven to 40px content + 2*5px padding = 50px border-box.
        // The bottom cell: inner = 50 - 10 = 40, content 10 -> offset 30.
        let (mut tree, root) = MockTable::new(300.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("tall").content_height(40.0).padding(5.0),
                cell("bot")
                    .content_height(10.0)
                    .valign(VerticalAlign::Bottom)
                    .padding(5.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 300.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(
            tree.layout(cells[1]).unwrap().content_offset_y,
            30.0,
            "bottom offset inside padding"
        );
    }

    // Caption on top: full table width, grid shifted down below it.
    #[test]
    fn caption_on_top() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .caption(20.0, false)
            .body_row(vec![
                cell("a").height(10.0).padding(0.0),
                cell("b").height(10.0).padding(0.0),
            ])
            .into_tree();

        let (_, total_h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let caption = tree.nodes_with_role(TableRole::Caption)[0];
        let cap_layout = tree.layout(caption).expect("caption");
        assert_approx!(cap_layout.position.y, 0.0, "caption at the top");
        assert_approx!(cap_layout.size.width, 100.0, "caption spans the table");
        assert_approx!(cap_layout.size.height, 20.0, "caption height from content");

        let group = tree.nodes_with_role(TableRole::RowGroup)[0];
        assert_approx!(
            tree.layout(group).expect("group").position.y,
            20.0,
            "grid below caption"
        );
        assert_approx!(total_h, 30.0, "caption + one 10px row");
    }

    // Caption on the bottom: grid at the top, caption below it.
    #[test]
    fn caption_on_bottom() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .caption(20.0, true)
            .body_row(vec![
                cell("a").height(10.0).padding(0.0),
                cell("b").height(10.0).padding(0.0),
            ])
            .into_tree();

        let (_, total_h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let group = tree.nodes_with_role(TableRole::RowGroup)[0];
        assert_approx!(tree.layout(group).expect("group").position.y, 0.0, "grid at the top");

        let caption = tree.nodes_with_role(TableRole::Caption)[0];
        assert_approx!(
            tree.layout(caption).expect("caption").position.y,
            10.0,
            "caption below grid"
        );
        assert_approx!(total_h, 30.0, "row + caption");
    }

    // A caption keeps its margins inside the table wrapper: they push the grid away and inset
    // the caption's box (CSS 2 §17.4, WPT caption-position-001).
    #[test]
    fn caption_margins_take_room_in_the_wrapper() {
        let build = |bottom| {
            MockTable::new(100.0)
                .width(100.0)
                .spacing(0.0, 0.0)
                .caption(20.0, bottom)
                .caption_margin(5.0)
                .body_row(vec![cell("a").height(10.0).padding(0.0)])
                .into_tree()
        };

        let (mut tree, root) = build(false);
        let (_, total_h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        let cap = tree
            .layout(tree.nodes_with_role(TableRole::Caption)[0])
            .expect("caption");
        assert_approx!(cap.position.x, 5.0, "inset by the left margin");
        assert_approx!(cap.position.y, 5.0, "below the top margin");
        assert_approx!(cap.size.width, 90.0, "table width less both margins");
        assert_approx!(cap.size.height, 20.0, "border box only");
        let group = tree
            .layout(tree.nodes_with_role(TableRole::RowGroup)[0])
            .expect("group");
        assert_approx!(group.position.y, 30.0, "grid below the bottom margin");
        assert_approx!(total_h, 40.0, "5 + 20 + 5 + 10");

        let (mut tree, root) = build(true);
        let (_, total_h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        let cap = tree
            .layout(tree.nodes_with_role(TableRole::Caption)[0])
            .expect("caption");
        assert_approx!(cap.position.y, 15.0, "row, then the top margin");
        assert_approx!(total_h, 40.0, "10 + 5 + 20 + 5");
    }

    // border-collapse: gutters vanish - cells sit flush and conflict
    // resolution (tested separately) decides which cell paints each boundary.
    #[test]
    fn border_collapse_removes_gutters() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(5.0, 5.0) // must be ignored under collapse
            .collapse()
            .body_row(vec![
                cell("a").border(1.0).height(10.0).padding(0.0),
                cell("b").border(1.0).height(10.0).padding(0.0),
            ])
            .body_row(vec![
                cell("c").border(1.0).height(10.0).padding(0.0),
                cell("d").border(1.0).height(10.0).padding(0.0),
            ])
            .into_tree();

        let (_, total_h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        // The table box spans outer border edge to outer border edge (like browsers):
        // the perimeter half-borders (0.5 for a 1px border) are inside the box, so the
        // grid starts at 0.5 and the box is 23px tall (0.5 + 11 + 11 + 0.5).
        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(
            tree.position_in_table(cells[0]).x,
            0.5,
            "col 0 starts after the left perimeter half (no gutter)"
        );
        assert_approx!(tree.position_in_table(cells[1]).x, 50.5, "col 1 flush against col 0");

        // Collapsed borders are centered on the grid lines: each cell's layout
        // reserves half the resolved 1px boundary, so both rows are 0.5+10+0.5 = 11px.
        // Row positions are group-relative; the group itself sits below the top
        // perimeter half.
        let rows = tree.nodes_with_role(TableRole::Row);
        assert_approx!(
            tree.layout(rows[1]).expect("row 1").position.y,
            11.0,
            "row 1 flush below row 0"
        );
        let groups = tree.nodes_with_role(TableRole::RowGroup);
        assert_approx!(
            tree.layout(groups[0]).expect("group").position.y,
            0.5,
            "group starts after the top perimeter half"
        );
        assert_approx!(total_h, 23.0, "grid plus a perimeter half-border on each side");
    }

    /// Owner of segment `seg` on edge `side` of collapsed cell `id`.
    fn owner(tree: &MockTree, id: u32, side: Side, seg: usize) -> Option<(u32, Side)> {
        let paint = tree.collapsed_paint(id).expect("collapsed paint");
        paint.edges[side as usize][seg].owner.map(|o| (o.node, o.side))
    }

    fn segments(tree: &MockTree, id: u32, side: Side) -> usize {
        tree.collapsed_paint(id).expect("collapsed paint").edges[side as usize].len()
    }

    // Collapse conflict resolution, uniform borders: ties go to the left/top
    // cell, and both cells of a boundary paint their half in its style.
    #[test]
    fn border_collapse_ties_go_left_top() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .collapse()
            .body_row(vec![
                cell("a").border(1.0).height(10.0).padding(0.0),
                cell("b").border(1.0).height(10.0).padding(0.0),
            ])
            .body_row(vec![
                cell("c").border(1.0).height(10.0).padding(0.0),
                cell("d").border(1.0).height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let c = tree.nodes_with_role(TableRole::Cell);
        let (a, b, cc, d) = (c[0], c[1], c[2], c[3]);
        assert_eq!(owner(&tree, a, Side::Right, 0), Some((a, Side::Right)));
        assert_eq!(
            owner(&tree, b, Side::Left, 0),
            Some((a, Side::Right)),
            "b paints a's border"
        );
        assert_eq!(
            owner(&tree, cc, Side::Top, 0),
            Some((a, Side::Bottom)),
            "c paints a's border"
        );
        assert_eq!(owner(&tree, d, Side::Top, 0), Some((b, Side::Bottom)));
        assert_eq!(owner(&tree, d, Side::Left, 0), Some((cc, Side::Right)));
        // The centre joint goes to the segment above it, a's right border.
        let joint =
            |id: u32, corner: usize| tree.collapsed_paint(id).unwrap().corners[corner].map(|o| (o.node, o.side));
        assert_eq!(joint(a, 2), Some((a, Side::Right)));
        assert_eq!(joint(d, 0), Some((a, Side::Right)));
    }

    // Collapse conflict resolution: the wider border wins even against the
    // left/top preference.
    #[test]
    fn border_collapse_wider_border_wins() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .collapse()
            .body_row(vec![
                cell("thin").border(1.0).height(10.0).padding(0.0),
                cell("thick").border(3.0).height(10.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let c = tree.nodes_with_role(TableRole::Cell);
        assert_eq!(owner(&tree, c[0], Side::Right, 0), Some((c[1], Side::Left)));
        assert_eq!(owner(&tree, c[1], Side::Left, 0), Some((c[1], Side::Left)));
        assert_approx!(tree.layout(c[0]).unwrap().border.right, 1.5, "half the 3px boundary");
    }

    // CSS 2 §17.6.2.1: between equally wide borders the style decides (double > solid >
    // dashed > ...), before the left/top preference.
    #[test]
    fn border_collapse_style_beats_position() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .collapse()
            .body_row(vec![
                cell("a")
                    .border_side(Side::Right, 5.0, BorderStyle::Dashed)
                    .padding(0.0),
                cell("b").border_side(Side::Left, 5.0, BorderStyle::Solid).padding(0.0),
                cell("c").border_side(Side::Left, 5.0, BorderStyle::Ridge).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let c = tree.nodes_with_role(TableRole::Cell);
        assert_eq!(
            owner(&tree, c[0], Side::Right, 0),
            Some((c[1], Side::Left)),
            "solid beats dashed"
        );
        assert_eq!(
            owner(&tree, c[2], Side::Left, 0),
            Some((c[2], Side::Left)),
            "ridge beats none"
        );
    }

    // `hidden` wins every conflict and suppresses the border: nothing is painted and no
    // width is reserved, however wide the other side is.
    #[test]
    fn border_collapse_hidden_wins() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .collapse()
            .body_row(vec![
                cell("a")
                    .border_side(Side::Right, 9.0, BorderStyle::Hidden)
                    .padding(0.0),
                cell("b").border(5.0).padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let c = tree.nodes_with_role(TableRole::Cell);
        assert_eq!(owner(&tree, c[0], Side::Right, 0), None);
        assert_eq!(owner(&tree, c[1], Side::Left, 0), None);
        assert_approx!(tree.layout(c[1]).unwrap().border.left, 0.0, "hidden reserves nothing");
        assert_approx!(
            tree.layout(c[1]).unwrap().border.right,
            2.5,
            "the perimeter keeps b's border"
        );
    }

    // Rows, row groups and the table take part: a wider row border wins a line, an equal one
    // loses to the cell (cell > row > row group > column > column group > table).
    #[test]
    fn border_collapse_rows_groups_and_table_take_part() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .collapse()
            .body_row(vec![
                cell("a").border(1.0).padding(0.0),
                cell("b").border(1.0).padding(0.0),
            ])
            .body_row(vec![
                cell("c").border(1.0).padding(0.0),
                cell("d").border(1.0).padding(0.0),
            ])
            .into_tree();
        let rows = tree.nodes_with_role(TableRole::Row);
        let group = tree.nodes_with_role(TableRole::RowGroup)[0];
        tree.set_border(rows[0], Side::Bottom, 4.0, BorderStyle::Solid);
        tree.set_border(rows[1], Side::Left, 1.0, BorderStyle::Solid);
        tree.set_border(group, Side::Bottom, 3.0, BorderStyle::Solid);
        tree.set_border(root, Side::Right, 6.0, BorderStyle::Solid);

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let c = tree.nodes_with_role(TableRole::Cell);
        assert_eq!(
            owner(&tree, c[1], Side::Bottom, 0),
            Some((rows[0], Side::Bottom)),
            "row wins"
        );
        assert_eq!(owner(&tree, c[2], Side::Top, 0), Some((rows[0], Side::Bottom)));
        assert_eq!(
            owner(&tree, c[2], Side::Left, 0),
            Some((c[2], Side::Left)),
            "cell beats row"
        );
        assert_eq!(
            owner(&tree, c[3], Side::Bottom, 0),
            Some((group, Side::Bottom)),
            "group wins"
        );
        assert_eq!(
            owner(&tree, c[1], Side::Right, 0),
            Some((root, Side::Right)),
            "table wins"
        );
        assert_approx!(tree.layout(c[0]).unwrap().border.bottom, 2.0, "half the row's 4px");
    }

    // A column's border runs along its whole vertical line; a column group's only at the
    // group's edges.
    #[test]
    fn border_collapse_columns_take_part() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .collapse()
            .col(None)
            .col(None)
            .body_row(vec![
                cell("a").border(1.0).padding(0.0),
                cell("b").border(1.0).padding(0.0),
            ])
            .body_row(vec![
                cell("c").border(1.0).padding(0.0),
                cell("d").border(1.0).padding(0.0),
            ])
            .into_tree();
        let cols = tree.nodes_with_role(TableRole::Column);
        let group = tree.nodes_with_role(TableRole::ColumnGroup)[0];
        tree.set_border(cols[1], Side::Left, 2.0, BorderStyle::Solid);
        tree.set_border(group, Side::Top, 3.0, BorderStyle::Solid);
        tree.set_border(group, Side::Right, 3.0, BorderStyle::Solid);

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let c = tree.nodes_with_role(TableRole::Cell);
        assert_eq!(owner(&tree, c[0], Side::Right, 0), Some((cols[1], Side::Left)));
        assert_eq!(owner(&tree, c[2], Side::Right, 0), Some((cols[1], Side::Left)));
        assert_eq!(owner(&tree, c[0], Side::Top, 0), Some((group, Side::Top)));
        assert_eq!(owner(&tree, c[3], Side::Right, 0), Some((group, Side::Right)));
    }

    // A collapsed table's border is the outer half of each collapsed border on its perimeter,
    // whichever box's border won it (css-tables-3 §3.6.2).
    #[test]
    fn border_collapse_reports_the_tables_outer_halves() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .collapse()
            .body_row(vec![
                cell("a").border(10.0).padding(0.0),
                cell("b").border(4.0).padding(0.0),
            ])
            .into_tree();
        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let halves = tree.collapsed_table_borders[&root];
        assert_approx!(halves.left, 5.0, "a's left border");
        assert_approx!(halves.right, 2.0, "b's right border");
        assert_approx!(halves.top, 5.0, "a's top border is the widest");
        assert_approx!(halves.bottom, 5.0, "a's bottom border is the widest");
    }

    #[test]
    fn separated_tables_report_no_collapsed_borders() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .body_row(vec![cell("a").border(10.0)])
            .into_tree();
        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert!(tree.collapsed_table_borders.is_empty());
    }

    // A slot no cell covers is painted by its row: the row's border runs on over it, and the
    // cells next to it paint only their own half (WPT border-collapse-empty-row).
    #[test]
    fn border_collapse_rows_paint_their_empty_slots() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .collapse()
            .body_row(vec![
                cell("a").border(10.0).padding(0.0),
                cell("b").border(10.0).padding(0.0),
            ])
            .body_row(vec![cell("c").border(10.0).padding(0.0)])
            .into_tree();
        let rows = tree.nodes_with_role(TableRole::Row);
        tree.set_border(rows[1], Side::Bottom, 20.0, BorderStyle::Solid);

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let c = tree.nodes_with_role(TableRole::Cell);
        let slots = tree.empty_slots(rows[1]);
        assert_eq!(slots.len(), 1, "row 1 has one empty slot");
        let slot = &slots[0];
        assert_approx!(slot.x, tree.layout(c[1]).unwrap().position.x, "under b");
        let bottom = slot.paint.edges[Side::Bottom as usize][0];
        assert_eq!(bottom.owner.map(|o| (o.node, o.side)), Some((rows[1], Side::Bottom)));
        assert_approx!(bottom.outset, 10.0, "the perimeter half sticks out");
        let top = slot.paint.edges[Side::Top as usize][0];
        assert_eq!(top.owner.map(|o| (o.node, o.side)), Some((c[1], Side::Bottom)));
        assert_approx!(top.outset, 0.0, "b paints the other half");
        let b_bottom = tree.collapsed_paint(c[1]).unwrap().edges[Side::Bottom as usize][0];
        assert_approx!(b_bottom.outset, 0.0, "the slot below is painted by its row");
        assert_eq!(
            slot.paint.corner_outsets[1],
            [5.0, 0.0],
            "the top-right joint reaches past the perimeter as far as b's right border"
        );
        assert!(tree.empty_slots(rows[0]).is_empty());
    }

    // An empty slot on the perimeter widens the table like a cell would: css-tables-3 fills it
    // with an anonymous cell, and its outer half is painted outside the grid.
    #[test]
    fn border_collapse_empty_slots_count_toward_the_perimeter() {
        let (mut tree, root) = MockTable::new(200.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .collapse()
            .body_row(vec![
                cell("a").border(2.0).padding(0.0),
                cell("b").border(2.0).padding(0.0),
            ])
            .body_row(vec![cell("c").border(2.0).padding(0.0)])
            .into_tree();
        let rows = tree.nodes_with_role(TableRole::Row);
        tree.set_border(rows[1], Side::Right, 20.0, BorderStyle::Solid);

        let (width, _) = compute_table_layout(&mut tree, root, 200.0, None).expect("layout");
        assert_approx!(width, 111.0, "1px half on the left, the slot's 10px half on the right");
    }

    // A spanning cell's edge is resolved per grid segment: each row it spans has its own
    // winner, and a line inside it has no border at all (WPT
    // rowspan-cell-border-after-color, border-collapse-spanning-cells-*).
    #[test]
    fn border_collapse_resolves_spanning_edges_per_segment() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .collapse()
            .body_row(vec![
                cell("span").rowspan(3).border(1.0).padding(0.0),
                cell("b").border(1.0).height(10.0).padding(0.0),
            ])
            .body_row(vec![cell("c")
                .border(1.0)
                .border_side(Side::Left, 3.0, BorderStyle::Solid)
                .height(10.0)
                .padding(0.0)])
            .body_row(vec![cell("d").border(1.0).height(10.0).padding(0.0)])
            .into_tree();
        let rows = tree.nodes_with_role(TableRole::Row);
        tree.set_border(rows[0], Side::Bottom, 5.0, BorderStyle::Solid);
        tree.set_border(rows[2], Side::Bottom, 5.0, BorderStyle::Solid);

        compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let c = tree.nodes_with_role(TableRole::Cell);
        let span = c[0];
        assert_eq!(segments(&tree, span, Side::Right), 3);
        assert_eq!(owner(&tree, span, Side::Right, 0), Some((span, Side::Right)));
        assert_eq!(owner(&tree, span, Side::Right, 1), Some((c[2], Side::Left)));
        assert_eq!(owner(&tree, span, Side::Right, 2), Some((span, Side::Right)));
        let paint = tree.collapsed_paint(span).unwrap();
        let mid = paint.edges[Side::Right as usize][1];
        assert_approx!(mid.start, 13.0, "second row starts below the first (0.5 + 10 + 2.5)");
        assert_approx!(mid.width, 1.5, "half of c's 3px border");
        assert_eq!(
            owner(&tree, span, Side::Bottom, 0),
            Some((rows[2], Side::Bottom)),
            "the bottom edge takes the last spanned row's border"
        );
        assert_eq!(
            owner(&tree, c[1], Side::Bottom, 0),
            Some((rows[0], Side::Bottom)),
            "row 0's border stays outside the span"
        );
        assert_approx!(tree.layout(span).unwrap().border.right, 1.5, "widest segment");
    }

    // CSS 2.1 §17.2.1: bare cells sitting BETWEEN two row groups form an anonymous row that
    // must keep its source position - after group 1's rows, before group 2's
    // (WPT table-anonymous-objects-063).
    #[test]
    fn bare_cells_between_row_groups_keep_source_order() {
        use crate::mock::MockTree;

        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 0.0, 0.0);

        let g1 = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, g1);
        let r1 = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(g1, r1);
        for label in ["a1", "a2", "a3"] {
            let c = tree.alloc_cell(cell(label).height(20.0).padding(0.0));
            tree.add_child(r1, c);
        }

        for label in ["b1", "b2", "b3"] {
            let c = tree.alloc_cell(cell(label).height(20.0).padding(0.0));
            tree.add_child(root, c);
        }

        let g2 = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, g2);
        let r2 = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(g2, r2);
        for label in ["c1", "c2", "c3"] {
            let c = tree.alloc_cell(cell(label).height(20.0).padding(0.0));
            tree.add_child(r2, c);
        }

        compute_table_layout(&mut tree, root, 300.0, None).expect("layout");

        let y_of = |label: &str| {
            let cells = tree.nodes_with_role(TableRole::Cell);
            let id = cells
                .iter()
                .copied()
                .find(|&id| tree.label(id) == Some(label))
                .expect("cell exists");
            tree.layout(id).expect("cell laid out").position.y
        };
        // Positions are relative to the DOM parent: cells in real rows stay row-relative,
        // while the bare cells (whose DOM parent is the table) carry the anonymous row's
        // table-relative offset themselves.
        assert_approx!(y_of("a1"), 0.0, "cell in group-1's real row is row-relative");
        assert_approx!(y_of("b1"), 20.0, "bare cell carries the anonymous row's offset");
        assert_approx!(y_of("c1"), 0.0, "cell in group-2's real row is row-relative");
        assert_approx!(
            tree.layout(g2).expect("group 2 laid out").position.y,
            40.0,
            "group 2 sits below the anonymous row"
        );
    }

    // CSS 2 §17.5.2: the used table width is floored at CAPMIN (the caption's minimum
    // width) - an empty auto table with a 100px caption is 100px wide, not 0 and not
    // fill-available (WPT anonymous-table-box-width-001).
    #[test]
    fn caption_min_width_floors_table_width() {
        use crate::mock::MockTree;

        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 0.0, 0.0);
        let cap = tree.alloc(
            TableRole::Caption,
            Some("cap".into()),
            1,
            1,
            Some(100.0),
            None,
            0.0,
            0.0,
        );
        tree.add_child(root, cap);
        let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, row);
        let cell = tree.alloc_cell(cell("empty").padding(0.0));
        tree.add_child(row, cell);

        let (w, _) = compute_table_layout(&mut tree, root, 784.0, None).expect("layout");
        // Mock trees keep the fill-available fallback ONLY without a caption; CAPMIN
        // must still floor the result. With the mock's no-intrinsics fallback the
        // table fills 784 (>100), so assert the floor via a narrow container instead.
        let (w_narrow, _) = compute_table_layout(&mut tree, root, 40.0, None).expect("layout");
        assert!(w >= 100.0, "caption keeps table at least 100px, got {w}");
        assert_approx!(w_narrow, 100.0, "CAPMIN wins over a narrower containing block");
    }

    // A caption with no rows at all still gets laid out, floors the width (CAPMIN)
    // and contributes its height.
    #[test]
    fn caption_only_table_lays_out_caption() {
        use crate::mock::MockTree;

        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 0.0, 0.0);
        let cap = tree.alloc(
            TableRole::Caption,
            Some("cap".into()),
            1,
            1,
            Some(100.0),
            Some(20.0),
            0.0,
            0.0,
        );
        tree.add_child(root, cap);

        let (w, h) = compute_table_layout(&mut tree, root, 40.0, None).expect("layout");
        assert_approx!(w, 100.0, "CAPMIN floors a caption-only table");
        assert_approx!(h, 20.0, "caption height is the table height");
        let cap_layout = tree.layout(cap).expect("caption gets a layout");
        assert_approx!(cap_layout.size.width, 100.0, "caption spans the table");
        assert_approx!(cap_layout.size.height, 20.0, "caption height from its specified height");
    }

    // Vertical border-spacing goes around rows: a table without any, here a caption and an empty
    // row group, gets none (WPT css-tables caption-relative-positioning).
    #[test]
    fn no_vertical_spacing_without_rows() {
        use crate::mock::MockTree;

        let mut tree = MockTree::new(2.0, 2.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 0.0, 0.0);
        let cap = tree.alloc(TableRole::Caption, None, 1, 1, Some(100.0), Some(50.0), 0.0, 0.0);
        tree.add_child(root, cap);
        let group = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, group);

        let (_, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert_approx!(h, 50.0, "the caption alone");
    }

    // A specified height grows the rows by what the gutters around them leave; an empty group
    // takes no gutter there either.
    #[test]
    fn specified_height_ignores_empty_group_gutters() {
        use crate::mock::MockTree;

        let mut tree = MockTree::new(0.0, 20.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, Some(60.0), 0.0, 0.0);
        let body = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, body);
        let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(body, row);
        let c = tree.alloc_cell(cell("a").height(10.0).padding(0.0));
        tree.add_child(row, c);
        let empty = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, empty);

        let (_, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert_approx!(h, 60.0, "the specified height");
        assert_approx!(tree.layout(row).expect("row").size.height, 20.0, "60 - 2 gutters");
    }

    // CSS 2 §17.5.3: baseline-aligned cells share the deepest first-line baseline;
    // shallower cells shift down and the row grows to fit the shifted content.
    #[test]
    fn baseline_cells_align_on_row_baseline() {
        use crate::types::VerticalAlign;
        let (mut tree, root) = MockTable::new(300.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("deep")
                    .height(30.0)
                    .padding(0.0)
                    .valign(VerticalAlign::Baseline)
                    .baseline(25.0),
                cell("shallow")
                    .height(30.0)
                    .padding(0.0)
                    .valign(VerticalAlign::Baseline)
                    .baseline(10.0),
                cell("top").height(30.0).padding(0.0),
            ])
            .into_tree();

        let (_, total_h) = compute_table_layout(&mut tree, root, 300.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        let off = |i: usize| tree.layout(cells[i]).unwrap().content_offset_y;
        assert_approx!(off(0), 0.0, "deepest baseline cell stays put");
        assert_approx!(off(1), 15.0, "shallow cell shifts down by the baseline difference");
        assert_approx!(off(2), 0.0, "top-aligned cell unaffected");
        // Row grows to hold the shifted cell: 30 + 15.
        assert_approx!(total_h, 45.0, "row height includes the baseline shift");
    }

    // Auto layout: <col> widths seed columns; the rest distribute as usual.
    #[test]
    fn col_widths_in_auto_layout() {
        let (mut tree, root) = MockTable::new(300.0)
            .spacing(0.0, 0.0)
            .col(Some(80.0))
            .col(None)
            .col(None)
            .body_row(vec![
                cell("a").padding(0.0),
                cell("b").padding(0.0),
                cell("c").padding(0.0),
            ])
            .into_tree();

        compute_table_layout(&mut tree, root, 300.0, None).expect("layout");

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_approx!(tree.layout(cells[0]).unwrap().size.width, 80.0, "col-element width");
        assert_approx!(
            tree.layout(cells[1]).unwrap().size.width,
            110.0,
            "auto col = (300-80)/2"
        );
        assert_approx!(
            tree.layout(cells[2]).unwrap().size.width,
            110.0,
            "auto col = (300-80)/2"
        );
    }

    /// A one-body table built by hand, so rows can carry a height of their own: each entry is
    /// the row's explicit `height` and its cells.
    fn table_with_rows(rows: Vec<(Option<f64>, Vec<crate::mock::MockCell>)>) -> (MockTree, u32) {
        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 0.0, 0.0);
        let body = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, body);
        for (height, cells) in rows {
            let row = tree.alloc(TableRole::Row, None, 1, 1, None, height, 0.0, 0.0);
            tree.add_child(body, row);
            for mc in cells {
                let id = tree.alloc_cell(mc);
                tree.add_child(row, id);
            }
        }
        (tree, root)
    }

    /// CSS 2 §17.5.3: a row is the tallest of its own `height` and its cells, so the row's
    /// height is a minimum the cells can only grow - and an empty spacer row keeps it.
    #[test]
    fn a_rows_own_height_is_a_minimum() {
        let (mut tree, root) = table_with_rows(vec![
            (Some(30.0), vec![cell("a").height(20.0).padding(0.0)]),
            (Some(5.0), vec![]),
            (Some(8.0), vec![cell("c").height(12.0).padding(0.0)]),
        ]);

        let (_, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let rows = tree.nodes_with_role(TableRole::Row);
        let heights: Vec<f64> = rows.iter().map(|&r| tree.layout(r).unwrap().size.height).collect();
        assert_approx!(heights[0], 30.0, "row height beats a shorter cell");
        assert_approx!(heights[1], 5.0, "an empty row keeps its height");
        assert_approx!(heights[2], 12.0, "a taller cell beats the row height");
        assert_approx!(h, 47.0, "table height");
    }

    /// The table's specified width is its border box under `box-sizing: border-box`, so the grid
    /// gets what is left after the table's own border and padding.
    #[test]
    fn a_border_box_table_width_includes_its_edges() {
        let layout = |border_box: bool| {
            let mut tree = MockTree::new(0.0, 0.0);
            tree.border_box = border_box;
            let root = tree.alloc(TableRole::Table, None, 1, 1, Some(100.0), None, 1.0, 2.0);
            let body = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(root, body);
            let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(body, row);
            let a = tree.alloc_cell(cell("a").padding(0.0));
            tree.add_child(row, a);
            compute_table_layout(&mut tree, root, 400.0, None).expect("layout").0
        };
        assert_approx!(layout(false), 100.0, "content-box: the grid is the specified width");
        assert_approx!(
            layout(true),
            94.0,
            "border-box: 100 less 2px of border and 4px of padding"
        );
    }

    /// Under collapse the table has no padding and its border joined the grid's, so a border-box
    /// width loses the perimeter border halves instead - and the box still comes out at the
    /// specified width.
    #[test]
    fn a_collapsed_border_box_table_is_its_specified_width() {
        let layout = |border_box: bool| {
            let (mut tree, root) = MockTable::new(400.0)
                .width(100.0)
                .collapse()
                .body_row(vec![cell("a").border(4.0).padding(0.0)])
                .into_tree();
            tree.border_box = border_box;
            compute_table_layout(&mut tree, root, 400.0, None).expect("layout").0
        };
        assert_approx!(layout(false), 104.0, "content-box: the perimeter halves wrap the width");
        assert_approx!(layout(true), 100.0, "border-box: the perimeter halves are inside it");
    }

    /// Rows without a single cell leave the table with no columns, but they are still rows: an
    /// empty spacer row keeps its height and gets laid out.
    #[test]
    fn rows_without_cells_keep_their_height() {
        let (mut tree, root) = table_with_rows(vec![(Some(5.0), vec![]), (Some(7.0), vec![])]);

        let (_, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let rows = tree.nodes_with_role(TableRole::Row);
        let heights: Vec<f64> = rows
            .iter()
            .map(|&r| tree.layout(r).expect("row laid out").size.height)
            .collect();
        assert_approx!(heights[0], 5.0, "first row");
        assert_approx!(heights[1], 7.0, "second row");
        assert_approx!(h, 12.0, "table height");
    }

    /// With no columns the table is still at least its specified size, as it was when such a
    /// table skipped the grid altogether.
    #[test]
    fn rows_without_cells_keep_the_tables_specified_size() {
        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, Some(100.0), Some(50.0), 0.0, 0.0);
        let body = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, body);
        let row = tree.alloc(TableRole::Row, None, 1, 1, None, Some(5.0), 0.0, 0.0);
        tree.add_child(body, row);

        let (w, h) = compute_table_layout(&mut tree, root, 400.0, None).expect("layout");

        assert_approx!(w, 100.0, "specified width");
        assert_approx!(h, 50.0, "specified height beats the 5px row");
    }

    /// An auto table shrinks to fit its containing block with its border box, so the grid gets
    /// what is left after the table's own border - whatever `box-sizing` says.
    #[test]
    fn an_auto_table_fits_its_border_inside_the_available_width() {
        let layout = |border_box: bool| {
            let mut tree = MockTree::new(0.0, 0.0);
            tree.border_box = border_box;
            let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 10.0, 0.0);
            let body = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(root, body);
            let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(body, row);
            let a = tree.alloc_cell(cell("a").content_width(500.0).padding(0.0));
            tree.add_child(row, a);
            compute_table_layout(&mut tree, root, 100.0, None).expect("layout").0
        };
        assert_approx!(layout(false), 80.0, "content-box: 100 less 20px of border");
        assert_approx!(layout(true), 80.0, "border-box: 100 less 20px of border");
    }

    /// Under collapse the returned width already includes the perimeter border halves, so an
    /// auto table that wants more room than there is comes out at exactly the available width.
    #[test]
    fn an_auto_collapsed_table_fits_the_available_width() {
        let (mut tree, root) = MockTable::new(100.0)
            .collapse()
            .body_row(vec![cell("a").content_width(500.0).border(10.0).padding(0.0)])
            .into_tree();

        let (w, _) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        assert_approx!(w, 100.0, "the perimeter halves fit inside the available width");
    }

    /// With a width limit apart from the percentage basis, an auto table shrinks to fit the limit,
    /// also when its percentage columns would widen it further.
    #[test]
    fn an_auto_table_fits_the_limit_not_the_percentage_basis() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(0.0, 0.0)
            .body_row(vec![cell("a").content_width(500.0).padding(0.0)])
            .into_tree();
        let (w, _) = compute_table_layout_within(&mut tree, root, 400.0, 100.0, None).expect("layout");
        assert_approx!(w, 100.0, "capped by the limit, not the basis");

        let (mut tree, root) = MockTable::new(400.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("a").width_pct(50.0).content_width(10.0).padding(0.0),
                cell("b").content_width(250.0).padding(0.0),
            ])
            .into_tree();
        let (w, _) = compute_table_layout_within(&mut tree, root, 400.0, 300.0, None).expect("layout");
        assert_approx!(w, 300.0, "widened to 250 / 50% = 500, capped by the 300px limit");
    }

    /// In an auto table a percentage column is a share of the table, which widens to give it that
    /// share as browsers do: by the percentage column's own max-content width over its
    /// percentage, and by the other columns' over what the percentages leave.
    #[test]
    fn a_percentage_column_is_a_share_of_the_widened_auto_table() {
        let layout = |cells: Vec<MockCell>, limit: f64| {
            let (mut tree, root) = MockTable::new(limit).spacing(0.0, 0.0).body_row(cells).into_tree();
            let (w, _) = compute_table_layout(&mut tree, root, limit, None).expect("layout");
            let widths: Vec<f64> = tree
                .nodes_with_role(TableRole::Cell)
                .into_iter()
                .map(|c| tree.layout(c).unwrap().size.width)
                .collect();
            (w, widths)
        };
        let plain = |label: &str, content: f64| cell(label).content_width(content).padding(0.0);
        let pct = |label: &str, p: f64, content: f64| cell(label).width_pct(p).content_width(content).padding(0.0);

        let (w, widths) = layout(vec![pct("a", 50.0, 60.0), plain("b", 60.0)], 200.0);
        assert_approx!(w, 120.0, "60 / 50% either way, not 50% of the containing block");
        assert_approx!(widths[0], 60.0, "half of the table");

        let (w, widths) = layout(vec![pct("a", 25.0, 10.0), plain("b", 90.0)], 400.0);
        assert_approx!(w, 120.0, "90 / 75%");
        assert_approx!(widths[0], 30.0, "a quarter of the table");

        let (w, _) = layout(vec![pct("a", 100.0, 60.0)], 200.0);
        assert_approx!(w, 60.0, "a lone 100% column wants only its own content");

        let (w, widths) = layout(
            vec![pct("a", 100.0, 10.0), plain("b", 20.0).min_content_width(20.0)],
            200.0,
        );
        assert_approx!(w, 200.0, "nothing left for the other column: as wide as there is room");
        assert_approx!(widths[0], 180.0, "the rest");
        assert_approx!(widths[1], 20.0, "the other column keeps its min-content width");
    }

    /// The branches of the percentage-column widths: shares past 100% (the later column gets the
    /// rest), a percentage column beside a fixed one and beside an empty one (the excess of
    /// css-tables-3 §3.9.3.2), and a lone percentage column.
    #[test]
    fn percentage_columns_share_out_the_widened_table() {
        let layout = |cells: Vec<MockCell>| {
            let (mut tree, root) = MockTable::new(1000.0).spacing(0.0, 0.0).body_row(cells).into_tree();
            let (w, _) = compute_table_layout(&mut tree, root, 1000.0, None).expect("layout");
            let widths: Vec<f64> = tree
                .nodes_with_role(TableRole::Cell)
                .into_iter()
                .map(|c| tree.layout(c).unwrap().size.width)
                .collect();
            (w, widths)
        };
        let pct = |label: &str, p: f64, content: f64| cell(label).width_pct(p).content_width(content).padding(0.0);

        let (w, widths) = layout(vec![pct("a", 60.0, 60.0), pct("b", 60.0, 60.0)]);
        assert_approx!(w, 150.0, "the second column gets the 40% left: 60 / 40%");
        assert_approx!(widths[0], 90.0, "60%");
        assert_approx!(widths[1], 60.0, "40%");

        let (w, widths) = layout(vec![
            pct("a", 50.0, 200.0),
            cell("b").width(100.0).content_width(10.0).padding(0.0),
        ]);
        assert_approx!(w, 400.0, "200 / 50%");
        assert_approx!(widths[1], 200.0, "the fixed column takes the excess");

        let (w, widths) = layout(vec![pct("a", 50.0, 200.0), cell("b").padding(0.0)]);
        assert_approx!(w, 400.0, "200 / 50%");
        assert_approx!(widths[1], 200.0, "the empty column takes the excess");

        let (w, _) = layout(vec![pct("a", 30.0, 60.0)]);
        assert_approx!(w, 200.0, "60 / 30%");
    }

    /// A spanning cell's percentage, less what its columns already have, goes to the columns
    /// without one, by their own max-content widths (css-tables-3 §3.8.3).
    #[test]
    fn a_spanning_cells_percentage_goes_to_its_columns_by_their_content() {
        let pct = |label: &str, p: f64, content: f64| cell(label).width_pct(p).content_width(content).padding(0.0);
        let plain = |label: &str, content: f64| cell(label).content_width(content).padding(0.0);
        let layout = |rows: Vec<Vec<MockCell>>| {
            let table = rows
                .into_iter()
                .fold(MockTable::new(1000.0).spacing(0.0, 0.0), |table, row| {
                    table.body_row(row)
                });
            let (mut tree, root) = table.into_tree();
            let (w, _) = compute_table_layout(&mut tree, root, 1000.0, None).expect("layout");
            let widths: Vec<f64> = tree
                .nodes_with_role(TableRole::Cell)
                .into_iter()
                .map(|c| tree.layout(c).unwrap().size.width)
                .collect();
            (w, widths)
        };

        // 50% over columns of 30 and 90: 12.5% and 37.5%, so each wants 240.
        let (w, _) = layout(vec![
            vec![pct("span", 50.0, 10.0).colspan(2), plain("c", 60.0)],
            vec![plain("a", 30.0), plain("b", 90.0), plain("c2", 60.0)],
        ]);
        assert_approx!(w, 240.0, "by max-content, not halved");

        // 80% over a column that already has 50%: the other one gets the 30% left.
        let (w, widths) = layout(vec![
            vec![pct("a", 50.0, 60.0), plain("b", 60.0), plain("c", 60.0)],
            vec![pct("span", 80.0, 10.0).colspan(2), plain("c2", 60.0)],
        ]);
        assert_approx!(w, 300.0, "c gets 20%: 60 / 20%");
        assert_approx!(widths[3], 240.0, "the spanning cell is 80%");
    }

    /// A spanning cell's percentage is shared by the columns' widths as their own cells and
    /// `<col>`s give them, a set width included, not by content alone (css-tables-3 §3.8.3).
    #[test]
    fn a_spanning_cells_percentage_goes_to_its_columns_by_their_set_widths() {
        let span = || {
            vec![
                cell("span").width_pct(50.0).content_width(10.0).padding(0.0).colspan(2),
                cell("c2").content_width(60.0).padding(0.0),
            ]
        };
        let by_cells = MockTable::new(2000.0)
            .spacing(0.0, 0.0)
            .body_row(vec![
                cell("a").width(100.0).content_width(10.0).padding(0.0),
                cell("b").width(300.0).content_width(10.0).padding(0.0),
                cell("c").content_width(60.0).padding(0.0),
            ])
            .body_row(span());
        let by_cols = MockTable::new(2000.0)
            .spacing(0.0, 0.0)
            .col(Some(100.0))
            .col(Some(300.0))
            .col(None)
            .body_row(vec![
                cell("a").content_width(10.0).padding(0.0),
                cell("b").content_width(10.0).padding(0.0),
                cell("c").content_width(60.0).padding(0.0),
            ])
            .body_row(span());

        for (table, how) in [(by_cells, "cells"), (by_cols, "cols")] {
            let (mut tree, root) = table.into_tree();
            let (w, _) = compute_table_layout(&mut tree, root, 2000.0, None).expect("layout");
            let widths: Vec<f64> = tree
                .nodes_with_role(TableRole::Cell)
                .into_iter()
                .map(|c| tree.layout(c).unwrap().size.width)
                .collect();

            assert!(
                approx(w, 800.0),
                "{how}: 12.5% and 37.5%, 100 / 12.5% = 300 / 37.5%, got {w}"
            );
            assert!(
                approx(widths[0], 100.0),
                "{how}: a keeps its set width, got {}",
                widths[0]
            );
            assert!(
                approx(widths[1], 300.0),
                "{how}: b keeps its set width, got {}",
                widths[1]
            );
        }
    }

    /// Spanning cells of one span length each give their columns a share from what the columns
    /// had before that length, and a column keeps the largest, so the order of the rows does not
    /// matter (css-tables-3 §3.8.3).
    #[test]
    fn spanning_cells_of_one_length_share_their_percentages_in_any_order() {
        let pct = |label: &str, p: f64, content: f64| cell(label).width_pct(p).content_width(content).padding(0.0);
        let plain = |label: &str, content: f64| cell(label).content_width(content).padding(0.0);
        let layout = |rows: Vec<Vec<MockCell>>| {
            let table = rows
                .into_iter()
                .fold(MockTable::new(1000.0).spacing(0.0, 0.0), |table, row| {
                    table.body_row(row)
                });
            let (mut tree, root) = table.into_tree();
            let (w, _) = compute_table_layout(&mut tree, root, 1000.0, None).expect("layout");
            let widths: Vec<f64> = tree
                .nodes_with_role(TableRole::Cell)
                .into_iter()
                .take(3)
                .map(|c| tree.layout(c).unwrap().size.width)
                .collect();
            (w, widths)
        };
        let first = || vec![pct("a", 25.0, 60.0), plain("b", 60.0), plain("c", 60.0)];
        let half = || vec![pct("half", 50.0, 10.0).colspan(2), plain("c2", 60.0)];
        let most = || vec![pct("most", 75.0, 10.0).colspan(2), plain("c3", 60.0)];

        // b gets 75% - 25% = 50% from the larger spanning cell, whichever row comes first.
        for rows in [vec![first(), half(), most()], vec![first(), most(), half()]] {
            let (w, widths) = layout(rows);
            assert_approx!(w, 240.0, "60 / 25%");
            assert_approx!(widths[0], 60.0, "25%");
            assert_approx!(widths[1], 120.0, "50%");
            assert_approx!(widths[2], 60.0, "the 25% left");
        }
    }

    /// A caption belongs to the wrapper around the table box, so under the separated model it
    /// is placed out past the table's own border and padding (positions are relative to the
    /// table's content box), and with an auto width it is as wide as the table's border box.
    #[test]
    fn a_caption_sits_outside_the_tables_border_and_padding() {
        let layout = |bottom: bool| {
            let mut tree = MockTree::new(0.0, 0.0);
            let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 4.0, 3.0);
            let cap = tree.alloc(TableRole::Caption, Some("cap".into()), 1, 1, None, Some(30.0), 0.0, 0.0);
            tree.add_child(root, cap);
            tree.caption_bottom = bottom;
            let body = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(root, body);
            let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(body, row);
            let a = tree.alloc_cell(cell("a").content_width(100.0).content_height(20.0).padding(0.0));
            tree.add_child(row, a);
            let (w, h) = compute_table_layout(&mut tree, root, 400.0, None).expect("layout");
            let cap = tree.layout(cap).expect("caption laid out");
            (w, h, (cap.position.x, cap.position.y, cap.size.width))
        };

        let (w, h, cap) = layout(false);
        assert_approx!(w, 100.0, "grid width");
        assert_approx!(h, 50.0, "grid plus caption");
        assert_approx!(cap.0, -7.0, "left of the table's border and padding");
        assert_approx!(cap.1, -7.0, "above the table's border and padding");
        assert_approx!(cap.2, 114.0, "the table's border-box width");

        let (_, _, cap) = layout(true);
        assert_approx!(cap.1, 27.0, "below the grid, its padding and its border");
        assert_approx!(cap.2, 114.0, "the table's border-box width");
    }

    /// A caption with a `width` gets a box that wide plus its own border and padding, at the
    /// wrapper's left edge, and is measured at that width; the grid does not follow it. The
    /// wrapper is the table's 114px border box (a 100px grid, border 4, padding 3).
    #[test]
    fn a_caption_box_takes_its_own_width() {
        // (table width, caption x, caption width, width the caption was measured at)
        let layout = |collapse: bool, style: &dyn Fn(&mut MockTree, u32)| {
            let mut tree = MockTree::new(0.0, 0.0);
            tree.collapse = collapse;
            let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 4.0, 3.0);
            let cap = tree.alloc(
                TableRole::Caption,
                Some("cap".into()),
                1,
                1,
                Some(40.0),
                Some(30.0),
                1.0,
                2.0,
            );
            style(&mut tree, cap);
            tree.add_child(root, cap);
            let body = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(root, body);
            let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(body, row);
            let a = tree.alloc_cell(cell("a").content_width(100.0).content_height(20.0).padding(0.0));
            tree.add_child(row, a);
            let (w, _) = compute_table_layout(&mut tree, root, 400.0, None).expect("layout");
            let measured = tree.measured_widths.get(&cap).copied().expect("caption measured");
            let cap = tree.layout(cap).expect("caption laid out");
            (w, cap.position.x, cap.size.width, measured)
        };

        let (w, x, width, measured) = layout(false, &|_, _| {});
        assert_approx!(w, 100.0, "grid width");
        assert_approx!(x, -7.0, "at the left of the table's border box");
        assert_approx!(width, 46.0, "40 plus its border and padding");
        assert_approx!(measured, 40.0, "measured at its own width");

        let (_, x, width, measured) = layout(true, &|_, _| {});
        assert_approx!(x, 0.0, "collapsed: at the table's border edge");
        assert_approx!(width, 46.0, "collapsed: 40 plus its border and padding");
        assert_approx!(measured, 40.0, "collapsed: measured at its own width");

        let (_, _, width, measured) = layout(false, &|tree, cap| tree.set_border_box(cap));
        assert_approx!(width, 40.0, "border-box: the width is the border box");
        assert_approx!(measured, 34.0, "border-box: less its border and padding");

        let (_, _, width, measured) = layout(false, &|tree, cap| tree.set_width_pct(cap, 50.0));
        assert_approx!(width, 63.0, "50% of the 114px wrapper plus border and padding");
        assert_approx!(measured, 57.0, "50% of the wrapper");

        // Percentage padding is of the wrapper too, and adds to the box like pixel padding.
        let (_, _, width, measured) = layout(false, &|tree, cap| {
            tree.set_padding_pct(cap, Side::Left, 10.0);
            tree.set_padding_pct(cap, Side::Right, 10.0);
        });
        assert_approx!(width, 64.8, "40 + 2 x 11.4 padding + 2 x 1 border");
        assert_approx!(measured, 40.0, "padding: measured at its own width");
    }

    // A table's specified height. Every expectation below is what Chromium lays out for the
    // same table with `border-spacing: 0` and cells without padding.

    /// Row heights, in row order, and the returned table height.
    fn row_heights_and_height(tree: &mut MockTree, root: u32) -> (Vec<f64>, f64) {
        let (_, h) = compute_table_layout(tree, root, 100.0, None).expect("layout");
        let rows = tree.nodes_with_role(TableRole::Row);
        let heights = rows
            .iter()
            .map(|&r| tree.layout(r).expect("row laid out").size.height)
            .collect();
        (heights, h)
    }

    fn line(label: &str) -> crate::mock::MockCell {
        cell(label).content_height(10.0).padding(0.0)
    }

    #[test]
    fn a_tables_height_goes_to_its_auto_rows() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .height(200.0)
            .body_row(vec![line("a")])
            .body_row(vec![line("b").height(30.0)])
            .into_tree();
        let (rows, h) = row_heights_and_height(&mut tree, root);
        assert_approx!(rows[0], 170.0, "the auto row takes all of it");
        assert_approx!(rows[1], 30.0, "a cell's own height fixes its row");
        assert_approx!(h, 200.0, "table height");
    }

    #[test]
    fn a_tables_height_grows_fixed_rows_in_proportion_when_there_is_nothing_else() {
        let (mut tree, root) = table_with_rows(vec![(Some(20.0), vec![line("a")]), (Some(60.0), vec![line("b")])]);
        tree.set_height(root, 200.0);
        let (rows, h) = row_heights_and_height(&mut tree, root);
        assert_approx!(rows[0], 50.0, "20 of 80");
        assert_approx!(rows[1], 150.0, "60 of 80");
        assert_approx!(h, 200.0, "table height");
    }

    #[test]
    fn a_tables_height_goes_to_the_body_not_the_header_or_footer() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .height(200.0)
            .header_row(vec![line("h")])
            .body_row(vec![line("b")])
            .footer_row(vec![line("f")])
            .into_tree();
        let (rows, _) = row_heights_and_height(&mut tree, root);
        assert_approx!(rows[0], 10.0, "thead");
        assert_approx!(rows[1], 180.0, "tbody");
        assert_approx!(rows[2], 10.0, "tfoot");
    }

    #[test]
    fn a_tables_height_is_shared_over_its_bodies_in_proportion() {
        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, Some(200.0), 0.0, 0.0);
        for c in [line("a"), line("b").height(30.0)] {
            let body = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(root, body);
            let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(body, row);
            let id = tree.alloc_cell(c);
            tree.add_child(row, id);
        }
        let (rows, _) = row_heights_and_height(&mut tree, root);
        // By body height, 10:30, although the second row is fixed by its cell.
        assert_approx!(rows[0], 50.0, "first tbody");
        assert_approx!(rows[1], 150.0, "second tbody");
    }

    #[test]
    fn a_tables_height_skips_rows_without_cells_unless_that_is_all_there_is() {
        let (mut tree, root) = table_with_rows(vec![(None, vec![line("a")]), (None, vec![])]);
        tree.set_height(root, 200.0);
        let (rows, _) = row_heights_and_height(&mut tree, root);
        assert_approx!(rows[0], 200.0, "the row with a cell");
        assert_approx!(rows[1], 0.0, "the row without");

        let (mut tree, root) = table_with_rows(vec![(Some(5.0), vec![]), (None, vec![])]);
        tree.set_height(root, 200.0);
        let (rows, _) = row_heights_and_height(&mut tree, root);
        assert_approx!(rows[0], 5.0, "the fixed empty row");
        assert_approx!(rows[1], 195.0, "the auto empty row");
    }

    #[test]
    fn a_percentage_row_is_its_share_of_the_tables_height() {
        let (mut tree, root) = table_with_rows(vec![
            (None, vec![line("a")]),
            (None, vec![line("b")]),
            (None, vec![line("c")]),
        ]);
        tree.set_height(root, 200.0);
        let first = tree.nodes_with_role(TableRole::Row)[0];
        tree.set_height_pct(first, 50.0);
        let (rows, _) = row_heights_and_height(&mut tree, root);
        assert_approx!(rows[0], 100.0, "50% of 200");
        assert_approx!(rows[1], 50.0, "half the rest");
        assert_approx!(rows[2], 50.0, "half the rest");
    }

    /// A percentage `height` on the table is of the containing block's height the caller passes,
    /// and counts as `auto` when the caller has none (CSS 2 §10.5).
    #[test]
    fn a_percentage_table_height_needs_a_containing_block_height() {
        let (mut tree, root) = table_with_rows(vec![(None, vec![line("a")])]);
        tree.set_height_pct(root, 50.0);
        let (_, h) = compute_table_layout(&mut tree, root, 100.0, Some(300.0)).expect("layout");
        assert_approx!(h, 150.0, "50% of 300");

        let (mut tree, root) = table_with_rows(vec![(None, vec![line("a")])]);
        tree.set_height_pct(root, 50.0);
        let (_, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert_approx!(h, 10.0, "auto: the row's content");
    }

    /// `max-height` caps the table's specified height and `min-height` floors it after, so the
    /// minimum wins; neither takes the grid below its rows (CSS 2 §10.7). Without a containing
    /// block height a percentage `min-height` is 0 and a percentage `max-height` is `none`.
    #[test]
    fn min_and_max_height_clamp_the_tables_height() {
        use crate::types::CssLength;

        let height = |h: Option<f64>, min: Option<CssLength>, max: Option<CssLength>, basis| {
            let (mut tree, root) = table_with_rows(vec![(None, vec![line("a")])]);
            if let Some(h) = h {
                tree.set_height(root, h);
            }
            if let Some(min) = min {
                tree.set_min_height(root, min);
            }
            if let Some(max) = max {
                tree.set_max_height(root, max);
            }
            compute_table_layout(&mut tree, root, 100.0, basis).expect("layout").1
        };
        let (px, pct) = (CssLength::Px, CssLength::Percent);
        assert_approx!(
            height(None, Some(px(50.0)), None, None),
            50.0,
            "min-height grows the rows"
        );
        assert_approx!(
            height(Some(80.0), None, Some(px(40.0)), None),
            40.0,
            "max-height caps height"
        );
        assert_approx!(height(None, None, Some(px(0.0)), None), 10.0, "but not below the rows");
        assert_approx!(
            height(None, Some(px(60.0)), Some(px(30.0)), None),
            60.0,
            "min wins over max"
        );
        assert_approx!(height(None, Some(pct(50.0)), None, Some(200.0)), 100.0, "50% of 200");
        assert_approx!(
            height(None, Some(pct(50.0)), None, None),
            10.0,
            "no basis: min-height 0"
        );
        assert_approx!(
            height(Some(80.0), None, Some(pct(50.0)), None),
            80.0,
            "no basis: max-height none"
        );

        let (mut tree, root) = table_with_rows(vec![]);
        tree.set_min_height(root, CssLength::Px(40.0));
        let (_, h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");
        assert_approx!(h, 40.0, "a table without rows too");
    }

    #[test]
    fn a_border_box_tables_height_loses_its_edges_and_gutters() {
        let mut tree = MockTree::new(0.0, 4.0);
        tree.border_box = true;
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, Some(200.0), 10.0, 5.0);
        let body = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, body);
        for label in ["a", "b"] {
            let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
            tree.add_child(body, row);
            let id = tree.alloc_cell(line(label));
            tree.add_child(row, id);
        }
        let (rows, h) = row_heights_and_height(&mut tree, root);
        // 200 less 20 of border, 10 of padding and three 4px gutters, halved.
        assert_approx!(rows[0], 79.0, "first row");
        assert_approx!(rows[1], 79.0, "second row");
        assert_approx!(h, 170.0, "the grid, inside the border and padding");
    }

    #[test]
    fn a_caption_is_outside_the_tables_height() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .height(200.0)
            .caption(10.0, false)
            .body_row(vec![line("a")])
            .into_tree();
        let (rows, h) = row_heights_and_height(&mut tree, root);
        assert_approx!(rows[0], 200.0, "the row fills the table height");
        assert_approx!(h, 210.0, "plus the caption");

        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .height(200.0)
            .caption(10.0, false)
            .into_tree();
        let (_, h) = row_heights_and_height(&mut tree, root);
        assert_approx!(h, 210.0, "with no rows the height is empty space under the caption");
    }

    #[test]
    fn a_collapsed_tables_height_holds_its_perimeter_halves_under_border_box() {
        let layout = |border_box: bool| {
            let (mut tree, root) = MockTable::new(100.0)
                .spacing(0.0, 0.0)
                .height(200.0)
                .collapse()
                .body_row(vec![line("a").border(10.0)])
                .body_row(vec![line("b").border(2.0)])
                .into_tree();
            tree.border_box = border_box;
            row_heights_and_height(&mut tree, root).1
        };
        // The perimeter halves are 5px on top (the 10px border) and 1px below (the 2px one).
        assert_approx!(layout(true), 200.0, "border-box: the halves are inside the height");
        assert_approx!(
            layout(false),
            206.0,
            "content-box: the rows fill 200, the halves wrap it"
        );
    }

    #[test]
    fn a_rowspanning_cells_height_does_not_fix_its_rows() {
        let (mut tree, root) = MockTable::new(100.0)
            .spacing(0.0, 0.0)
            .height(200.0)
            .body_row(vec![line("a").rowspan(2).height(100.0), line("b")])
            .body_row(vec![line("c")])
            .into_tree();
        let (rows, _) = row_heights_and_height(&mut tree, root);
        assert_approx!(rows[0], 100.0, "first row");
        assert_approx!(rows[1], 100.0, "second row");
    }

    // A cell's percentage padding is of the grid's width, not of the cell's: the columns and the
    // gutter between them, without the gutters at the table's edges. 10% of 180 is 18 for an 85px
    // cell. It sizes the row, places the content and is handed to the implementor.
    #[test]
    fn a_cells_percentage_padding_is_of_the_grid() {
        let (mut tree, root) = MockTable::new(200.0)
            .width(200.0)
            .fixed()
            .spacing(10.0, 0.0)
            .body_row(vec![
                cell("a").padding(0.0),
                cell("b").padding(0.0).content_height(10.0),
            ])
            .into_tree();
        let b = tree.nodes_with_role(TableRole::Cell)[1];
        tree.set_padding_pct(b, Side::Left, 10.0);
        tree.set_padding_pct(b, Side::Top, 5.0);

        compute_table_layout(&mut tree, root, 200.0, None).expect("layout");

        let layout = tree.layout(b).expect("cell b");
        assert_approx!(layout.size.width, 85.0, "cell width");
        assert_approx!(layout.padding.left, 18.0, "left padding");
        assert_approx!(layout.padding.top, 9.0, "top padding");
        assert_approx!(layout.size.height, 19.0, "content and top padding");
        let reported = tree.cell_padding.get(&b).expect("padding reported");
        assert_approx!(reported.left, 18.0, "reported left padding");
        assert_approx!(reported.top, 9.0, "reported top padding");
    }

    // An auto table's columns are sized before the grid width is known, so the percentage adds
    // nothing to them; once the width is there it resolves against it.
    #[test]
    fn a_cells_percentage_padding_is_not_in_its_intrinsic_width() {
        let (mut tree, root) = MockTable::new(1000.0)
            .spacing(0.0, 0.0)
            .body_row(vec![cell("a").padding(0.0).content_width(50.0).min_content_width(50.0)])
            .into_tree();
        let a = tree.nodes_with_role(TableRole::Cell)[0];
        tree.set_padding_pct(a, Side::Left, 50.0);

        let (w, _) = compute_table_layout(&mut tree, root, 1000.0, None).expect("layout");

        assert_approx!(w, 50.0, "table width from the content alone");
        assert_approx!(tree.layout(a).expect("cell").padding.left, 25.0, "50% of 50");
    }

    // A caption's percentage padding is of the table's border box, which its margins are not
    // taken off: 10% of 100 is 10, and it adds to the caption's height.
    #[test]
    fn a_captions_percentage_padding_is_of_the_table() {
        let (mut tree, root) = MockTable::new(100.0)
            .width(100.0)
            .spacing(0.0, 0.0)
            .caption(20.0, false)
            .caption_margin(5.0)
            .body_row(vec![cell("a").height(10.0).padding(0.0)])
            .into_tree();
        let caption = tree.nodes_with_role(TableRole::Caption)[0];
        tree.set_padding_pct(caption, Side::Top, 10.0);
        tree.set_padding_pct(caption, Side::Left, 10.0);

        let (_, total_h) = compute_table_layout(&mut tree, root, 100.0, None).expect("layout");

        let cap = tree.layout(caption).expect("caption");
        assert_approx!(cap.padding.top, 10.0, "top padding");
        assert_approx!(cap.padding.left, 10.0, "left padding");
        assert_approx!(cap.size.height, 30.0, "content and top padding");
        assert_approx!(total_h, 50.0, "5 + 30 + 5 + 10");
        let reported = tree.cell_padding.get(&caption).expect("padding reported");
        assert_approx!(reported.left, 10.0, "reported left padding");
    }

    // The table's own border and padding are part of the box a caption's percentages are of: 10%
    // of a 114px border box around a 100px grid is 11.4.
    #[test]
    fn a_captions_percentage_padding_counts_the_tables_border_and_padding() {
        let mut tree = MockTree::new(0.0, 0.0);
        let root = tree.alloc(TableRole::Table, None, 1, 1, None, None, 4.0, 3.0);
        let cap = tree.alloc(TableRole::Caption, Some("cap".into()), 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, cap);
        tree.caption_bottom = true;
        let body = tree.alloc(TableRole::RowGroup, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(root, body);
        let row = tree.alloc(TableRole::Row, None, 1, 1, None, None, 0.0, 0.0);
        tree.add_child(body, row);
        let a = tree.alloc_cell(cell("a").content_width(100.0).content_height(20.0).padding(0.0));
        tree.add_child(row, a);
        tree.set_padding_pct(cap, Side::Left, 10.0);

        let (w, _) = compute_table_layout(&mut tree, root, 400.0, None).expect("layout");

        assert_approx!(w, 100.0, "grid width");
        let layout = tree.layout(cap).expect("caption laid out");
        assert_approx!(layout.size.width, 114.0, "the table's border-box width");
        assert_approx!(layout.padding.left, 11.4, "10% of the border box");
    }
}

// `visibility: collapse` on rows, row groups, columns and column groups: the tracks are sized with
// every track there, then a collapsed one drops out with its gutter (CSS 2 §17.5.5, css-tables-3
// §3.11), and a cell spanning one is clipped (§5.4.1).
#[cfg(test)]
mod visibility_collapse_tests {
    use crate::compute::compute_table_layout;
    use crate::mock::{cell, MockCell, MockTable, MockTree};
    use crate::types::{CellClip, TableRole, VerticalAlign};

    /// The size a cell clipped by a collapsed track was laid out at, if it has one.
    fn laid_out(tree: &MockTree, id: u32) -> Option<crate::geo::Size> {
        match tree.cell_clips.get(&id) {
            Some(CellClip::Content { laid_out }) => Some(*laid_out),
            _ => None,
        }
    }

    /// The size a cell with no visible track left was laid out at, if it is one.
    fn whole(tree: &MockTree, id: u32) -> Option<crate::geo::Size> {
        match tree.cell_clips.get(&id) {
            Some(CellClip::Whole { laid_out }) => Some(*laid_out),
            _ => None,
        }
    }

    fn sized(label: &str, width: f64) -> MockCell {
        cell(label).padding(0.0).content_width(width).min_content_width(width)
    }

    fn lay_out(tree: &mut MockTree, root: u32) -> (f64, f64) {
        compute_table_layout(tree, root, 400.0, None).expect("layout")
    }

    fn x_and_width(tree: &MockTree, id: u32) -> (f64, f64) {
        let layout = tree.layout(id).expect("laid out");
        (tree.position_in_table(id).x, layout.size.width)
    }

    #[test]
    fn a_collapsed_row_takes_no_space_and_no_gutter() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(2.0, 4.0)
            .body_row(vec![cell("a").padding(0.0).height(10.0)])
            .body_row(vec![cell("b").padding(0.0).height(20.0)])
            .body_row(vec![cell("c").padding(0.0).height(30.0)])
            .into_tree();
        let rows = tree.nodes_with_role(TableRole::Row);
        tree.set_collapsed(rows[1]);
        let (_, h) = lay_out(&mut tree, root);

        assert_eq!(h, 4.0 + 10.0 + 4.0 + 30.0 + 4.0);
        assert_eq!(tree.layout(rows[1]).expect("row").size.height, 0.0);
        assert_eq!(tree.position_in_table(rows[2]).y, 18.0, "the next row moves up");
    }

    #[test]
    fn collapsed_first_and_last_rows_leave_one_gutter_at_each_end() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(2.0, 4.0)
            .body_row(vec![cell("a").padding(0.0).height(10.0)])
            .body_row(vec![cell("b").padding(0.0).height(20.0)])
            .body_row(vec![cell("c").padding(0.0).height(30.0)])
            .into_tree();
        let rows = tree.nodes_with_role(TableRole::Row);
        tree.set_collapsed(rows[0]);
        tree.set_collapsed(rows[2]);
        let (_, h) = lay_out(&mut tree, root);

        assert_eq!(h, 4.0 + 20.0 + 4.0);
        assert_eq!(tree.position_in_table(rows[1]).y, 4.0);
        let group = tree.nodes_with_role(TableRole::RowGroup)[0];
        let group_layout = tree.layout(group).expect("group");
        assert_eq!((group_layout.position.y, group_layout.size.height), (4.0, 20.0));
    }

    // A row in a collapsed group is not a visible track, whatever its own `visibility` says.
    #[test]
    fn a_collapsed_row_group_takes_no_space() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(2.0, 4.0)
            .header_row(vec![cell("head").padding(0.0).height(10.0)])
            .body_row(vec![cell("body").padding(0.0).height(20.0)])
            .into_tree();
        let header = tree.nodes_with_role(TableRole::HeaderGroup)[0];
        let body = tree.nodes_with_role(TableRole::RowGroup)[0];
        tree.set_collapsed(header);
        let (_, h) = lay_out(&mut tree, root);

        assert_eq!(h, 4.0 + 20.0 + 4.0);
        assert_eq!(tree.layout(header).expect("header").size.height, 0.0);
        assert_eq!(tree.layout(body).expect("body").position.y, 4.0);
    }

    // CSS 2 §17.5.5: the suppression "does not otherwise affect the layout": the collapsed
    // column's cell still sizes the row.
    #[test]
    fn a_collapsed_column_narrows_the_table_but_keeps_its_height() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(2.0, 0.0)
            .col(None)
            .col(None)
            .col(None)
            .body_row(vec![
                sized("a", 30.0).height(10.0),
                sized("b", 40.0).height(60.0),
                sized("c", 50.0).height(10.0),
            ])
            .into_tree();
        let cols = tree.nodes_with_role(TableRole::Column);
        tree.set_collapsed(cols[1]);
        let (w, h) = lay_out(&mut tree, root);

        assert_eq!(w, 2.0 + 30.0 + 2.0 + 50.0 + 2.0);
        assert_eq!(h, 60.0);
        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_eq!(x_and_width(&tree, cells[2]), (34.0, 50.0));
    }

    #[test]
    fn a_collapsed_column_group_collapses_every_column_it_spans() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(2.0, 0.0)
            .col(None)
            .col(None)
            .body_row(vec![sized("a", 30.0), sized("b", 40.0)])
            .into_tree();
        let group = tree.nodes_with_role(TableRole::ColumnGroup)[0];
        tree.set_collapsed(group);
        let (w, _) = lay_out(&mut tree, root);

        assert_eq!(w, 2.0, "no column left, one gutter");
        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_eq!(whole(&tree, cells[0]).map(|s| s.width), Some(30.0));
        assert_eq!(whole(&tree, cells[1]).map(|s| s.width), Some(40.0));
    }

    // A span covers its visible columns and the gutters between them, wherever in the span the
    // collapsed column is; it is clipped, and a cell left with no column is not painted.
    #[test]
    fn a_cell_spanning_a_collapsed_column_covers_the_visible_ones_and_is_clipped() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(2.0, 0.0)
            .col(None)
            .col(None)
            .col(None)
            .body_row(vec![cell("all").padding(0.0).colspan(3)])
            .body_row(vec![sized("a", 30.0), sized("b", 40.0), sized("c", 50.0)])
            .body_row(vec![sized("d", 30.0), cell("from-collapsed").padding(0.0).colspan(2)])
            .body_row(vec![cell("to-collapsed").padding(0.0).colspan(2), sized("e", 50.0)])
            .into_tree();
        let cols = tree.nodes_with_role(TableRole::Column);
        tree.set_collapsed(cols[1]);
        lay_out(&mut tree, root);

        let cells = tree.nodes_with_role(TableRole::Cell);
        let (all, a, b, c, from, to) = (cells[0], cells[1], cells[2], cells[3], cells[5], cells[6]);
        assert_eq!(x_and_width(&tree, all), (2.0, 30.0 + 2.0 + 50.0));
        assert_eq!(x_and_width(&tree, b), (34.0, 0.0));
        assert_eq!(x_and_width(&tree, c), (34.0, 50.0));
        assert_eq!(x_and_width(&tree, from), (34.0, 50.0));
        assert_eq!(x_and_width(&tree, to), (2.0, 30.0));

        assert_eq!(
            laid_out(&tree, all).map(|s| s.width),
            Some(30.0 + 2.0 + 40.0 + 2.0 + 50.0)
        );
        assert_eq!(laid_out(&tree, from).map(|s| s.width), Some(40.0 + 2.0 + 50.0));
        assert_eq!(laid_out(&tree, to).map(|s| s.width), Some(30.0 + 2.0 + 40.0));
        assert_eq!(whole(&tree, b).map(|s| s.width), Some(40.0));
        assert_eq!(tree.cell_clips.get(&a), None);
        assert_eq!(tree.cell_clips.get(&c), None);
    }

    // css-tables-3 border-spacing-002: a cell spanning into a collapsed row loses the gutter too.
    #[test]
    fn a_rowspan_into_a_collapsed_row_covers_the_visible_rows_only() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(50.0, 100.0)
            .body_row(vec![sized("span", 100.0).rowspan(2)])
            .body_row(vec![])
            .into_tree();
        let rows = tree.nodes_with_role(TableRole::Row);
        tree.set_collapsed(rows[1]);
        let (w, h) = lay_out(&mut tree, root);

        let span = tree.nodes_with_role(TableRole::Cell)[0];
        assert_eq!(tree.layout(span).expect("span").size.height, 0.0);
        assert_eq!((w, h), (200.0, 200.0));
        // Laid out over both rows and the gutter between them.
        assert_eq!(laid_out(&tree, span), Some(crate::geo::Size::new(100.0, 100.0)));
    }

    // The content of a cell spanning a collapsed row stays where it was laid out: it is aligned
    // in the height the cell had with every row visible.
    #[test]
    fn a_spanning_cell_aligns_its_content_as_if_every_row_were_visible() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(0.0, 6.0)
            .body_row(vec![
                cell("span")
                    .padding(2.0)
                    .border(1.0)
                    .rowspan(2)
                    .content_height(10.0)
                    .valign(VerticalAlign::Middle),
                cell("a").padding(0.0).height(30.0),
            ])
            .body_row(vec![cell("b").padding(0.0).height(50.0)])
            .into_tree();
        let rows = tree.nodes_with_role(TableRole::Row);
        tree.set_collapsed(rows[1]);
        lay_out(&mut tree, root);

        let span = tree.layout(tree.nodes_with_role(TableRole::Cell)[0]).expect("span");
        assert_eq!(span.size.height, 30.0);
        assert_eq!(span.content_offset_y, (30.0 + 6.0 + 50.0 - 6.0 - 10.0) / 2.0);
    }

    #[test]
    fn a_specified_width_and_height_shrink_by_the_collapsed_tracks() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(0.0, 0.0)
            .width(200.0)
            .height(100.0)
            .col(None)
            .col(None)
            .body_row(vec![cell("a").padding(0.0), cell("b").padding(0.0)])
            .body_row(vec![cell("c").padding(0.0), cell("d").padding(0.0)])
            .into_tree();
        let cols = tree.nodes_with_role(TableRole::Column);
        let rows = tree.nodes_with_role(TableRole::Row);
        tree.set_collapsed(cols[1]);
        tree.set_collapsed(rows[0]);
        let (w, h) = lay_out(&mut tree, root);

        assert_eq!((w, h), (100.0, 50.0));
    }

    #[test]
    fn a_percentage_column_is_sized_as_if_every_column_were_visible() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(0.0, 0.0)
            .width(200.0)
            .col(None)
            .col(None)
            .col(None)
            .body_row(vec![
                cell("a").padding(0.0).width_pct(25.0),
                cell("b").padding(0.0),
                cell("c").padding(0.0),
            ])
            .into_tree();
        let cols = tree.nodes_with_role(TableRole::Column);
        tree.set_collapsed(cols[2]);
        let (w, _) = lay_out(&mut tree, root);

        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_eq!(x_and_width(&tree, cells[0]), (0.0, 50.0), "25% of the specified 200");
        assert_eq!(w, 200.0 - 75.0, "the auto columns share the other 150");
    }

    #[test]
    fn fixed_layout_drops_a_collapsed_column() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(0.0, 0.0)
            .fixed()
            .width(150.0)
            .col(Some(50.0))
            .col(Some(50.0))
            .col(Some(50.0))
            .body_row(vec![
                cell("a").padding(0.0),
                cell("b").padding(0.0),
                cell("c").padding(0.0),
            ])
            .into_tree();
        let cols = tree.nodes_with_role(TableRole::Column);
        tree.set_collapsed(cols[1]);
        let (w, _) = lay_out(&mut tree, root);

        assert_eq!(w, 100.0);
        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_eq!(x_and_width(&tree, cells[2]), (50.0, 50.0));
    }

    #[test]
    fn a_caption_follows_a_grid_whose_rows_are_all_collapsed() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(0.0, 4.0)
            .caption(20.0, true)
            .body_row(vec![cell("a").padding(0.0).height(30.0)])
            .into_tree();
        let row = tree.nodes_with_role(TableRole::Row)[0];
        tree.set_collapsed(row);
        let (_, h) = lay_out(&mut tree, root);

        assert_eq!(h, 20.0, "no row, no gutter: the caption alone");
        let caption = tree.nodes_with_role(TableRole::Caption)[0];
        assert_eq!(tree.layout(caption).expect("caption").position.y, 0.0);
    }

    // A collapsed column keeps its layer under a cell spanning it, with no width, so nothing of
    // it shows; the cell covers its visible column.
    #[test]
    fn a_collapsed_columns_layer_has_no_width() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(2.0, 0.0)
            .col(None)
            .col(None)
            .body_row(vec![cell("span").padding(0.0).colspan(2)])
            .body_row(vec![sized("a", 30.0), sized("b", 40.0)])
            .into_tree();
        let cols = tree.nodes_with_role(TableRole::Column);
        tree.set_collapsed(cols[0]);
        lay_out(&mut tree, root);

        let span = tree.nodes_with_role(TableRole::Cell)[0];
        let column = tree.cell_layers[&span]
            .iter()
            .find(|layer| layer.node == cols[0])
            .expect("the collapsed column's layer");
        assert_eq!((column.position.x, column.size.width), (2.0, 0.0));
        assert_eq!(x_and_width(&tree, span), (2.0, 40.0));
    }

    // Under `border-collapse` a collapsed row paints none of its empty slots, and a row paints
    // no slot in a collapsed column.
    #[test]
    fn collapsed_tracks_paint_no_empty_slots() {
        let layout = |collapse_row: bool| {
            let (mut tree, root) = MockTable::new(400.0)
                .spacing(0.0, 0.0)
                .collapse()
                .col(None)
                .col(None)
                .col(None)
                .body_row(vec![
                    sized("a", 10.0).border(2.0),
                    sized("b", 10.0).border(2.0),
                    sized("c", 10.0).border(2.0),
                ])
                .body_row(vec![sized("d", 10.0).border(2.0)])
                .into_tree();
            let cols = tree.nodes_with_role(TableRole::Column);
            let rows = tree.nodes_with_role(TableRole::Row);
            tree.set_collapsed(cols[2]);
            if collapse_row {
                tree.set_collapsed(rows[1]);
            }
            lay_out(&mut tree, root);
            let slots: Vec<f64> = tree.empty_slots(rows[1]).iter().map(|slot| slot.x).collect();
            slots
        };
        assert_eq!(layout(false).len(), 1, "only the slot in the visible column");
        assert!(layout(true).is_empty());
    }

    // A `<colgroup span=2>` without `<col>` children collapses both columns it spans.
    #[test]
    fn a_collapsed_column_group_without_columns_collapses_its_span() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(2.0, 0.0)
            .body_row(vec![sized("a", 30.0), sized("b", 40.0), sized("c", 50.0)])
            .into_tree();
        let group = tree.alloc(TableRole::ColumnGroup, None, 2, 1, None, None, 0.0, 0.0);
        tree.add_child(root, group);
        tree.set_collapsed(group);
        let (w, _) = lay_out(&mut tree, root);

        assert_eq!(w, 2.0 + 50.0 + 2.0);
        let cells = tree.nodes_with_role(TableRole::Cell);
        assert_eq!(x_and_width(&tree, cells[2]), (2.0, 50.0));
    }

    #[test]
    fn a_top_caption_stays_above_a_grid_with_a_collapsed_row() {
        let (mut tree, root) = MockTable::new(400.0)
            .spacing(0.0, 4.0)
            .caption(20.0, false)
            .body_row(vec![cell("a").padding(0.0).height(10.0)])
            .body_row(vec![cell("b").padding(0.0).height(30.0)])
            .into_tree();
        let rows = tree.nodes_with_role(TableRole::Row);
        tree.set_collapsed(rows[1]);
        let (_, h) = lay_out(&mut tree, root);

        assert_eq!(h, 20.0 + 4.0 + 10.0 + 4.0);
        assert_eq!(tree.position_in_table(rows[0]).y, 24.0);
        let caption = tree.nodes_with_role(TableRole::Caption)[0];
        assert_eq!(tree.layout(caption).expect("caption").position.y, 0.0);
    }
}
