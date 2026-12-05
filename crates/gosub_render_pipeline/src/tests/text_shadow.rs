//! `text-shadow`: carried on each piece of page text's paint command, in list order, with
//! `currentColor` taken from the text's own `color`, and reaching the tiles it shows on.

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
use crate::painter::commands::text::TextShadow;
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

/// `html` laid out in an 800x600 viewport, the font system it was measured with, and the node with
/// id `id`.
fn lay_out(html: &str, id: &str) -> (LayoutTree, Arc<Mutex<dyn FontSystem>>, NodeId) {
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
    let tree = layouter.layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
    (tree, font_system, node)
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

/// The text pieces directly inside `node`.
fn texts(tree: &LayoutTree, node: NodeId) -> Vec<LayoutElementId> {
    tree.arena
        .values()
        .filter(|el| {
            matches!(el.context, ElementContext::Text(_)) && tree.render_tree.doc.parent(el.dom_node_id) == Some(node)
        })
        .map(|el| el.id)
        .collect()
}

/// The shadows painted with the text inside the element with this `id`, as (x, y, blur, rgba
/// 0..255).
fn shadows(html: &str, id: &str) -> Vec<(f64, f64, f64, [u8; 4])> {
    let (tree, font_system, node) = lay_out(html, id);
    let [text] = texts(&tree, node)[..] else {
        panic!("one piece of text in #{id}");
    };
    let painter = Painter::new(Arc::new(LayerList::new(Arc::new(tree))), Some(font_system));
    let commands = painter.paint_element(text, &state());
    let [PaintCommand::Text(text)] = &commands[..] else {
        panic!("one text command: {commands:#?}");
    };
    text.shadows
        .iter()
        .map(
            |TextShadow {
                 offset_x,
                 offset_y,
                 blur,
                 color,
             }| {
                let byte = |v: f32| (v * 255.0).round() as u8;
                (
                    *offset_x,
                    *offset_y,
                    *blur,
                    [byte(color.r()), byte(color.g()), byte(color.b()), byte(color.a())],
                )
            },
        )
        .collect()
}

#[test]
fn text_carries_every_shadow_in_order() {
    let html = r#"<p id="p" style="text-shadow: 1px 2px 3px rgb(255, 0, 0), -4px -5px rgb(0, 128, 0)">Hello</p>"#;
    assert_eq!(
        shadows(html, "p"),
        vec![(1.0, 2.0, 3.0, [255, 0, 0, 255]), (-4.0, -5.0, 0.0, [0, 128, 0, 255])]
    );
}

#[test]
fn no_text_shadow_is_none() {
    assert_eq!(shadows(r#"<p id="p">Hello</p>"#, "p"), vec![]);
    let html = r#"<div style="text-shadow: 1px 1px red"><p id="p" style="text-shadow: none">Hello</p></div>"#;
    assert_eq!(shadows(html, "p"), vec![], "`none` overrides the inherited shadow");
}

/// A shadow with no colour is in `currentColor`, the colour of the text it is painted under, not
/// of the element that declared it.
#[test]
fn a_shadow_without_a_colour_is_in_the_texts_colour() {
    let html = r#"<p style="color: rgb(255, 0, 0); text-shadow: 2px 2px">a <span id="s" style="color: rgb(0, 0, 255)">b</span></p>"#;
    assert_eq!(shadows(html, "s"), vec![(2.0, 2.0, 0.0, [0, 0, 255, 255])]);
    let html = r#"<p style="color: rgb(255, 0, 0); text-shadow: 2px 2px currentcolor">a <span id="s" style="color: rgb(0, 0, 255)">b</span></p>"#;
    assert_eq!(shadows(html, "s"), vec![(2.0, 2.0, 0.0, [0, 0, 255, 255])]);
}

#[test]
fn a_transparent_shadow_is_dropped() {
    let html = r#"<p id="p" style="text-shadow: 1px 1px transparent, 2px 2px rgb(255, 0, 0)">Hello</p>"#;
    assert_eq!(shadows(html, "p"), vec![(2.0, 2.0, 0.0, [255, 0, 0, 255])]);
}

/// The shadow is faded as its text is. Under `opacity` the text sits in an opacity group that is
/// faded as a whole when composited, so neither is faded here, or they would be faded twice.
#[test]
fn a_shadow_fades_as_its_text_does() {
    let (tree, font_system, node) = lay_out(
        r#"<p id="p" style="opacity: 0.4; color: rgb(255, 0, 0); text-shadow: 1px 1px rgb(255, 0, 0)">Hello</p>"#,
        "p",
    );
    let [text] = texts(&tree, node)[..] else {
        panic!("one piece of text");
    };
    let painter = Painter::new(Arc::new(LayerList::new(Arc::new(tree))), Some(font_system));
    let commands = painter.paint_element(text, &state());
    let [PaintCommand::Text(text)] = &commands[..] else {
        panic!("one text command: {commands:#?}");
    };
    let Brush::Solid(colour) = &text.brush else {
        panic!("a solid text colour");
    };
    let [shadow] = &text.shadows[..] else {
        panic!("one shadow");
    };
    assert_eq!(shadow.color.a(), 1.0);
    assert_eq!(colour.a(), 1.0);
}

/// Text that ends inside the first 256px row of tiles, with a shadow 40px below it, is put on
/// the second row too, or that tile would cut the shadow off.
#[test]
fn a_shadow_reaches_the_tiles_it_shows_on() {
    let html = r#"<html><body style="margin: 0">
      <p id="p" style="position: absolute; top: 220px; margin: 0; font-size: 16px; line-height: 20px; text-shadow: 0 40px red">Hello</p>
      <div style="height: 800px"></div>
    </body></html>"#;
    let (tree, _, node) = lay_out(html, "p");
    let [text] = texts(&tree, node)[..] else {
        panic!("one piece of text");
    };
    let bottom = tree.arena[&text].box_model.border_box.y + tree.arena[&text].box_model.border_box.height;
    assert!(bottom <= 256.0, "the text ends in the first row: {bottom}");
    let mut tile_list = TileList::from_arc(Arc::new(LayerList::new(Arc::new(tree))), Dimension::new(256.0, 256.0));
    tile_list.generate();
    let rows: std::collections::BTreeSet<_> = tile_list
        .get_tiles_for_element(text)
        .into_iter()
        .filter_map(|id| tile_list.get_tile(id).map(|tile| tile.rect.y as i64))
        .collect();
    assert_eq!(rows.into_iter().collect::<Vec<_>>(), vec![0, 256]);
}

/// Every piece of text on the page, painted: its text and how many shadows it carries.
fn shadowed_texts(html: &str) -> Vec<(String, usize)> {
    let (tree, font_system, _) = lay_out(html, "x");
    let ids: Vec<_> = tree
        .arena
        .values()
        .filter(|el| matches!(el.context, ElementContext::Text(_)))
        .map(|el| el.id)
        .collect();
    let painter = Painter::new(Arc::new(LayerList::new(Arc::new(tree))), Some(font_system));
    ids.into_iter()
        .flat_map(|id| painter.paint_element(id, &state()))
        .filter_map(|command| match command {
            PaintCommand::Text(text) => Some((text.text.to_string(), text.shadows.len())),
            _ => None,
        })
        .collect()
}

/// A list marker is text of its list item and is shadowed like the rest of it.
#[test]
fn a_list_markers_text_is_shadowed() {
    let html = r#"<ol id="x" style="text-shadow: 1px 1px red"><li>one</li></ol>"#;
    let texts = shadowed_texts(html);
    assert!(texts.iter().any(|(t, _)| t.starts_with('1')), "a marker: {texts:?}");
    assert!(texts.iter().all(|&(_, n)| n == 1), "{texts:?}");
}

/// A button's label is page text, not a control's value, and carries the button's shadow. The
/// UA sheet sets `text-shadow: none` on buttons, so one is not inherited.
#[test]
fn a_button_label_is_shadowed() {
    let html = r#"<div id="x"><button style="text-shadow: 1px 1px red">Go</button></div>"#;
    assert_eq!(shadowed_texts(html), vec![("Go".to_string(), 1)]);
    let html = r#"<div id="x" style="text-shadow: 1px 1px red"><button>Go</button></div>"#;
    assert_eq!(shadowed_texts(html), vec![("Go".to_string(), 0)]);
}

/// `text-shadow` inherits to every box, but only text paints it: a box with no text of its own
/// gets no more tiles for it.
#[test]
fn a_box_without_text_gets_no_tiles_for_a_text_shadow() {
    let html = r#"<html><body style="margin: 0">
      <div id="x" style="position: absolute; top: 100px; width: 100px; height: 100px; text-shadow: 0 80px red"></div>
      <div style="height: 800px"></div>
    </body></html>"#;
    let (tree, _, node) = lay_out(html, "x");
    let Some(id) = tree.arena.values().find(|el| el.dom_node_id == node).map(|el| el.id) else {
        panic!("#x is laid out");
    };
    let mut tile_list = TileList::from_arc(Arc::new(LayerList::new(Arc::new(tree))), Dimension::new(256.0, 256.0));
    tile_list.generate();
    let rows: std::collections::BTreeSet<_> = tile_list
        .get_tiles_for_element(id)
        .into_iter()
        .filter_map(|id| tile_list.get_tile(id).map(|tile| tile.rect.y as i64))
        .collect();
    assert_eq!(rows.into_iter().collect::<Vec<_>>(), vec![0]);
}
