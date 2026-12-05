//! What a table that lattice resizes does to the boxes around it.

use cow_utils::CowUtils as _;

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

/// A collapsed table that lattice makes taller than the first pass did: the cell's 1in border
/// is in the row's height there, and only half of it is here (CSS 2 §17.6.2).
const GROWING_TABLE: &str = r#"<table id="t" style="border-collapse: collapse; border-spacing: 0">
    <tr style="height: 1in"><td style="border-top: 1in solid orange; padding: 0; width: 50px"></td></tr>
</table>"#;

/// `ancestor_style` on `#d`, which holds [`GROWING_TABLE`] and a block `#in` after it, and is
/// followed by a block `#after`. The border boxes of `#d`, `#t`, `#in` and `#after`.
fn around_growing_table(ancestor_style: &str, wrapper_style: &str) -> [Rect; 4] {
    let (layers, ids) = lay_out(
        &format!(
            r#"<html><body style="margin: 0">
              <div style="{wrapper_style}">
                <div id="d" style="{ancestor_style}">{GROWING_TABLE}<div id="in" style="height: 10px"></div></div>
              </div>
              <div id="after" style="height: 10px"></div>
            </body></html>"#
        ),
        ["d", "t", "in", "after"],
    );
    ids.map(|id| border_box(&layers, id))
}

/// collapsing-border-model-003: a `height: 1.5in` div keeps its 144px when the table in it
/// grows from 96px to as tall as the div. What follows the table inside the div overflows it;
/// what follows the div does not move.
#[test]
fn definite_height_ancestor_keeps_its_height_when_a_table_grows() {
    let [d, t, inner, after] = around_growing_table("height: 1.5in; width: 100px", "");
    assert_eq!((d.height, t.height), (144.0, 144.0), "div {d:?} table {t:?}");
    assert_eq!(
        inner.y,
        t.y + t.height,
        "the block after the table follows it: {inner:?} {t:?}"
    );
    assert_eq!(
        after.y,
        d.y + 144.0,
        "the block after the div follows the div: {after:?} {d:?}"
    );
}

/// collapsing-border-model-009: the same with the cell's border at the bottom.
#[test]
fn definite_height_ancestor_keeps_its_height_with_a_bottom_border() {
    let (layers, [d, t]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="d" style="height: 1.5in; width: 100px">
            <table id="t" style="border-collapse: collapse">
              <tr style="height: 1in"><td style="border-bottom: 1in solid orange; padding: 0; width: 50px"></td></tr>
            </table>
          </div>
        </body></html>"#,
        ["d", "t"],
    );
    let (d, t) = (border_box(&layers, d), border_box(&layers, t));
    assert_eq!(d.height, 144.0, "div {d:?} table {t:?}");
}

/// The height is the border box's under `box-sizing: border-box`, and stays so; padding and a
/// border on the div change nothing.
#[test]
fn border_box_height_ancestor_keeps_its_height() {
    let [d, _, _, after] = around_growing_table(
        "box-sizing: border-box; height: 150px; padding: 5px; border: 3px solid",
        "",
    );
    assert_eq!(d.height, 150.0, "div {d:?}");
    assert_eq!(after.y, d.y + 150.0, "after {after:?} div {d:?}");
}

/// A percentage of a definite height is definite too (CSS 2 §10.5). A percentage of an `auto`
/// height is `auto`: that div grows with the table, as one without a height does.
#[test]
fn percentage_height_keeps_its_height_only_when_it_resolves() {
    let [d, _, _, after] = around_growing_table("height: 75%", "height: 200px");
    assert_eq!(d.height, 150.0, "div {d:?}");
    assert_eq!(after.y, d.y + 200.0, "after {after:?} div {d:?}");

    let [d, t, inner, after] = around_growing_table("height: 75%", "");
    assert_eq!(d.height, t.height + 10.0, "div {d:?} table {t:?}");
    assert_eq!(inner.y, t.y + t.height, "in {inner:?} table {t:?}");
    assert_eq!(after.y, d.y + d.height, "after {after:?} div {d:?}");
}

/// An `auto` height block around the definite one does not grow either: its content, the
/// definite div, did not.
#[test]
fn auto_height_block_around_a_definite_one_keeps_its_height() {
    let (layers, [w, d, after]) = lay_out(
        &format!(
            r#"<html><body style="margin: 0">
              <div id="w"><div id="d" style="height: 1.5in">{GROWING_TABLE}</div></div>
              <div id="after" style="height: 10px"></div>
            </body></html>"#
        ),
        ["w", "d", "after"],
    );
    let (w, d, after) = (
        border_box(&layers, w),
        border_box(&layers, d),
        border_box(&layers, after),
    );
    assert_eq!((d.height, w.height), (144.0, 144.0), "div {d:?} wrapper {w:?}");
    assert_eq!(after.y, w.y + 144.0, "after {after:?} wrapper {w:?}");
}

/// Every kind of box with a definite height keeps it: containers of each layout mode, a float, a
/// line item, an absolutely positioned box, a flex item, a flex column around a shrunk item, a
/// `span` blockified by floating, positioning or being a flex or grid item, and heights clamped
/// by `min-height` and `max-height`, raised to the box's own padding, or with a percentage
/// padding inside a `border-box` height. `G` is [`GROWING_TABLE`]; each case gives the heights
/// it wants of `#d` and `#c`.
#[test]
fn definite_heights_of_every_kind_hold_when_a_table_grows() {
    let block = |style: &str| format!(r#"<div id="c"><div id="d" style="{style}">G</div></div>"#);
    let cases: Vec<(String, f64, f64)> = vec![
        (block("display: flex; height: 120px"), 120.0, 120.0),
        (block("display: flex; flex-direction: column; height: 120px"), 120.0, 120.0),
        (block("display: grid; height: 120px"), 120.0, 120.0),
        (
            r#"<div id="c" style="display: flow-root"><div id="d" style="float: left; height: 120px">G</div></div>"#.into(),
            120.0,
            120.0,
        ),
        (block("height: 100px; min-height: 300px"), 300.0, 300.0),
        (block("height: 300px; max-height: 100px"), 100.0, 100.0),
        (block("box-sizing: border-box; height: 10px; padding: 20px"), 40.0, 40.0),
        (block("display: inline-block; height: 100px; vertical-align: top"), 100.0, 100.0),
        (
            r#"<div id="c" style="height: 200px"><div id="d" style="display: inline-block; height: 50%; vertical-align: top">G</div></div>"#.into(),
            100.0,
            200.0,
        ),
        (
            r#"<div style="position: relative; height: 400px"><div id="c"><div id="d" style="position: absolute; height: 50%">G</div></div></div>"#.into(),
            200.0,
            0.0,
        ),
        (
            r#"<div id="c" style="position: relative; height: 400px"><div id="d" style="position: absolute">G</div></div>"#.into(),
            144.0,
            400.0,
        ),
        (
            r#"<div id="c" style="display: flex; flex-direction: column"><div id="d" style="height: 100px">G</div><div style="height: 10px"></div></div>"#.into(),
            100.0,
            110.0,
        ),
        (block("box-sizing: border-box; height: 120px; padding: 5%"), 120.0, 120.0),
        (
            r#"<div id="c" style="display: flow-root"><span id="d" style="float: left; height: 120px">G</span></div>"#.into(),
            120.0,
            120.0,
        ),
        (
            r#"<div id="c" style="position: relative"><span id="d" style="position: absolute; height: 120px">G</span></div>"#.into(),
            120.0,
            0.0,
        ),
        (
            r#"<div id="c" style="display: flex; align-items: flex-start"><span id="d" style="height: 120px">G</span></div>"#.into(),
            120.0,
            120.0,
        ),
        (
            r#"<div id="c" style="display: grid; align-items: start"><span id="d" style="height: 120px">G</span></div>"#.into(),
            120.0,
            120.0,
        ),
        (
            r#"<div id="c" style="box-sizing: border-box; height: 300px; padding: 5%"><div id="d" style="height: 50%">G</div></div>"#.into(),
            110.0,
            300.0,
        ),
        (
            r#"<div id="c"><div id="d" style="display: flex; flex-direction: column; height: 50px"><div style="height: 100px">G</div></div></div>"#.into(),
            50.0,
            50.0,
        ),
        (
            r#"<div id="c"><div id="d" style="height: 120px"><table style="display: inline-table; border-collapse: collapse; border-spacing: 0; vertical-align: top"><tr style="height: 1in"><td style="border-top: 1in solid orange; padding: 0; width: 50px"></td></tr></table></div></div>"#.into(),
            120.0,
            120.0,
        ),
    ];
    let mut wrong = Vec::new();
    for (html, want_d, want_c) in cases {
        let html = html.cow_replace('G', GROWING_TABLE);
        let (layers, [d, c]) = lay_out(
            &format!(r#"<html><body style="margin: 0">{html}</body></html>"#),
            ["d", "c"],
        );
        let (d, c) = (border_box(&layers, d).height, border_box(&layers, c).height);
        if (d, c) != (want_d, want_c) {
            wrong.push(format!("{html}\n  d, c: {d}, {c}; want {want_d}, {want_c}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `height` does not apply to an inline box (CSS 2 §10.6.1), so it does not stop the growth: the
/// box and its parent hold the 144px table. `font-size: 0` keeps the parent's line box out of
/// it, which depends on the font.
#[test]
fn inline_box_with_a_height_does_not_keep_it() {
    let (layers, [d, c, after]) = lay_out(
        &format!(
            r#"<html><body style="margin: 0">
              <div id="c" style="font-size: 0"><div id="d" style="display: inline; height: 10px">{GROWING_TABLE}</div></div>
              <div id="after" style="height: 10px"></div>
            </body></html>"#
        ),
        ["d", "c", "after"],
    );
    let (d, c, after) = (
        border_box(&layers, d),
        border_box(&layers, c),
        border_box(&layers, after),
    );
    assert_eq!((d.height, c.height), (144.0, 144.0), "inline {d:?} parent {c:?}");
    assert_eq!(after.y, c.y + c.height, "after {after:?} parent {c:?}");
}

/// A non-replaced inline box is as tall as its line, whatever its `height`, `min-height` or
/// `max-height` say (CSS 2 §10.6.1).
#[test]
fn height_does_not_apply_to_an_inline_box() {
    let wrappers = [
        (r#"<div id="d">"#, "</div>"),
        (r#"<table><tr><td id="d" style="padding: 0">"#, "</td></tr></table>"),
        (r#"<ul style="margin: 0"><li id="d">"#, "</li></ul>"),
    ];
    for (open, close) in wrappers {
        for limit in [
            "height: 50px",
            "min-height: 50px",
            "max-height: 5px",
            "position: relative; height: 50px",
        ] {
            let (layers, [d, s]) = lay_out(
                &format!(
                    r#"<html><body style="margin: 0">{open}<span id="s" style="{limit}">text</span>{close}</body></html>"#
                ),
                ["d", "s"],
            );
            let (d, s) = (border_box(&layers, d), border_box(&layers, s));
            assert_eq!(s.height, d.height, "{open} {limit}: span {s:?} line {d:?}");
            assert!(d.height > 5.0 && d.height < 50.0, "{open} {limit}: line {d:?}");
        }
    }
    // An `<object>` showing its fallback is a non-replaced inline box too.
    let (layers, [d, o]) = lay_out(
        r#"<html><body style="margin: 0"><div id="d"><object id="o" style="height: 50px">text</object></div></body></html>"#,
        ["d", "o"],
    );
    let (d, o) = (border_box(&layers, d), border_box(&layers, o));
    assert!(d.height < 50.0 && o.height < 50.0, "object {o:?} line {d:?}");
    // A replaced element is not such a box, and a span that floats, is absolutely positioned or
    // is a flex or grid item is blockified: their height applies.
    for html in [
        r#"<div><canvas id="s" style="height: 50px"></canvas></div>"#,
        r#"<div><span id="s" style="float: left; height: 50px">text</span></div>"#,
        r#"<div style="position: relative"><span id="s" style="position: absolute; height: 50px">text</span></div>"#,
        r#"<div style="display: flex"><span id="s" style="height: 50px">text</span></div>"#,
        r#"<div style="display: grid"><span id="s" style="height: 50px">text</span></div>"#,
        // Widgets are atomic inline boxes under `display: inline` as well (HTML §15.5).
        r#"<div><button id="s" style="display: inline; box-sizing: border-box; height: 50px">text</button></div>"#,
        r#"<div><select id="s" style="display: inline; box-sizing: border-box; height: 50px"><option>text</option></select></div>"#,
        r#"<div><textarea id="s" style="display: inline; box-sizing: border-box; height: 50px">text</textarea></div>"#,
        r#"<div><progress id="s" style="display: inline; box-sizing: border-box; height: 50px"></progress></div>"#,
        r#"<div><meter id="s" style="display: inline; box-sizing: border-box; height: 50px"></meter></div>"#,
    ] {
        let (layers, [s]) = lay_out(&format!(r#"<html><body style="margin: 0">{html}</body></html>"#), ["s"]);
        assert_eq!(border_box(&layers, s).height, 50.0, "{html}");
    }
    // The root element is blockified too (css-display-3 §2.7).
    let (layers, [h]) = lay_out(
        r#"<html id="h" style="display: inline; height: 50px"><body style="margin: 0"><div style="height: 10px"></div></body></html>"#,
        ["h"],
    );
    assert_eq!(border_box(&layers, h).height, 50.0, "inline root");
}

/// An item's height along a flex column is its flex size (css-flexbox §9.7): here the 50px column
/// shrinks a `height: 100px` item to its content, so the item does not keep a height of its own
/// and grows with its table. The column keeps its 50px. The item's 144px is not the right value
/// (100px, its automatic minimum, css-flexbox §4.5); it pins that flow shifts leave the item as
/// the first pass sized it (96px if they took the first pass's content height as its own), until
/// flex layout is run again after the table pass.
#[test]
fn shrunk_flex_column_item_does_not_keep_its_height() {
    let (layers, [d, c]) = lay_out(
        &format!(
            r#"<html><body style="margin: 0">
              <div id="c" style="display: flex; flex-direction: column; height: 50px"><div id="d" style="height: 100px">{GROWING_TABLE}</div></div>
            </body></html>"#
        ),
        ["d", "c"],
    );
    let (d, c) = (border_box(&layers, d), border_box(&layers, c));
    assert_eq!((d.height, c.height), (144.0, 50.0), "item {d:?} column {c:?}");
}

/// `html { height: 100% }` with an `auto` body: the root is as tall as the viewport, and the body
/// grows with the table, overflowing it.
#[test]
fn viewport_percentage_root_keeps_its_height() {
    let (layers, [root, body, t]) = lay_out(
        &format!(
            r#"<html id="h" style="height: 100%"><body id="b" style="margin: 0">
              <div style="height: 500px"></div>{GROWING_TABLE}
            </body></html>"#
        ),
        ["h", "b", "t"],
    );
    let (root, body, t) = (
        border_box(&layers, root),
        border_box(&layers, body),
        border_box(&layers, t),
    );
    assert_eq!(root.height, 600.0, "root {root:?}");
    assert_eq!(body.y + body.height, t.y + t.height, "body {body:?} table {t:?}");
}

/// Collapsed cell borders are shared between rows (CSS 2 §17.6.2), so lattice makes three rows
/// of 20px-bordered cells shorter than the first pass, which stacks every border in full. A
/// definite height does not shrink with the table, whether the table ends up shorter or taller
/// than it.
#[test]
fn definite_height_ancestor_keeps_its_height_when_a_table_shrinks() {
    let row = r#"<tr><td style="border: 20px solid; padding: 0; height: 10px"></td></tr>"#;
    for height in [300.0, 50.0] {
        let (layers, [d, t, after]) = lay_out(
            &format!(
                r#"<html><body style="margin: 0">
                  <div id="d" style="height: {height}px"><table id="t" style="border-collapse: collapse">{row}{row}{row}</table></div>
                  <div id="after" style="height: 10px"></div>
                </body></html>"#
            ),
            ["d", "t", "after"],
        );
        let (d, t, after) = (
            border_box(&layers, d),
            border_box(&layers, t),
            border_box(&layers, after),
        );
        assert_eq!(d.height, height, "div {d:?} table {t:?}");
        assert_eq!(after.y, d.y + height, "after {after:?} div {d:?}");
    }
}

/// `html, body { height: 100% }`: the body is as tall as the 600px viewport, whatever the table
/// in it does. The table overflows the body, and the block after it follows the table.
#[test]
fn viewport_percentage_body_keeps_its_height() {
    let (layers, [body, t, after]) = lay_out(
        r#"<html style="height: 100%"><body id="b" style="margin: 0; height: 100%">
          <div style="height: 500px"></div>
          <table id="t" style="border-collapse: collapse">
            <tr style="height: 1in"><td style="border-top: 1in solid orange; padding: 0; width: 50px"></td></tr>
          </table>
          <div id="after" style="height: 10px"></div>
        </body></html>"#,
        ["b", "t", "after"],
    );
    let (body, t, after) = (
        border_box(&layers, body),
        border_box(&layers, t),
        border_box(&layers, after),
    );
    assert_eq!(body.height, 600.0, "body {body:?}");
    assert_eq!(after.y, t.y + t.height, "after {after:?} table {t:?}");
}

/// `wrapper_style` on `#w`, which holds the table `#t` with `table_style`. The border boxes of
/// both.
fn shrink_to_fit_around(wrapper_style: &str, table_style: &str, table_content: &str) -> [Rect; 2] {
    let (layers, ids) = lay_out(
        &format!(
            r#"<html><body style="margin: 0">
              <div id="w" style="{wrapper_style}"><table id="t" style="{table_style}">{table_content}</table></div>
            </body></html>"#
        ),
        ["w", "t"],
    );
    ids.map(|id| border_box(&layers, id))
}

const COLLAPSED_PADDED: &str = "border-collapse: collapse; width: 100px; height: 100px; padding: 100px";

/// collapsing-border-model-013 and -014: a collapsed table has no padding (CSS 2 §17.6.2), so
/// the float around it is as wide as the table's 100px, under either `box-sizing`.
#[test]
fn float_around_a_collapsed_table_ignores_its_padding() {
    for sizing in ["content-box", "border-box"] {
        let [w, t] = shrink_to_fit_around("float: left", &format!("{COLLAPSED_PADDED}; box-sizing: {sizing}"), "");
        assert_eq!((t.width, t.height), (100.0, 100.0), "{sizing}: table {t:?}");
        assert_eq!((w.width, w.height), (100.0, 100.0), "{sizing}: float {w:?}");
    }
}

/// The border boxes of `#w`, `#t` and `#s` in `html` laid out in the body, once with `PAD` in it
/// replaced by `30px` and once by `0`.
fn padded_and_unpadded(html: &str) -> ([Rect; 3], [Rect; 3]) {
    let lay = |padding: &str| {
        let html = html.cow_replace("PAD", padding);
        let (layers, ids) = lay_out(
            &format!(r#"<html><body style="margin: 0">{html}</body></html>"#),
            ["w", "t", "s"],
        );
        ids.map(|id| border_box(&layers, id))
    };
    (lay("30px"), lay("0"))
}

/// A collapsed table has no padding (CSS 2 §17.6.2), wherever the table is and whatever is
/// sized from it: the page is laid out as with `padding: 0`.
#[test]
fn collapsed_table_padding_changes_nothing_around_it() {
    let cell = r#"<tr><td style="width: 50px; height: 20px; padding: 0"></td></tr>"#;
    let tables = [
        format!(r#"<table id="t" style="border-collapse: collapse; padding: PAD">{cell}</table>"#),
        format!(r#"<table id="t" style="display: inline-table; border-collapse: collapse; padding: PAD">{cell}</table>"#),
        format!(r#"<table id="t" style="border-collapse: collapse; padding: PAD; border: 10px solid">{cell}</table>"#),
        format!(
            r#"<table id="t" style="border-collapse: collapse; padding: PAD"><caption style="caption-side: bottom; padding: 0; height: 10px"></caption>{cell}</table>"#
        ),
        r#"<div id="t" style="display: table; border-collapse: collapse; padding: PAD"><div style="display: table-cell; width: 50px; height: 20px"></div></div>"#.to_string(),
    ];
    let contexts = [
        r#"<div id="w" style="float: left">T</div><div id="s" style="clear: both; height: 10px"></div>"#,
        r#"<div id="w" style="display: inline-block">T</div><span id="s">x</span>"#,
        r#"<div id="w" style="position: absolute">T</div><div id="s" style="height: 10px"></div>"#,
        r#"<table id="w" style="border-spacing: 0"><tr><td style="padding: 0">T</td><td id="s" style="padding: 0">x</td></tr></table>"#,
        r#"<div id="w" style="display: flex; align-items: flex-start">T<div id="s">x</div></div>"#,
        r#"<div id="w">a T <span id="s">b</span></div>"#,
    ];
    let mut wrong = Vec::new();
    for context in contexts {
        for table in &tables {
            let html = context.cow_replace('T', table.as_str());
            let (padded, unpadded) = padded_and_unpadded(&html);
            if padded != unpadded {
                wrong.push(format!("{html}\n  w, t, s: {padded:?}\n      want: {unpadded:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
