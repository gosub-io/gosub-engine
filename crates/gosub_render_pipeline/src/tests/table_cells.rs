//! Cell sizing: min-content under an explicit width, a cell's `height` as a minimum, percentage
//! heights under a cell (css-tables-3 §3.10.6), a table's `overflow` and its captions, and
//! `empty-cells: hide` (§5.2).

use std::sync::Arc;

use super::overflow_clip::{clip, lay_out, lay_out_with_layouter, state};
use crate::common::geo::Rect;
use crate::layering::layer::LayerList;
use crate::layouter::LayoutElementId;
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

fn content_box(layers: &LayerList, id: LayoutElementId) -> Rect {
    layers
        .layout_tree
        .get_node_by_id(id)
        .expect("laid out")
        .box_model
        .content_box
}

/// A box with an explicit width is as wide as that in the cell's min-content, whatever it holds,
/// `width: 0` included.
#[test]
fn an_explicit_width_is_the_min_content_of_what_it_holds() {
    let (layers, [zero, fifty]) = lay_out(
        r#"<html><body>
          <table style="border-spacing: 0"><tr>
            <td id="zero" style="padding: 0"><div style="width: 0"><div style="width: 100px; height: 10px"></div></div></td>
          </tr></table>
          <table style="border-spacing: 0"><tr>
            <td id="fifty" style="padding: 0"><div style="width: 50px"><div style="width: 500px; height: 10px"></div></div></td>
          </tr></table>
        </body></html>"#,
        ["zero", "fifty"],
    );
    assert_eq!(border_box(&layers, zero).width, 0.0);
    assert_eq!(border_box(&layers, fifty).width, 50.0);
}

/// A table's `overflow` clips its grid, not its captions.
#[test]
fn table_overflow_does_not_clip_its_caption() {
    let (layers, [caption, inner]) = lay_out(
        r#"<html><body>
          <table style="overflow: hidden; border-spacing: 0">
            <caption id="caption" style="caption-side: bottom">caption</caption>
            <tr><td style="padding: 0"><div style="width: 50px; height: 50px">
              <div id="inner" style="width: 500px; height: 500px"></div>
            </div></td></tr>
          </table>
        </body></html>"#,
        ["caption", "inner"],
    );
    assert_eq!(clip(&layers, caption), None);
    assert!(clip(&layers, inner).is_some(), "the cells are clipped");
}

/// A generated caption gets no anonymous table, so it sits in the block, and the block's
/// `overflow` clips it.
#[test]
fn a_caption_outside_a_table_is_clipped() {
    let (layers, [block]) = lay_out(
        r#"<html><head><style>
          #block::before { content: "x"; display: table-caption; height: 100px }
        </style></head><body>
          <div id="block" style="overflow: hidden; height: 10px"></div>
        </body></html>"#,
        ["block"],
    );
    let before = layers.layout_tree.get_node_by_id(block).expect("laid out").children[0];
    assert!(clip(&layers, before).is_some());
}

/// A cell's `height` is a minimum: the row grows to the content, with or without `overflow`, and
/// `max-height` does not cap it.
#[test]
fn a_cell_height_is_a_minimum() {
    let (layers, [hidden, capped, short]) = lay_out(
        r#"<html><body>
          <table><tr><td id="hidden" style="height: 20px; overflow: hidden; padding: 0">
            <div style="height: 300px"></div>
          </td></tr></table>
          <table><tr><td id="capped" style="height: 20px; max-height: 20px; padding: 0">
            <div style="height: 300px"></div>
          </td></tr></table>
          <table><tr><td id="short" style="height: 40px; padding: 0">
            <div style="height: 10px"></div>
          </td></tr></table>
        </body></html>"#,
        ["hidden", "capped", "short"],
    );
    assert_eq!(border_box(&layers, hidden).height, 300.0);
    assert_eq!(border_box(&layers, capped).height, 300.0);
    assert_eq!(border_box(&layers, short).height, 40.0);
}

/// With a table height, a percentage height under a cell resolves against the cell's final
/// height, and the cell's own length height is what the percentage resolves against when the
/// row is sized.
#[test]
fn percentage_heights_resolve_against_the_cell() {
    let (layers, [cell, child, scroller_cell, scroller]) = lay_out(
        r#"<html><body>
          <div style="display: table; width: 150px; height: 100px">
            <div id="cell" style="display: table-cell; padding: 5px 0 10px">
              <div id="child" style="height: 100%"></div>
            </div>
          </div>
          <div id="scroller-cell" style="display: table-cell; width: 100px; height: 100px">
            <div id="scroller" style="overflow: auto; height: 100%"><div style="height: 200px"></div></div>
          </div>
        </body></html>"#,
        ["cell", "child", "scroller-cell", "scroller"],
    );
    let cell_content = content_box(&layers, cell);
    assert_eq!(border_box(&layers, cell).height, 100.0);
    assert_eq!(border_box(&layers, child).height, cell_content.height);
    assert_eq!(border_box(&layers, child).y, cell_content.y);

    assert_eq!(border_box(&layers, scroller_cell).height, 100.0);
    assert_eq!(border_box(&layers, scroller).height, 100.0);
}

/// Measured for the row, a percentage height under a cell counts as auto, and as 0 for a
/// scroller; the second pass resolves it against the row's height.
#[test]
fn percentage_heights_count_as_auto_for_the_row() {
    let (layers, [visible, visible_child, scroller, scroller_child]) = lay_out(
        r#"<html><body>
          <table><tr><td id="visible" style="height: 20px; overflow: hidden; padding: 0">
            <div id="visible-child" style="height: 100%"><div style="height: 300px"></div></div>
          </td></tr></table>
          <table><tr><td id="scroller" style="height: 20px; padding: 0">
            <div id="scroller-child" style="height: 100%; overflow: auto"><div style="height: 300px"></div></div>
          </td></tr></table>
        </body></html>"#,
        ["visible", "visible-child", "scroller", "scroller-child"],
    );
    assert_eq!(border_box(&layers, visible).height, 300.0);
    assert_eq!(border_box(&layers, visible_child).height, 300.0);
    assert_eq!(border_box(&layers, scroller).height, 20.0);
    assert_eq!(border_box(&layers, scroller_child).height, 20.0);
}

/// A percentage height on a line resolves against the cell's final height, not its `height`.
#[test]
fn a_percentage_height_on_a_line_resolves_against_the_row() {
    let (layers, [cell, item]) = lay_out(
        r#"<html><body>
          <table style="border-spacing: 0"><tr>
            <td id="cell" style="height: 20px; padding: 0"><span id="item" style="display: inline-block; width: 10px; height: 100%"></span></td>
            <td style="padding: 0"><div style="height: 100px"></div></td>
          </tr></table>
        </body></html>"#,
        ["cell", "item"],
    );
    assert_eq!(border_box(&layers, cell).height, 100.0);
    assert_eq!(border_box(&layers, item).height, 100.0);
}

/// A blank line from a `<br>` takes up room in the cell when it is aligned.
#[test]
fn a_blank_line_counts_when_a_cell_is_aligned() {
    let (layers, [one, two]) = lay_out(
        r#"<html><body>
          <table style="height: 100px; line-height: 10px"><tr>
            <td id="one" style="vertical-align: bottom; padding: 0"><div style="height: 0%"></div>x</td>
            <td id="two" style="vertical-align: bottom; padding: 0"><div style="height: 0%"></div>x<br><br></td>
          </tr></table>
        </body></html>"#,
        ["one", "two"],
    );
    let text_y = |cell| {
        let cell = layers.layout_tree.get_node_by_id(cell).expect("laid out");
        let text = cell.children[1];
        border_box(&layers, text).y
    };
    assert_eq!(text_y(one) - text_y(two), 10.0);
}

/// An absolutely positioned child takes up no room in the cell when it is aligned.
#[test]
fn an_absolutely_positioned_child_does_not_count_when_a_cell_is_aligned() {
    let (layers, [cell]) = lay_out(
        r#"<html><body>
          <table style="height: 100px; line-height: 10px; border-spacing: 0"><tr>
            <td id="cell" style="position: relative; vertical-align: bottom; padding: 0"><div style="height: 0%"></div>x<div style="position: absolute; top: 0; height: 300px"></div></td>
          </tr></table>
        </body></html>"#,
        ["cell"],
    );
    let el = layers.layout_tree.get_node_by_id(cell).expect("laid out");
    let text = border_box(&layers, el.children[1]);
    assert_eq!(
        text.y + 10.0,
        el.box_model.border_box.y + el.box_model.border_box.height
    );
}

/// An absolutely positioned child's percentage height resolves against the cell's final height
/// even where the cell's height does not count as specified; an in-flow one still behaves as auto.
#[test]
fn an_absolutely_positioned_percentage_height_resolves_against_the_cell() {
    let (layers, [cell, positioned, flow]) = lay_out(
        r#"<html><body>
          <table style="border-spacing: 0"><tr>
            <td id="cell" style="position: relative; padding: 0">
              <div style="height: 100px"></div>
              <div id="positioned" style="position: absolute; top: 0; width: 10px; height: 100%"></div>
              <div id="flow" style="height: 100%"><div style="height: 10px"></div></div>
            </td>
            <td style="padding: 0"><div style="height: 150px"></div></td>
          </tr></table>
        </body></html>"#,
        ["cell", "positioned", "flow"],
    );
    assert_eq!(border_box(&layers, cell).height, 150.0);
    assert_eq!(border_box(&layers, positioned).height, 150.0);
    assert_eq!(border_box(&layers, flow).height, 10.0);
}

/// A percentage table height counts as specified even where it behaves as auto (§3.10.6), so a
/// percentage child resolves against the cell's height from the first pass.
#[test]
fn a_percentage_table_height_makes_the_cell_height_specified() {
    let (layers, [cell, child]) = lay_out(
        r#"<html><body>
          <div style="display: table; height: 100%; width: 100px">
            <div id="cell" style="display: table-cell">
              <div id="child" style="height: 50%"><div style="height: 100px"></div></div>
            </div>
          </div>
        </body></html>"#,
        ["cell", "child"],
    );
    assert_eq!(border_box(&layers, cell).height, 100.0);
    assert_eq!(border_box(&layers, child).height, 50.0);
}

/// `empty-cells: hide` drops the background, borders, shadows and outline of an empty cell in the
/// separated borders model. Whitespace that collapses away and an absolutely positioned child leave a cell
/// empty, an `&nbsp;` does not; under `border-collapse: collapse` the property does nothing. The
/// borders model is the table's, whatever the cell's own `border-collapse`.
#[test]
fn empty_cells_hide_paints_nothing_for_an_empty_cell() {
    let (layers, [empty, spaces, positioned, nbsp, filled, collapsed, own_collapse, own_separate]) = lay_out(
        r#"<html><body>
          <table style="empty-cells: hide"><tr>
            <td id="empty" style="background: red; border: 2px solid red; box-shadow: 2px 2px red, inset 0 0 2px red; outline: 2px solid red; width: 10px; height: 10px"></td>
            <td id="spaces" style="background: red; width: 10px; height: 10px">  </td>
            <td id="positioned" style="background: red; width: 10px; height: 10px"><span style="position: absolute"></span></td>
            <td id="nbsp" style="background: green; width: 10px; height: 10px">&nbsp;</td>
            <td id="filled" style="background: green; width: 10px; height: 10px">x</td>
          </tr></table>
          <table style="empty-cells: hide; border-collapse: collapse"><tr>
            <td id="collapsed" style="background: green; width: 10px; height: 10px"></td>
          </tr></table>
          <table style="empty-cells: hide"><tr>
            <td id="own-collapse" style="border-collapse: collapse; background: red; width: 10px; height: 10px"></td>
          </tr></table>
          <table style="empty-cells: hide; border-collapse: collapse"><tbody><tr>
            <td id="own-separate" style="border-collapse: separate; background: green; width: 10px; height: 10px"></td>
          </tr></tbody></table>
        </body></html>"#,
        [
            "empty",
            "spaces",
            "positioned",
            "nbsp",
            "filled",
            "collapsed",
            "own-collapse",
            "own-separate",
        ],
    );
    let painter = Painter::new(Arc::clone(&layers), None);
    let paints_box = |id| {
        painter
            .paint_element(id, &state())
            .iter()
            .any(|command| matches!(command, PaintCommand::Rectangle(_)))
    };
    assert!(!paints_box(empty));
    assert!(!paints_box(spaces));
    assert!(!paints_box(positioned));
    assert!(paints_box(nbsp));
    assert!(paints_box(filled));
    assert!(paints_box(collapsed));
    assert!(!paints_box(own_collapse));
    assert!(paints_box(own_separate));
}

/// The cell's passes put back only the heights they set: a baseline shift made meanwhile stays
/// on the item's margin.
#[test]
fn a_baseline_shift_outlives_the_cell_passes() {
    let (layouter, _, _) = lay_out_with_layouter(
        r#"<html><body>
          <table style="height: 100px"><tr><td>
            <span style="display: inline-block; height: 100%"></span><span style="display: inline-block; height: 50%">x</span>
          </td></tr></table>
        </body></html>"#,
        [],
    );
    assert_eq!(layouter.stale_baseline_shifts(), []);
}

/// A cell that declares no `vertical-align` is on the baseline, its initial value: the first
/// lines of the row's cells line up. An HTML `<td>` inherits `middle` from its row, as the
/// user-agent sheet says, and a declared `top` keeps the cells' tops together.
#[test]
fn a_cell_without_vertical_align_is_on_the_baseline() {
    let row = |cell: &str| {
        format!(
            r#"<div style="display: table; border-spacing: 0; line-height: 1"><div style="display: table-row">
              <div id="small" style="display: table-cell; font-size: 10px; {cell}">x</div>
              <div id="big" style="display: table-cell; font-size: 30px; {cell}">x</div>
            </div></div>"#
        )
    };
    let text_top = |layers: &LayerList, id: LayoutElementId| {
        let el = layers.layout_tree.get_node_by_id(id).expect("laid out");
        border_box(layers, el.children[0]).y
    };
    for (cell, baseline) in [
        ("", true),
        ("vertical-align: baseline", true),
        ("vertical-align: top", false),
    ] {
        let (layers, [small, big]) = lay_out(&format!("<html><body>{}</body></html>", row(cell)), ["small", "big"]);
        let (small, big) = (text_top(&layers, small), text_top(&layers, big));
        if baseline {
            // 1em lines: the 10px text sits about 20px * its ascent ratio lower
            assert!(small > big + 10.0, "{cell:?}: small text at {small}, big at {big}");
        } else {
            assert_eq!(small, big, "{cell:?}");
        }
    }
}

/// `vertical-align` does not inherit (CSS 2 §10.8.1): a cell is aligned by its own value, and a
/// row's, section's or table's aligns only the cells that take it with `inherit`, as an HTML
/// `<td>` does through the user-agent sheet. A value other than top, middle or bottom, a length
/// or a percentage too, is the baseline (§17.5.3). An anonymous cell, or a pseudo-element one,
/// declares nothing and is on the baseline as well.
#[test]
fn a_cell_is_aligned_by_its_own_vertical_align() {
    let boxes = |table: &str, row: &str, cell: &str| {
        format!(
            r#"<div id="table" style="display: table; height: 100px; border-spacing: 0; line-height: 1; {table}"><div style="display: table-row; {row}">
              <div id="small" style="display: table-cell; font-size: 10px; {cell}">x</div>
              <div id="big" style="display: table-cell; font-size: 30px; {cell}">x</div>
            </div></div>"#
        )
    };
    let html = |table: &str, section: &str, row: &str, cell: &str| {
        format!(
            r#"<table id="table" style="height: 100px; border-spacing: 0; line-height: 1; {table}"><tbody style="{section}"><tr style="{row}">
              <td id="small" style="padding: 0; font-size: 10px; {cell}">x</td>
              <td id="big" style="padding: 0; font-size: 30px; {cell}">x</td>
            </tr></tbody></table>"#
        )
    };
    let cases = [
        (boxes("display: inline-table; vertical-align: top", "", ""), "baseline"),
        (boxes("", "vertical-align: middle", ""), "baseline"),
        (boxes("vertical-align: bottom", "", ""), "baseline"),
        (html("", "", "", "vertical-align: 5px"), "baseline"),
        (html("", "", "", "vertical-align: 10%"), "baseline"),
        (html("", "", "", ""), "middle"),
        (html("", "", "vertical-align: top", ""), "top"),
        (html("", "vertical-align: bottom", "", ""), "bottom"),
        (html("vertical-align: top", "", "", ""), "middle"),
        (boxes("", "vertical-align: middle", "vertical-align: inherit"), "middle"),
        (
            boxes("vertical-align: top", "vertical-align: 5px", "vertical-align: inherit"),
            "baseline",
        ),
        (html("", "", "", "vertical-align: sub"), "baseline"),
        // the length the `<td>` inherits is the baseline as well
        (html("", "", "vertical-align: 5px", ""), "baseline"),
        (boxes("", "vertical-align: middle", "vertical-align: unset"), "baseline"),
        (boxes("", "vertical-align: middle", "vertical-align: initial"), "baseline"),
        // an anonymous cell, alone on its row's baseline: at the top
        (
            r#"<div id="table" style="display: table; height: 100px; line-height: 1; font-size: 10px; vertical-align: bottom"><span id="small">x</span></div>"#.to_string(),
            "top",
        ),
        (
            r#"<div id="table" style="display: table; height: 100px; line-height: 1; font-size: 10px"><div style="display: table-row; vertical-align: bottom"><span id="small">x</span></div></div>"#.to_string(),
            "top",
        ),
        // a 30px pseudo-element cell on the baseline moves the 10px text down to its baseline
        (
            r#"<style>.row::before { content: "x"; display: table-cell; font-size: 30px }</style>
            <div id="table" style="display: table; height: 100px; border-spacing: 0; line-height: 1"><div class="row" style="display: table-row; vertical-align: bottom">
              <div id="small" style="display: table-cell; font-size: 10px; vertical-align: baseline">x</div>
            </div></div>"#.to_string(),
            "baseline",
        ),
    ];
    for (table, expected) in cases {
        let (layers, [table_id, small]) = lay_out(&format!("<html><body>{table}</body></html>"), ["table", "small"]);
        let el = layers.layout_tree.get_node_by_id(small).expect("laid out");
        // how far the 10px text sits below the top of the 100px table
        let offset = border_box(&layers, el.children[0]).y - border_box(&layers, table_id).y;
        let aligned = match offset {
            o if o < 1.0 => "top",
            // the 30px text's ascent less the 10px text's
            o if (5.0..30.0).contains(&o) => "baseline",
            o if (40.0..50.0).contains(&o) => "middle",
            o if o > 85.0 => "bottom",
            _ => "unknown",
        };
        assert_eq!(aligned, expected, "{table}: text {offset}px down");
    }
}

/// A row's own `vertical-align` does not put its cells off the baseline, so the cells still
/// size the row by their baselines: the small text drops to the big text's baseline, and the
/// block under it with it. A length on a cell is the baseline as well.
#[test]
fn a_cell_without_its_own_vertical_align_sizes_the_row_by_its_baseline() {
    let height = |html: &str| {
        let (layers, [row]) = lay_out(&format!("<html><body>{html}</body></html>"), ["row"]);
        border_box(&layers, row).height
    };
    let boxes = |row: &str| {
        format!(
            r#"<div style="display: table; border-spacing: 0; line-height: 1"><div id="row" style="display: table-row; {row}">
              <div style="display: table-cell; font-size: 30px">x</div>
              <div style="display: table-cell; font-size: 10px">x<div style="height: 50px"></div></div>
            </div></div>"#
        )
    };
    let html = |cell: &str| {
        format!(
            r#"<table style="border-spacing: 0; line-height: 1"><tr id="row">
              <td style="padding: 0; font-size: 30px; {cell}">x</td>
              <td style="padding: 0; font-size: 10px; {cell}">x<div style="height: 50px"></div></td>
            </tr></table>"#
        )
    };
    // 10px of text and 50px of block, moved down to the 30px text's baseline
    let on_baseline = height(&boxes(""));
    assert!(on_baseline > 65.0, "{on_baseline}");
    assert_eq!(height(&boxes("vertical-align: middle")), on_baseline);
    assert_eq!(
        height(&html("vertical-align: 5px")),
        height(&html("vertical-align: baseline"))
    );
    assert!(height(&html("")) < 65.0, "a <td> is in the middle");
}

/// A float takes up room in the cell when it is aligned: the cell is its block formatting context.
#[test]
fn a_float_counts_when_a_cell_is_aligned() {
    let (layers, [cell, float]) = lay_out(
        r#"<html><body>
          <table style="height: 100px; line-height: 10px; border-spacing: 0"><tr>
            <td id="cell" style="vertical-align: bottom; padding: 0"><div style="height: 0%"></div><div id="float" style="float: left; width: 10px; height: 50px"></div>x</td>
          </tr></table>
        </body></html>"#,
        ["cell", "float"],
    );
    let el = layers.layout_tree.get_node_by_id(cell).expect("laid out");
    let cell_box = el.box_model.border_box;
    let text = border_box(&layers, el.children[2]);
    let float = border_box(&layers, float);
    assert_eq!(float.y + float.height, cell_box.y + cell_box.height);
    assert_eq!(text.y, float.y);
}
