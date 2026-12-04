//! The anonymous table boxes (css-tables-3 §2.2.1): what a replaced element with a table display
//! turns into.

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
    let a = adapter(html);
    let root = by_id(&a, "root");
    let mut out = String::new();
    dump(&a, root, 0, &mut out);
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
