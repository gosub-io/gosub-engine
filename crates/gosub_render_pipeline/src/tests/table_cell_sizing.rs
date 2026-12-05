//! Cell widths and what the boxes inside a cell resolve against (CSS 2 §17.5.2).

use super::overflow_clip::lay_out;
use crate::common::geo::Rect;
use crate::layering::layer::LayerList;
use crate::layouter::LayoutElementId;

fn border_box(layers: &LayerList, id: LayoutElementId) -> Rect {
    layers
        .layout_tree
        .get_node_by_id(id)
        .expect("laid out")
        .box_model
        .border_box
}

/// GOV.UK's search button: a `width: 1%` cell beside a greedy one. The cell is never narrower
/// than its content (CSS 2 §17.5.2.2), and the fixed-width child keeps its own 50px.
#[test]
fn fixed_width_child_of_a_percentage_cell_keeps_its_width() {
    let (layers, [table, cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <div style="width: 630px">
            <div id="t" style="display: table; width: 100%">
              <div style="display: table-cell"><input style="width: 100%; height: 50px; border: 0; box-sizing: border-box"></div>
              <div id="c" style="display: table-cell; width: 1%">
                <span id="s" style="display: inline-block; width: 50px; height: 50px; background: #d2e2f1"></span>
              </div>
            </div>
          </div>
        </body></html>"#,
        ["t", "c", "s"],
    );
    let (table, cell, child) = (
        border_box(&layers, table),
        border_box(&layers, cell),
        border_box(&layers, child),
    );
    assert_eq!(table.width, 630.0);
    assert_eq!((child.width, child.height), (50.0, 50.0), "child {child:?}");
    assert_eq!(cell.width, 50.0, "cell {cell:?}");
    assert_eq!(cell.x + cell.width, 630.0, "cell {cell:?}");
    assert_eq!(child.x, cell.x, "child {child:?} cell {cell:?}");
}

/// The same with GOV.UK's own styles on top: a `<button>` that hides its label with
/// `overflow: hidden` and a large `text-indent`, in `position: relative` cells.
#[test]
fn hidden_label_button_in_a_percentage_cell_keeps_its_width() {
    let (layers, [cell, button]) = lay_out(
        r#"<html><body style="margin: 0">
          <div style="width: 630px">
            <div style="display: table; width: 100%">
              <div style="display: table-cell; position: relative"><input style="width: 100%; height: 50px; border: 0; box-sizing: border-box"></div>
              <div id="c" style="display: table-cell; width: 1%; position: relative">
                <button id="b" style="width: 50px; height: 50px; border: 0; padding: 0; margin: 0; overflow: hidden; text-indent: -5000px; position: relative">Search</button>
              </div>
            </div>
          </div>
        </body></html>"#,
        ["c", "b"],
    );
    let (cell, button) = (border_box(&layers, cell), border_box(&layers, button));
    assert_eq!((button.width, button.height), (50.0, 50.0), "button {button:?}");
    assert_eq!(cell.width, 50.0, "cell {cell:?}");
    assert_eq!(cell.x + cell.width, 630.0, "cell {cell:?}");
    assert_eq!(button.x, cell.x, "button {button:?} cell {cell:?}");
}

/// Captions are measured through the same re-layout as cells, at the width lattice gives them:
/// a block child of a `width: 40px` caption is 40px wide.
#[test]
fn caption_width_limits_its_content() {
    let (layers, [child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; border-spacing: 0">
            <caption style="width: 40px; padding: 0"><div id="d" style="width: 100%; height: 10px"></div></caption>
            <tr><td style="padding: 0">x</td></tr>
          </table>
        </body></html>"#,
        ["d"],
    );
    let child = border_box(&layers, child);
    assert_eq!(child.width, 40.0, "child {child:?}");
}

fn content_box(layers: &LayerList, id: LayoutElementId) -> Rect {
    layers
        .layout_tree
        .get_node_by_id(id)
        .expect("laid out")
        .box_model
        .content_box
}

/// The cell's width from lattice is a border box; a content-box cell's padding and border sit
/// inside it, so a `width: 100%` child fills the content box and no more.
#[test]
fn padded_cell_child_fills_the_content_box() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; border-spacing: 0">
            <tr><td id="c" style="padding: 10px; border: 5px solid black"><div id="d" style="width: 100%; height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (cell, inner, child) = (
        border_box(&layers, cell),
        content_box(&layers, cell),
        border_box(&layers, child),
    );
    assert_eq!(cell.width, 200.0, "cell {cell:?}");
    assert_eq!(inner.width, 170.0, "content {inner:?}");
    assert_eq!(
        (child.x, child.width),
        (inner.x, inner.width),
        "child {child:?} content {inner:?}"
    );
}

/// Percentage padding on a content-box cell: what is left between the paddings is the
/// child's, and it does not run past the cell's right edge.
#[test]
fn percentage_padding_cell_child_stays_inside_the_cell() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 100px; table-layout: fixed; border-spacing: 0">
            <tr><td id="c" style="padding: 0 50% 0 10%; border: 0"><div id="d" style="width: 100%; height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (cell, child) = (border_box(&layers, cell), border_box(&layers, child));
    assert_eq!(cell.width, 100.0, "cell {cell:?}");
    assert_eq!((child.x, child.width), (10.0, 40.0), "child {child:?}");
}

/// Collapsed borders: the cell keeps half of each boundary, and its content is what is left.
#[test]
fn collapsed_cell_child_fills_the_content_box() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; border-collapse: collapse">
            <tr><td id="c" style="padding: 0; border: 10px solid black"><div id="d" style="width: 100%; height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = (content_box(&layers, cell), border_box(&layers, child));
    assert_eq!(
        (child.x, child.width),
        (inner.x, inner.width),
        "child {child:?} content {inner:?}"
    );
}

/// A collapsed cell's content is laid out at the cell's content width on every table pass. A
/// form control keeps the width it was laid out at, and the next pass reads that back as the
/// cell's min-content, so the table stays at its own `width` only if the first pass got it right.
#[test]
fn collapsed_cell_control_keeps_the_table_at_its_width() {
    for sizing in ["content-box", "border-box"] {
        let (layers, [table, cell, input]) = lay_out(
            &format!(
                r#"<html><body style="margin: 0">
                  <table id="t" style="width: 300px; border-collapse: collapse">
                    <tr><td id="c" style="border: 10px solid; box-sizing: {sizing}"><input id="i" style="width: 100%; box-sizing: border-box"></td><td>y</td></tr>
                  </table>
                </body></html>"#
            ),
            ["t", "c", "i"],
        );
        let (table, inner, input) = (
            border_box(&layers, table),
            content_box(&layers, cell),
            border_box(&layers, input),
        );
        assert_eq!(table.width, 300.0, "{sizing}: table {table:?}");
        assert!(
            input.x == inner.x && (input.width - inner.width).abs() < 0.01,
            "{sizing}: input {input:?} content {inner:?}"
        );
    }
}

/// Pinning the width must leave the height alone: a content-box cell's `height` is still its
/// content height, so a `height: 100%` child is that tall.
#[test]
fn pinned_width_keeps_a_content_box_height() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; border-spacing: 0">
            <tr><td id="c" style="height: 100px; padding: 10px"><div id="d" style="height: 100%"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = (content_box(&layers, cell), border_box(&layers, child));
    assert_eq!(child.height, 100.0, "child {child:?} content {inner:?}");
}

/// The same for a `border-box` cell: its padding and border stay inside the width lattice gave it.
#[test]
fn border_box_cell_child_fills_the_content_box() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; border-spacing: 0">
            <tr><td id="c" style="box-sizing: border-box; height: 100px; padding: 10px; border: 5px solid black"><div id="d" style="width: 100%; height: 100%"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (cell, inner, child) = (
        border_box(&layers, cell),
        content_box(&layers, cell),
        border_box(&layers, child),
    );
    assert_eq!((cell.width, cell.height), (200.0, 100.0), "cell {cell:?}");
    assert_eq!(
        (child.x, child.width, child.height),
        (inner.x, inner.width, 70.0),
        "child {child:?} content {inner:?}"
    );
}

/// The cell's padding box and its content as one: `(content x, content width)` of the cell and
/// `(x, width)` of the child, which fills it.
fn cell_and_child(layers: &LayerList, cell: LayoutElementId, child: LayoutElementId) -> ((f64, f64), (f64, f64)) {
    let (inner, child) = (content_box(layers, cell), border_box(layers, child));
    ((inner.x, inner.width), (child.x, child.width))
}

/// Percentage padding on a cell resolves against the table's grid, and the cell's own content
/// box agrees with where its child is laid out: 10% and 50% of 100px.
#[test]
fn percentage_padding_gives_the_cell_its_content_box() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 100px; table-layout: fixed; border-spacing: 0">
            <tr><td id="c" style="padding: 0 50% 0 10%; border: 0"><div id="d" style="width: 100%; height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = cell_and_child(&layers, cell, child);
    assert_eq!(inner, (10.0, 40.0), "content");
    assert_eq!(child, inner, "child");
}

/// Not against the cell's own width: in a 200px table a 100px cell's 10% is 20px.
#[test]
fn percentage_padding_is_of_the_table_not_the_cell() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; table-layout: fixed; border-spacing: 0">
            <tr><td style="padding: 0"></td><td id="c" style="padding: 0 0 0 10%; border: 0"><div id="d" style="height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = cell_and_child(&layers, cell, child);
    assert_eq!(inner, (120.0, 80.0), "content");
    assert_eq!(child, inner, "child");
}

/// The gutters at the table's edges are not part of what the percentage is of: in a 120px table
/// with 10px border-spacing that is the 100px between them, as Blink and Gecko have it (WPT
/// css-tables/tentative/padding-percentage.html).
#[test]
fn percentage_padding_leaves_out_the_outer_border_spacing() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 120px; table-layout: fixed; border-spacing: 10px 0">
            <tr><td id="c" style="padding: 0 0 0 10%; border: 0"><div id="d" style="height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = cell_and_child(&layers, cell, child);
    assert_eq!(inner, (20.0, 90.0), "content");
    assert_eq!(child, inner, "child");
}

/// The table's own border and padding are not part of the grid: a 100px border-box table with
/// 5px borders and 10px padding has a 70px grid, and 10% of that is 7px.
#[test]
fn percentage_padding_leaves_out_the_tables_edges() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 100px; table-layout: fixed; border-spacing: 0; border: 5px solid; padding: 10px">
            <tr><td id="c" style="padding: 0 0 0 10%; border: 0"><div id="d" style="height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = cell_and_child(&layers, cell, child);
    assert_eq!(inner, (22.0, 63.0), "content");
    assert_eq!(child, inner, "child");
}

/// Under `border-collapse` the outer border halves are the table's border: 10px borders leave a
/// 190px grid, 10% is 19px, and the cell keeps 5px of each border.
#[test]
fn percentage_padding_in_a_collapsed_table() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; table-layout: fixed; border-collapse: collapse">
            <tr><td id="c" style="padding: 0 0 0 10%; border: 10px solid black"><div id="d" style="height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = cell_and_child(&layers, cell, child);
    assert_eq!(inner, (29.0, 161.0), "content");
    assert_eq!(child, inner, "child");
}

/// Vertical percentage padding is of the table's width too, and it makes the row taller.
#[test]
fn vertical_percentage_padding_grows_the_row() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 100px; table-layout: fixed; border-spacing: 0">
            <tr><td id="c" style="padding: 10% 0 0 0; border: 0; vertical-align: top"><div id="d" style="height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (outer, inner, child) = (
        border_box(&layers, cell),
        content_box(&layers, cell),
        border_box(&layers, child),
    );
    assert_eq!(outer.height, 20.0, "cell {outer:?}");
    assert_eq!(inner.y, outer.y + 10.0, "content {inner:?}");
    assert_eq!(child.y, inner.y, "child {child:?}");
}

/// A `border-box` cell keeps its percentage padding inside its own height: 20px a side of a
/// 200px table leaves 160 x 60 of a 100px tall cell.
#[test]
fn percentage_padding_on_a_border_box_cell() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; table-layout: fixed; border-spacing: 0">
            <tr><td id="c" style="box-sizing: border-box; height: 100px; padding: 10%; border: 0"><div id="d" style="width: 100%; height: 100%"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = (content_box(&layers, cell), border_box(&layers, child));
    assert_eq!((inner.width, inner.height), (160.0, 60.0), "content {inner:?}");
    assert_eq!(
        (child.x, child.y, child.width, child.height),
        (inner.x, inner.y, inner.width, inner.height),
        "child {child:?}"
    );
}

/// A cell spanning two columns resolves against the whole grid as well.
#[test]
fn percentage_padding_on_a_spanning_cell() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; table-layout: fixed; border-spacing: 0">
            <tr><td style="padding: 0"></td><td style="padding: 0"></td></tr>
            <tr><td id="c" colspan="2" style="padding: 0 0 0 10%; border: 0"><div id="d" style="height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = cell_and_child(&layers, cell, child);
    assert_eq!(inner, (20.0, 180.0), "content");
    assert_eq!(child, inner, "child");
}

/// The same under `table-layout: auto`. The padding adds nothing to the column's intrinsic
/// width, so the two empty columns share the table equally.
#[test]
fn percentage_padding_in_an_auto_table() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; border-spacing: 0">
            <tr><td id="c" style="padding: 0 0 0 10%; border: 0"><div id="d" style="height: 10px"></div></td><td style="padding: 0"></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let outer = border_box(&layers, cell);
    let (inner, child) = cell_and_child(&layers, cell, child);
    assert_eq!(outer.width, 100.0, "cell {outer:?}");
    assert_eq!(inner, (20.0, 80.0), "content");
    assert_eq!(child, inner, "child");
}

/// An auto-width table is as wide as the cell's content; the percentage padding then takes half
/// of that, and the child overflows the cell rather than widening the table.
#[test]
fn percentage_padding_does_not_widen_an_auto_width_table() {
    let (layers, [table, cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <div style="width: 300px">
            <table id="t" style="border-spacing: 0">
              <tr><td id="c" style="padding: 0 0 0 50%; border: 0"><div id="d" style="width: 50px; height: 10px"></div></td></tr>
            </table>
          </div>
        </body></html>"#,
        ["t", "c", "d"],
    );
    let (table, inner, child) = (
        border_box(&layers, table),
        content_box(&layers, cell),
        border_box(&layers, child),
    );
    assert_eq!(table.width, 50.0, "table {table:?}");
    assert_eq!((inner.x, inner.width), (25.0, 25.0), "content {inner:?}");
    assert_eq!(child.x, inner.x, "child {child:?}");
}

/// A cell's `height` is its content box: percentage padding on top makes it taller, and
/// `vertical-align: middle` centres the child in what is left below the padding.
#[test]
fn percentage_padding_with_a_height_and_middle_alignment() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 100px; table-layout: fixed; border-spacing: 0">
            <tr><td id="c" style="height: 100px; padding: 10% 0 0 0; border: 0; vertical-align: middle"><div id="d" style="height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (outer, inner, child) = (
        border_box(&layers, cell),
        content_box(&layers, cell),
        border_box(&layers, child),
    );
    assert_eq!(outer.height, 110.0, "cell {outer:?}");
    assert_eq!((inner.y, inner.height), (10.0, 100.0), "content {inner:?}");
    assert_eq!(child.y, 55.0, "child {child:?}");
}

/// A caption's percentage padding resolves against the table's border box, as its margins do.
#[test]
fn percentage_padding_on_a_caption() {
    let (layers, [caption, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; border-spacing: 0">
            <caption id="c" style="padding: 0 0 0 10%"><div id="d" style="height: 10px"></div></caption>
            <tr><td style="padding: 0">x</td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = cell_and_child(&layers, caption, child);
    assert_eq!(inner, (20.0, 180.0), "content");
    assert_eq!(child, inner, "child");
}

/// Also when the caption has margins and so is narrower than the table: 10% is still of 200px.
/// Only the child's x: its width comes out 50px short with a pixel padding as well, the caption's
/// margin being taken off twice in its re-layout.
#[test]
fn percentage_padding_on_a_caption_with_a_margin() {
    let (layers, [caption, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; border-spacing: 0">
            <caption id="c" style="margin-left: 50px; padding: 0 0 0 10%"><div id="d" style="height: 10px"></div></caption>
            <tr><td style="padding: 0">x</td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = cell_and_child(&layers, caption, child);
    assert_eq!(inner, (70.0, 130.0), "content");
    assert_eq!(child.0, inner.0, "child");
}

/// The gutter between two columns is part of it: 50% of the 210px between the outer gutters is
/// 105px.
#[test]
fn percentage_padding_counts_the_inner_border_spacing() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 230px; table-layout: fixed; border-spacing: 10px 0">
            <tr><td style="padding: 0"></td><td id="c" style="padding: 0 0 0 50%; border: 0"><div id="d" style="height: 10px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (outer, inner) = (border_box(&layers, cell), content_box(&layers, cell));
    assert_eq!(outer.x, 120.0, "cell {outer:?}");
    assert_eq!(inner.x, 225.0, "content {inner:?}");
    assert_eq!(border_box(&layers, child).x, inner.x, "child");
}

/// The first case of WPT css-tables/tentative/padding-percentage.html: an auto table as wide as
/// a 100px child plus its outer gutters, where `padding-left: 100%` is the 100px between them.
#[test]
fn percentage_padding_of_an_auto_table_is_of_its_columns() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="border-spacing: 10px 0; margin-left: -110px">
            <tr><td id="c" style="padding: 0 0 0 100%; border: 0"><div id="d" style="width: 100px; height: 25px"></div></td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = (content_box(&layers, cell), border_box(&layers, child));
    assert_eq!(inner.x, 0.0, "content {inner:?}");
    assert_eq!(child.x, 0.0, "child {child:?}");
}

/// A caption's percentages are of the table's border box, its border and padding included:
/// 10% of 200 is 20, not 10% of the 170px inside them.
#[test]
fn percentage_padding_on_a_caption_counts_the_tables_border_and_padding() {
    let (layers, [caption, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; border-spacing: 0; border: 5px solid; padding: 10px">
            <caption id="c" style="caption-side: bottom; padding: 0 0 0 10%"><div id="d" style="height: 10px"></div></caption>
            <tr><td style="padding: 0">x</td></tr>
          </table>
        </body></html>"#,
        ["c", "d"],
    );
    let (inner, child) = cell_and_child(&layers, caption, child);
    assert_eq!(inner, (20.0, 180.0), "content");
    assert_eq!(child, inner, "child");
}

/// A cell holding a table is not laid out again, so its content stays where the first pass put
/// it; it moves with the padding lattice gives the cell. Here 10% of the 200px outer table.
#[test]
fn percentage_padding_around_a_nested_table() {
    let (layers, [cell, nested]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; table-layout: fixed; border-spacing: 0">
            <tr><td style="padding: 0; width: 70px"></td><td id="c" style="padding: 10% 0 0 10%; border: 0">
              <table id="n" style="width: 30px; border-spacing: 0"><tr><td style="padding: 0; height: 13px"></td></tr></table>
            </td></tr>
          </table>
        </body></html>"#,
        ["c", "n"],
    );
    let (inner, nested) = (content_box(&layers, cell), border_box(&layers, nested));
    assert_eq!((inner.x, inner.y), (90.0, 20.0), "content {inner:?}");
    assert_eq!((nested.x, nested.y), (inner.x, inner.y), "nested {nested:?}");
}

/// The same in an auto-width outer table, where the first pass resolved the percentage against
/// the page rather than the 30px table: 10% of 30 is 3.
#[test]
fn percentage_padding_around_a_nested_table_in_an_auto_width_table() {
    let (layers, [cell, nested]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="border-spacing: 0">
            <tr><td id="c" style="padding: 10% 0 0 10%; border: 0">
              <table id="n" style="width: 30px; border-spacing: 0"><tr><td style="padding: 0; height: 13px"></td></tr></table>
            </td></tr>
          </table>
        </body></html>"#,
        ["c", "n"],
    );
    let (inner, nested) = (content_box(&layers, cell), border_box(&layers, nested));
    assert_eq!((inner.x, inner.y), (3.0, 3.0), "content {inner:?}");
    assert_eq!((nested.x, nested.y), (inner.x, inner.y), "nested {nested:?}");
}

/// And under `border-collapse`, where the cell's border also differs from the first pass.
#[test]
fn percentage_padding_around_a_nested_table_in_a_collapsed_table() {
    let (layers, [cell, nested]) = lay_out(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; table-layout: fixed; border-collapse: collapse">
            <tr><td id="c" style="padding: 10% 0 0 10%; border: 10px solid black">
              <table id="n" style="width: 30px; border-spacing: 0"><tr><td style="padding: 0; height: 13px"></td></tr></table>
            </td></tr>
          </table>
        </body></html>"#,
        ["c", "n"],
    );
    let (inner, nested) = (content_box(&layers, cell), border_box(&layers, nested));
    assert_eq!((inner.x, inner.y), (29.0, 29.0), "content {inner:?}");
    assert_eq!((nested.x, nested.y), (inner.x, inner.y), "nested {nested:?}");
}

/// A caption wider than its table widens it by its content alone: its percentage padding counts
/// as zero there, and then takes half of the 150px table.
#[test]
fn percentage_padding_does_not_widen_a_table_for_its_caption() {
    let (layers, [table, caption, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table id="t" style="width: 100px; border-spacing: 0">
            <caption id="c" style="padding: 0 0 0 50%"><div id="d" style="width: 150px; height: 10px"></div></caption>
            <tr><td style="padding: 0">x</td></tr>
          </table>
        </body></html>"#,
        ["t", "c", "d"],
    );
    let (table, inner, child) = (
        border_box(&layers, table),
        content_box(&layers, caption),
        border_box(&layers, child),
    );
    assert_eq!(table.width, 150.0, "table {table:?}");
    assert_eq!((inner.x, inner.width), (75.0, 75.0), "content {inner:?}");
    assert_eq!(child.x, inner.x, "child {child:?}");
}

/// The caption's border box and that of its `width: 100%` child, in a 200px table whose own
/// style starts with `table`.
fn caption_and_child(table: &str, caption: &str) -> (Rect, Rect) {
    let html = format!(
        r#"<html><body style="margin: 0">
          <table style="width: 200px; {table}">
            <caption id="c" style="{caption}"><div id="d" style="width: 100%; height: 10px"></div></caption>
            <tr><td style="padding: 0">x</td></tr>
          </table>
        </body></html>"#
    );
    let (layers, [caption, child]) = lay_out(&html, ["c", "d"]);
    (border_box(&layers, caption), border_box(&layers, child))
}

/// A caption is a block in the table wrapper (CSS 2 §17.4): its box is as wide as its own
/// `width`, at the wrapper's left edge, whichever side it is on and however the table is drawn.
#[test]
fn caption_box_takes_the_captions_width() {
    for table in [
        "border-spacing: 0",
        "border-spacing: 10px",
        "border-spacing: 0; border: 5px solid; padding: 10px",
        "border-collapse: collapse; border: 4px solid",
    ] {
        for side in ["top", "bottom"] {
            let (caption, child) = caption_and_child(table, &format!("width: 40px; padding: 0; caption-side: {side}"));
            assert_eq!(
                (caption.x, caption.width),
                (0.0, 40.0),
                "{table}, {side}: caption {caption:?}"
            );
            assert_eq!((child.x, child.width), (0.0, 40.0), "{table}, {side}: child {child:?}");
        }
    }

    let (caption, _) = caption_and_child("border-spacing: 0", "padding: 0");
    assert_eq!(caption.width, 200.0, "an auto width fills the wrapper: {caption:?}");
}

/// The caption's `width` is in its own `box-sizing`.
#[test]
fn caption_width_is_in_its_own_box_sizing() {
    let (caption, child) = caption_and_child("border-spacing: 0", "width: 40px; padding: 5px; border: 2px solid");
    assert_eq!(caption.width, 54.0, "content-box: {caption:?}");
    assert_eq!((child.x, child.width), (7.0, 40.0), "child {child:?}");

    let (caption, child) = caption_and_child("border-spacing: 0", "width: 40px; padding: 5px; box-sizing: border-box");
    assert_eq!(caption.width, 40.0, "border-box: {caption:?}");
    assert_eq!((child.x, child.width), (5.0, 30.0), "child {child:?}");
}

/// A percentage width resolves against the wrapper, which is as wide as the table, margins or not.
#[test]
fn caption_percentage_width_resolves_against_the_table() {
    let (caption, child) = caption_and_child("border-spacing: 0", "width: 25%; padding: 0");
    assert_eq!(caption.width, 50.0, "caption {caption:?}");
    assert_eq!(child.width, 50.0, "child {child:?}");

    let (caption, child) = caption_and_child("border-spacing: 0", "width: 50%; margin: 0 10px; padding: 0");
    assert_eq!((caption.x, caption.width), (10.0, 100.0), "caption {caption:?}");
    assert_eq!((child.x, child.width), (10.0, 100.0), "child {child:?}");
}

/// A caption's percentage padding is of the wrapper, as its width is, and comes on top of a
/// content-box `width`: 10% of 200 is 20 on each side.
#[test]
fn caption_percentage_padding_is_outside_its_width() {
    let cases = [
        ("width: 40px; padding: 0 10%", 80.0, 20.0, 40.0),
        (
            "width: 100px; box-sizing: border-box; padding: 0 10%",
            100.0,
            20.0,
            60.0,
        ),
        ("padding: 0 10%", 200.0, 20.0, 160.0),
    ];
    for (style, width, child_x, child_width) in cases {
        let (caption, child) = caption_and_child("border-spacing: 0", style);
        assert_eq!((caption.x, caption.width), (0.0, width), "{style}: caption {caption:?}");
        assert_eq!(
            (child.x, child.width),
            (child_x, child_width),
            "{style}: child {child:?}"
        );
    }
}

/// `min-width` and `max-width` limit the caption's box and the width its content gets
/// (CSS 2 §10.4).
#[test]
fn caption_min_and_max_width_limit_its_box() {
    let (caption, child) = caption_and_child("border-spacing: 0", "max-width: 60px; padding: 0");
    assert_eq!(caption.width, 60.0, "max-width: {caption:?}");
    assert_eq!(child.width, 60.0, "max-width child {child:?}");

    let (caption, child) = caption_and_child("border-spacing: 0", "width: 40px; min-width: 120px; padding: 0");
    assert_eq!(caption.width, 120.0, "min-width: {caption:?}");
    assert_eq!(child.width, 120.0, "min-width child {child:?}");
}

/// Auto margins place a narrow caption in the wrapper as they would a block (CSS 2 §10.3.3).
#[test]
fn caption_auto_margins_place_it_in_the_wrapper() {
    let cases = [
        ("width: 40px; margin: 0 auto; padding: 0", 80.0, 40.0, 80.0),
        ("width: 40px; margin-left: auto; padding: 0", 160.0, 40.0, 160.0),
        ("width: 40px; margin-left: 10px; padding: 0", 10.0, 40.0, 10.0),
        (
            "width: 40px; margin: 0 auto; padding: 5px; border: 5px solid",
            70.0,
            60.0,
            80.0,
        ),
        ("max-width: 50%; margin: 0 auto; padding: 0", 50.0, 100.0, 50.0),
    ];
    for (style, x, width, child_x) in cases {
        let (caption, child) = caption_and_child("border-spacing: 0", style);
        assert_eq!((caption.x, caption.width), (x, width), "{style}: caption {caption:?}");
        assert_eq!(child.x, child_x, "{style}: child {child:?}");
    }
}

/// A `calc()` margin mixing a length and a percentage is laid out as though it were not declared
/// (0, as taffy does), not as `auto`: it neither moves the caption nor takes part in centring it.
#[test]
fn caption_calc_margins_are_not_auto() {
    let cases = [
        ("width: 40px; margin-left: calc(10px + 5%); padding: 0", 0.0),
        (
            "width: 40px; margin-left: calc(10px + 5%); margin-right: auto; padding: 0",
            0.0,
        ),
        (
            "width: 40px; margin-left: auto; margin-right: calc(10px + 5%); padding: 0",
            160.0,
        ),
    ];
    for (style, x) in cases {
        let (caption, child) = caption_and_child("border-spacing: 0", style);
        assert_eq!((caption.x, caption.width), (x, 40.0), "{style}: caption {caption:?}");
        assert_eq!(child.x, x, "{style}: child {child:?}");
    }
}

/// An auto-width caption fills the wrapper less its margins, and its content gets that width.
#[test]
fn caption_content_fills_its_box_inside_the_margins() {
    let (caption, child) = caption_and_child("border-spacing: 0", "margin: 0 10px; padding: 0");
    assert_eq!((caption.x, caption.width), (10.0, 180.0), "caption {caption:?}");
    assert_eq!((child.x, child.width), (10.0, 180.0), "child {child:?}");
}

/// Percentage padding wider than the cell leaves it no content width: the content box is empty
/// where the child is, not negative.
#[test]
fn percentage_padding_wider_than_the_cell_leaves_an_empty_content_box() {
    let cases = [
        (
            "width: 100px; table-layout: fixed; border-spacing: 0",
            "padding: 0 60%; border: 0",
            60.0,
        ),
        ("width: 100px; border-spacing: 0", "padding: 0 60%; border: 0", 60.0),
        (
            "width: 100px; border-spacing: 0",
            "padding: 0 60%; border: 5px solid",
            65.0,
        ),
        (
            "width: 100px; border-collapse: collapse",
            "padding: 0 60%; border: 5px solid",
            62.0,
        ),
    ];
    for (table, cell, x) in cases {
        let (layers, [cell_id, child]) = lay_out(
            &format!(
                r#"<html><body style="margin: 0">
                  <table style="{table}"><tr><td id="c" style="{cell}"><div id="d" style="height: 10px"></div></td></tr></table>
                </body></html>"#
            ),
            ["c", "d"],
        );
        let (inner, child) = (content_box(&layers, cell_id), border_box(&layers, child));
        assert_eq!((inner.x, inner.width), (x, 0.0), "{table} / {cell}: content {inner:?}");
        assert_eq!((child.x, child.width), (x, 0.0), "{table} / {cell}: child {child:?}");
    }
}

/// A percentage cell or column of an auto-width table is a share of the table, which widens to
/// give it that share, not a share of the containing block; in flow and absolutely positioned,
/// where the room left by an inset caps the table.
#[test]
fn a_percentage_column_is_a_share_of_an_auto_table() {
    let (layers, [in_flow, in_flow_cell, abspos, inset, col, alone, cb, right, capped]) = lay_out(
        r#"<html><style>
          body { margin: 0 }
          table { border-spacing: 0 }
          td { padding: 0; line-height: 0 }
          span { display: inline-block; width: 60px; height: 10px }
          .cb { position: relative; width: 200px; height: 30px; margin-left: 100px }
          .cb table { position: absolute }
        </style><body>
          <div style="width: 200px"><table id="in-flow"><td id="in-flow-cell" style="width: 50%"><span></span></td><td><span></span></td></table></div>
          <div class="cb"><table id="abspos"><td style="width: 50%"><span></span></td><td><span></span></td></table></div>
          <div class="cb"><table id="inset" style="left: 100px"><td style="width: 50%"><span></span></td><td><span></span></td></table></div>
          <div class="cb"><table id="col" style="left: 100px"><col style="width: 50%"><col><td><span></span></td><td><span></span></td></table></div>
          <div class="cb"><table id="alone" style="left: 50px"><td style="width: 100%"><span></span></td></table></div>
          <div class="cb" id="cb"><table id="right" style="right: 50px"><td style="width: 100%"><span></span></td></table></div>
          <div class="cb"><table id="capped" style="left: 50px"><td style="width: 100%"><span></span></td><td><span></span></td></table></div>
        </body></html>"#,
        [
            "in-flow",
            "in-flow-cell",
            "abspos",
            "inset",
            "col",
            "alone",
            "cb",
            "right",
            "capped",
        ],
    );
    let width = |id| border_box(&layers, id).width;
    assert_eq!(width(in_flow), 120.0);
    assert_eq!(width(in_flow_cell), 60.0);
    assert_eq!(width(abspos), 120.0);
    assert_eq!(width(inset), 120.0);
    assert_eq!(width(col), 120.0);
    assert_eq!(width(alone), 60.0);
    let (cb, right) = (border_box(&layers, cb), border_box(&layers, right));
    assert_eq!((right.x, right.width), (cb.x + 90.0, 60.0), "right {right:?}");
    // A 100% column beside another one would widen the table without end: the room caps it.
    assert_eq!(width(capped), 150.0);
}
