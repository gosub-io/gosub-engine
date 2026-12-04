//! Breaking inside words (`overflow-wrap`, `word-break`), lines that may not wrap, and
//! `text-overflow: ellipsis`, laid out and painted through Parley.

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

use crate::common::browser_state::{BrowserState, WireframeState};
use crate::common::document::pipeline_doc::GosubDocumentAdapter;
use crate::common::geo::{Dimension, Rect};
use crate::common::media::MediaStore;
use crate::layering::layer::LayerList;
use crate::layouter::taffy::TaffyLayouter;
use crate::layouter::{CanLayout as _, ElementContext, LayoutTree};
use crate::painter::commands::PaintCommand;
use crate::painter::Painter;
use crate::rendertree_builder::tree::RenderTree;

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

/// A long word with no break opportunity in it, far wider than the boxes it is put in.
const LONG_WORD: &str = "Supercalifragilisticexpialidocious";

/// `html` laid out in an 800x600 viewport, the font system it was measured with, and the node of
/// each `id` asked for.
fn lay_out<const N: usize>(html: &str, ids: [&str; N]) -> (LayoutTree, Arc<Mutex<dyn FontSystem>>, [NodeId; N]) {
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
    let mut layouter =
        TaffyLayouter::with_font_system_and_media_store(Arc::clone(&font_system), Arc::new(MediaStore::new()));
    let tree = layouter.layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
    (tree, font_system, nodes)
}

fn border_box(tree: &LayoutTree, node: NodeId) -> Rect {
    tree.arena
        .values()
        .find(|el| el.dom_node_id == node)
        .expect("the element is laid out")
        .box_model
        .border_box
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

/// The border boxes of every piece of text inside `node`, in reading order.
fn text_boxes(tree: &LayoutTree, node: NodeId) -> Vec<Rect> {
    let mut boxes: Vec<Rect> = tree
        .arena
        .values()
        .filter(|el| matches!(el.context, ElementContext::Text(_)) && within(tree, el.dom_node_id, node))
        .map(|el| el.box_model.border_box)
        .collect();
    // The arena is a map, so its own order is not reading order.
    boxes.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));
    boxes
}

/// The texts painted for the text inside the element with this `id`, in reading order.
fn painted_texts(html: &str, id: &str) -> Vec<String> {
    let (tree, font_system, [node]) = lay_out(html, [id]);
    let mut pieces: Vec<_> = tree
        .arena
        .iter()
        .filter(|(_, el)| matches!(el.context, ElementContext::Text(_)) && within(&tree, el.dom_node_id, node))
        .map(|(id, el)| (*id, el.box_model.border_box))
        .collect();
    pieces.sort_by(|(_, a), (_, b)| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));

    let layer_list = Arc::new(LayerList::new(Arc::new(tree)));
    let state = BrowserState {
        visible_layer_list: vec![true; layer_list.layer_ids.read().len()],
        wireframed: WireframeState::None,
        debug_hover: false,
        current_hovered_element: None,
        show_tilegrid: false,
        debug_table_cells: false,
        viewport: Rect::new(0.0, 0.0, 800.0, 600.0),
        tile_list: None,
        dpi_scale_factor: 1.0,
    };
    let painter = Painter::new(layer_list, Some(font_system));
    pieces
        .into_iter()
        .flat_map(|(id, _)| painter.paint_element(id, &state))
        .filter_map(|command| match command {
            PaintCommand::Text(text) => Some(text.text.to_string()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_long_word_overflows_its_box_by_default() {
    let (tree, _, [block]) = lay_out(
        &format!(r#"<body style="margin: 0"><div id="block" style="width: 100px">{LONG_WORD}</div></body>"#),
        ["block"],
    );
    let text = text_boxes(&tree, block);
    assert_eq!(text.len(), 1);
    assert!(text[0].width > 150.0, "the word is not broken: {:?}", text[0]);
}

#[test]
fn a_long_word_breaks_where_the_style_allows_it() {
    for style in [
        "overflow-wrap: break-word",
        "overflow-wrap: anywhere",
        "word-wrap: break-word",
        "word-break: break-word",
        "word-break: break-all",
    ] {
        let (tree, _, [node]) = lay_out(
            &format!(
                r#"<body style="margin: 0"><div id="block" style="width: 100px; {style}">{LONG_WORD}</div></body>"#
            ),
            ["block"],
        );
        let block = border_box(&tree, node);
        let text = text_boxes(&tree, node);
        for piece in &text {
            assert!(
                piece.x + piece.width <= block.x + block.width + 0.5,
                "{style}: the text stays in its box: {piece:?} in {block:?}"
            );
        }
        // Three lines at least, at the default 16px.
        let height: f64 = text.iter().map(|piece| piece.height).sum();
        assert!(height > 40.0, "{style}: the word takes several lines: {text:?}");
    }
}

/// `break-word` breaks a word only to keep it inside its line; the word still counts whole
/// towards the min-content width. `anywhere` and `break-all` breaks count.
#[test]
fn only_anywhere_and_break_all_shrink_the_min_content_width() {
    let (tree, _, [normal, break_word, anywhere, break_all]) = lay_out(
        &format!(
            r#"<table style="width: 1px; border-spacing: 0"><tr>
                <td id="normal" style="padding: 0">{LONG_WORD}</td>
                <td id="break-word" style="padding: 0; overflow-wrap: break-word">{LONG_WORD}</td>
                <td id="anywhere" style="padding: 0; overflow-wrap: anywhere">{LONG_WORD}</td>
                <td id="break-all" style="padding: 0; word-break: break-all">{LONG_WORD}</td>
            </tr></table>"#
        ),
        ["normal", "break-word", "anywhere", "break-all"],
    );
    let width = |node| border_box(&tree, node).width;
    assert!(width(normal) > 150.0, "normal: {}", width(normal));
    assert_eq!(width(break_word), width(normal), "break-word keeps the word whole");
    assert!(width(anywhere) < 30.0, "anywhere is a letter wide: {}", width(anywhere));
    assert!(
        width(break_all) < 30.0,
        "break-all is a letter wide: {}",
        width(break_all)
    );
}

/// Text that is itself a flex item is not in a line box: its automatic minimum is its min-content
/// width, so under `break-word` it keeps the word whole and overflows, as in other browsers.
#[test]
fn a_flex_item_keeps_its_min_content_width() {
    let (tree, _, [break_word, anywhere]) = lay_out(
        &format!(
            r#"<body style="margin: 0">
                <div id="break-word" style="display: flex; width: 100px; overflow-wrap: break-word">{LONG_WORD}</div>
                <div id="anywhere" style="display: flex; width: 100px; overflow-wrap: anywhere">{LONG_WORD}</div>
            </body>"#
        ),
        ["break-word", "anywhere"],
    );
    let widest = |node| {
        text_boxes(&tree, node)
            .iter()
            .map(|piece| piece.width)
            .fold(0.0, f64::max)
    };
    assert!(widest(break_word) > 150.0, "break-word: {}", widest(break_word));
    assert!(widest(anywhere) <= 100.5, "anywhere: {}", widest(anywhere));
}

/// `nowrap` keeps a block's line together even where it is made of several inline boxes.
#[test]
fn a_nowrap_block_keeps_mixed_inline_content_on_one_line() {
    let (tree, _, [wraps, nowrap]) = lay_out(
        r#"<body style="margin: 0">
            <div id="wraps" style="width: 100px">With <b>bold part</b> and <i>italic part</i> after</div>
            <div id="nowrap" style="width: 100px; white-space: nowrap">With <b>bold part</b> and <i>italic part</i> after</div>
        </body>"#,
        ["wraps", "nowrap"],
    );
    let rows = |node| {
        let mut tops: Vec<i64> = text_boxes(&tree, node)
            .iter()
            .map(|piece| piece.y.round() as i64)
            .collect();
        tops.dedup();
        tops.len()
    };
    assert!(rows(wraps) > 1, "without nowrap the line wraps");
    assert_eq!(rows(nowrap), 1, "with nowrap it does not");
}

#[test]
fn ellipsis_cuts_the_text_at_the_end_edge() {
    let ellipsis = "white-space: nowrap; overflow: hidden; text-overflow: ellipsis";
    let html = |style: &str, text: &str| {
        format!(r#"<body style="margin: 0"><div id="block" style="width: 120px; {style}">{text}</div></body>"#)
    };
    let long = "A rather long line of text that gets cut off";

    let painted = painted_texts(&html(ellipsis, long), "block");
    assert_eq!(painted.len(), 1);
    assert!(painted[0].ends_with('\u{2026}'), "the cut is marked: {painted:?}");
    assert!(long.starts_with(painted[0].trim_end_matches('\u{2026}')));
    assert!(painted[0].chars().count() < long.chars().count());

    // Text that fits is left alone.
    assert_eq!(painted_texts(&html(ellipsis, "Short"), "block"), ["Short"]);
    // `clip`, and an ellipsis on a box whose overflow shows, change nothing.
    let clip = "white-space: nowrap; overflow: hidden; text-overflow: clip";
    assert_eq!(painted_texts(&html(clip, long), "block"), [long]);
    let visible = "white-space: nowrap; text-overflow: ellipsis";
    assert_eq!(painted_texts(&html(visible, long), "block"), [long]);
}

/// Across several inline boxes, the run at the edge is cut and those past it are not painted.
#[test]
fn ellipsis_cuts_a_line_of_several_inline_boxes() {
    let painted = painted_texts(
        r#"<body style="margin: 0"><div id="block" style="width: 120px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis">With <b>bold part</b> and <i>italic part</i> after</div></body>"#,
        "block",
    );
    let joined = painted.concat();
    assert!(
        joined.ends_with('\u{2026}'),
        "the line ends in the ellipsis: {painted:?}"
    );
    assert!(
        !joined.contains("after"),
        "the runs past the edge are gone: {painted:?}"
    );
    assert!(joined.starts_with("With"), "{painted:?}");
}

/// A run that wrapped is left whole even where one word in it overflows: the ellipsis marks a
/// line cut at the edge, and cutting the run there would drop its other lines.
#[test]
fn ellipsis_leaves_a_wrapped_run_whole() {
    let text = format!("a few words then {LONG_WORD} and more after");
    let painted = painted_texts(
        &format!(
            r#"<body style="margin: 0"><div id="block" style="width: 100px; overflow: hidden; text-overflow: ellipsis">{text}</div></body>"#
        ),
        "block",
    );
    assert_eq!(painted, [text]);
}

/// A long word among inline boxes is a box of its own; it breaks like a word in a run of plain
/// text does.
#[test]
fn a_long_word_breaks_among_inline_boxes() {
    let (tree, _, [node]) = lay_out(
        &format!(
            r#"<body style="margin: 0"><div id="block" style="width: 100px; overflow-wrap: break-word">See <b>this</b> {LONG_WORD} now</div></body>"#
        ),
        ["block"],
    );
    let block = border_box(&tree, node);
    for piece in text_boxes(&tree, node) {
        assert!(
            piece.x + piece.width <= block.x + block.width + 0.5,
            "the text stays in its box: {piece:?} in {block:?}"
        );
    }
}

/// A `nowrap` line is not split between the bands beside a float and below it: too wide for the
/// room beside the float, the whole line goes below it.
#[test]
fn a_nowrap_line_beside_a_float_stays_whole() {
    let (tree, _, [block]) = lay_out(
        r#"<body style="margin: 0"><div id="block" style="width: 300px; white-space: nowrap"><div style="float: left; width: 150px; height: 60px"></div>With <b>bold part</b> and <i>italic part</i> after that and more</div></body>"#,
        ["block"],
    );
    let text = text_boxes(&tree, block);
    assert!(text.len() > 1, "{text:?}");
    for piece in &text {
        assert_eq!(piece.y, text[0].y, "one line: {text:?}");
    }
    assert!(text[0].y >= 60.0, "below the float: {:?}", text[0]);
}

/// A line beside a float is charged against the float's band at the height it renders at: at
/// least the block's strut, when the text on it is smaller. Lines that would reach below the
/// float go below it, at the full width.
#[test]
fn a_line_beside_a_float_is_charged_its_strut() {
    for (block, text) in [
        (
            "font-size: 40px; line-height: 40px",
            "font-size: 16px; line-height: 16px",
        ),
        ("font-size: 40px; line-height: 40px", "font-size: 16px"),
        ("font-size: 16px; line-height: 40px", "line-height: 16px"),
    ] {
        let (tree, _, [node]) = lay_out(
            &format!(
                r#"<body style="margin: 0"><div id="block" style="width: 300px; {block}"><div style="float: left; width: 150px; height: 48px"></div><span style="{text}">one two three four five six seven eight nine ten eleven twelve thirteen fourteen</span></div></body>"#
            ),
            ["block"],
        );
        // The words; a collapsed space at a break is a piece of its own, a few px wide.
        let pieces: Vec<_> = text_boxes(&tree, node)
            .into_iter()
            .filter(|piece| piece.width > 8.0)
            .collect();
        assert!(pieces.len() > 1, "{block} | {text}: {pieces:?}");
        // Each line: its top and where its first word starts (after a space at the break, if any).
        let mut lines: Vec<(f64, f64)> = Vec::new();
        for piece in &pieces {
            match lines.iter_mut().find(|(y, _)| (y - piece.y).abs() < 0.5) {
                Some(line) => line.1 = line.1.min(piece.x),
                None => lines.push((piece.y, piece.x)),
            }
        }
        for (y, x) in &lines {
            assert!(
                *x < 10.0 || *y < 48.0,
                "{block} | {text}: a line beside the float starts below it, at {y}: {lines:?}"
            );
        }
        assert!(
            lines.iter().any(|(y, x)| *x < 10.0 && *y >= 47.5),
            "{block} | {text}: lines below the float: {lines:?}"
        );
    }
}

/// Text items that touch are kept on one line together, but one of them that may break inside
/// its words still breaks: the parentheses around a long link stay whole beside it.
#[test]
fn a_long_word_breaks_beside_the_text_it_touches() {
    let (tree, _, [block]) = lay_out(
        &format!(
            r#"<body style="margin: 0"><div id="block" style="width: 100px; overflow-wrap: anywhere">(<a>{LONG_WORD}</a>)</div></body>"#
        ),
        ["block"],
    );
    let block_box = border_box(&tree, block);
    let text = text_boxes(&tree, block);
    assert_eq!(text.len(), 3, "{text:?}");
    for piece in &text {
        assert!(
            piece.x + piece.width <= block_box.x + block_box.width + 0.5,
            "the text stays in its box: {piece:?} in {block_box:?}"
        );
    }
    assert!(text[1].height > 40.0, "the word takes several lines: {:?}", text[1]);
    // A parenthesis is one grapheme: it cannot be squeezed.
    assert_eq!(text[0].width, text[2].width, "{text:?}");
    assert!(text[0].width > 4.0, "{:?}", text[0]);
}

/// A `nowrap` line holding an inline-block cannot be measured before layout; it stays beside the
/// float rather than being sent below it.
#[test]
fn a_nowrap_line_with_an_inline_block_stays_beside_a_float() {
    let (tree, _, [block]) = lay_out(
        r#"<body style="margin: 0"><div id="block" style="width: 300px; white-space: nowrap"><div style="float: left; width: 150px; height: 60px"></div>Go <span style="display: inline-block; width: 20px; height: 10px"></span> on</div></body>"#,
        ["block"],
    );
    let text = text_boxes(&tree, block);
    assert!(!text.is_empty());
    for piece in &text {
        assert!(piece.y < 60.0, "beside the float: {text:?}");
        assert!(piece.x >= 150.0, "beside the float: {text:?}");
    }
}

/// The same line with text too wide for the room beside the float: the text that can be
/// measured is already too wide, so the line goes below the float.
#[test]
fn a_nowrap_line_too_wide_beside_a_float_goes_below_it_with_an_inline_block() {
    let (tree, _, [block]) = lay_out(
        r#"<body style="margin: 0"><div id="block" style="width: 300px; white-space: nowrap"><div style="float: left; width: 250px; height: 60px"></div>Go on and on and on <span style="display: inline-block; width: 20px; height: 10px"></span> on</div></body>"#,
        ["block"],
    );
    let text = text_boxes(&tree, block);
    assert!(!text.is_empty());
    for piece in &text {
        assert!(piece.y >= 60.0, "below the float: {text:?}");
    }
}

/// `nowrap` on an inline element keeps its own text on one line inside a block that wraps.
#[test]
fn a_nowrap_inline_keeps_its_text_on_one_line() {
    let (tree, _, [span]) = lay_out(
        r#"<body style="margin: 0">
            <div style="width: 100px">Some <span id="span" style="white-space: nowrap">words that do not wrap</span> after</div>
        </body>"#,
        ["span"],
    );
    let mut tops: Vec<i64> = text_boxes(&tree, span)
        .iter()
        .map(|piece| piece.y.round() as i64)
        .collect();
    tops.dedup();
    assert_eq!(tops.len(), 1, "the nowrap text stays on one line");
}

/// No space between a `nowrap` run and the text after it, so the line cannot break there.
#[test]
fn a_nowrap_inline_stays_with_the_text_it_touches() {
    let (tree, _, [block]) = lay_out(
        r#"<body style="margin: 0">
            <div id="block" style="width: 120px">aaaa <span style="white-space: nowrap">one two</span><b>three</b></div>
        </body>"#,
        ["block"],
    );
    let boxes = text_boxes(&tree, block);
    let three = boxes.last().expect("text");
    let two = boxes.iter().rev().nth(1).expect("text");
    assert_eq!(two.y.round(), three.y.round(), "`two` and `three` share a line");
}

#[test]
fn a_space_at_the_edge_of_a_full_line_adds_no_line() {
    // The box fills the line all but 2px, so the space after it does not fit and starts the next
    // row, where it is removed (css-text-3 §4.1.2). The word after it is on the second line.
    let (tree, _, [full, roomy]) = lay_out(
        r#"<body style="margin: 0">
        <p id="full" style="margin: 0; width: 300px; line-height: 20px"><span style="display: inline-block; width: 298px; height: 10px"></span> word</p>
        <p id="roomy" style="margin: 0; width: 300px; line-height: 20px"><span style="display: inline-block; width: 280px; height: 10px"></span> word word</p>
        </body>"#,
        ["full", "roomy"],
    );
    let full_box = border_box(&tree, full);
    let roomy_box = border_box(&tree, roomy);
    assert!(
        (full_box.height - roomy_box.height).abs() < 0.5,
        "two lines either way: {} vs {}",
        full_box.height,
        roomy_box.height
    );
    let word = text_boxes(&tree, full).last().copied().expect("the word");
    // Each line is 20px.
    let line = (word.y - full_box.y) / 20.0;
    assert!((1.0..2.0).contains(&line), "the word is on the second line: {word:?}");
}

#[test]
fn a_space_after_a_broken_word_keeps_no_width() {
    // The space after the word starts the next line, where it is removed (css-text-3 §4.1.2),
    // even though a space that may break inside words is given a minimum width.
    let (tree, _, [block, after]) = lay_out(
        &format!(
            r#"<body style="margin: 0"><div id="block" style="width: 100px; overflow-wrap: break-word"><b>x</b>{LONG_WORD} <i id="after">go</i></div></body>"#
        ),
        ["block", "after"],
    );
    let left = border_box(&tree, block).x;
    let go = text_boxes(&tree, after)[0];
    assert!((go.x - left).abs() < 0.5, "go starts its line: {go:?}");
}

#[test]
fn the_line_after_a_float_band_starts_at_the_edge() {
    // The line beside the float ends with a space that does not fit there. It is the break
    // between the bands, and CSS removes it (css-text-3 §4.1.2): the next line starts at the
    // block's edge, not one space in. The space between words is drawn as an NBSP. Lines are
    // 20px and the float is one line tall, so the band does not depend on the font's own line
    // height.
    let html = |float: f64| {
        format!(
            r#"<body style="margin: 0"><div id="block" style="width: 245px; line-height: 20px"><div style="float: left; width: {float}px; height: 20px"></div><b>one</b> one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty</div></body>"#
        )
    };
    // The words, not the spaces, in reading order.
    let words = |tree: &LayoutTree, block: NodeId| {
        let mut words: Vec<Rect> = tree
            .arena
            .values()
            .filter(|el| {
                matches!(&el.context, ElementContext::Text(t) if !t.text.trim().is_empty())
                    && within(tree, el.dom_node_id, block)
            })
            .map(|el| el.box_model.border_box)
            .collect();
        words.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));
        words
    };
    // How wide "one one two three" and a space are in this font, measured with a float that takes
    // no room. The band is wider than the words by 3/4 of a space: the line is broken on widths a
    // little wider than the rounded word boxes, and the space after "three" still does not fit.
    let (tree, _, [block]) = lay_out(&html(0.0), ["block"]);
    let (three, four) = (words(&tree, block)[3], words(&tree, block)[4]);
    let space = four.x - (three.x + three.width);
    let float = 245.0 - (three.x + three.width - border_box(&tree, block).x + 0.75 * space);

    let (tree, _, [block]) = lay_out(&html(float), ["block"]);
    let block_box = border_box(&tree, block);
    // Each line: how far below the block's top and how far in it starts, and how many words it has.
    let mut lines: Vec<(f64, f64, usize)> = Vec::new();
    for rect in words(&tree, block) {
        match lines.last_mut() {
            Some((y, _, count)) if (rect.y - block_box.y - *y).abs() < 1.0 => *count += 1,
            _ => lines.push((rect.y - block_box.y, rect.x - block_box.x, 1)),
        }
    }
    assert!(lines.len() > 2, "lines below the float ({float}px): {lines:?}");
    let (y, x, count) = lines[0];
    assert!(
        y.abs() < 1.0 && (x - float).abs() < 0.5 && count == 4,
        "one one two three, beside the float ({float}px): {lines:?}"
    );
    assert!(
        lines[1..].iter().all(|(y, x, _)| *y > 10.0 && x.abs() < 0.5),
        "the lines below the float start at the edge: {lines:?}"
    );
}

#[test]
fn an_nbsp_after_a_float_band_split_is_kept() {
    // The band beside the float ends right after "abcdefgh", so the line breaks at the space after
    // it, which is dropped. The `&nbsp;` after that space is content: it starts the next line, and
    // "bbb" comes after it and the space that follows (css-text-3 §4.1.2).
    let html = |float: f64| {
        format!(
            r#"<body style="margin: 0"><div id="block" style="width: 200px"><div style="float: left; width: {float}px; height: 30px"></div><b>x</b>abcdefgh &nbsp; <i id="word">bbb</i> ccc ddd eee fff ggg hhh iii jjj kkk</div></body>"#
        )
    };
    // "x", "abcdefgh" and the space after it, the first pieces of text that take room.
    let head = |tree: &LayoutTree, block: NodeId| {
        let mut pieces = text_boxes(tree, block).into_iter().filter(|rect| rect.width > 0.0);
        let x = pieces.next().expect("x");
        let abc = pieces.next().expect("abcdefgh");
        (x, abc, pieces.next().expect("the space").width)
    };
    // How wide "xabcdefgh" and a space are in this font, measured with a float that takes no
    // room. The band is wider than the words by 3/4 of a space: the line is broken on widths a
    // little wider than the rounded word boxes, and the space after "abcdefgh" still does not fit.
    let (tree, _, [block]) = lay_out(&html(0.0), ["block"]);
    let (_, abc, space) = head(&tree, block);
    let float = 200.0 - (abc.x + abc.width - border_box(&tree, block).x + 0.75 * space);

    let (tree, _, [block, word]) = lay_out(&html(float), ["block", "word"]);
    let left = border_box(&tree, block).x;
    let (x, abc, _) = head(&tree, block);
    assert!(
        (x.x - left - float).abs() < 0.5 && (abc.y - x.y).abs() < 0.5,
        "xabcdefgh is beside the float ({float}px): {x:?} {abc:?}"
    );
    let bbb = text_boxes(&tree, word)[0];
    assert!(bbb.y > abc.y + 0.5, "bbb is on the second line: {bbb:?}");
    // One NBSP and one space, each as wide as the space after "bbb".
    let space = text_boxes(&tree, block)
        .into_iter()
        .find(|rect| (rect.y - bbb.y).abs() < 0.5 && rect.x > bbb.x)
        .expect("the space after bbb")
        .width;
    assert!(space > 1.0, "a space has a width: {space}");
    let offset = bbb.x - left;
    assert!(
        (offset - 2.0 * space).abs() < 0.5,
        "bbb starts after the NBSP and a space ({space} each): {offset}"
    );
}

#[test]
fn an_nbsp_that_starts_a_wrapped_row_is_kept() {
    // The row ends after "aaaa": the space after it is dropped at the break, and the `&nbsp;` is
    // content, so it starts the next row and "bbb" comes after it and the space that follows
    // (css-text-3 §4.1.2). The word splitter cuts both texts into word boxes: the indented one
    // because of its indent, the other because of the `<b>` beside it.
    for (style, head) in [("text-indent: 20px", ""), ("", "<b>x</b>")] {
        let html = |width: f64| {
            format!(
                r#"<body style="margin: 0"><div id="block" style="width: {width}px; {style}">{head}aaaa &nbsp; bbb ccc</div></body>"#
            )
        };
        // Where "aaaa" ends and how wide a space is, on one line.
        let (tree, _, [block]) = lay_out(&html(700.0), ["block"]);
        let left = border_box(&tree, block).x;
        let boxes = text_boxes(&tree, block);
        let aaaa = boxes
            .iter()
            .copied()
            .max_by(|a, b| a.width.total_cmp(&b.width))
            .expect("aaaa");
        let space = boxes
            .iter()
            .find(|rect| rect.x > aaaa.x)
            .expect("the space after aaaa")
            .width;
        assert!(space > 1.0, "{style}{head}: a space has a width: {space}");

        // Half a space past "aaaa": the `&nbsp;` does not fit after it.
        let (tree, _, [block]) = lay_out(&html(aaaa.x + aaaa.width - left + 0.5 * space), ["block"]);
        let left = border_box(&tree, block).x;
        let first = text_boxes(&tree, block)[0].y;
        let bbb = text_boxes(&tree, block)
            .into_iter()
            .find(|rect| rect.y > first + 0.5 && rect.width > 2.0 * space)
            .expect("bbb on the second row");
        let offset = bbb.x - left;
        assert!(
            (offset - 2.0 * space).abs() < 0.5,
            "{style}{head}: bbb starts after the NBSP and a space ({space} each): {offset}"
        );
    }
}
