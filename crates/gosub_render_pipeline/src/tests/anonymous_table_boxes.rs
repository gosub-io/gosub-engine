//! The anonymous table boxes (css-tables-3 §2.2.1): what a replaced element with a table display
//! turns into, `display: contents` inside table parts, and the white space a run keeps.

use std::sync::Arc;

use gosub_css3::system::Css3System;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::html_compile;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::css3::CssSystem as _;
use gosub_interface::document::Document as _;
use gosub_interface::style::Display;
use gosub_shared::node::NodeId;

use super::background_origin_clip::png;
use super::overflow_clip::lay_out;
use crate::common::document::pipeline_doc::{GosubDocumentAdapter, PipelineDocument, PipelineNodeKind};
use crate::common::geo::Rect;
use crate::layering::layer::LayerList;
use crate::layouter::LayoutElementId;

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

fn adapter(html: &str) -> GosubDocumentAdapter<Config> {
    let mut doc = html_compile::<Config>(html);
    doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
    GosubDocumentAdapter::<Config>::new(Arc::new(doc))
}

/// The box tree under the element with `id="root"`, one indented line per box: an element by its
/// tag, text by its content (`_` for white space only), an anonymous box or a pseudo-element by
/// its display in brackets. White space the table fixup removes is left out. Every box's `parent`
/// is checked against the tree it sits in.
fn box_tree(html: &str) -> String {
    box_tree_of(&adapter(html))
}

fn box_tree_of(a: &GosubDocumentAdapter<Config>) -> String {
    let mut out = String::new();
    dump(a, by_id(a, "root"), 0, &mut out);
    out
}

fn dump(a: &GosubDocumentAdapter<Config>, id: NodeId, depth: usize, out: &mut String) {
    let label = match a.tag_name(id) {
        Some(tag) => format!("<{tag}>"),
        None => match a.doc.text_value(id) {
            Some(text) if text.trim().is_empty() => "_".to_string(),
            Some(text) => format!("{:?}", text.trim()),
            None if a.node_kind(id) == PipelineNodeKind::Text => "(generated text)".to_string(),
            None => format!("[{:?}]", a.computed_style(id).box_group.display),
        },
    };
    out.push_str(&format!("{}{label}\n", "  ".repeat(depth)));
    for child in a.children(id) {
        assert_eq!(
            a.parent(child),
            Some(id),
            "the parent of {child:?} is the box it sits in"
        );
        if !a.generates_no_table_box(child) {
            dump(a, child, depth + 1, out);
        }
    }
}

fn by_id(a: &GosubDocumentAdapter<Config>, needle: &str) -> NodeId {
    fn walk(doc: &DocumentImpl<Config>, id: NodeId, needle: &str) -> Option<NodeId> {
        if doc.attribute(id, "id") == Some(needle) {
            return Some(id);
        }
        doc.children(id).iter().find_map(|&c| walk(doc, c, needle))
    }
    walk(&a.doc, a.doc.root(), needle).unwrap_or_else(|| panic!("no element with id={needle}"))
}

fn border_box(layers: &LayerList, id: LayoutElementId) -> Rect {
    layers
        .layout_tree
        .get_node_by_id(id)
        .expect("laid out")
        .box_model
        .border_box
}

// ── replaced elements ────────────────────────────────────────────────────────

/// css-display-3 §2.4: a replaced element with a table-internal display is inline, so it shares
/// the anonymous cell with the text around it (WPT CSS2 table-anonymous-objects-211).
#[test]
fn a_replaced_cell_is_inline_content_of_the_anonymous_cell() {
    assert_eq!(
        box_tree(
            "<body><div id=root style=display:table-row>a<img style=display:table-cell>b\
             <div style=display:table-cell>c</div></div>"
        ),
        "<div>\n  [TableCell]\n    \"a\"\n    <img>\n    \"b\"\n  <div>\n    \"c\"\n"
    );
}

/// No anonymous table is built around a replaced element with a table display in a block.
#[test]
fn a_replaced_cell_in_a_block_gets_no_anonymous_table() {
    assert_eq!(
        box_tree("<body><div id=root>a<img style=display:table-cell>b</div>"),
        "<div>\n  \"a\"\n  <img>\n  \"b\"\n"
    );
    assert_eq!(
        box_tree("<body><div id=root><img style=\"display:table-cell;float:left\"></div>"),
        "<div>\n  <img>\n",
        "floated"
    );
}

/// In a table, a replaced row, caption or column is inline content in an anonymous row and cell.
#[test]
fn a_replaced_table_part_in_a_table_is_wrapped_like_inline_content() {
    for display in ["table-row", "table-row-group", "table-caption", "table-column"] {
        assert_eq!(
            box_tree(&format!(
                "<body><div id=root style=display:table><img style=display:{display}></div>"
            )),
            "<div>\n  [TableRow]\n    [TableCell]\n      <img>\n",
            "display: {display}"
        );
    }
}

/// Every replaced element is inline; a button and an object are containers and stay cells.
/// `table` and `inline-table` are not layout-internal, so a replaced element keeps them.
#[test]
fn only_replaced_elements_lose_their_table_display() {
    let a = adapter(
        "<body><img id=img><video id=video></video><audio id=audio controls></audio>\
         <canvas id=canvas></canvas><iframe id=iframe></iframe><embed id=embed><input id=input>\
         <svg id=svg></svg><button id=button></button><object id=object></object>\
         <img id=table style=display:table><img id=inline-table style=display:inline-table>\
         <style>[id] { display: table-cell }</style>",
    );
    let display = |id| a.computed_style(by_id(&a, id)).box_group.display;
    for id in ["img", "video", "audio", "canvas", "iframe", "embed", "input", "svg"] {
        assert_eq!(display(id), Display::Inline, "<{id}>");
    }
    for id in ["button", "object"] {
        assert_eq!(display(id), Display::TableCell, "<{id}>");
    }
    assert_eq!(display("table"), Display::Table);
    assert_eq!(display("inline-table"), Display::InlineTable);
}

/// The image sits on the line next to the one before it, not in a table on a line of its own.
#[test]
fn a_replaced_cell_stays_on_the_line() {
    let img = png(10, 10);
    let (layers, [before, cell]) = lay_out(
        &format!(
            r#"<html><body style="margin: 0"><div>
              <img id="before" src="{img}" style="width: 10px; height: 10px; vertical-align: top"><img id="cell" src="{img}" style="display: table-cell; width: 10px; height: 10px; padding: 2px; border: 1px solid; vertical-align: top">
            </div></body></html>"#
        ),
        ["before", "cell"],
    );
    let (before, cell) = (border_box(&layers, before), border_box(&layers, cell));
    assert_eq!(cell.y, before.y, "same line");
    assert_eq!(cell.x, before.x + 10.0, "right after the first image");
    assert_eq!(
        (cell.width, cell.height),
        (16.0, 16.0),
        "padding and border around 10x10"
    );
}

// ── display: contents ────────────────────────────────────────────────────────

/// css-display-3 §2.5: a `contents` element in a table is replaced by its children, which then
/// get their anonymous rows and cells from the table (WPT css-tables display-contents-001).
#[test]
fn contents_in_a_table_is_replaced_by_its_children() {
    assert_eq!(
        box_tree(
            "<body><div id=root style=display:table><div style=display:contents>\
             a<div style=display:table-cell>b</div>c<div style=display:table-row>d</div>e</div></div>"
        ),
        "<div>\n  [TableRow]\n    [TableCell]\n      \"a\"\n    <div>\n      \"b\"\n    [TableCell]\n      \"c\"\n  \
         <div>\n    [TableCell]\n      \"d\"\n  [TableRow]\n    [TableCell]\n      \"e\"\n"
    );
}

/// The same in a row group (display-contents-002).
#[test]
fn contents_in_a_row_group_is_replaced_by_its_children() {
    assert_eq!(
        box_tree(
            "<body><div id=root style=display:table-row-group><div style=display:contents>\
             a<div style=display:table-cell>b</div><div style=display:table-row>c</div></div></div>"
        ),
        "<div>\n  [TableRow]\n    [TableCell]\n      \"a\"\n    <div>\n      \"b\"\n  <div>\n    [TableCell]\n      \"c\"\n"
    );
}

/// The same in a row: text and cells become the row's cells (display-contents-003).
#[test]
fn contents_in_a_row_is_replaced_by_its_children() {
    assert_eq!(
        box_tree(
            "<body><div id=root style=display:table-row><div style=display:contents>\
             a<div style=display:table-cell>b</div>c</div></div>"
        ),
        "<div>\n  [TableCell]\n    \"a\"\n  <div>\n    \"b\"\n  [TableCell]\n    \"c\"\n"
    );
}

/// The `::before` and `::after` of a `contents` element take its place too, as inline content of
/// the anonymous cell its children are in (css-display-3 §2.5).
#[test]
fn the_pseudo_elements_of_contents_share_the_anonymous_cell() {
    let style = "<style>#c::before{content:'b'}#c::after{content:'a'}</style>";
    let contents = "<div id=c style=display:contents><span>m</span></div>";
    assert_eq!(
        box_tree(&format!(
            "{style}<body><div id=root style=display:table-row>{contents}</div>"
        )),
        "<div>\n  [TableCell]\n    [Inline]\n      (generated text)\n    <span>\n      \"m\"\n    [Inline]\n      \
         (generated text)\n"
    );
    for display in ["table", "table-row-group"] {
        assert_eq!(
            box_tree(&format!(
                "{style}<body><div id=root style=display:{display}>{contents}</div>"
            )),
            "<div>\n  [TableRow]\n    [TableCell]\n      [Inline]\n        (generated text)\n      <span>\n        \
             \"m\"\n      [Inline]\n        (generated text)\n",
            "display: {display}"
        );
    }
}

/// A row's own `::before` is content like any other: it goes into an anonymous cell, with the
/// text next to it. A `display: none` one generates nothing to wrap.
#[test]
fn a_rows_pseudo_elements_go_into_an_anonymous_cell() {
    assert_eq!(
        box_tree(
            "<style>#root::before{content:'b'}#root::after{content:'a';display:none}</style>\
             <body><div id=root style=display:table-row>t<div style=display:table-cell>c</div></div>"
        ),
        "<div>\n  [TableCell]\n    [Inline]\n      (generated text)\n    \"t\"\n  <div>\n    \"c\"\n"
    );
}

/// A pseudo-element with a table display gets the anonymous boxes an element would: around it, and
/// between it and its generated text.
#[test]
fn a_pseudo_element_with_a_table_display_is_fixed_up_inside_and_out() {
    assert_eq!(
        box_tree(
            "<style>#root::before{content:'r';display:table-row}#root::after{content:'t';display:table}</style>\
             <body><div id=root>x</div>"
        ),
        "<div>\n  [Table]\n    [TableRow]\n      [TableCell]\n        (generated text)\n  \"x\"\n  [Table]\n    \
         [TableRow]\n      [TableCell]\n        (generated text)\n"
    );
}

/// White space as the only generated text of a pseudo-element table is removed like any other
/// (css-tables-3 §2.2.1 rule 4), so a clearfix with border spacing is no taller than its spacing.
#[test]
fn white_space_generated_into_a_pseudo_element_table_is_removed() {
    assert_eq!(
        box_tree("<style>#root::before{content:' ';display:table}</style><body><div id=root>x</div>"),
        "<div>\n  [Table]\n  \"x\"\n"
    );
    let (layers, [block]) = lay_out(
        r#"<html><head><style>
          #cf::before { content: " "; display: table; border-spacing: 4px }
        </style></head><body style="margin: 0">
          <div id="cf"><div id="block" style="height: 30px"></div></div>
        </body></html>"#,
        ["block"],
    );
    assert_eq!(border_box(&layers, block).y, 0.0);
}

/// Laid out, a `contents` element's `::before`, its child, its `::after` and the inline box
/// after it are one line in one cell.
#[test]
fn the_pseudo_elements_of_contents_stay_on_the_line() {
    let (layers, [table, mid, tail]) = lay_out(
        r#"<html><head><style>
          .c::before { content: ""; display: inline-block; width: 10px; height: 10px }
          .c::after { content: ""; display: inline-block; width: 20px; height: 10px }
          span { display: inline-block; height: 10px; vertical-align: top }
        </style></head><body style="margin: 0">
          <div id="table" style="display: table"><div style="display: table-row"><div class="c" style="display: contents"><span id="mid" style="width: 30px"></span></div><span id="tail" style="width: 5px"></span></div></div>
        </body></html>"#,
        ["table", "mid", "tail"],
    );
    let (table, mid, tail) = (
        border_box(&layers, table),
        border_box(&layers, mid),
        border_box(&layers, tail),
    );
    assert_eq!(mid.x, 10.0, "after the ::before");
    assert_eq!((tail.x, tail.y), (60.0, mid.y), "after the ::after, on the same line");
    assert_eq!(table.width, 65.0, "all of it on one line");
}

/// Cells inside a `contents` element in a block get their anonymous table under the block.
#[test]
fn cells_inside_contents_get_an_anonymous_table_in_the_box_parent() {
    assert_eq!(
        box_tree(
            "<body><div id=root><div style=display:contents>\
             <span style=display:table-cell>a</span><span style=display:table-cell>b</span></div></div>"
        ),
        "<div>\n  [Table]\n    [TableRow]\n      <span>\n        \"a\"\n      <span>\n        \"b\"\n"
    );
}

/// A `contents` row group, nested `contents` elements, and rows on either side keep their order.
#[test]
fn rows_inside_nested_contents_keep_their_place_among_the_others() {
    assert_eq!(
        box_tree(
            "<body><table id=root><tbody style=display:contents><tr><td>a</td></tr></tbody>\
             <tbody><tr><td>b</td></tr></tbody>\
             <tbody style=display:contents><tr style=display:contents><td>c</td></tr><tr><td>d</td></tr></tbody></table>"
        ),
        "<table>\n  <tr>\n    <td>\n      \"a\"\n  <tbody>\n    <tr>\n      <td>\n        \"b\"\n  \
         [TableRow]\n    <td>\n      \"c\"\n  <tr>\n    <td>\n      \"d\"\n"
    );
}

/// Text inherits through the element tree, from the `contents` element; an anonymous box
/// inherits through the box tree, from the table (css-display-3 §1).
#[test]
fn anonymous_boxes_inherit_from_their_box_parent() {
    use gosub_interface::style::Color;

    let a = adapter(
        "<body><div id=root style=\"display:table;color:rgb(255,0,0)\">\
         <div id=contents style=\"display:contents;color:rgb(0,128,0)\">text</div></div>",
    );
    let row = a.children(by_id(&a, "root"))[0];
    let cell = a.children(row)[0];
    let text = a.children(cell)[0];
    assert_eq!(a.computed_style(cell).box_group.display, Display::TableCell);
    assert_eq!(a.doc.text_value(text), Some("text"), "the text is the cell's own child");
    assert_eq!(a.computed_style(cell).inherited.color, Color::rgba(255, 0, 0, 255));
    assert_eq!(a.computed_style(text).inherited.color, Color::rgba(0, 128, 0, 255));
}

/// Content slotted into a row of a shadow tree is in that row, not in the host it came from.
#[test]
fn content_slotted_into_a_row_gets_its_cells_from_the_row() {
    assert_eq!(
        box_tree(
            "<body><div id=root><template shadowrootmode=open><div style=display:table-row><slot></slot></div>\
             </template>a<span style=display:table-cell>b</span></div>"
        ),
        "<div>\n  [Table]\n    <div>\n      [TableCell]\n        \"a\"\n      <span>\n        \"b\"\n"
    );
}

/// Laid out, the children of a `contents` element in a table are cells side by side.
#[test]
fn contents_children_in_a_table_lay_out_as_cells_in_one_row() {
    let (layers, [a, b, c]) = lay_out(
        r#"<html><body style="margin: 0">
          <div style="display: table"><div style="display: contents">
            <span id="a" style="display: inline-block; width: 10px; height: 10px"></span>
            <div id="b" style="display: table-cell; width: 20px; height: 10px; padding: 1px"></div>
            <span id="c" style="display: inline-block; width: 30px; height: 10px"></span>
          </div></div>
        </body></html>"#,
        ["a", "b", "c"],
    );
    let (a, b, c) = (border_box(&layers, a), border_box(&layers, b), border_box(&layers, c));
    assert_eq!((a.x, b.x, c.x), (0.0, 10.0, 32.0), "one column each");
    assert_eq!(a.y, c.y, "one row");
}

/// A `contents` row group and row lay out exactly as the plain table, whatever the table's
/// borders, spacing, collapsing, width or layout algorithm.
#[test]
fn contents_row_groups_and_rows_lay_out_as_the_plain_table() {
    let cells = r#"<td id="a" style="width: 20px; height: 20px; border: 2px solid; padding: 3px">a</td><td id="b" style="width: 20px; height: 20px; border: 2px solid; padding: 3px"><div style="display: table; border: 1px solid"><div style="display: table-cell; height: 10px">n</div></div></td>"#;
    let geometry = |table_style: &str, contents: bool| {
        let open = if contents {
            r#"<tbody style="display: contents"><tr style="display: contents">"#
        } else {
            "<tbody><tr>"
        };
        let (layers, ids) = lay_out(
            &format!(
                r#"<html><body style="margin: 0"><table id="t" style="{table_style}"><caption>c</caption>{open}{cells}</tr></tbody></table></body></html>"#
            ),
            ["t", "a", "b"],
        );
        ids.map(|id| border_box(&layers, id))
    };
    for table_style in [
        "",
        "border-collapse: collapse",
        "border-spacing: 5px; border: 3px solid; padding: 4px",
        "border-collapse: collapse; border: 6px solid",
        "width: 50%",
        "table-layout: fixed; width: 300px",
    ] {
        assert_eq!(
            geometry(table_style, true),
            geometry(table_style, false),
            "{table_style:?}"
        );
    }
}

/// A restyle that turns an element into `display: contents` rebuilds the runs around it: the
/// remembered box children and white space answers are dropped with the styles.
#[test]
fn a_restyle_to_contents_rebuilds_the_anonymous_cell() {
    use gosub_interface::interaction::{InteractionSnapshot, InteractionState};

    let mut doc = html_compile::<Config>(
        "<style>#root:hover #w { display: contents }</style>\
         <body><div id=root style=display:table-row><div id=w><span>a</span> <span>b</span></div></div>",
    );
    doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
    let a = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
    assert_eq!(
        box_tree_of(&a),
        "<div>\n  [TableCell]\n    <div>\n      <span>\n        \"a\"\n      <span>\n        \"b\"\n"
    );

    let state = InteractionState {
        hover_leaf: Some(by_id(&a, "root")),
        ..Default::default()
    };
    a.set_interaction(InteractionSnapshot::new::<Config>(&state, &a.doc));
    a.invalidate_style_for_nodes(&[by_id(&a, "root"), by_id(&a, "w")]);
    assert_eq!(
        box_tree_of(&a),
        "<div>\n  [TableCell]\n    <span>\n      \"a\"\n    _\n    <span>\n      \"b\"\n"
    );
}

/// An anonymous table inherits from its box parent. When the element it was generated in turns
/// into `display: contents`, its box parent is the element above, and a restyle must give it that
/// one's inherited values, as a full recompute does.
#[test]
fn a_restyle_to_contents_gives_the_anonymous_table_its_new_parents_style() {
    use gosub_interface::interaction::{InteractionSnapshot, InteractionState};

    let mut doc = html_compile::<Config>(
        "<style>#root:hover #w { display: contents }</style>\
         <body><div id=root style=border-spacing:0><div id=w style=border-spacing:10px>\
         <div style=display:table-cell>a</div></div></div>",
    );
    doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
    let a = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
    // The anonymous table among `parent`'s box children, and its horizontal border spacing.
    let spacing = |a: &GosubDocumentAdapter<Config>, parent: &str| {
        let table = a
            .children(by_id(a, parent))
            .into_iter()
            .find(|&child| a.tag_name(child).is_none() && a.computed_style(child).box_group.display == Display::Table)
            .expect("an anonymous table");
        a.computed_style(table).inherited.border_spacing_x
    };
    assert_eq!(spacing(&a, "w"), 10.0);

    let state = InteractionState {
        hover_leaf: Some(by_id(&a, "root")),
        ..Default::default()
    };
    a.set_interaction(InteractionSnapshot::new::<Config>(&state, &a.doc));
    a.invalidate_style_for_nodes(&[by_id(&a, "root"), by_id(&a, "w")]);
    assert_eq!(spacing(&a, "root"), 0.0, "after the restyle");
    a.clear_style_cache();
    assert_eq!(spacing(&a, "root"), 0.0, "after a full recompute");
}

// ── white space in a run ─────────────────────────────────────────────────────

/// css-tables-3 §2.2.1 removes white space only next to table parts: between two inline boxes
/// that share an anonymous cell, it stays.
#[test]
fn white_space_between_inline_boxes_in_a_row_is_kept() {
    assert_eq!(
        box_tree("<body><div id=root style=display:table-row><span>a</span> <span>b</span></div>"),
        "<div>\n  [TableCell]\n    <span>\n      \"a\"\n    _\n    <span>\n      \"b\"\n"
    );
}

/// The same directly in a table and in a row group (WPT css-tables anonymous-table-ws-001), and
/// with a comment in the white space (whitespace-001).
#[test]
fn white_space_between_inline_boxes_in_a_table_or_row_group_is_kept() {
    for display in ["table", "table-row-group"] {
        assert_eq!(
            box_tree(&format!(
                "<body><div id=root style=display:{display}><span>a</span> <!-- c --> <span>b</span></div>"
            )),
            "<div>\n  [TableRow]\n    [TableCell]\n      <span>\n        \"a\"\n      _\n      _\n      <span>\n        \"b\"\n",
            "display: {display}"
        );
    }
}

/// Inside a `contents` element in a row the same white space is kept.
#[test]
fn white_space_inside_contents_in_a_row_is_kept() {
    assert_eq!(
        box_tree(
            "<body><div id=root style=display:table-row><div style=display:contents><span>a</span> <span>b</span></div></div>"
        ),
        "<div>\n  [TableCell]\n    <span>\n      \"a\"\n    _\n    <span>\n      \"b\"\n"
    );
}

/// Next to a cell, white space is removed: between cells, and first or last in the row next to
/// one. With `white-space: pre` too, although it is content elsewhere (WPT CSS2
/// table-anonymous-objects-211). Between a cell and inline content it is content of the
/// anonymous cell (css-tables-3 §2.2.1 rules 3 and 4 need table parts on both sides).
#[test]
fn white_space_next_to_a_cell_is_removed() {
    for white_space in ["normal", "pre"] {
        assert_eq!(
            box_tree(&format!(
                "<body><div id=root style=\"display:table-row;white-space:{white_space}\">\n\
                 <div style=display:table-cell>a</div>\t <div style=display:table-cell>b</div>\n</div>"
            )),
            "<div>\n  <div>\n    \"a\"\n  <div>\n    \"b\"\n",
            "white-space: {white_space}"
        );
    }
    assert_eq!(
        box_tree(
            "<body><div id=root style=display:table-row>\n<span>a</span> <div style=display:table-cell>b</div> \
             <span>c</span>\n</div>"
        ),
        "<div>\n  [TableCell]\n    _\n    <span>\n      \"a\"\n    _\n  <div>\n    \"b\"\n  [TableCell]\n    _\n    \
         <span>\n      \"c\"\n    _\n"
    );
    assert_eq!(
        box_tree("<body><table id=root><tr><td>a</td> <td>b</td></tr></table>"),
        "<table>\n  <tbody>\n    <tr>\n      <td>\n        \"a\"\n      <td>\n        \"b\"\n"
    );
}

/// Preserved white space is removed only with table parts on both sides: between two bare cells
/// in a block it goes, so both cells share one anonymous table. On its own in a block, or between
/// inline content and a cell, it is still content.
#[test]
fn preserved_white_space_is_removed_only_between_table_parts() {
    assert_eq!(
        box_tree(
            "<body><div id=root style=white-space:pre><span style=display:table-cell>a</span> \
             <span style=display:table-cell>b</span></div>"
        ),
        "<div>\n  [Table]\n    [TableRow]\n      <span>\n        \"a\"\n      <span>\n        \"b\"\n"
    );
    assert_eq!(
        box_tree("<body><div id=root style=white-space:pre> </div>"),
        "<div>\n  _\n"
    );
    assert_eq!(
        box_tree(
            "<body><div id=root style=\"display:table-row;white-space:pre\"> <span>a</span>\t \
             <div style=display:table-cell>b</div></div>"
        ),
        "<div>\n  [TableCell]\n    _\n    <span>\n      \"a\"\n    _\n  <div>\n    \"b\"\n"
    );
}

/// Laid out, the kept white space is a gap between the two words.
#[test]
fn white_space_in_an_anonymous_cell_is_a_gap_on_the_line() {
    let (layers, [a, b]) = lay_out(
        r#"<html><body style="margin: 0">
          <div style="display: table"><span id="a">Row 1,</span> <span id="b">Col 1</span></div>
        </body></html>"#,
        ["a", "b"],
    );
    let (a, b) = (border_box(&layers, a), border_box(&layers, b));
    assert_eq!(a.y, b.y, "one line");
    assert!(
        b.x > a.x + a.width + 1.0,
        "a space between: a ends at {}, b starts at {}",
        a.x + a.width,
        b.x
    );
}
