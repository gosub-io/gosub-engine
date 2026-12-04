//! Collapsed table borders: the cells paint every border of the table, each segment in the
//! style of the border that won it (CSS 2 §17.6.2.1).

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

use super::overflow_clip::clip;
use crate::common::browser_state::{BrowserState, WireframeState};
use crate::common::document::pipeline_doc::GosubDocumentAdapter;
use crate::common::geo::{Dimension, Rect};
use crate::common::media::MediaStore;
use crate::layering::layer::LayerList;
use crate::layouter::taffy::TaffyLayouter;
use crate::layouter::{CanLayout as _, ElementContext, LayoutElementId};
use crate::painter::commands::border::BorderStyle;
use crate::painter::commands::brush::Brush;
use crate::painter::commands::rectangle::Rectangle;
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

/// `html` laid out in an 800x600 viewport, as a layer list, with the layout element of `id`.
fn lay_out(html: &str, id: &str) -> (Arc<LayerList>, LayoutElementId) {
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
    let mut layouter = TaffyLayouter::with_font_system_and_media_store(font_system, Arc::new(MediaStore::new()));
    let tree = layouter.layout(render_tree, Some(Dimension::new(800.0, 600.0)), 1.0);
    let element = tree
        .arena
        .values()
        .find(|el| el.dom_node_id == node && !matches!(el.context, ElementContext::TableBorderOverlay(_)))
        .expect("the element is laid out")
        .id;
    (Arc::new(LayerList::new(Arc::new(tree))), element)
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

fn rectangles(commands: Vec<PaintCommand>) -> Vec<Rectangle> {
    commands
        .into_iter()
        .filter_map(|cmd| match cmd {
            PaintCommand::Rectangle(r) => Some(r),
            _ => None,
        })
        .collect()
}

fn is_red(r: &Rectangle) -> bool {
    r.border()
        .brushes()
        .iter()
        .any(|b| matches!(b, Brush::Solid(c) if c.r8() == 255 && c.g8() == 0 && c.b8() == 0))
}

/// A row's wider border wins the line under it and is painted by the cells on both sides; the
/// row itself paints none. Between equally wide borders, solid beats dashed.
#[test]
fn a_row_border_is_painted_by_the_cells() {
    let (layers, table) = lay_out(
        r#"<html><body><table id="t" style="border-collapse: collapse">
          <tr id="r" style="border-bottom: 5px solid rgb(255, 0, 0)">
            <td style="border: 1px solid blue">a</td>
            <td style="border: 1px solid blue; border-left-style: dashed">b</td>
          </tr>
          <tr><td style="border: 1px solid blue">c</td><td style="border: 1px solid blue">d</td></tr>
        </table></body></html>"#,
        "t",
    );
    let tree = &layers.layout_tree;
    let painter = Painter::new(Arc::clone(&layers), None);
    let table_el = tree.get_node_by_id(table).unwrap();
    let overlay = table_el
        .children
        .iter()
        .copied()
        .find(|&id| {
            matches!(
                tree.get_node_by_id(id).unwrap().context,
                ElementContext::TableBorderOverlay(_)
            )
        })
        .expect("a collapsed table has a border overlay");
    let strips = rectangles(painter.paint_element(overlay, &state()));

    let red: Vec<&Rectangle> = strips.iter().filter(|r| is_red(r)).collect();
    assert!(!red.is_empty(), "the row's border is painted: {strips:?}");
    let top = red.iter().map(|r| r.rect().y).fold(f64::MAX, f64::min);
    let bottom = red
        .iter()
        .map(|r| r.rect().y + r.rect().height)
        .fold(f64::MIN, f64::max);
    assert_eq!(bottom - top, 5.0, "both halves of the 5px line");
    let left = red.iter().map(|r| r.rect().x).fold(f64::MAX, f64::min);
    let right = red.iter().map(|r| r.rect().x + r.rect().width).fold(f64::MIN, f64::max);
    assert!(
        right - left >= table_el.box_model.border_box.width - 1.0,
        "the line runs the width of the table, {left}..{right}"
    );
    assert!(
        strips
            .iter()
            .all(|r| !r.border().styles().contains(&BorderStyle::Dashed)),
        "b's dashed left border loses to a's solid right one"
    );

    // The row, its group and the table paint no border of their own.
    for id in tree.arena.keys().copied() {
        let el = tree.get_node_by_id(id).unwrap();
        if el.collapsed_borders.is_some() || id == overlay {
            continue;
        }
        let painted = rectangles(painter.paint_element(id, &state()));
        assert!(
            painted.iter().all(|r| !is_red(r)),
            "only the overlay paints the row's border, {id:?} did: {painted:?}"
        );
    }
}

/// A row's border runs on over the slots no cell covers: the row paints them.
#[test]
fn a_row_border_runs_over_empty_slots() {
    let (layers, table) = lay_out(
        r#"<html><body><table id="t" style="border-collapse: collapse">
          <tr><td>a</td><td>b</td><td>c</td></tr>
          <tr style="border-bottom: 4px solid rgb(255, 0, 0)"><td>d</td></tr>
        </table></body></html>"#,
        "t",
    );
    let tree = &layers.layout_tree;
    let painter = Painter::new(Arc::clone(&layers), None);
    let table_el = tree.get_node_by_id(table).unwrap();
    let overlay = table_el
        .children
        .iter()
        .copied()
        .find(|&id| {
            matches!(
                tree.get_node_by_id(id).unwrap().context,
                ElementContext::TableBorderOverlay(_)
            )
        })
        .expect("a collapsed table has a border overlay");
    let red: Vec<Rectangle> = rectangles(painter.paint_element(overlay, &state()))
        .into_iter()
        .filter(is_red)
        .collect();
    let left = red.iter().map(|r| r.rect().x).fold(f64::MAX, f64::min);
    let right = red.iter().map(|r| r.rect().x + r.rect().width).fold(f64::MIN, f64::max);
    assert!(
        right - left >= table_el.box_model.border_box.width - 1.0,
        "the line runs the width of the table, {left}..{right}: {red:?}"
    );
}

/// A border thinner than a device pixel still paints one; both its halves used to round onto
/// the line between the cells, and nothing was drawn.
#[test]
fn a_thin_border_paints_a_device_pixel() {
    let (layers, table) = lay_out(
        r#"<html><body><table id="t" style="border-collapse: collapse">
          <tr><td style="width: 19.75px; padding: 0; border-right: 0.5px solid rgb(255, 0, 0)">a</td><td>b</td></tr>
        </table></body></html>"#,
        "t",
    );
    let tree = &layers.layout_tree;
    let painter = Painter::new(Arc::clone(&layers), None);
    let overlay = tree
        .get_node_by_id(table)
        .unwrap()
        .children
        .iter()
        .copied()
        .find(|&id| {
            matches!(
                tree.get_node_by_id(id).unwrap().context,
                ElementContext::TableBorderOverlay(_)
            )
        })
        .expect("a collapsed table has a border overlay");
    let red: Vec<Rectangle> = rectangles(painter.paint_element(overlay, &state()))
        .into_iter()
        .filter(is_red)
        .collect();
    let width: f64 = red.iter().map(|r| r.rect().width).sum();
    assert_eq!(width, 1.0, "{red:?}");
}

/// The box of the element with `id` (not its table's border overlay).
fn element(layers: &LayerList, id: &str) -> LayoutElementId {
    let tree = &layers.layout_tree;
    let doc = &tree.render_tree.doc;
    tree.arena
        .values()
        .find(|el| {
            doc.attribute(el.dom_node_id, "id").as_deref() == Some(id)
                && !matches!(el.context, ElementContext::TableBorderOverlay(_))
        })
        .unwrap_or_else(|| panic!("no box for #{id}"))
        .id
}

/// The border overlay hanging under `owner`, if there is one.
fn overlay_under(layers: &LayerList, owner: LayoutElementId) -> Option<LayoutElementId> {
    let tree = &layers.layout_tree;
    tree.get_node_by_id(owner)?.children.iter().copied().find(|&id| {
        tree.get_node_by_id(id)
            .is_some_and(|el| matches!(el.context, ElementContext::TableBorderOverlay(_)))
    })
}

/// Every element in the order it is painted: layer by layer in compositing order, and in each
/// layer in its own order.
fn paint_order(layers: &LayerList) -> Vec<LayoutElementId> {
    let all = layers.layers.read();
    layers
        .layer_ids
        .read()
        .iter()
        .filter_map(|id| all.get(id))
        .flat_map(|layer| layer.elements.iter().copied())
        .collect()
}

fn painted_at(order: &[LayoutElementId], id: LayoutElementId) -> usize {
    order
        .iter()
        .position(|&el| el == id)
        .unwrap_or_else(|| panic!("{id:?} is not painted"))
}

/// Whether `id` is `ancestor` or lies under it.
fn is_under(layers: &LayerList, id: LayoutElementId, ancestor: LayoutElementId) -> bool {
    let tree = &layers.layout_tree;
    let mut id = Some(id);
    while let Some(current) = id {
        if current == ancestor {
            return true;
        }
        id = tree.get_node_by_id(current).and_then(|el| el.parent);
    }
    false
}

/// The table's collapsed borders paint over the block boxes in its cells and under their
/// floats, text and inline-blocks (css-tables collapsed-border-paint-phase-001/002).
#[test]
fn collapsed_borders_paint_between_block_backgrounds_and_inline_content() {
    let (layers, table) = lay_out(
        r#"<html><body><table id="t" style="border-collapse: collapse">
          <tr><td style="border-right: 50px solid red; padding: 0">
            <div id="block" style="width: 50px; background: blue">
              text <span id="ib" style="display: inline-block; width: 10px; height: 10px; background: green"></span>
              <div id="float" style="float: left; width: 5px; height: 5px; background: green"></div>
            </div>
            <div id="after" style="height: 5px; background: blue"></div>
          </td></tr>
        </table></body></html>"#,
        "t",
    );
    let order = paint_order(&layers);
    let overlay = painted_at(&order, overlay_under(&layers, table).expect("the table's overlay"));
    for id in ["block", "after"] {
        assert!(
            painted_at(&order, element(&layers, id)) < overlay,
            "#{id} is a block box and paints under the borders"
        );
    }
    for id in ["ib", "float"] {
        assert!(
            painted_at(&order, element(&layers, id)) > overlay,
            "#{id} paints over the borders"
        );
    }
    let tree = &layers.layout_tree;
    let text: Vec<LayoutElementId> = tree
        .arena
        .values()
        .filter(|el| matches!(el.context, ElementContext::Text(_)) && is_under(&layers, el.id, table))
        .map(|el| el.id)
        .collect();
    assert!(!text.is_empty());
    for id in text {
        assert!(painted_at(&order, id) > overlay, "text paints over the borders");
    }
}

/// An inner collapsed table's borders paint under the outer table's, its text over both.
#[test]
fn nested_collapsed_tables_paint_both_borders_under_the_inner_text() {
    let (layers, outer) = lay_out(
        r#"<html><body><table id="outer" style="border-collapse: collapse">
          <tr><td style="border: 10px solid green">
            <table id="inner" style="border-collapse: collapse">
              <tr><td style="border: 10px solid blue">inner text</td></tr>
            </table>
          </td></tr>
        </table></body></html>"#,
        "outer",
    );
    let inner = element(&layers, "inner");
    let order = paint_order(&layers);
    let outer_overlay = painted_at(&order, overlay_under(&layers, outer).expect("outer overlay"));
    let inner_overlay = painted_at(&order, overlay_under(&layers, inner).expect("inner overlay"));
    assert!(
        inner_overlay < outer_overlay,
        "the outer borders paint over the inner ones"
    );
    let tree = &layers.layout_tree;
    let text = tree
        .arena
        .values()
        .find(|el| matches!(el.context, ElementContext::Text(_)) && is_under(&layers, el.id, inner))
        .expect("the inner cell's text")
        .id;
    assert!(painted_at(&order, text) > outer_overlay, "the text paints over both");
}

/// A row group, row or cell with a layer of its own paints over the table's layer, so it paints
/// the borders of its cells too, after their backgrounds (css-tables
/// collapsed-border-positioned-tr-td). Each cell's borders are painted once.
#[test]
fn a_part_with_a_layer_of_its_own_paints_the_borders_of_its_cells() {
    let cases = [
        (
            "positioned row",
            r#"<tr id="owner" style="position: relative"><td>a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr>"#,
        ),
        (
            "positioned cell",
            r#"<tr><td id="owner" style="position: relative">a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr>"#,
        ),
        (
            "positioned row group",
            r#"<tbody id="owner" style="position: relative"><tr><td>a</td><td>b</td></tr></tbody><tbody><tr><td>c</td><td>d</td></tr></tbody>"#,
        ),
        (
            "translucent cell",
            r#"<tr><td id="owner" style="opacity: 0.5">a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr>"#,
        ),
        (
            "positioned row with an empty slot",
            r#"<tr><td>a</td><td>b</td></tr><tr id="owner" style="position: relative"><td>c</td></tr>"#,
        ),
        (
            "positioned cell in a positioned row",
            r#"<tr style="position: relative"><td id="owner" style="position: relative">a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr>"#,
        ),
    ];
    for (name, rows) in cases {
        let html = format!(
            r#"<html><body><table id="t" style="border-collapse: collapse">{rows}</table>
              <style>td {{ border: 2px solid blue; background: yellow }}</style></body></html>"#
        );
        let (layers, _) = lay_out(&html, "t");
        let owner = element(&layers, "owner");
        let tree = &layers.layout_tree;
        let order = paint_order(&layers);
        let owner_overlay = overlay_under(&layers, owner).unwrap_or_else(|| panic!("{name}: no overlay under it"));
        let mut painted: Vec<LayoutElementId> = Vec::new();
        let overlays: Vec<LayoutElementId> = tree
            .arena
            .values()
            .filter(|el| matches!(el.context, ElementContext::TableBorderOverlay(_)))
            .map(|el| el.id)
            .collect();
        for overlay in overlays {
            let ElementContext::TableBorderOverlay(cells) = &tree.get_node_by_id(overlay).unwrap().context else {
                unreachable!()
            };
            for &cell in cells {
                assert_eq!(
                    overlay == owner_overlay,
                    is_under(&layers, cell, owner),
                    "{name}: {cell:?} is painted by the overlay of the box whose layer it is in"
                );
                assert!(
                    painted_at(&order, cell) < painted_at(&order, overlay),
                    "{name}: {cell:?}'s borders paint over its background"
                );
                painted.push(cell);
            }
        }
        let mut cells: Vec<LayoutElementId> = tree
            .arena
            .values()
            .filter(|el| el.collapsed_borders.is_some() || !el.collapsed_slots.is_empty())
            .map(|el| el.id)
            .collect();
        cells.sort_by_key(|id| id.as_u64());
        painted.sort_by_key(|id| id.as_u64());
        assert_eq!(painted, cells, "{name}: every cell's borders, once");
    }
}

/// In a promoted group a positioned row shares the table's layer: its overlay paints after its
/// cells, the table's after the rest of the block boxes, and the text after both.
#[test]
fn a_positioned_row_in_a_translucent_table_shares_its_layer() {
    let (layers, table) = lay_out(
        r#"<html><body><table id="t" style="border-collapse: collapse; opacity: 0.5">
          <tr id="r" style="position: relative"><td style="border: 4px solid blue">row text</td></tr>
          <tr><td id="below" style="border: 4px solid blue; background: yellow">b</td></tr>
        </table></body></html>"#,
        "t",
    );
    let row = element(&layers, "r");
    let row_overlay = overlay_under(&layers, row).expect("the row paints its cells' borders");
    let table_overlay = overlay_under(&layers, table).expect("the table's overlay");
    let all = layers.layers.read();
    let layer = all
        .values()
        .find(|layer| layer.elements.contains(&row_overlay))
        .expect("the row's overlay is painted");
    assert!(layer.elements.contains(&table_overlay), "one layer for the whole group");
    let order = &layer.elements;
    let at = |id| painted_at(order, id);
    let cell = layers.layout_tree.get_node_by_id(row).unwrap().children[0];
    assert!(at(cell) < at(row_overlay));
    assert!(at(row_overlay) < at(table_overlay));
    assert!(at(element(&layers, "below")) < at(table_overlay));
    let text = layers
        .layout_tree
        .arena
        .values()
        .find(|el| matches!(el.context, ElementContext::Text(_)) && is_under(&layers, el.id, row))
        .expect("the row's text")
        .id;
    assert!(at(text) > at(table_overlay), "text paints over both overlays");
}

/// An overlay under a row covers the row's strips, not the whole table: the tiler gives an
/// element tiles by its box.
#[test]
fn a_rows_overlay_covers_its_strips_only() {
    let rows = r#"<tr><td style="height: 200px">a</td></tr>"#.repeat(4);
    let html = format!(
        r#"<html><body><table id="t" style="border-collapse: collapse">{rows}
          <tr id="r" style="position: relative"><td style="height: 50px">r</td></tr>{rows}
        </table><style>td {{ border: 6px solid blue }}</style></body></html>"#
    );
    let (layers, _) = lay_out(&html, "t");
    let tree = &layers.layout_tree;
    let row = element(&layers, "r");
    let row_box = tree.get_node_by_id(row).unwrap().box_model.border_box;
    let overlay = overlay_under(&layers, row).expect("the row paints its cells' borders");
    let overlay_box = tree.get_node_by_id(overlay).unwrap().box_model.border_box;
    // Half the 6px border reaches out of the row on each side, and a pixel for snapping.
    assert!(overlay_box.y <= row_box.y - 3.0, "{overlay_box:?} {row_box:?}");
    assert!(
        overlay_box.y + overlay_box.height >= row_box.y + row_box.height + 3.0,
        "{overlay_box:?} {row_box:?}"
    );
    assert!(
        overlay_box.height <= row_box.height + 12.0,
        "{overlay_box:?} {row_box:?}"
    );
}

/// The borders a positioned cell paints are clipped as the table's are, and by the table's own
/// `overflow` at its border box, which keeps the outer halves of the borders on its edge.
#[test]
fn the_borders_a_cell_paints_are_clipped_as_the_table() {
    for (clipper, overflow) in [
        (
            r#"<div style="overflow: hidden; width: 30px; height: 30px">"#,
            "visible",
        ),
        (r#"<div style="overflow: hidden; width: 30px; height: 30px">"#, "hidden"),
        (r#"<div>"#, "hidden"),
        (r#"<div>"#, "clip"),
    ] {
        let html = format!(
            r#"<html><body>{clipper}<table id="t" style="border-collapse: collapse; overflow: {overflow}">
              <tr><td id="c" style="position: relative; border: 6px solid blue">a</td></tr>
            </table></div></body></html>"#
        );
        let (layers, table) = lay_out(&html, "t");
        let table_box = layers.layout_tree.get_node_by_id(table).unwrap().box_model.border_box;
        let overlay = overlay_under(&layers, element(&layers, "c")).expect("the cell paints its borders");
        let expected = match (clip(&layers, table), overflow) {
            (clip, "visible") => clip,
            (Some(clip), _) => Some(crate::layering::clip::intersect(clip, table_box)),
            (None, _) => Some(table_box),
        };
        assert_eq!(clip(&layers, overlay), expected, "{clipper} {overflow}");
        assert_eq!(
            clip(&layers, table).is_some(),
            clipper.contains("overflow"),
            "{clipper} {overflow}"
        );
    }
}

/// A row moved out of a table that clips its overflow is cut off at the table, its borders with
/// it.
#[test]
fn a_row_moved_out_of_a_clipping_table_loses_its_borders_with_it() {
    let (layers, table) = lay_out(
        r#"<html><body><table id="t" style="border-collapse: collapse; overflow: hidden">
          <tr><td>a</td><td>b</td></tr>
          <tr id="r" style="position: relative; top: 250px; left: 300px"><td>c</td><td>d</td></tr>
        </table><style>td { width: 50px; height: 30px; border: 10px solid blue }</style></body></html>"#,
        "t",
    );
    let tree = &layers.layout_tree;
    let table_box = tree.get_node_by_id(table).unwrap().box_model.border_box;
    let overlay = overlay_under(&layers, element(&layers, "r")).expect("the row paints its cells' borders");
    let overlay_box = tree.get_node_by_id(overlay).unwrap().box_model.border_box;
    let clip = clip(&layers, overlay).expect("the table clips the row's borders");
    assert_eq!(clip, table_box);
    let left = crate::layering::clip::intersect(clip, overlay_box);
    assert!(
        left.width * left.height == 0.0,
        "nothing of {overlay_box:?} is left inside {clip:?}"
    );
}

/// The table's outline is painted by the table, not again by its border overlays.
#[test]
fn a_border_overlay_paints_no_outline() {
    let (layers, table) = lay_out(
        r#"<html><body><table id="t" style="border-collapse: collapse; outline: 3px solid rgb(255, 0, 0)">
          <tr><td style="border: 1px solid blue">a</td></tr>
        </table></body></html>"#,
        "t",
    );
    let painter = Painter::new(Arc::clone(&layers), None);
    let overlay = overlay_under(&layers, table).expect("the table's overlay");
    let painted = rectangles(painter.paint_element(overlay, &state()));
    assert!(!painted.is_empty());
    assert!(painted.iter().all(|r| !is_red(r)), "{painted:?}");
    assert!(rectangles(painter.paint_element(table, &state())).iter().any(is_red));
}

/// An inset shadow fills the padding box, which on a collapsed cell or table lies inside half
/// the resolved border, not inside its own `border-width` (css-tables box-shadow-001).
#[test]
fn an_inset_shadow_stays_inside_the_laid_out_border() {
    // (case, collapse, the element's id, how far its padding box is inset)
    let cases = [
        ("collapsed cell", "collapse", "c", 20.0),
        ("separated cell", "separate", "c", 40.0),
        ("collapsed table", "collapse", "t", 20.0),
    ];
    for (name, collapse, id, inset) in cases {
        let html = format!(
            r#"<html><body><table id="t" style="border-collapse: {collapse}; border: 30px solid green;
                box-shadow: inset 5px 0 green">
              <tr><td id="c" style="border: 40px solid green; padding: 4px; box-shadow: inset 60px 0 green">
                <span style="display: inline-block; width: 60px; height: 60px"></span>
              </td></tr>
            </table></body></html>"#
        );
        let (layers, el) = lay_out(&html, id);
        let painter = Painter::new(Arc::clone(&layers), None);
        let bb = layers.layout_tree.get_node_by_id(el).unwrap().box_model.border_box;
        let shadow = rectangles(painter.paint_element(el, &state()))
            .into_iter()
            .flat_map(|r| r.shadows().to_vec())
            .find(|s| s.inset)
            .unwrap_or_else(|| panic!("{name}: an inset shadow"));
        let padding_box = shadow.clip.rect;
        assert_eq!(
            (
                padding_box.x - bb.x,
                bb.x + bb.width - padding_box.x - padding_box.width
            ),
            (inset, inset),
            "{name}: {padding_box:?} in {bb:?}"
        );
    }
}

/// The borders a positioned cell paints add nothing to the page's scrollable extent: a table as
/// wide as the page stays as wide as the page.
#[test]
fn a_cells_border_overlay_does_not_grow_the_page() {
    let page = |cell: &str| {
        format!(
            r#"<html><body style="margin: 0"><table id="t" style="border-collapse: collapse; width: 100%">
              <tr><td>a</td><td>b</td></tr><tr><td>c</td><td {cell}>d</td></tr>
            </table><style>td {{ height: 30px; padding: 0; border: 10px solid blue }}</style></body></html>"#
        )
    };
    let extent = |html: &str| {
        let (layers, _) = lay_out(html, "t");
        crate::layouter::scroll_extent::scrollable_extent(&layers.layout_tree)
    };
    let plain = extent(&page(""));
    let positioned = extent(&page(r#"id="c" style="position: relative""#));
    assert_eq!((positioned.width, positioned.height), (plain.width, plain.height));
}

/// An absolutely positioned or fixed table moves with its overlays; they are not placed again as
/// if they were the table.
#[test]
fn the_overlays_of_a_positioned_table_move_with_it() {
    for position in ["absolute; left: 100px; top: 80px", "fixed; left: 50px; top: 20px"] {
        let (layers, table) = lay_out(
            &format!(
                r#"<html><body><div style="position: relative; height: 300px">
                  <table id="t" style="border-collapse: collapse; position: {position}">
                    <tr><td style="border: 10px solid blue">a</td><td id="c" style="position: relative; border: 10px solid blue">b</td></tr>
                    <tr><td style="border: 10px solid blue">c</td><td style="border: 10px solid blue">d</td></tr>
                  </table></div></body></html>"#
            ),
            "t",
        );
        let tree = &layers.layout_tree;
        let table_box = tree.get_node_by_id(table).unwrap().box_model.border_box;
        let table_overlay = overlay_under(&layers, table).expect("the table's overlay");
        assert_eq!(
            tree.get_node_by_id(table_overlay).unwrap().box_model.border_box,
            table_box,
            "{position}"
        );
        let cell = element(&layers, "c");
        let cell_box = tree.get_node_by_id(cell).unwrap().box_model.border_box;
        let overlay = overlay_under(&layers, cell).expect("the cell paints its borders");
        let overlay_box = tree.get_node_by_id(overlay).unwrap().box_model.border_box;
        assert!(
            overlay_box.x <= cell_box.x
                && overlay_box.y <= cell_box.y
                && overlay_box.x + overlay_box.width >= cell_box.x + cell_box.width
                && overlay_box.y + overlay_box.height >= cell_box.y + cell_box.height,
            "{position}: {overlay_box:?} holds {cell_box:?}"
        );
    }
}

/// A row moved by `position: relative` paints its cells' borders wherever it went: every tile
/// its strips cross carries its overlay, also when the row left the table.
#[test]
fn a_moved_rows_borders_reach_every_tile_they_cross() {
    use crate::tiler::TileList;

    for (name, shift, edge) in [
        ("across a tile edge", "top: 130px; left: 40px", 256.0),
        ("out of the table", "top: 400px; left: 300px", 512.0),
    ] {
        let row = r#"<tr><td></td><td></td><td></td></tr>"#;
        let html = format!(
            r#"<html><body><table id="t" style="border-collapse: collapse">{row}
              <tr id="r" style="position: relative; {shift}"><td></td><td></td><td></td></tr>{row}
            </table><style>td {{ width: 60px; height: 40px; padding: 0; border: 10px solid blue }}</style>
            </body></html>"#
        );
        let (layers, _) = lay_out(&html, "t");
        let tree = &layers.layout_tree;
        let row = element(&layers, "r");
        let overlay = overlay_under(&layers, row).expect("the row paints its cells' borders");
        let layer = layers
            .layers
            .read()
            .iter()
            .find(|(_, layer)| layer.elements.contains(&overlay))
            .map(|(&id, _)| id)
            .expect("the overlay is in a layer");
        let mut tiles = TileList::from_arc(Arc::clone(&layers), Dimension::new(256.0, 256.0));
        tiles.generate();

        let mut crossed = false;
        for &cell in &tree.get_node_by_id(row).unwrap().children {
            let el = tree.get_node_by_id(cell).unwrap();
            if el.collapsed_borders.is_none() {
                continue;
            }
            // Half the 10px border reaches out of the cell.
            let b = el.box_model.border_box;
            let strips = Rect::new(b.x - 5.0, b.y - 5.0, b.width + 10.0, b.height + 10.0);
            crossed |= strips.x < edge && strips.x + strips.width > edge;
            for tile in tiles.arena.values().filter(|tile| tile.layer_id == layer) {
                let t = tile.rect;
                let overlaps = t.x < strips.x + strips.width
                    && strips.x < t.x + t.width
                    && t.y < strips.y + strips.height
                    && strips.y < t.y + t.height;
                if overlaps {
                    assert!(
                        tile.elements.iter().any(|el| el.id == overlay),
                        "{name}: the tile at {t:?} misses the borders of {strips:?}"
                    );
                }
            }
        }
        assert!(crossed, "{name}: the row's strips cross x = {edge}");
    }
}
