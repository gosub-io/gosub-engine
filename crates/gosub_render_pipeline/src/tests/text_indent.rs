//! `text-indent` (css-text-3 §8.1): the first line of a block container starts in from its start
//! edge, and with `hanging` every line but the first does.

use std::sync::Arc;

use gosub_css3::system::Css3System;
use gosub_fontmanager::ParleyFontSystem;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::html_compile;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::css3::CssSystem as _;
use gosub_interface::document::Document as _;
use gosub_interface::font_system::FontSystem;
use gosub_shared::node::NodeId;
use parking_lot::Mutex;

use crate::common::document::pipeline_doc::GosubDocumentAdapter;
use crate::common::geo::{Dimension, Rect};
use crate::common::media::MediaStore;
use crate::layouter::taffy::TaffyLayouter;
use crate::layouter::{CanLayout as _, ElementContext, LayoutTree};
use crate::rendertree_builder::tree::RenderTree;

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

/// Words enough to wrap a 300px block onto several lines.
const LONG_TEXT: &str = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen \
                         fifteen sixteen seventeen eighteen nineteen twenty";

/// `html` laid out in an 800x600 viewport, and the node of each `id` asked for.
fn lay_out<const N: usize>(html: &str, ids: [&str; N]) -> (LayoutTree, [NodeId; N]) {
    let mut doc = html_compile::<Config>(html);
    doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
    let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
    let nodes = ids.map(|id| {
        fn find(a: &GosubDocumentAdapter<Config>, node: NodeId, id: &str) -> Option<NodeId> {
            if a.doc.attribute(node, "id") == Some(id) {
                return Some(node);
            }
            a.doc.children(node).iter().find_map(|&child| find(a, child, id))
        }
        find(&adapter, adapter.doc.root(), id).unwrap_or_else(|| panic!("no element with id {id}"))
    });
    let mut render_tree = RenderTree::new(Arc::new(adapter));
    render_tree.parse().expect("render tree");
    let font_system: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(ParleyFontSystem::new()));
    let mut layouter = TaffyLayouter::with_font_system_and_media_store(font_system, Arc::new(MediaStore::new()));
    let tree = layouter.layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
    (tree, nodes)
}

/// Whether `node` is `ancestor` or inside it.
fn within(tree: &LayoutTree, mut node: NodeId, ancestor: NodeId) -> bool {
    loop {
        if node == ancestor {
            return true;
        }
        match tree.render_tree.doc.parent(node) {
            Some(parent) => node = parent,
            None => return false,
        }
    }
}

/// The left edge of the content box of `node`.
fn content_left(tree: &LayoutTree, node: NodeId) -> f64 {
    tree.arena
        .values()
        .find(|el| el.dom_node_id == node)
        .map(|el| el.box_model.content_box.x)
        .expect("a box for the node")
}

/// The pieces of visible text inside `node`, grouped into the lines they sit on, in reading order.
fn lines(tree: &LayoutTree, node: NodeId) -> Vec<Vec<(String, Rect)>> {
    let mut pieces: Vec<(String, Rect)> = tree
        .arena
        .values()
        .filter_map(|el| match &el.context {
            ElementContext::Text(text) if within(tree, el.dom_node_id, node) && !text.text.trim().is_empty() => {
                Some((text.text.clone(), el.box_model.border_box))
            }
            _ => None,
        })
        .collect();
    pieces.sort_by(|(_, a), (_, b)| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));
    let mut lines: Vec<Vec<(String, Rect)>> = Vec::new();
    for piece in pieces {
        match lines.last_mut() {
            Some(line) if (line[0].1.y - piece.1.y).abs() < 1.0 => line.push(piece),
            _ => lines.push(vec![piece]),
        }
    }
    lines
}

/// Where each line of `node` starts, from the left edge of the content box of `block`.
fn line_starts(tree: &LayoutTree, node: NodeId, block: NodeId) -> Vec<f64> {
    let left = content_left(tree, block);
    lines(tree, node).iter().map(|line| line[0].1.x - left).collect()
}

/// Where the lines of `#v` in `html` start, laid out at the first of `widths` and laid out again on
/// the same tree (a resize) at each of the others.
fn starts_after_relayouts(html: &str, widths: &[f64]) -> Vec<f64> {
    let mut doc = html_compile::<Config>(html);
    doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
    let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
    let v = {
        fn find(a: &GosubDocumentAdapter<Config>, node: NodeId) -> Option<NodeId> {
            if a.doc.attribute(node, "id") == Some("v") {
                return Some(node);
            }
            a.doc.children(node).iter().find_map(|&child| find(a, child))
        }
        find(&adapter, adapter.doc.root()).expect("#v")
    };
    let mut render_tree = RenderTree::new(Arc::new(adapter));
    render_tree.parse().expect("render tree");
    let font_system: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(ParleyFontSystem::new()));
    let mut layouter = TaffyLayouter::with_font_system_and_media_store(font_system, Arc::new(MediaStore::new()));
    let mut tree = layouter.layout(render_tree, Some(Dimension::new(widths[0], 600.0)), 1.0);
    for width in &widths[1..] {
        layouter.relayout(&mut tree, Some(Dimension::new(*width, 600.0)));
    }
    line_starts(&tree, v, v)
}

#[track_caller]
fn assert_starts(starts: &[f64], expected: &[f64]) {
    assert!(
        starts.len() >= expected.len(),
        "expected at least {} lines, got {starts:?}",
        expected.len()
    );
    for (start, want) in starts.iter().zip(expected) {
        assert!(
            (start - want).abs() < 0.5,
            "line starts {starts:?}, expected {expected:?}"
        );
    }
}

#[test]
fn a_length_indents_the_first_line_of_wrapped_text_only() {
    let html = format!(
        "<body style=\"margin: 0\">\
         <div id=\"px\" style=\"width: 300px; text-indent: 40px\">{LONG_TEXT}</div>\
         <div id=\"em\" style=\"width: 300px; font-size: 20px; text-indent: 2em\">{LONG_TEXT}</div>\
         </body>"
    );
    let (tree, [px, em]) = lay_out(&html, ["px", "em"]);
    assert_starts(&line_starts(&tree, px, px), &[40.0, 0.0, 0.0]);
    assert_starts(&line_starts(&tree, em, em), &[40.0, 0.0, 0.0]);
}

#[test]
fn the_first_line_still_fills_the_rest_of_the_block() {
    // The `<b>` splits the plain block's text into words as well, so the two count alike.
    let html = format!(
        "<body style=\"margin: 0\">\
         <div id=\"plain\" style=\"width: 300px\"><b>go</b> {LONG_TEXT}</div>\
         <div id=\"indented\" style=\"width: 300px; text-indent: 100px\"><b>go</b> {LONG_TEXT}</div>\
         </body>"
    );
    let (tree, [plain, indented]) = lay_out(&html, ["plain", "indented"]);
    let right = |node| {
        let left = content_left(&tree, node);
        lines(&tree, node)[0]
            .last()
            .map(|(_, rect)| rect.x + rect.width - left)
            .unwrap_or_default()
    };
    assert!(right(indented) <= 300.5, "the first line stays inside the block");
    assert!(
        lines(&tree, indented)[0].len() < lines(&tree, plain)[0].len(),
        "the indented first line holds fewer words"
    );
}

#[test]
fn a_percentage_is_of_the_block_content_width() {
    let html = format!(
        "<body style=\"margin: 0\">\
         <div id=\"plain\" style=\"width: 400px; text-indent: 10%\">{LONG_TEXT}</div>\
         <div id=\"boxed\" style=\"box-sizing: border-box; width: 400px; padding: 0 20px 0 30px; \
         border: 5px solid; text-indent: 10%\">{LONG_TEXT}</div>\
         <div style=\"box-sizing: border-box; width: 500px; padding-left: 60px\">\
         <div id=\"nested\" style=\"text-indent: 10%\">{LONG_TEXT}</div></div>\
         </body>"
    );
    let (tree, [plain, boxed, nested]) = lay_out(&html, ["plain", "boxed", "nested"]);
    assert_starts(&line_starts(&tree, plain, plain), &[40.0, 0.0]);
    assert_starts(&line_starts(&tree, boxed, boxed), &[34.0, 0.0]);
    assert_starts(&line_starts(&tree, nested, nested), &[44.0, 0.0]);
}

#[test]
fn a_calc_mixing_px_and_a_percentage_is_not_applied() {
    // Taffy is built without calc, so like a margin such a `text-indent` is dropped.
    let html = format!(
        "<body style=\"margin: 0\">\
         <div id=\"calc\" style=\"width: 400px; text-indent: calc(10% + 5px)\">{LONG_TEXT}</div>\
         <div id=\"px\" style=\"width: 400px; text-indent: calc(1em + 4px)\">{LONG_TEXT}</div>\
         </body>"
    );
    let (tree, [calc, px]) = lay_out(&html, ["calc", "px"]);
    assert_starts(&line_starts(&tree, calc, calc), &[0.0]);
    assert_starts(&line_starts(&tree, px, px), &[20.0, 0.0]);
}

#[test]
fn a_full_width_indent_moves_unwrapped_text_out_of_the_box() {
    let (tree, [div]) = lay_out(
        "<body style=\"margin: 0\"><div id=\"div\" style=\"width: 200px; overflow: hidden; \
         white-space: nowrap; text-indent: 100%\">Hidden text</div></body>",
        ["div"],
    );
    assert_starts(&line_starts(&tree, div, div), &[200.0]);
}

#[test]
fn a_negative_indent_hangs_the_first_line_out() {
    let html = format!(
        "<body style=\"margin: 0\">\
         <div id=\"div\" style=\"width: 300px; margin-left: 50px; text-indent: -30px\">{LONG_TEXT}</div>\
         </body>"
    );
    let (tree, [div]) = lay_out(&html, ["div"]);
    assert_starts(&line_starts(&tree, div, div), &[-30.0, 0.0, 0.0]);
}

#[test]
fn hanging_indents_every_line_but_the_first() {
    let html = format!(
        "<body style=\"margin: 0\">\
         <div id=\"px\" style=\"width: 300px; text-indent: 30px hanging\">{LONG_TEXT}</div>\
         <div id=\"pct\" style=\"width: 400px; text-indent: hanging 10%\">{LONG_TEXT}</div>\
         <div id=\"negative\" style=\"width: 300px; margin-left: 50px; text-indent: -20px hanging\">{LONG_TEXT}</div>\
         </body>"
    );
    let (tree, [px, pct, negative]) = lay_out(&html, ["px", "pct", "negative"]);
    assert_starts(&line_starts(&tree, px, px), &[0.0, 30.0, 30.0]);
    assert_starts(&line_starts(&tree, pct, pct), &[0.0, 40.0, 40.0]);
    assert_starts(&line_starts(&tree, negative, negative), &[0.0, -20.0, -20.0]);
    // At 100% no width is left for the rows after the first; the first stays flush.
    let (tree, [full]) = lay_out(
        "<body style=\"margin: 0\"><div id=\"full\" style=\"width: 400px; white-space: nowrap; \
         text-indent: 100% hanging\">one two</div></body>",
        ["full"],
    );
    assert_starts(&line_starts(&tree, full, full), &[0.0]);
}

#[test]
fn a_child_block_inherits_the_computed_indent() {
    let (tree, [p, big]) = lay_out(
        "<body style=\"margin: 0\"><div style=\"font-size: 10px; text-indent: 2em\">\
         <p id=\"p\" style=\"margin: 0\">inherited</p>\
         <p id=\"big\" style=\"margin: 0; font-size: 20px\">inherited as px</p>\
         </div></body>",
        ["p", "big"],
    );
    assert_starts(&line_starts(&tree, p, p), &[20.0]);
    assert_starts(&line_starts(&tree, big, big), &[20.0]);
}

#[test]
fn only_the_first_formatted_line_is_indented() {
    let (tree, [br, each, after_block, own]) = lay_out(
        "<body style=\"margin: 0\">\
         <div id=\"br\" style=\"text-indent: 30px\">one<br>two</div>\
         <div id=\"each\" style=\"text-indent: 30px each-line\">one<br>two<br><br>four</div>\
         <div id=\"after-block\" style=\"text-indent: 30px\"><div id=\"own\" style=\"text-indent: 0\">a</div>b</div>\
         </body>",
        ["br", "each", "after-block", "own"],
    );
    assert_starts(&line_starts(&tree, br, br), &[30.0, 0.0]);
    assert_starts(&line_starts(&tree, each, each), &[30.0, 30.0, 30.0]);
    // The first line of `after-block` is inside its first child, which says 0; the text after
    // that child is in a line of its own that is not the first.
    assert_starts(&line_starts(&tree, after_block, after_block), &[0.0, 0.0]);
    assert_starts(&line_starts(&tree, own, own), &[0.0]);
}

#[test]
fn text_after_a_positioned_child_is_not_a_second_first_line() {
    let (tree, [text, blank]) = lay_out(
        "<body style=\"margin: 0\">\
         <div id=\"text\" style=\"text-indent: 30px\">one \
         <div style=\"position: absolute; left: 600px; top: 300px\">x</div> two</div>\
         <div id=\"blank\" style=\"text-indent: 30px\"><br>\
         <div style=\"position: absolute; left: 600px; top: 400px\">y</div>three</div>\
         </body>",
        ["text", "blank"],
    );
    let start_of = |block, word: &str| {
        let left = content_left(&tree, block);
        lines(&tree, block)
            .iter()
            .flatten()
            .find(|(text, _)| text.trim() == word)
            .map(|(_, rect)| rect.x - left)
            .unwrap_or_else(|| panic!("no {word}"))
    };
    assert!((start_of(text, "one") - 30.0).abs() < 0.5);
    // The engine starts a line box after the positioned box (CSS keeps `one two` on one line);
    // that line is not the block's first.
    assert!(start_of(text, "two").abs() < 0.5, "two: {}", start_of(text, "two"));
    // Nor is the one after a first line that holds only a `<br>`.
    assert!(
        start_of(blank, "three").abs() < 0.5,
        "three: {}",
        start_of(blank, "three")
    );
}

#[test]
fn the_first_line_beside_a_float_is_indented_from_its_edge() {
    let html = format!(
        "<body style=\"margin: 0\">\
         <div id=\"px\" style=\"width: 400px; text-indent: 30px\">\
         <div style=\"float: left; width: 100px; height: 40px\"></div>{LONG_TEXT}</div>\
         <div id=\"pct\" style=\"width: 400px; text-indent: 10%\">\
         <div style=\"float: left; width: 100px; height: 40px\"></div>{LONG_TEXT}</div>\
         </body>"
    );
    let (tree, [px, pct]) = lay_out(&html, ["px", "pct"]);
    // Beside the float the line box starts at its right edge, and the indent is from there.
    let px_starts = line_starts(&tree, px, px);
    assert_starts(&px_starts, &[130.0, 100.0]);
    assert!(
        px_starts.iter().any(|start| start.abs() < 0.5),
        "below the float the lines start at the block edge: {px_starts:?}"
    );
    // A percentage stays one of the block's width, not of the line beside the float.
    assert_starts(&line_starts(&tree, pct, pct), &[140.0, 100.0]);
}

#[test]
fn inline_content_in_the_first_line_is_indented_with_it() {
    let html = format!(
        "<body style=\"margin: 0\">\
         <p id=\"mixed\" style=\"margin: 0; width: 300px; text-indent: 30px\">one <b>two</b> three {LONG_TEXT}</p>\
         <p id=\"sole\" style=\"margin: 0; width: 300px; text-indent: 30px\"><a>{LONG_TEXT}</a></p>\
         </body>"
    );
    let (tree, [mixed, sole]) = lay_out(&html, ["mixed", "sole"]);
    assert_starts(&line_starts(&tree, mixed, mixed), &[30.0, 0.0]);
    assert_starts(&line_starts(&tree, sole, sole), &[30.0, 0.0, 0.0]);
}

#[test]
fn an_inline_block_and_a_table_cell_indent_their_own_first_line() {
    let (tree, [outer, inline_block, cell]) = lay_out(
        "<body style=\"margin: 0\">\
         <div id=\"outer\" style=\"text-indent: 30px\">\
         <span id=\"ib\" style=\"display: inline-block; width: 200px\">one two three four five six seven eight</span>\
         </div>\
         <table style=\"border-spacing: 0\"><tr>\
         <td id=\"td\" style=\"width: 200px; padding: 7px; text-indent: 25px\">one two three four five six seven eight</td>\
         </tr></table></body>",
        ["outer", "ib", "td"],
    );
    // The inline-block starts the outer block's first line, so it is indented there, and it
    // inherits the indent for its own first line too.
    assert!((content_left(&tree, inline_block) - content_left(&tree, outer) - 30.0).abs() < 0.5);
    assert_starts(&line_starts(&tree, inline_block, inline_block), &[30.0, 0.0]);
    assert_starts(&line_starts(&tree, cell, cell), &[25.0, 0.0]);
}

#[test]
fn a_tab_on_an_indented_line_still_stops_on_the_block_grid() {
    let (tree, [indented, plain]) = lay_out(
        "<body style=\"margin: 0\">\
         <pre id=\"indented\" style=\"margin: 0; tab-size: 100px; text-indent: 30px\">a\tb</pre>\
         <pre id=\"plain\" style=\"margin: 0; tab-size: 100px\">a\tb</pre></body>",
        ["indented", "plain"],
    );
    let indented_starts: Vec<f64> = lines(&tree, indented)[0]
        .iter()
        .map(|(_, rect)| rect.x - content_left(&tree, indented))
        .collect();
    let plain_starts: Vec<f64> = lines(&tree, plain)[0]
        .iter()
        .map(|(_, rect)| rect.x - content_left(&tree, plain))
        .collect();
    assert!((indented_starts[0] - 30.0).abs() < 0.5, "{indented_starts:?}");
    let b = |starts: &[f64]| starts.last().copied().unwrap_or_default();
    assert!(
        (b(&indented_starts) - 100.0).abs() < 0.5 && (b(&plain_starts) - 100.0).abs() < 0.5,
        "b is on the first tab stop either way: {indented_starts:?} {plain_starts:?}"
    );
}

#[test]
fn a_first_item_with_a_margin_of_its_own_gets_both() {
    let (tree, [px, pct, both, b1, b2, b3]) = lay_out(
        "<body style=\"margin: 0\">\
         <div id=\"px\" style=\"width: 400px; text-indent: 30px\">\
         <span id=\"b1\" style=\"display: inline-block; width: 50px; height: 10px; margin-left: 10%\"></span> b</div>\
         <div id=\"pct\" style=\"width: 400px; text-indent: 10%\">\
         <span id=\"b2\" style=\"display: inline-block; width: 50px; height: 10px; margin-left: 20px\"></span> b</div>\
         <div id=\"both\" style=\"width: 400px; text-indent: 10%\">\
         <span id=\"b3\" style=\"display: inline-block; width: 50px; height: 10px; margin-left: 5%\"></span> b</div>\
         </body>",
        ["px", "pct", "both", "b1", "b2", "b3"],
    );
    let left_of = |item: NodeId, block: NodeId| {
        tree.arena
            .values()
            .find(|el| el.dom_node_id == item)
            .map(|el| el.box_model.border_box.x)
            .expect("a box")
            - content_left(&tree, block)
    };
    assert!((left_of(b1, px) - 70.0).abs() < 0.5, "{}", left_of(b1, px));
    assert!((left_of(b2, pct) - 60.0).abs() < 0.5, "{}", left_of(b2, pct));
    assert!((left_of(b3, both) - 60.0).abs() < 0.5, "{}", left_of(b3, both));
}

#[test]
fn centred_text_is_centred_in_what_the_indent_leaves() {
    let (tree, [plain, indented]) = lay_out(
        "<body style=\"margin: 0\">\
         <div id=\"plain\" style=\"width: 300px; text-align: center\">abc</div>\
         <div id=\"indented\" style=\"width: 300px; text-align: center; text-indent: 40px\">abc</div>\
         </body>",
        ["plain", "indented"],
    );
    let plain_start = line_starts(&tree, plain, plain)[0];
    assert_starts(&line_starts(&tree, indented, indented), &[plain_start + 20.0]);
}

#[test]
fn each_line_and_hanging_follow_preserved_newlines() {
    let (tree, [each, hanging]) = lay_out(
        "<body style=\"margin: 0\">\
         <pre id=\"each\" style=\"margin: 0; text-indent: 30px each-line\">a\nb</pre>\
         <pre id=\"hanging\" style=\"margin: 0; text-indent: 30px hanging\">a\nb</pre>\
         </body>",
        ["each", "hanging"],
    );
    assert_starts(&line_starts(&tree, each, each), &[30.0, 30.0]);
    // Under `hanging` the line after a forced break is not the first, so it is the one indented.
    assert_starts(&line_starts(&tree, hanging, hanging), &[0.0, 30.0]);
}

#[test]
fn a_tab_on_a_hanging_line_stops_on_the_block_grid() {
    let (tree, [pre]) = lay_out(
        "<body style=\"margin: 0\"><pre id=\"pre\" style=\"margin: 0; tab-size: 100px; \
         text-indent: 30px hanging\">a\tb\nc\td</pre></body>",
        ["pre"],
    );
    let left = content_left(&tree, pre);
    let starts: Vec<Vec<f64>> = lines(&tree, pre)
        .iter()
        .map(|line| line.iter().map(|(_, rect)| rect.x - left).collect())
        .collect();
    let close = |a: f64, b: f64| (a - b).abs() < 0.5;
    assert!(close(starts[0][0], 0.0) && close(starts[0][1], 100.0), "{starts:?}");
    assert!(close(starts[1][0], 30.0) && close(starts[1][1], 100.0), "{starts:?}");
}

#[test]
fn beside_a_float_nowrap_and_hanging_lines_are_indented_too() {
    let html = format!(
        "<body style=\"margin: 0\">\
         <div id=\"nowrap\" style=\"width: 400px; white-space: nowrap; text-indent: 30px\">\
         <div style=\"float: left; width: 100px; height: 40px\"></div>abc</div>\
         <div id=\"hanging\" style=\"width: 400px; text-indent: 30px hanging\">\
         <div style=\"float: left; width: 100px; height: 40px\"></div>{LONG_TEXT}</div>\
         </body>"
    );
    let (tree, [nowrap, hanging]) = lay_out(&html, ["nowrap", "hanging"]);
    assert_starts(&line_starts(&tree, nowrap, nowrap), &[130.0]);
    let starts = line_starts(&tree, hanging, hanging);
    assert_starts(&starts, &[100.0, 130.0]);
    assert!(
        starts.iter().skip(2).all(|start| (start - 30.0).abs() < 0.5),
        "below the float the hanging lines start 30px in: {starts:?}"
    );
}

#[test]
fn a_list_item_indents_its_text_and_an_inside_marker() {
    let (tree, [outside, inside]) = lay_out(
        "<body style=\"margin: 0\"><ul style=\"margin: 0; padding-left: 40px\">\
         <li id=\"outside\" style=\"text-indent: 30px\">item</li>\
         <li id=\"inside\" style=\"list-style-position: inside; text-indent: 30px\">item</li>\
         </ul></body>",
        ["outside", "inside"],
    );
    let left = content_left(&tree, outside);
    let item = lines(&tree, outside)[0]
        .iter()
        .find(|(text, _)| text == "item")
        .map(|(_, rect)| rect.x - left)
        .expect("the text");
    assert!((item - 30.0).abs() < 0.5, "outside: {:?}", lines(&tree, outside));
    // The inside marker starts the first line, so it is what the indent moves.
    assert_starts(&line_starts(&tree, inside, inside), &[30.0]);
}

#[test]
fn a_first_item_that_wraps_by_itself_leaves_the_line_unindented() {
    // The first row's indent goes on the line's first item, and an item that wraps is one box:
    // all its rows would get it. Such a line is left unindented. One that does not start the
    // line, or does not wrap, keeps the indent.
    let long_word = "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz";
    let html = format!(
        "<body style=\"margin: 0\">\
         <div id=\"span\" style=\"width: 300px; text-indent: 30px\"><span style=\"background: yellow\">{LONG_TEXT}</span></div>\
         <div id=\"later-span\" style=\"width: 300px; text-indent: 30px\">go <span style=\"background: yellow\">{LONG_TEXT}</span></div>\
         <div id=\"pre-wrap\" style=\"width: 300px; white-space: pre-wrap; text-indent: 30px\">{LONG_TEXT}</div>\
         <div id=\"pre\" style=\"width: 300px; white-space: pre; text-indent: 30px\">one two</div>\
         <div id=\"broken\" style=\"width: 100px; overflow-wrap: break-word; text-indent: 30px\">{long_word} go</div>\
         <div id=\"whole\" style=\"width: 300px; overflow-wrap: break-word; text-indent: 30px\">{LONG_TEXT}</div>\
         </body>"
    );
    let (tree, [span, later_span, pre_wrap, pre, broken, whole]) =
        lay_out(&html, ["span", "later-span", "pre-wrap", "pre", "broken", "whole"]);
    // The span's text and preserved text are one box each, wrapped inside.
    assert_starts(&line_starts(&tree, span, span), &[0.0]);
    assert_starts(&line_starts(&tree, later_span, later_span), &[30.0]);
    assert_starts(&line_starts(&tree, pre_wrap, pre_wrap), &[0.0]);
    assert_starts(&line_starts(&tree, pre, pre), &[30.0]);
    // The broken word is one box over several lines; "go" starts the line after it.
    assert_starts(&line_starts(&tree, broken, broken), &[0.0, 0.0]);
    assert_starts(&line_starts(&tree, whole, whole), &[30.0, 0.0, 0.0]);
}

#[test]
fn hanging_applies_only_where_the_width_is_definite() {
    // A box that shrinks to fit is sized with the hanging indent's two margins, and its single
    // line came out wrapped: there the indent is not applied. A set width makes it definite.
    let html = "<body style=\"margin: 0\">\
         <div style=\"float: left\"><div id=\"float\" style=\"text-indent: 10% hanging\">abc def</div></div>\
         <div style=\"clear: both; display: flex\"><div id=\"flex\" style=\"text-indent: 30px hanging\">abc def</div></div>\
         <div style=\"float: left; clear: both\"><div id=\"fixed\" style=\"width: 100px; text-indent: 30px hanging\">abc def ghi jkl mno</div></div>\
         </body>";
    let (tree, [float, flex, fixed]) = lay_out(html, ["float", "flex", "fixed"]);
    assert_eq!(lines(&tree, float).len(), 1, "float: {:?}", lines(&tree, float));
    assert_starts(&line_starts(&tree, float, float), &[0.0]);
    assert_eq!(lines(&tree, flex).len(), 1, "flex item: {:?}", lines(&tree, flex));
    assert_starts(&line_starts(&tree, fixed, fixed), &[0.0, 30.0]);
}

#[test]
fn a_relayout_asks_again_whether_the_first_word_broke() {
    // A resize lays the same tree out again. The word that fits at one width and breaks at the
    // other has to lose the indent, or get it back, as a fresh layout at that width would.
    let html = "<body style=\"margin: 0\"><div id=\"v\" style=\"width: 50%; overflow-wrap: break-word; \
                text-indent: 30px\">abcdefghijklmnopqrstuvwxyz go on and on</div></body>";
    let layout_at = |widths: &[f64]| starts_after_relayouts(html, widths);
    // Fits at 2000px (block 1000px), breaks at 200px (block 100px).
    assert_starts(&layout_at(&[200.0]), &[0.0, 0.0]);
    assert_starts(&layout_at(&[2000.0]), &[30.0]);
    assert_eq!(
        layout_at(&[2000.0, 200.0]),
        layout_at(&[200.0]),
        "narrowed by a relayout"
    );
    assert_eq!(
        layout_at(&[200.0, 2000.0]),
        layout_at(&[2000.0]),
        "widened by a relayout"
    );
}

#[test]
fn hanging_applies_to_a_percentage_width_of_a_definite_block() {
    // A percentage width is of the containing block: definite when that is, whatever the box's
    // display. Inside a box that shrinks to fit it is not.
    let html = format!(
        "<body style=\"margin: 0\"><div style=\"width: 400px\">\
         <span id=\"inline-block\" style=\"display: inline-block; width: 50%; text-indent: 30px hanging\">{LONG_TEXT}</span>\
         <div id=\"float\" style=\"float: left; width: 50%; text-indent: 30px hanging\">{LONG_TEXT}</div>\
         </div>\
         <div style=\"clear: both; float: left\"><span id=\"shrinks\" style=\"display: inline-block; width: 50%; text-indent: 30px hanging\">abc def</span></div>\
         </body>"
    );
    let (tree, [inline_block, float, shrinks]) = lay_out(&html, ["inline-block", "float", "shrinks"]);
    assert_starts(&line_starts(&tree, inline_block, inline_block), &[0.0, 30.0, 30.0]);
    assert_starts(&line_starts(&tree, float, float), &[0.0, 30.0, 30.0]);
    // 50% of a float sized by its content: the text is wider than the box and wraps, and no line
    // is indented more than another.
    let starts = line_starts(&tree, shrinks, shrinks);
    assert!(
        starts.windows(2).all(|pair| (pair[0] - pair[1]).abs() < 0.5),
        "{starts:?}"
    );
}

#[test]
fn a_percentage_indent_beside_a_float_follows_a_relayout() {
    // Beside a float the indent is taken of the block's width when the lines are built. A resize
    // that changes that width has to give the indent a fresh layout would.
    let html = "<body style=\"margin: 0\"><div id=\"v\" style=\"width: 50%; white-space: nowrap; \
                text-indent: 10%\"><div style=\"float: left; width: 100px; height: 30px\"></div>word</div></body>";
    assert_starts(&starts_after_relayouts(html, &[800.0]), &[140.0]);
    assert_starts(&starts_after_relayouts(html, &[1200.0]), &[160.0]);
    assert_eq!(
        starts_after_relayouts(html, &[800.0, 1200.0]),
        starts_after_relayouts(html, &[1200.0]),
        "widened by a relayout"
    );
    assert_eq!(
        starts_after_relayouts(html, &[1200.0, 800.0]),
        starts_after_relayouts(html, &[800.0]),
        "narrowed by a relayout"
    );
}
