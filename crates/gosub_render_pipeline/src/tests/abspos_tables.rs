//! An absolutely positioned table takes its percentages of its containing block and shrinks to
//! fit in that block less its insets and margins, never more than the block itself (CSS 2
//! §10.3.7; css-tables WPT absolute-tables-008 to 011, tentative).

use super::overflow_clip::{lay_out, lay_out_with_layouter};
use crate::common::geo::Dimension;
use crate::common::geo::Rect;
use crate::layering::layer::LayerList;
use crate::layouter::{ElementContext, LayoutElementId, LayoutTree};

fn border_box(layers: &LayerList, id: LayoutElementId) -> Rect {
    layers
        .layout_tree
        .get_node_by_id(id)
        .expect("laid out")
        .box_model
        .border_box
}

/// Shared styles: cells hold 60px blocks, so a cell's min-content is 60px and its max-content
/// grows with every block on the line.
const STYLE: &str = r#"<style>
  body { margin: 0 }
  table { position: absolute; border-spacing: 0 }
  td { padding: 0; line-height: 0 }
  span { display: inline-block; width: 60px; height: 10px }
</style>"#;

/// Three blocks: min-content 60px, max-content over 180px.
const WIDE: &str = "<span></span> <span></span> <span></span>";

fn page(body: &str) -> String {
    format!("<html>{STYLE}<body>{body}</body></html>")
}

/// A percentage width is taken of the containing block once, in both layout modes.
#[test]
fn a_percentage_width_is_of_the_containing_block() {
    let (layers, [fixed, auto]) = lay_out(
        &page(
            r#"<div style="position: relative; width: 200px; height: 100px">
                 <table id="fixed" style="width: 50%; height: 100px; table-layout: fixed"></table>
               </div>
               <div style="position: relative; width: 200px; height: 100px">
                 <table id="auto" style="width: 50%"><td><span></span></td></table>
               </div>"#,
        ),
        ["fixed", "auto"],
    );
    assert_eq!(border_box(&layers, fixed).width, 100.0);
    assert_eq!(border_box(&layers, auto).width, 100.0);
}

/// A negative inset or static position does not give an `auto` table more room than its
/// containing block has.
#[test]
fn a_negative_inset_does_not_widen_the_room() {
    let (layers, [cb1, left, cb2, both, cb3, stat, cb4, right]) = lay_out(
        &page(&format!(
            r#"<div id="cb1" style="position: relative; width: 100px; height: 20px; margin-left: 100px">
                 <table id="left" style="left: -100px"><td>{WIDE}</td></table>
               </div>
               <div id="cb2" style="position: relative; width: 100px; height: 20px; margin-left: 100px">
                 <table id="both" style="left: -100px; right: 0"><td>{WIDE}</td></table>
               </div>
               <div id="cb3" style="position: relative; width: 100px; height: 20px; margin-left: 100px">
                 <div style="margin-left: -100px"><table id="static"><td>{WIDE}</td></table></div>
               </div>
               <div id="cb4" style="position: relative; width: 100px; height: 20px; margin-left: 100px">
                 <table id="right" style="right: -100px"><td>{WIDE}</td></table>
               </div>"#
        )),
        ["cb1", "left", "cb2", "both", "cb3", "static", "cb4", "right"],
    );
    for (cb, table) in [(cb1, left), (cb2, both), (cb3, stat)] {
        let (cb, table) = (border_box(&layers, cb), border_box(&layers, table));
        assert_eq!(
            (table.x, table.width),
            (cb.x - 100.0, 100.0),
            "table {table:?} cb {cb:?}"
        );
    }
    let (cb, table) = (border_box(&layers, cb4), border_box(&layers, right));
    assert_eq!(
        (table.x, table.width),
        (cb.x + 100.0, 100.0),
        "table {table:?} cb {cb:?}"
    );
}

/// A positive inset and the table's margins narrow the room an `auto` table shrinks to fit in,
/// but a percentage is still of the whole containing block.
#[test]
fn positive_insets_narrow_the_room_but_not_the_percentages() {
    let (layers, [cb, left, right, percent]) = lay_out(
        &page(&format!(
            r#"<div id="cb" style="position: relative; width: 200px; height: 100px">
                 <table id="left" style="left: 50px"><td>{WIDE}</td></table>
                 <table id="right" style="right: 30px; margin-left: 20px"><td>{WIDE}</td></table>
                 <table id="percent" style="left: 50px; width: 50%"><td><span></span></td></table>
               </div>"#
        )),
        ["cb", "left", "right", "percent"],
    );
    let cb = border_box(&layers, cb);
    let left = border_box(&layers, left);
    assert_eq!((left.x, left.width), (cb.x + 50.0, 150.0), "left {left:?}");
    let right = border_box(&layers, right);
    assert_eq!(
        (right.x + right.width, right.width),
        (cb.x + 170.0, 150.0),
        "right {right:?}"
    );
    let percent = border_box(&layers, percent);
    assert_eq!((percent.x, percent.width), (cb.x + 50.0, 100.0), "percent {percent:?}");
}

/// The containing block is the padding box of the positioned ancestor, borders and padding
/// apart; the table's own border and padding are inside its percentage width.
#[test]
fn a_percentage_width_is_of_the_padding_box_and_holds_the_tables_edges() {
    let (layers, [padded, edged, collapsed]) = lay_out(
        &page(
            r#"<div style="position: relative; width: 200px; height: 50px; padding: 20px; border: 5px solid">
                 <table id="padded" style="width: 50%"><td><span></span></td></table>
               </div>
               <div style="position: relative; width: 200px; height: 50px">
                 <table id="edged" style="width: 50%; border: 5px solid; padding: 10px"><td><span></span></td></table>
               </div>
               <div style="position: relative; width: 200px; height: 50px">
                 <table id="collapsed" style="width: 50%; border-collapse: collapse; border: 4px solid">
                   <td style="border: 2px solid"><span></span></td>
                 </table>
               </div>"#,
        ),
        ["padded", "edged", "collapsed"],
    );
    assert_eq!(border_box(&layers, padded).width, 120.0);
    assert_eq!(border_box(&layers, edged).width, 100.0);
    assert_eq!(border_box(&layers, collapsed).width, 100.0);
}

/// A captioned table, one nested in a positioned cell, and a fixed one, whose containing block
/// is the viewport.
#[test]
fn captions_nested_and_fixed_tables_take_their_percentages_of_the_containing_block() {
    let (layers, [captioned, caption, cell, nested, fixed]) = lay_out(
        &page(
            r#"<div style="position: relative; width: 200px; height: 50px">
                 <table id="captioned" style="width: 50%"><caption id="caption">c</caption><td><span></span></td></table>
               </div>
               <table style="position: static"><td id="cell" style="position: relative; width: 300px; height: 50px">
                 <table id="nested" style="width: 50%"><td><span></span></td></table>
               </td></table>
               <table id="fixed" style="position: fixed; width: 25%"><td><span></span></td></table>"#,
        ),
        ["captioned", "caption", "cell", "nested", "fixed"],
    );
    assert_eq!(border_box(&layers, captioned).width, 100.0);
    assert_eq!(border_box(&layers, caption).width, 100.0);
    let cell = border_box(&layers, cell);
    assert_eq!(border_box(&layers, nested).width, cell.width / 2.0, "cell {cell:?}");
    assert_eq!(border_box(&layers, fixed).width, 200.0);
}

/// A collapsed table as the containing block: its padding box ends at the inner half of its
/// border, also while the table passes still have the halves in its box.
#[test]
fn a_collapsed_tables_padding_box_is_the_containing_block() {
    let (layers, [percent, right]) = lay_out(
        &page(&format!(
            r#"<table style="position: relative; border-collapse: collapse; border: 10px solid; width: 200px">
                 <td><div style="height: 20px"></div>
                   <table id="percent" style="width: 50%"><td><span></span></td></table>
                   <table id="right" style="right: 0"><td>{WIDE} {WIDE}</td></table>
                 </td>
               </table>"#
        )),
        ["percent", "right"],
    );
    assert_eq!(border_box(&layers, percent).width, 95.0);
    let right = border_box(&layers, right);
    assert_eq!((right.x, right.width), (5.0, 190.0), "right {right:?}");
}

/// Percentages of the table's own box and its margins, a percentage inset and a static position
/// inside a padded parent: each is measured on the containing block, not on the parent or the
/// table.
#[test]
fn percentages_insets_and_static_offsets_are_measured_on_the_containing_block() {
    let (layers, [cb, padded, min, max, content_box, inset, margin, stat]) = lay_out(
        &page(&format!(
            r#"<div id="cb" style="position: relative; width: 200px; height: 100px; margin-left: 100px">
                 <table id="padded" style="left: 50px; padding-left: 10%"><td>{WIDE}</td></table>
                 <table id="min" style="left: 50px; min-width: 50%"><td><span></span></td></table>
                 <table id="max" style="max-width: 40%"><td>{WIDE}</td></table>
                 <table id="content-box" style="width: 50%; border: 5px solid; padding: 10px; box-sizing: content-box"><td><span></span></td></table>
                 <table id="inset" style="left: 50%"><td>{WIDE}</td></table>
                 <table id="margin" style="margin-left: 10%"><td>{WIDE}</td></table>
                 <div style="width: 80px; padding-left: 30px"><table id="static"><td>{WIDE}</td></table></div>
               </div>"#
        )),
        ["cb", "padded", "min", "max", "content-box", "inset", "margin", "static"],
    );
    let cb = border_box(&layers, cb);
    let width = |id| border_box(&layers, id).width;
    assert_eq!(width(padded), 150.0);
    assert_eq!(width(min), 100.0);
    assert_eq!(width(max), 80.0);
    assert_eq!(width(content_box), 130.0);
    assert_eq!(width(inset), 100.0);
    let margin = border_box(&layers, margin);
    assert_eq!((margin.x, margin.width), (cb.x + 20.0, 180.0), "margin {margin:?}");
    let stat = border_box(&layers, stat);
    assert_eq!((stat.x, stat.width), (cb.x + 30.0, 170.0), "static {stat:?}");
}

/// A table at its static position inside a float takes its room from where the float ends up,
/// not from where the flow had the float before floats were placed.
#[test]
fn a_static_table_in_a_float_measures_from_where_the_float_lands() {
    let (layers, [cb1, right, cb2, second]) = lay_out(
        &page(&format!(
            r#"<div id="cb1" style="position: relative; width: 200px; height: 20px; margin-left: 100px">
                 <div style="float: right; width: 100px; height: 10px"><table id="right"><td>{WIDE} {WIDE}</td></table></div>
               </div>
               <div id="cb2" style="position: relative; width: 200px; height: 20px; margin-left: 100px">
                 <div style="float: left; width: 90px; height: 10px"></div>
                 <div style="float: left; width: 80px; height: 10px"><table id="second"><td>{WIDE} {WIDE}</td></table></div>
               </div>"#
        )),
        ["cb1", "right", "cb2", "second"],
    );
    let (cb, right) = (border_box(&layers, cb1), border_box(&layers, right));
    assert_eq!((right.x, right.width), (cb.x + 100.0, 100.0), "right {right:?}");
    let (cb, second) = (border_box(&layers, cb2), border_box(&layers, second));
    assert_eq!((second.x, second.width), (cb.x + 90.0, 110.0), "second {second:?}");
}

/// A `calc()` width, min-width or max-width of the table's own is resolved against what its
/// percentages are of, the containing block here, and the parent for a table in flow.
#[test]
fn a_calc_width_resolves_against_the_percentage_basis() {
    let (layers, [wide, narrow, min, max, in_flow]) = lay_out(
        &page(&format!(
            r#"<div style="position: relative; width: 400px; height: 100px">
                 <table id="wide" style="left: 0; width: calc(50% - 20px)"><td>{WIDE} {WIDE} {WIDE}</td></table>
                 <table id="narrow" style="width: calc(50% - 20px)"><td><span></span></td></table>
                 <table id="min" style="min-width: calc(25% + 10px)"><td><span></span></td></table>
                 <table id="max" style="max-width: calc(25% + 10px)"><td>{WIDE}</td></table>
               </div>
               <div style="width: 400px"><table id="in-flow" style="position: static; width: calc(50% - 20px)"><td><span></span></td></table></div>"#
        )),
        ["wide", "narrow", "min", "max", "in-flow"],
    );
    let width = |id| border_box(&layers, id).width;
    assert_eq!(width(wide), 180.0);
    assert_eq!(width(narrow), 180.0);
    assert_eq!(width(min), 110.0);
    assert_eq!(width(max), 110.0);
    assert_eq!(width(in_flow), 180.0);
}

/// The static position replayed after a viewport change: the float before the table's float
/// resizes with the page, and so does the room it leaves the table.
#[test]
fn a_relayout_measures_a_static_table_from_where_its_float_lands() {
    let (mut layouter, mut tree, [cb, table]) = lay_out_with_layouter(
        &page(&format!(
            r#"<div id="cb" style="position: relative; width: 50%; height: 20px">
                 <div style="float: left; width: 45%; height: 10px"></div>
                 <div style="float: left; width: 40%; height: 10px"><table id="t"><td>{WIDE} {WIDE}</td></table></div>
               </div>"#
        )),
        ["cb", "t"],
    );
    for width in [800.0, 600.0, 800.0, 700.0] {
        layouter.relayout(&mut tree, Some(Dimension::new(width, 600.0)));
        let border_box = |id| tree.get_node_by_id(id).expect("laid out").box_model.border_box;
        let (cb, table) = (border_box(cb), border_box(table));
        assert_eq!(
            (table.x - cb.x, table.width),
            (cb.width * 0.45, cb.width - cb.width * 0.45),
            "at {width}px: table {table:?} cb {cb:?}"
        );
    }
}

/// A collapsed table keeps one border overlay however often it is laid out on the same tree: once
/// more when floats moved its static position, and again on each relayout. A collapsed table
/// nested in its cell keeps its own one.
#[test]
fn a_collapsed_table_laid_out_again_keeps_one_border_overlay() {
    let nested =
        r#"<table style="position: static; border-collapse: collapse"><td style="border: 1px solid">x</td></table>"#;
    for (inner, tables) in [("", 1), (nested, 2)] {
        let (mut layouter, mut tree, _) = lay_out_with_layouter(
            &page(&format!(
                r#"<div style="position: relative; width: 200px; height: 20px; margin-left: 100px">
                     <div style="float: left; width: 90px; height: 10px"></div>
                     <div style="float: left; width: 80px; height: 10px">
                       <table style="border-collapse: collapse"><td style="border: 1px solid">{WIDE} {WIDE}{inner}</td></table>
                     </div>
                   </div>"#
            )),
            [],
        );
        let overlays = |tree: &LayoutTree| {
            let overlay = |id: &LayoutElementId| {
                tree.get_node_by_id(*id)
                    .is_some_and(|el| matches!(el.context, ElementContext::TableBorderOverlay(_)))
            };
            let in_arena = tree.arena.keys().filter(|id| overlay(id)).count();
            let as_child = tree
                .arena
                .values()
                .flat_map(|el| &el.children)
                .filter(|id| overlay(id))
                .count();
            (in_arena, as_child)
        };
        assert_eq!(overlays(&tree), (tables, tables), "{tables} table(s), after layout");
        for width in [600.0, 800.0] {
            layouter.relayout(&mut tree, Some(Dimension::new(width, 600.0)));
            assert_eq!(
                overlays(&tree),
                (tables, tables),
                "{tables} table(s), after a relayout to {width}px"
            );
        }
    }
}
