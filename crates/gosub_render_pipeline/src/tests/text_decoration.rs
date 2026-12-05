//! `text-decoration-color`, `-thickness` and `text-underline-offset`: carried on each piece of page
//! text's paint command, taken from the box that sets the lines (the decorating box), not from
//! the text's own element.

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
use crate::layouter::{CanLayout as _, ElementContext, LayoutElementId, LayoutTree};
use crate::painter::commands::brush::Brush;
use crate::painter::commands::text::Text;
use crate::painter::commands::PaintCommand;
use crate::painter::Painter;
use crate::rendertree_builder::tree::RenderTree;
use crate::tiler::TileList;

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

fn state() -> BrowserState {
    BrowserState {
        visible_layer_list: vec![true; 8],
        wireframed: WireframeState::None,
        debug_hover: false,
        current_hovered_element: None,
        show_tilegrid: false,
        debug_table_cells: false,
        viewport: Rect::new(0.0, 0.0, 800.0, 600.0),
        tile_list: None,
        dpi_scale_factor: 1.0,
    }
}

/// `html` laid out in an 800x600 viewport, the font system it was measured with, and the one
/// piece of text directly inside the element with this `id`.
fn lay_out(html: &str, id: &str) -> (LayoutTree, Arc<Mutex<dyn FontSystem>>, LayoutElementId) {
    let mut doc = html_compile::<Config>(html);
    doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
    let adapter = GosubDocumentAdapter::<Config>::new(Arc::new(doc));
    fn find(a: &GosubDocumentAdapter<Config>, node: NodeId, id: &str) -> Option<NodeId> {
        if a.doc.attribute(node, "id") == Some(id) {
            return Some(node);
        }
        a.doc.children(node).iter().find_map(|&child| find(a, child, id))
    }
    let node = find(&adapter, adapter.doc.root(), id).unwrap_or_else(|| panic!("no element with id {id}"));
    let mut render_tree = RenderTree::new(Arc::new(adapter));
    render_tree.parse().expect("render tree");
    let font_system: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(ParleyFontSystem::new()));
    let mut layouter =
        TaffyLayouter::with_font_system_and_media_store(Arc::clone(&font_system), Arc::new(MediaStore::new()));
    let tree: LayoutTree = layouter.layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
    let texts: Vec<_> = tree
        .arena
        .values()
        .filter(|el| {
            matches!(el.context, ElementContext::Text(_)) && tree.render_tree.doc.parent(el.dom_node_id) == Some(node)
        })
        .map(|el| el.id)
        .collect();
    let [text] = texts[..] else {
        panic!("one piece of text in #{id}");
    };
    (tree, font_system, text)
}

/// The text command painted for the one piece of text directly inside the element with this
/// `id`.
fn text_in(html: &str, id: &str) -> Text {
    let (tree, font_system, text) = lay_out(html, id);
    let painter = Painter::new(Arc::new(LayerList::new(Arc::new(tree))), Some(font_system));
    let commands = painter.paint_element(text, &state());
    let [PaintCommand::Text(text)] = &commands[..] else {
        panic!("one text command: {commands:#?}");
    };
    text.clone()
}

/// The tops of the 256px tile rows the text inside `id` is painted on.
fn tile_rows(html: &str, id: &str) -> Vec<i64> {
    let (tree, _, text) = lay_out(html, id);
    let mut tile_list = TileList::from_arc(Arc::new(LayerList::new(Arc::new(tree))), Dimension::new(256.0, 256.0));
    tile_list.generate();
    let rows: std::collections::BTreeSet<_> = tile_list
        .get_tiles_for_element(text)
        .into_iter()
        .filter_map(|id| tile_list.get_tile(id).map(|tile| tile.rect.y as i64))
        .collect();
    rows.into_iter().collect()
}

fn rgba(text: &Text) -> Option<[u8; 4]> {
    let byte = |v: f32| (v * 255.0).round() as u8;
    text.decoration
        .color
        .as_ref()
        .map(|c| [byte(c.r()), byte(c.g()), byte(c.b()), byte(c.a())])
}

#[test]
fn the_lines_are_drawn_in_text_decoration_color() {
    let text = text_in(
        r#"<p id="p" style="text-decoration: underline rgb(255, 0, 0)">Hello</p>"#,
        "p",
    );
    assert!(text.font_info.underline);
    assert_eq!(rgba(&text), Some([255, 0, 0, 255]));

    let html =
        r#"<p id="p" style="text-decoration-line: line-through; text-decoration-color: rgb(0, 0, 255)">Hello</p>"#;
    assert_eq!(rgba(&text_in(html, "p")), Some([0, 0, 255, 255]));

    // The initial `currentcolor` is the decorating box's colour: a link's underline is the link's.
    let html = r#"<p><a id="a" href="x" style="color: rgb(0, 128, 0)">Hello</a></p>"#;
    let text = text_in(html, "a");
    assert!(text.font_info.underline, "the user agent underlines links");
    assert_eq!(rgba(&text), Some([0, 128, 0, 255]));
}

/// Text inside a decorating box takes that box's colour, thickness and offset, whatever its own
/// element says (css-text-decor-4 §2.3, §2.4, §2.8).
#[test]
fn text_inside_a_decorating_box_draws_that_boxs_lines() {
    let html = r#"<p style="color: rgb(0, 128, 0); text-decoration: underline; text-decoration-thickness: 3px; text-underline-offset: 2px">a
        <span id="s" style="color: rgb(0, 0, 255); text-decoration-color: rgb(255, 0, 0); text-decoration-thickness: 9px; text-underline-offset: 7px">b</span></p>"#;
    let text = text_in(html, "s");
    assert!(text.font_info.underline);
    assert_eq!(rgba(&text), Some([0, 128, 0, 255]));
    assert_eq!(text.decoration.thickness, Some(3.0));
    assert_eq!(text.decoration.underline_offset, Some(2.0));
    let Brush::Solid(colour) = &text.brush else {
        panic!("a solid text colour");
    };
    assert_eq!(colour.b(), 1.0, "the text itself is in its own colour");
}

/// `text-underline-offset` inherits, so one set on an ancestor reaches the underline of a box
/// inside it; a percentage there is of the decorating box's font size.
#[test]
fn the_underline_offset_is_inherited_into_the_decorating_box() {
    let html =
        r#"<div style="text-underline-offset: 4px"><p id="p" style="text-decoration: underline">Hello</p></div>"#;
    assert_eq!(text_in(html, "p").decoration.underline_offset, Some(4.0));

    let html = r#"<div style="text-underline-offset: 25%"><p id="p" style="font-size: 32px; text-decoration: underline; text-decoration-thickness: 10%">Hello</p></div>"#;
    let text = text_in(html, "p");
    assert_eq!(text.decoration.underline_offset, Some(8.0));
    assert!(text.decoration.thickness.is_some_and(|t| (t - 3.2).abs() < 1e-4));
}

#[test]
fn without_them_the_font_places_the_lines() {
    let text = text_in(r#"<p id="p" style="text-decoration: underline">Hello</p>"#, "p");
    assert_eq!(text.decoration.thickness, None);
    assert_eq!(text.decoration.underline_offset, None);
    let html = r#"<p id="p" style="text-decoration: underline; text-decoration-thickness: from-font; text-underline-offset: auto">Hello</p>"#;
    let text = text_in(html, "p");
    assert_eq!(text.decoration.thickness, None);
    assert_eq!(text.decoration.underline_offset, None);
}

/// Under `opacity` the text sits in an opacity group that is faded as a whole when composited,
/// lines and all, so neither the text nor its lines are faded here, or they would be faded twice.
#[test]
fn under_opacity_the_lines_are_left_to_the_group_as_the_text_is() {
    let html =
        r#"<p id="p" style="opacity: 0.4; color: rgb(255, 0, 0); text-decoration: underline rgb(0, 0, 255)">Hello</p>"#;
    let text = text_in(html, "p");
    let Brush::Solid(colour) = &text.brush else {
        panic!("a solid text colour");
    };
    assert_eq!(colour.a(), 1.0);
    assert_eq!(rgba(&text), Some([0, 0, 255, 255]));
}

/// A line placed outside its text by its offset and thickness gets the tiles it reaches, below
/// and above, or a tile edge cuts it off.
#[test]
fn a_line_outside_its_text_gets_the_tiles_it_reaches() {
    let at = |top: u32, style: &str| {
        format!(
            r#"<body style="margin: 0; font: 24px sans-serif"><div style="height: 800px"></div><p id="p" style="position: absolute; top: {top}px; margin: 0; line-height: 30px; text-decoration: underline red; {style}">Hello</p></body>"#
        )
    };
    // The text ends at 250px, in the first row; the line goes from about 252px to 264px.
    assert_eq!(tile_rows(&at(220, ""), "p"), vec![0]);
    let below = at(220, "text-decoration-thickness: 12px; text-underline-offset: 8px");
    assert_eq!(tile_rows(&below, "p"), vec![0, 256]);
    // The text starts at 262px, in the second row; the line is at about 246px.
    let above = at(262, "text-decoration-thickness: 4px; text-underline-offset: -40px");
    assert_eq!(tile_rows(&above, "p"), vec![0, 256]);
    // A thick line-through grows both ways from the middle of the text.
    let through = at(
        262,
        "text-decoration: line-through red; text-decoration-thickness: 40px",
    );
    assert_eq!(tile_rows(&through, "p"), vec![0, 256]);
}

/// A line box shorter than the font puts the baseline outside the box, and the line further out:
/// with `line-height: 0` the box is at 244px and has no height, the baseline is 9px below it
/// and the line is drawn from 257px to 263px, in the second row. (The glyphs themselves get no
/// tiles there, GOS-613.)
#[test]
fn a_line_below_a_short_line_box_gets_its_tiles() {
    let at = |top: u32| {
        format!(
            r#"<body style="margin: 0; font: 24px sans-serif"><div style="height: 800px"></div><p id="p" style="position: absolute; top: {top}px; margin: 0; line-height: 0; text-decoration: underline red; text-decoration-thickness: 6px; text-underline-offset: 4px">H</p></body>"#
        )
    };
    assert_eq!(tile_rows(&at(244), "p"), vec![0, 256]);
}

/// A shadow draws the lines too, moved by its offset: the shadow of a line moved down gets the
/// tiles below the line's own. The line is drawn from about 184px, its shadow from 294px.
#[test]
fn a_lines_shadow_gets_the_tiles_it_reaches() {
    let at = |shadow: &str| {
        format!(
            r#"<body style="margin: 0; font: 24px sans-serif"><div style="height: 800px"></div><p id="p" style="position: absolute; top: 100px; margin: 0; line-height: 30px; text-decoration: underline red; text-decoration-thickness: 6px; text-underline-offset: 60px; {shadow}">Hello</p></body>"#
        )
    };
    assert_eq!(tile_rows(&at(""), "p"), vec![0]);
    assert_eq!(tile_rows(&at("text-shadow: 0 110px blue"), "p"), vec![0, 256]);
}

/// A thickness or offset too large to paint still leaves the text on its tiles.
#[test]
fn an_endless_line_leaves_the_text_its_tiles() {
    let at = |style: &str| {
        format!(
            r#"<body style="margin: 0; font: 24px sans-serif"><p id="p" style="margin: 0; text-decoration: underline red; {style}">Hello</p></body>"#
        )
    };
    for style in [
        "text-underline-offset: 1e39px",
        "text-underline-offset: -1e39px",
        "text-decoration-thickness: 3e38px; text-underline-offset: 3e38px",
        "text-decoration: line-through red; text-decoration-thickness: 1e39px",
    ] {
        assert!(tile_rows(&at(style), "p").contains(&0), "{style}");
    }
}
