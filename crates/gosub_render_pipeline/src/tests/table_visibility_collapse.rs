//! `visibility: collapse` on table rows and columns: the track drops out of the table, and a cell
//! spanning it clips its content to its border box (css-tables-3 §3.11, §5.4.1).

use std::sync::Arc;

use super::overflow_clip::{lay_out, state};
use crate::common::geo::Rect;
use crate::layering::layer::LayerList;
use crate::layouter::{ElementContext, LayoutElementId};
use crate::painter::commands::brush::Brush;
use crate::painter::commands::PaintCommand;
use crate::painter::Painter;

fn border_box(layers: &LayerList, id: LayoutElementId) -> Rect {
    layers
        .layout_tree
        .get_node_by_id(id)
        .expect("laid out")
        .box_model
        .border_box
}

/// CSS2 row-visibility-001: the collapsed row's place goes to the next one.
#[test]
fn a_collapsed_row_takes_no_space() {
    let (layers, [table, shown]) = lay_out(
        r#"<html><body><table id="t" style="border-spacing: 0">
          <tr style="visibility: collapse"><td style="padding: 0; width: 100px; height: 100px"></td></tr>
          <tr><td id="shown" style="padding: 0; width: 100px; height: 100px"></td></tr>
        </table></body></html>"#,
        ["t", "shown"],
    );
    let (table, shown) = (border_box(&layers, table), border_box(&layers, shown));
    assert_eq!(table.height, 100.0);
    assert_eq!(shown.y, table.y);
}

/// A collapsed column's width goes, its cell paints nothing, and a cell spanning it keeps its
/// content inside its border box.
#[test]
fn a_collapsed_column_drops_out_and_clips_the_cells_in_it() {
    let (layers, [table, collapsed, collapsed_child, after, after_child, span, span_child]) = lay_out(
        r#"<html><body><table id="t" style="border-spacing: 0">
          <col><col style="visibility: collapse"><col>
          <tr>
            <td style="padding: 0"><div style="width: 30px; height: 10px"></div></td>
            <td id="collapsed" style="padding: 0; background: red">
              <div id="collapsed-child" style="width: 40px; height: 10px"></div>
            </td>
            <td id="after" style="padding: 0"><div id="after-child" style="width: 50px; height: 10px"></div></td>
          </tr>
          <tr><td id="span" colspan="3" style="padding: 0">
            <div id="span-child" style="width: 120px; height: 10px"></div>
          </td></tr>
        </table></body></html>"#,
        [
            "t",
            "collapsed",
            "collapsed-child",
            "after",
            "after-child",
            "span",
            "span-child",
        ],
    );
    let table_box = border_box(&layers, table);
    assert_eq!(table_box.width, 80.0);
    assert_eq!(border_box(&layers, after).x - table_box.x, 30.0);

    let span_box = border_box(&layers, span);
    assert_eq!(span_box.width, 80.0);
    assert_eq!(layers.clip(span_child), Some(span_box));
    assert_eq!(layers.clip(after_child), None);

    let clip = layers
        .clip(collapsed_child)
        .expect("the collapsed cell's content is clipped");
    assert_eq!((clip.width, clip.height), (0.0, 0.0));
    let painter = Painter::new(Arc::clone(&layers), None);
    let paints = painter.paint_element(collapsed, &state());
    assert!(
        !paints
            .iter()
            .any(|command| matches!(command, PaintCommand::Rectangle(_))),
        "nothing of the collapsed cell is painted: {paints:?}"
    );
}

/// Under `border-collapse` a cell left with no visible column paints none of its borders. The
/// conflicts are still resolved over the whole grid, so the cell next to it paints its half of
/// the line they share in the collapsed cell's winning style.
#[test]
fn a_collapsed_cell_paints_none_of_its_collapsed_borders() {
    let (layers, [table, beside]) = lay_out(
        r#"<html><body><table id="t" style="border-collapse: collapse">
          <col><col style="visibility: collapse">
          <tr>
            <td id="beside" style="border: 1px solid blue; padding: 0"><div style="width: 30px; height: 10px"></div></td>
            <td style="border: 1px solid blue; border-left: 3px solid rgb(255, 0, 0); padding: 0">
              <div style="width: 30px; height: 10px"></div>
            </td>
          </tr>
        </table></body></html>"#,
        ["t", "beside"],
    );
    // The table's node has two layout elements, the table and its border overlay.
    let tree = &layers.layout_tree;
    let table_node = tree.get_node_by_id(table).expect("laid out").dom_node_id;
    let overlay = tree
        .arena
        .values()
        .find(|el| el.dom_node_id == table_node && matches!(el.context, ElementContext::TableBorderOverlay(_)))
        .expect("a collapsed table has a border overlay")
        .id;
    let painter = Painter::new(Arc::clone(&layers), None);
    let red: Vec<Rect> = painter
        .paint_element(overlay, &state())
        .into_iter()
        .filter_map(|command| match command {
            PaintCommand::Rectangle(r) => Some(r),
            _ => None,
        })
        .filter(|r| {
            r.border()
                .brushes()
                .iter()
                .any(|b| matches!(b, Brush::Solid(c) if c.r8() == 255 && c.g8() == 0 && c.b8() == 0))
        })
        .map(|r| r.rect())
        .collect();
    let beside_box = border_box(&layers, beside);
    assert!(!red.is_empty(), "the shared line is painted by the cell beside it");
    // Painted rects snap to device pixels.
    let beside_right = (beside_box.x + beside_box.width).ceil();
    assert!(
        red.iter().all(|r| r.x + r.width <= beside_right),
        "only inside the cell beside it, {beside_box:?}: {red:?}"
    );
}

/// A cell spanning a collapsed row clips at its border box, outside its padding and border.
#[test]
fn a_rowspan_into_a_collapsed_row_clips_at_its_border_box() {
    let (layers, [span, child]) = lay_out(
        r#"<html><body><table style="border-spacing: 0">
          <tr>
            <td id="span" rowspan="2" style="padding: 5px; border: 6px solid blue; vertical-align: top">
              <div id="child" style="width: 50px; height: 200px"></div>
            </td>
            <td style="padding: 0"><div style="width: 10px; height: 30px"></div></td>
          </tr>
          <tr style="visibility: collapse"><td style="padding: 0"><div style="height: 300px"></div></td></tr>
        </table></body></html>"#,
        ["span", "child"],
    );
    let span_box = border_box(&layers, span);
    assert_eq!(span_box.height, 30.0, "the visible row only");
    assert_eq!(layers.clip(child), Some(span_box));
}

/// The cells of a collapsed row do not make the page any taller.
#[test]
fn a_collapsed_rows_cells_do_not_extend_the_page() {
    let (layers, []) = lay_out(
        r#"<html><body style="margin: 0"><table style="border-spacing: 0">
          <tr style="visibility: collapse"><td style="padding: 0"><div style="width: 10px; height: 2000px"></div></td></tr>
          <tr><td style="padding: 0"><div style="height: 10px"></div></td></tr>
        </table></body></html>"#,
        [],
    );
    assert!(layers.layout_tree.root_dimension.height < 700.0);
}

/// What a cell spanning a collapsed row no longer shows does not make the page any taller.
#[test]
fn a_clipped_spanning_cell_does_not_extend_the_page() {
    // The rows share the 2000px as if both were visible, so the visible one keeps about half.
    let (layers, [table]) = lay_out(
        r#"<html><body style="margin: 0"><table id="t" style="border-spacing: 0">
          <tr><td rowspan="2" style="padding: 0; vertical-align: top"><div style="width: 10px; height: 2000px"></div></td>
            <td style="padding: 0"><div style="height: 10px"></div></td></tr>
          <tr style="visibility: collapse"><td style="padding: 0"></td></tr>
        </table></body></html>"#,
        ["t"],
    );
    let table = border_box(&layers, table);
    assert!(table.height < 2000.0);
    assert_eq!(layers.layout_tree.root_dimension.height, table.y + table.height);
}

/// A table nested in a cell of a collapsed row takes no room in the outer table.
#[test]
fn a_nested_table_in_a_collapsed_row_takes_no_space() {
    let (layers, [outer]) = lay_out(
        r#"<html><body><table id="outer" style="border-spacing: 0">
          <tr style="visibility: collapse"><td style="padding: 0">
            <table><tr><td style="height: 50px">nested</td></tr></table>
          </td></tr>
          <tr><td style="padding: 0"><div style="height: 10px"></div></td></tr>
        </table></body></html>"#,
        ["outer"],
    );
    assert_eq!(border_box(&layers, outer).height, 10.0);
}

/// Three 40px boxes: one 10px line in 120px or more, two or three lines below that.
const WRAPS_BELOW_120PX: &str = r#"<div style="display: flex; flex-wrap: wrap">
  <div style="width: 40px; height: 10px"></div><div style="width: 40px; height: 10px"></div>
  <div style="width: 40px; height: 10px"></div></div>"#;

/// A table in a cell spanning a collapsed column is laid out in the width the cell had with
/// every column visible, like the rest of the cell's content: it does not reflow, and the outer
/// table does not grow from it. The same page with nothing collapsed gives the expected boxes.
#[test]
fn a_nested_table_in_a_spanning_cell_keeps_the_width_it_had() {
    // Outer table style, cell style, nested table style, then the nested table's width.
    for (table_style, cell_style, nested_style, width) in [
        ("border-spacing: 0", "padding: 0", "width: 100%", 150.0),
        (
            "border-spacing: 0",
            "padding: 5px; border: 3px solid black",
            "width: 100%",
            134.0,
        ),
        ("border-spacing: 0", "padding: 0", "width: 50%", 75.0),
        ("border-spacing: 4px", "padding: 0", "width: 100%", 158.0),
        (
            "border-collapse: collapse",
            "padding: 3px; border: 6px solid black",
            "width: 100%",
            138.0,
        ),
    ] {
        let page = |visibility: &str| {
            let html = format!(
                r#"<html><body style="margin: 0"><table id="t" style="{table_style}">
                  <col><col style="visibility: {visibility}"><col>
                  <tr><td style="padding: 0"><div style="width: 50px; height: 10px"></div></td>
                    <td style="padding: 0"><div style="width: 50px; height: 10px"></div></td>
                    <td style="padding: 0"><div style="width: 50px; height: 10px"></div></td></tr>
                  <tr><td id="span" colspan="3" style="{cell_style}">
                    <table id="n" style="border-spacing: 0; {nested_style}"><tr><td style="padding: 0">{WRAPS_BELOW_120PX}</td></tr></table>
                  </td></tr>
                </table></body></html>"#
            );
            let (layers, [table, span, nested]) = lay_out(&html, ["t", "span", "n"]);
            let (span, nested) = (border_box(&layers, span), border_box(&layers, nested));
            (
                border_box(&layers, table).height,
                span.width,
                nested.x - span.x,
                nested.width,
                nested.height,
            )
        };
        let case = format!("{table_style}; {cell_style}; {nested_style}");
        let (table_h, span_w, x, nested_w, nested_h) = page("collapse");
        let (visible_table_h, visible_span_w, visible_x, _, visible_nested_h) = page("visible");
        assert!(span_w < visible_span_w, "{case}");
        assert_eq!(nested_w, width, "{case}");
        assert_eq!(
            (x, nested_h, table_h),
            (visible_x, visible_nested_h, visible_table_h),
            "{case}"
        );
    }
}

/// A table in a cell of a collapsed column keeps the column's width, so the row it is in does
/// not grow from it.
#[test]
fn a_nested_table_in_a_collapsed_column_does_not_make_its_row_taller() {
    let (layers, [table, nested]) = lay_out(
        &format!(
            r#"<html><body style="margin: 0"><table id="t" style="border-spacing: 0">
              <col><col style="visibility: collapse">
              <tr><td style="padding: 0"><div style="width: 50px; height: 5px"></div></td>
                <td style="padding: 0"><div style="width: 150px; height: 1px"></div>
                  <table id="n" style="border-spacing: 0; width: 100%"><tr><td style="padding: 0">{WRAPS_BELOW_120PX}</td></tr></table>
                </td></tr>
            </table></body></html>"#
        ),
        ["t", "n"],
    );
    assert_eq!(border_box(&layers, nested).width, 150.0);
    assert_eq!(border_box(&layers, table).height, 11.0);
}

/// A cell spanning a collapsed column is the containing block of its absolutely positioned
/// children at the size it had with every column visible: `right: 0` puts the box at that
/// right edge, out past the cell's clip (css-tables-3 §4.2).
#[test]
fn a_spanning_cell_is_a_containing_block_as_if_every_column_were_visible() {
    let (layers, [span, abs]) = lay_out(
        r#"<html><body style="margin: 0"><table style="border-spacing: 0">
          <col><col style="visibility: collapse"><col>
          <tr><td style="padding: 0"><div style="width: 50px; height: 10px"></div></td>
            <td style="padding: 0"><div style="width: 50px; height: 10px"></div></td>
            <td style="padding: 0"><div style="width: 50px; height: 10px"></div></td></tr>
          <tr><td id="span" colspan="3" style="position: relative; padding: 0; height: 20px">
            <div id="abs" style="position: absolute; right: 0; bottom: 0; width: 20px; height: 5px"></div>
          </td></tr>
        </table></body></html>"#,
        ["span", "abs"],
    );
    let span_box = border_box(&layers, span);
    assert_eq!(span_box.width, 100.0);
    let abs_box = border_box(&layers, abs);
    assert_eq!(abs_box.x, span_box.x + 150.0 - 20.0);
    assert_eq!(abs_box.y, span_box.y + span_box.height - 5.0);
    assert_eq!(layers.clip(abs), Some(span_box));
}

/// A spanning cell's padding box as a containing block is the as-if one: its border is not part
/// of it, its padding is.
#[test]
fn a_spanning_cells_containing_block_leaves_out_its_border() {
    let (layers, [span, abs]) = lay_out(
        r#"<html><body style="margin: 0"><table style="border-spacing: 0">
          <col><col style="visibility: collapse"><col>
          <tr><td style="padding: 0"><div style="width: 50px; height: 10px"></div></td>
            <td style="padding: 0"><div style="width: 50px; height: 10px"></div></td>
            <td style="padding: 0"><div style="width: 50px; height: 10px"></div></td></tr>
          <tr><td id="span" colspan="3" style="position: relative; padding: 4px; border: 2px solid black; height: 20px">
            <div id="abs" style="position: absolute; left: 0; right: 0; height: 5px"></div>
          </td></tr>
        </table></body></html>"#,
        ["span", "abs"],
    );
    let span = border_box(&layers, span);
    assert_eq!(span.width, 100.0);
    let abs = border_box(&layers, abs);
    assert_eq!((abs.x, abs.width), (span.x + 2.0, 150.0 - 4.0));
}

/// A cell spanning into a collapsed row is the containing block at its as-if height.
#[test]
fn a_rowspan_into_a_collapsed_row_is_a_containing_block_at_its_as_if_height() {
    let (layers, [span, bottom, full]) = lay_out(
        r#"<html><body style="margin: 0"><table style="border-spacing: 0"><tr>
          <td id="span" rowspan="2" style="position: relative; padding: 0; width: 60px">
            <div id="bottom" style="position: absolute; bottom: 0; width: 20px; height: 5px"></div>
            <div id="full" style="position: absolute; top: 0; left: 30px; width: 10px; height: 100%"></div>
          </td>
          <td style="padding: 0"><div style="width: 50px; height: 30px"></div></td></tr>
          <tr style="visibility: collapse"><td style="padding: 0"><div style="width: 50px; height: 40px"></div></td></tr>
        </table></body></html>"#,
        ["span", "bottom", "full"],
    );
    let span = border_box(&layers, span);
    assert_eq!(span.height, 30.0);
    assert_eq!(border_box(&layers, bottom).y, span.y + 70.0 - 5.0);
    assert_eq!(border_box(&layers, full).height, 70.0);
}

/// An absolutely positioned or fixed table sizes its columns in the width taffy gave it, as if
/// every column were visible, on both table passes: the same columns as the table with nothing
/// collapsed, less the collapsed one.
#[test]
fn an_out_of_flow_table_keeps_its_columns() {
    let table = |id: &str, collapse: &str, position: &str| {
        format!(
            r#"<table id="t-{id}" style="{position}; border-spacing: 0; padding: 3px; border: 2px solid black">
              <col><col style="visibility: {collapse}"><col>
              <tr><td id="{id}" style="padding: 0">aaa bbb ccc</td>
                <td style="padding: 0">aaa bbb ccc</td><td style="padding: 0">aaa bbb ccc</td></tr>
            </table>"#
        )
    };
    for position in [
        "position: absolute; left: 10px; top: 10px",
        "position: absolute; right: 10px; top: 10px",
        "position: absolute; left: 10px; right: 10px; top: 10px",
        "position: fixed; left: 10px; top: 10px",
    ] {
        let html = format!(
            r#"<html><body style="margin: 0"><div style="position: relative; height: 100px">{}</div><div style="position: relative; height: 100px">{}</div></body></html>"#,
            table("visible", "visible", position),
            table("narrowed", "collapse", position)
        );
        let (layers, [visible, narrowed, visible_table, narrowed_table]) =
            lay_out(&html, ["visible", "narrowed", "t-visible", "t-narrowed"]);
        let (visible, narrowed) = (border_box(&layers, visible), border_box(&layers, narrowed));
        assert_eq!(
            (narrowed.width, narrowed.height),
            (visible.width, visible.height),
            "{position}"
        );
        let one_column_less = border_box(&layers, visible_table).width - visible.width;
        assert_eq!(border_box(&layers, narrowed_table).width, one_column_less, "{position}");
    }
}

/// An absolutely positioned table with a collapsed column keeps the columns its text needs on
/// one line.
#[test]
fn an_out_of_flow_table_keeps_its_unwrapped_columns() {
    let (layers, [table, first]) = lay_out(
        r#"<html><body style="margin: 0"><table id="t" style="position: absolute; left: 0; top: 0; border-spacing: 0">
          <col><col style="visibility: collapse"><col>
          <tr><td id="first" style="padding: 0">aaa bbb ccc</td>
            <td style="padding: 0">aaa bbb ccc</td><td style="padding: 0">aaa bbb ccc</td></tr>
        </table></body></html>"#,
        ["t", "first"],
    );
    let (table, first) = (border_box(&layers, table), border_box(&layers, first));
    assert!((table.width - 2.0 * first.width).abs() < 0.01);
    assert_eq!(table.height, first.height);
    // One line: as tall as a cell of the same text with room to spare.
    let (layers, [single]) = lay_out(
        r#"<html><body style="margin: 0"><table style="border-spacing: 0"><tr>
          <td id="single" style="padding: 0">aaa bbb ccc</td></tr></table></body></html>"#,
        ["single"],
    );
    let single = border_box(&layers, single);
    assert_eq!((first.width, first.height), (single.width, single.height));
}
