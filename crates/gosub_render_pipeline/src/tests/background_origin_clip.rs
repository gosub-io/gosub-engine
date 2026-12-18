//! A background layer is sized and placed in its `background-origin` box and shows inside its
//! `background-clip` box; the colour is clipped as the bottom layer is (css-backgrounds-3 §3.2,
//! §3.7, §3.8). The initial values are `padding-box` and `border-box`.

use std::sync::Arc;

use super::overflow_clip::{lay_out_with_store, state};
use crate::common::geo::Rect;
use crate::common::media::MediaStore;
use crate::layering::layer::LayerList;
use crate::layouter::{ElementContext, LayoutElementId};
use crate::painter::commands::brush::Brush;
use crate::painter::commands::gradient::Gradient;
use crate::painter::commands::PaintCommand;
use crate::painter::Painter;

/// What one background rectangle paints, its rect relative to its element's border box.
#[derive(Clone, Debug, PartialEq)]
enum Painted {
    /// A solid colour, and whether the rect also carries the element's border.
    Color((f64, f64, f64, f64), bool),
    /// An image, its tile as (width, height, x, y), and whether the rect carries the border.
    Image((f64, f64, f64, f64), Option<(f32, f32, f32, f32)>, bool),
    /// A gradient, its tile as for an image, and whether the rect carries the border.
    Gradient((f64, f64, f64, f64), Option<(f32, f32, f32, f32)>, bool),
    /// No background, only the border.
    Border((f64, f64, f64, f64)),
}

/// `html` laid out with its images loaded, and the layout element of each `id`: its own box, not
/// the border overlay a collapsed table also has.
fn lay_out<const N: usize>(html: &str, ids: [&str; N]) -> (Arc<LayerList>, [LayoutElementId; N]) {
    let store = Arc::new(MediaStore::new());
    store.set_synchronous_fetch(true);
    let (_, tree, elements) = lay_out_with_store(html, ids, store);
    let elements = elements.map(|id| {
        let dom = tree.arena[&id].dom_node_id;
        tree.arena
            .values()
            .find(|el| el.dom_node_id == dom && !matches!(el.context, ElementContext::TableBorderOverlay(_)))
            .expect("the element's own box")
            .id
    });
    (Arc::new(LayerList::new(Arc::new(tree))), elements)
}

fn border_box(layers: &LayerList, id: LayoutElementId) -> Rect {
    layers
        .layout_tree
        .get_node_by_id(id)
        .expect("laid out")
        .box_model
        .border_box
}

/// The background and border rectangles `id` paints, in paint order.
fn painted(layers: &Arc<LayerList>, id: LayoutElementId) -> Vec<Painted> {
    let origin = border_box(layers, id);
    let at = |r: Rect| (r.x - origin.x, r.y - origin.y, r.width, r.height);
    let tile = |t: Option<&crate::painter::commands::gradient::Tiling>| {
        t.map(|t| (t.tile_size.0, t.tile_size.1, t.position.0, t.position.1))
    };
    Painter::new(Arc::clone(layers), None)
        .paint_element(id, &state())
        .into_iter()
        .filter_map(|command| {
            let PaintCommand::Rectangle(r) = command else {
                return None;
            };
            let bordered = r.border().widths().iter().any(|w| *w > 0.0);
            Some(match r.background() {
                Some(Brush::Solid(_)) => Painted::Color(at(r.rect()), bordered),
                Some(Brush::Image(_, tiling)) => Painted::Image(at(r.rect()), tile(tiling.as_ref()), bordered),
                Some(Brush::Gradient(Gradient::Linear(g))) => {
                    Painted::Gradient(at(r.rect()), tile(g.tiling.as_ref()), bordered)
                }
                None if bordered => Painted::Border(at(r.rect())),
                _ => return None,
            })
        })
        .collect()
}

/// A `width` x `height` opaque PNG as a data URL.
fn png(width: u32, height: u32) -> String {
    use base64::Engine;
    use image::ImageEncoder;
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            &vec![255; (width * height * 4) as usize],
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )
        .expect("encode");
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

#[test]
fn an_image_is_placed_in_the_padding_box_by_default() {
    let img = png(20, 10);
    let (layers, ids) = lay_out(
        &format!(
            r#"<html><head><style>
                body {{ margin: 0 }}
                div {{ width: 100px; height: 60px; background-image: url({img}) }}
            </style></head><body>
              <div id="plain"></div>
              <div id="bordered" style="border: 10px solid black"></div>
              <div id="content" style="border: 10px solid black; padding: 5px; background-origin: content-box"></div>
              <div id="border-origin" style="border: 10px solid black; background-origin: border-box"></div>
              <div id="bottom-right" style="border: 10px solid black; background-position: right bottom; background-repeat: no-repeat"></div>
              <div id="sized" style="border: 10px solid black; padding: 5px; background-size: 100% 100%"></div>
              <div id="border-sized" style="box-sizing: border-box; border: 10px solid black; padding: 5px; background-size: 100% 100%"></div>
            </body></html>"#
        ),
        [
            "plain",
            "bordered",
            "content",
            "border-origin",
            "bottom-right",
            "sized",
            "border-sized",
        ],
    );
    let [plain, bordered, content, border_origin, bottom_right, sized, border_sized] =
        ids.map(|id| painted(&layers, id));
    // The image paints over the whole border box, and the border once over it.
    let image = |rect, tile| vec![Painted::Image(rect, Some(tile), false), Painted::Border(rect)];

    // Without border or padding the three boxes are one; the image rect carries no border.
    assert_eq!(
        plain[1..],
        vec![Painted::Image(
            (0.0, 0.0, 100.0, 60.0),
            Some((20.0, 10.0, 0.0, 0.0)),
            false
        )]
    );
    // It starts at the padding box.
    let border_box = (0.0, 0.0, 120.0, 80.0);
    assert_eq!(bordered[1..], image(border_box, (20.0, 10.0, 10.0, 10.0)));
    assert_eq!(content[1..], image((0.0, 0.0, 130.0, 90.0), (20.0, 10.0, 15.0, 15.0)));
    assert_eq!(border_origin[1..], image(border_box, (20.0, 10.0, 0.0, 0.0)));
    // `right bottom` puts the image against the padding box's far corner.
    assert_eq!(bottom_right[1..], image(border_box, (20.0, 10.0, 90.0, 60.0)));
    // A percentage size is of the padding box.
    assert_eq!(sized[1..], image((0.0, 0.0, 130.0, 90.0), (110.0, 70.0, 10.0, 10.0)));
    assert_eq!(
        border_sized[1..],
        image((0.0, 0.0, 100.0, 60.0), (80.0, 40.0, 10.0, 10.0))
    );
}

#[test]
fn background_clip_limits_the_colour_and_the_images() {
    let img = png(20, 10);
    let (layers, ids) = lay_out(
        &format!(
            r#"<html><head><style>
                body {{ margin: 0 }}
                div {{ width: 100px; height: 60px; border: 10px dashed black; background-color: red }}
            </style></head><body>
              <div id="border-clip"></div>
              <div id="padding-clip" style="background-clip: padding-box"></div>
              <div id="content-clip" style="padding: 5px; background-clip: content-box"></div>
              <div id="image-clip" style="background-image: url({img}); background-clip: padding-box"></div>
              <div id="bottom-layer" style="padding: 5px; background-image: none, none; background-clip: content-box, padding-box"></div>
              <img id="img" src="{img}" style="display: block; width: 100px; height: 60px; padding: 5px; border: 10px dashed black; background-color: red; background-clip: content-box">
            </body></html>"#
        ),
        [
            "border-clip",
            "padding-clip",
            "content-clip",
            "image-clip",
            "bottom-layer",
            "img",
        ],
    );
    let [border_clip, padding_clip, content_clip, image_clip, bottom_layer, img] = ids.map(|id| painted(&layers, id));

    // The initial clip: one rect for colour and border.
    assert_eq!(border_clip, vec![Painted::Color((0.0, 0.0, 120.0, 80.0), true)]);
    // Clipped inside the border, the colour leaves it alone and the border comes on top.
    let border = Painted::Border((0.0, 0.0, 120.0, 80.0));
    assert_eq!(
        padding_clip,
        vec![Painted::Color((10.0, 10.0, 100.0, 60.0), false), border.clone()]
    );
    assert_eq!(
        content_clip,
        vec![
            Painted::Color((15.0, 15.0, 100.0, 60.0), false),
            Painted::Border((0.0, 0.0, 130.0, 90.0))
        ]
    );
    // The image shows in the padding box, placed from its start; the border comes after it.
    assert_eq!(
        image_clip,
        vec![
            Painted::Color((10.0, 10.0, 100.0, 60.0), false),
            Painted::Image((10.0, 10.0, 100.0, 60.0), Some((20.0, 10.0, 0.0, 0.0)), false),
            border.clone(),
        ]
    );
    // The colour is clipped as the bottom layer, the last one listed.
    assert_eq!(bottom_layer[0], Painted::Color((10.0, 10.0, 110.0, 70.0), false));
    // A replaced element's colour follows the clip too.
    assert_eq!(img[0], Painted::Color((15.0, 15.0, 100.0, 60.0), false));
}

/// Clipped inside a rounded border box, the colour follows the inner curve: the outer radius less
/// the border (css-backgrounds-3 §5.2).
#[test]
fn a_clipped_colour_follows_the_inner_radii() {
    let (layers, [rounded]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="rounded" style="width: 100px; height: 60px; border: 10px solid black; border-radius: 25px; background: red; background-clip: padding-box"></div>
        </body></html>"#,
        ["rounded"],
    );
    let commands = Painter::new(Arc::clone(&layers), None).paint_element(rounded, &state());
    let colour = commands
        .iter()
        .find_map(|c| match c {
            PaintCommand::Rectangle(r) if matches!(r.background(), Some(Brush::Solid(_))) => Some(r),
            _ => None,
        })
        .expect("a colour rect");
    assert_eq!(colour.radius_x(), (15.0, 15.0, 15.0, 15.0));
    assert_eq!(colour.radius_y(), (15.0, 15.0, 15.0, 15.0));
}

#[test]
fn a_gradient_is_placed_in_the_padding_box_and_stays_under_the_border() {
    let (layers, [plain, bordered, two]) = lay_out(
        r#"<html><head><style>
            body { margin: 0 }
            div { width: 100px; height: 60px; background-image: linear-gradient(red, blue) }
        </style></head><body>
          <div id="plain"></div>
          <div id="bordered" style="border: 10px solid black"></div>
          <div id="two" style="border: 10px solid black; padding: 5px; background-image: linear-gradient(red, blue), linear-gradient(green, blue); background-origin: content-box, border-box"></div>
        </body></html>"#,
        ["plain", "bordered", "two"],
    );
    // One tile over the whole box: the base brush, with no layer over the colour.
    assert_eq!(
        painted(&layers, plain),
        vec![Painted::Gradient((0.0, 0.0, 100.0, 60.0), None, false)]
    );
    // With a border, the tile is the padding box and repeats out under the border, which is
    // painted once, on top.
    assert_eq!(
        painted(&layers, bordered),
        vec![
            Painted::Color((0.0, 0.0, 120.0, 80.0), false),
            Painted::Gradient((0.0, 0.0, 120.0, 80.0), Some((100.0, 60.0, 10.0, 10.0)), false),
            Painted::Border((0.0, 0.0, 120.0, 80.0)),
        ]
    );
    // Each layer has its own origin: back to front, the border box (one tile, the whole box),
    // then the content box. The border is painted once, over both, not between them.
    assert_eq!(
        painted(&layers, two)[1..],
        vec![
            Painted::Gradient((0.0, 0.0, 130.0, 90.0), None, false),
            Painted::Gradient((0.0, 0.0, 130.0, 90.0), Some((100.0, 60.0, 15.0, 15.0)), false),
            Painted::Border((0.0, 0.0, 130.0, 90.0)),
        ]
    );
}

/// A collapsed table has no padding, and its border is the outer half of the collapsed border on
/// each side, so its padding box is the grid inside those (css-tables-3 §3.6.2). Cells and
/// separated tables place their images the same way as any box. Rows, row groups and columns
/// paint as if they had no border or padding: their images are laid out over the part's box,
/// whatever `background-origin` says.
#[test]
fn table_backgrounds_are_placed_in_the_padding_box() {
    let img = png(20, 10);
    let (layers, [collapsed, cell, separate, sep_cell, row, row_cell]) = lay_out(
        &format!(
            r#"<html><head><style>
                body {{ margin: 0 }}
                table {{ background-image: url({img}); border: 6px solid transparent; padding: 3px }}
                td {{ width: 20px; height: 10px; padding: 1px; border: 2px solid transparent; background-image: url({img}) }}
            </style></head><body>
              <table id="collapsed" style="border-collapse: collapse"><tr><td id="cell"></td></tr></table>
              <table id="separate" style="border-spacing: 0"><tr><td id="sep-cell"></td></tr></table>
              <table style="border-spacing: 0; background: none; border: 0; padding: 0">
                <tr id="row" style="background-image: url({img}); background-origin: content-box; padding: 4px">
                  <td id="row-cell" style="background: none"></td>
                </tr>
              </table>
            </body></html>"#
        ),
        ["collapsed", "cell", "separate", "sep-cell", "row", "row-cell"],
    );
    let image_tile = |id| {
        painted(&layers, id)
            .into_iter()
            .find_map(|p| match p {
                Painted::Image(_, tile, _) => tile,
                _ => None,
            })
            .unwrap_or_else(|| panic!("an image: {:?}", painted(&layers, id)))
    };
    let table = layers
        .layout_tree
        .get_node_by_id(collapsed)
        .expect("laid out")
        .box_model;
    // The outer halves: 3px of the table's 6px border on each side.
    assert_eq!(
        (
            table.padding_box.x - table.border_box.x,
            table.padding_box.y - table.border_box.y,
            table.border_box.width - table.padding_box.width,
        ),
        (3.0, 3.0, 6.0)
    );
    assert_eq!(table.padding_box, table.content_box, "no padding under collapse");
    assert_eq!(image_tile(collapsed), (20.0, 10.0, 3.0, 3.0));
    // The cell's border is its half of the 6px boundary.
    assert_eq!(image_tile(cell), (20.0, 10.0, 3.0, 3.0));
    // Separated: the table's own 6px border, then the cell's 2px.
    assert_eq!(image_tile(separate), (20.0, 10.0, 6.0, 6.0));
    assert_eq!(image_tile(sep_cell), (20.0, 10.0, 2.0, 2.0));

    // The row's image, under the cell, starts at the row's own top-left.
    let row_box = border_box(&layers, row);
    let under_cell = painted(&layers, row_cell);
    assert_eq!(
        under_cell.iter().find(|p| matches!(p, Painted::Image(..))),
        Some(&Painted::Image(
            {
                let cell_box = border_box(&layers, row_cell);
                (
                    row_box.x - cell_box.x,
                    row_box.y - cell_box.y,
                    row_box.width,
                    row_box.height,
                )
            },
            Some((20.0, 10.0, 0.0, 0.0)),
            false
        )),
        "{under_cell:?}"
    );
}

/// An absolutely positioned table takes its width from its own box between the two table passes.
/// The outer halves of a collapsed border must not narrow it. By the spec this table is 400px
/// wide; the 40px it is short of that is an older bug of absolutely positioned tables, the same
/// with or without the halves.
#[test]
fn a_collapsed_tables_border_halves_do_not_narrow_an_absolute_table() {
    let (layers, [table]) = lay_out(
        r#"<html><body style="margin: 0">
          <div style="position: relative; width: 400px; height: 300px">
            <table id="table" style="position: absolute; left: 0; top: 0; width: 100%; border-collapse: collapse; border: 20px solid black">
              <tr><td>hello world foo bar baz</td></tr>
            </table>
          </div>
        </body></html>"#,
        ["table"],
    );
    assert_eq!(border_box(&layers, table).width, 360.0);
}

/// The same with an auto width: the table is as wide as without the halves, and its border is
/// the outer half of the collapsed one.
#[test]
fn a_collapsed_tables_border_halves_do_not_narrow_an_auto_width_absolute_table() {
    let (layers, [table]) = lay_out(
        r#"<html><body style="margin: 0">
          <div style="position: relative; width: 400px; height: 300px">
            <table id="table" style="position: absolute; left: 0; top: 0; border-collapse: collapse; border: 20px solid black">
              <tr><td style="padding: 0"><div style="width: 160px; height: 10px"></div></td></tr>
            </table>
          </div>
        </body></html>"#,
        ["table"],
    );
    let bm = layers.layout_tree.get_node_by_id(table).expect("laid out").box_model;
    assert_eq!(bm.border_box.width, 200.0);
    assert_eq!((bm.border.left, bm.border.right), (10.0, 10.0));
}

/// A padding or content box with fractional edges is snapped to device pixels edge by edge, as
/// the border box is, so a clipped colour has no half-covered edge pixels.
#[test]
fn a_fractional_clip_box_snaps_to_whole_pixels() {
    let (layers, [fractional]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="fractional" style="width: 100px; height: 60px; border: 1px solid black; padding: 6.3px; background: lime content-box"></div>
        </body></html>"#,
        ["fractional"],
    );
    // The content box runs from 7.3 to 107.3 and from 7.3 to 67.3.
    assert_eq!(
        painted(&layers, fractional)[0],
        Painted::Color((7.0, 7.0, 100.0, 60.0), false)
    );
}

/// Every kind of element places its images the same way: block with text, button, inline svg.
#[test]
fn other_contexts_place_images_in_the_padding_box() {
    let img = png(20, 10);
    let (layers, ids) = lay_out(
        &format!(
            r#"<html><head><style>
                body {{ margin: 0 }}
                .b {{ display: block; width: 100px; height: 60px; border: 10px solid black; padding: 0; background-image: url({img}) }}
            </style></head><body>
              <div id="text" class="b">some text</div>
              <button id="button" class="b">press</button>
              <svg id="svg" class="b"></svg>
              <input id="input" class="b" value="x">
            </body></html>"#
        ),
        ["text", "button", "svg", "input"],
    );
    for (name, id) in ["text", "button", "svg", "input"].into_iter().zip(ids) {
        let p = painted(&layers, id);
        let tile = p.iter().find_map(|p| match p {
            Painted::Image(_, tile, _) => *tile,
            _ => None,
        });
        assert_eq!(tile, Some((20.0, 10.0, 10.0, 10.0)), "{name}: {p:?}");
    }
}

/// A form control's colour follows `background-clip`.
#[test]
fn a_form_controls_colour_follows_the_clip() {
    let (layers, [input]) = lay_out(
        r#"<html><body style="margin: 0">
          <input id="input" style="display: block; width: 100px; height: 60px; border: 10px solid black; padding: 5px; background: red content-box">
        </body></html>"#,
        ["input"],
    );
    let p = painted(&layers, input);
    assert_eq!(p[0], Painted::Color((15.0, 15.0, 100.0, 60.0), false), "{p:?}");
}

/// A gradient clipped inside the border fills only its clip box, as the base brush when it is the
/// only layer; the border is painted over it.
#[test]
fn a_clipped_gradient_fills_its_clip_box() {
    let (layers, [padding]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="padding" style="width: 100px; height: 60px; border: 10px solid black; background: linear-gradient(red, blue) padding-box"></div>
        </body></html>"#,
        ["padding"],
    );
    assert_eq!(
        painted(&layers, padding),
        vec![
            Painted::Gradient((10.0, 10.0, 100.0, 60.0), None, false),
            Painted::Border((0.0, 0.0, 120.0, 80.0)),
        ]
    );
}

/// A lone gradient that exactly fills its clip box is painted over the background colour, not in
/// its place: a translucent gradient must still show the colour under it.
#[test]
fn a_gradient_filling_its_clip_box_keeps_the_colour_under_it() {
    let (layers, [over]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="over" style="width: 100px; height: 60px; border: 10px solid black; background: green linear-gradient(transparent, transparent) padding-box"></div>
        </body></html>"#,
        ["over"],
    );
    assert_eq!(
        painted(&layers, over),
        vec![
            Painted::Color((10.0, 10.0, 100.0, 60.0), false),
            Painted::Gradient((10.0, 10.0, 100.0, 60.0), None, false),
            Painted::Border((0.0, 0.0, 120.0, 80.0)),
        ]
    );
}

/// An origin box larger than the clip box: the tile is placed from the origin and the part
/// outside the clip is cut off, so the tile's offset in the painted rect is negative.
#[test]
fn an_origin_outside_the_clip_box_gives_a_negative_offset() {
    let img = png(20, 10);
    let (layers, [outside]) = lay_out(
        &format!(
            r#"<html><body style="margin: 0">
              <div id="outside" style="width: 100px; height: 60px; border: 10px solid black; padding: 5px; background: url({img}) border-box content-box"></div>
            </body></html>"#
        ),
        ["outside"],
    );
    let p = painted(&layers, outside);
    assert_eq!(
        p[1],
        Painted::Image((15.0, 15.0, 100.0, 60.0), Some((20.0, 10.0, -15.0, -15.0)), false),
        "{p:?}"
    );
}

/// A collapsed cell's padding and content boxes lie inside its half borders; the table's border
/// overlay paints the border, so the cell paints none.
#[test]
fn a_collapsed_cells_colour_is_clipped_inside_its_half_borders() {
    let (layers, [padding, content]) = lay_out(
        r#"<html><head><style>
            body { margin: 0 }
            table { border-collapse: collapse }
            td { width: 20px; height: 10px; padding: 3px; border: 4px solid black; background-color: red }
        </style></head><body>
          <table><tr><td id="padding" style="background-clip: padding-box"></td><td id="content" style="background-clip: content-box"></td></tr></table>
        </body></html>"#,
        ["padding", "content"],
    );
    let size = |id| {
        let b = border_box(&layers, id);
        (b.width, b.height)
    };
    let (w, h) = size(padding);
    assert_eq!(
        painted(&layers, padding),
        vec![Painted::Color((2.0, 2.0, w - 4.0, h - 4.0), false)]
    );
    let (w, h) = size(content);
    assert_eq!(
        painted(&layers, content),
        vec![Painted::Color((5.0, 5.0, w - 10.0, h - 10.0), false)]
    );
}

/// A column's image is placed against the column's own rect, as a row's is.
#[test]
fn a_columns_image_is_placed_against_the_column() {
    let img = png(20, 10);
    let (layers, [cell]) = lay_out(
        &format!(
            r#"<html><head><style>
                body {{ margin: 0 }}
                table {{ border-spacing: 0 }}
                td {{ width: 20px; height: 10px; padding: 0 }}
            </style></head><body>
              <table><col><col style="background-image: url({img})">
                <tr><td></td><td id="cell"></td></tr>
                <tr><td></td><td></td></tr>
              </table>
            </body></html>"#
        ),
        ["cell"],
    );
    let p = painted(&layers, cell);
    assert_eq!(
        p.iter().find(|p| matches!(p, Painted::Image(..))),
        Some(&Painted::Image(
            (0.0, 0.0, 20.0, 20.0),
            Some((20.0, 10.0, 0.0, 0.0)),
            false
        )),
        "{p:?}"
    );
}

/// A caption is outside the table's border box: the table's image starts at its own padding box,
/// below the caption, separated or collapsed. A table nested in a collapsed cell has the outer
/// halves of its own border.
#[test]
fn captions_and_nested_tables_keep_their_padding_boxes() {
    let img = png(20, 10);
    let (layers, [separate, collapsed, nested]) = lay_out(
        &format!(
            r#"<html><head><style>
                body {{ margin: 0 }}
                table {{ border: 6px solid transparent; background-image: url({img}) }}
                td {{ width: 20px; height: 10px; padding: 0 }}
            </style></head><body>
              <table id="separate"><caption>cap</caption><tr><td></td></tr></table>
              <table id="collapsed" style="border-collapse: collapse"><caption>cap</caption><tr><td></td></tr></table>
              <table style="border-collapse: collapse; background: none"><tr><td style="width: auto; height: auto">
                <table id="nested" style="border-collapse: collapse; border-width: 4px"><tr><td></td></tr></table>
              </td></tr></table>
            </body></html>"#
        ),
        ["separate", "collapsed", "nested"],
    );
    let tile = |id| {
        painted(&layers, id).into_iter().find_map(|p| match p {
            Painted::Image(_, tile, _) => tile,
            _ => None,
        })
    };
    assert_eq!(tile(separate), Some((20.0, 10.0, 6.0, 6.0)));
    assert_eq!(tile(collapsed), Some((20.0, 10.0, 3.0, 3.0)));
    assert_eq!(tile(nested), Some((20.0, 10.0, 2.0, 2.0)));
    // The caption is not inside either table's border box.
    for id in [separate, collapsed] {
        let el = layers.layout_tree.get_node_by_id(id).expect("laid out");
        assert!(el.box_model.border_box.height < 30.0, "{:?}", el.box_model.border_box);
    }
}

/// An absolutely positioned child of a collapsed table is placed against the table's padding
/// box, which starts inside the outer half of its border (css-tables-3 §3.6.2).
#[test]
fn an_absolute_child_of_a_collapsed_table_is_placed_inside_the_outer_halves() {
    let (layers, [table, child]) = lay_out(
        r#"<html><body style="margin: 0">
          <table id="table" style="position: relative; border-collapse: collapse; border: 20px solid black">
            <tr><td style="width: 100px; height: 50px">x<div id="child" style="position: absolute; left: 10px; top: 10px; width: 5px; height: 5px"></div></td></tr>
          </table>
        </body></html>"#,
        ["table", "child"],
    );
    let (t, c) = (border_box(&layers, table), border_box(&layers, child));
    assert_eq!((c.x - t.x, c.y - t.y), (20.0, 20.0));
}

/// Layers paint back to front in list order, the first listed on top, whichever is the image and
/// whichever the gradient (css-backgrounds-3 §2.1).
#[test]
fn an_image_listed_first_paints_over_a_gradient() {
    let img = png(20, 10);
    let (layers, [bordered, content, gradient_first, plain_gradient_first]) = lay_out(
        &format!(
            r#"<html><head><style>
                body {{ margin: 0 }}
                div {{ width: 100px; height: 60px }}
            </style></head><body>
              <div id="bordered" style="border: 1px solid black; background: url({img}) no-repeat, linear-gradient(red, blue)"></div>
              <div id="content" style="padding: 5px; background: url({img}) no-repeat, linear-gradient(red, blue) content-box"></div>
              <div id="gradient-first" style="border: 1px solid black; background: linear-gradient(red, blue) no-repeat 0 0 / 10px 10px, url({img})"></div>
              <div id="plain-gradient-first" style="background: linear-gradient(red, blue), url({img})"></div>
            </body></html>"#
        ),
        ["bordered", "content", "gradient-first", "plain-gradient-first"],
    );
    let kinds = |id| {
        painted(&layers, id)
            .into_iter()
            .map(|p| match p {
                Painted::Color(..) => "colour",
                Painted::Image(..) => "image",
                Painted::Gradient(..) => "gradient",
                Painted::Border(..) => "border",
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(kinds(bordered), ["colour", "gradient", "image", "border"]);
    // The bottom layer's clip is the colour's, so the gradient is the base brush, under the image.
    assert_eq!(kinds(content), ["gradient", "image"]);
    assert_eq!(kinds(gradient_first), ["colour", "image", "gradient", "border"]);
    // A lone gradient over the image does not become the base brush under it.
    assert_eq!(kinds(plain_gradient_first), ["colour", "image", "gradient"]);
}

/// An empty positioning area still places a tile of the image's own size, repeated over the
/// painting area; it is not stretched over it (css-backgrounds-3 §3.9).
#[test]
fn an_empty_positioning_area_still_tiles() {
    let img = png(20, 10);
    let (layers, [flat, content, cover]) = lay_out(
        &format!(
            r#"<html><head><style>
                body {{ margin: 0 }}
                div {{ width: 100px; height: 0; border: 10px solid transparent; background-image: url({img}) }}
            </style></head><body>
              <div id="flat"></div>
              <div id="content" style="height: 20px; padding: 5px; box-sizing: border-box; background-origin: content-box"></div>
              <div id="cover" style="background-size: cover"></div>
            </body></html>"#
        ),
        ["flat", "content", "cover"],
    );
    let image = |id| {
        painted(&layers, id).into_iter().find_map(|p| match p {
            Painted::Image(_, tile, _) => Some(tile),
            _ => None,
        })
    };
    assert_eq!(image(flat), Some(Some((20.0, 10.0, 10.0, 10.0))));
    assert_eq!(image(content), Some(Some((20.0, 10.0, 15.0, 15.0))));
    // `cover` of a 100x0 area with a 20x10 image: scaled to the width.
    assert_eq!(image(cover), Some(Some((100.0, 50.0, 10.0, 10.0))));
}

/// A gradient on a form control or a bordered `<img>` is painted, placed in the padding box like
/// any other; the UA border of a text input is enough to make it a layer over the colour.
#[test]
fn form_controls_and_images_paint_their_gradients() {
    let img = png(20, 10);
    let (layers, ids) = lay_out(
        &format!(
            r#"<html><head><style>
                body {{ margin: 0 }}
                .g {{ display: block; box-sizing: content-box; width: 100px; height: 60px; padding: 0; border: 10px solid black; background: linear-gradient(red, blue) }}
            </style></head><body>
              <input id="input" class="g">
              <select id="select" class="g"><option>a</option></select>
              <textarea id="textarea" class="g"></textarea>
              <img id="img" class="g" src="{img}">
              <input id="ua-border" style="display: block; background: linear-gradient(red, blue)">
            </body></html>"#
        ),
        ["input", "select", "textarea", "img", "ua-border"],
    );
    let gradient = |id| {
        painted(&layers, id).into_iter().find_map(|p| match p {
            Painted::Gradient(_, tile, _) => Some(tile),
            _ => None,
        })
    };
    let [bordered @ .., ua_border] = ids;
    for (name, id) in ["input", "select", "textarea", "img"].into_iter().zip(bordered) {
        assert_eq!(gradient(id), Some(Some((100.0, 60.0, 10.0, 10.0))), "{name}");
    }
    assert!(gradient(ua_border).is_some(), "{:?}", painted(&layers, ua_border));
}

/// A collapsed table paints no border of its own, layers or not: its cells and border overlay do.
#[test]
fn a_collapsed_table_with_layers_paints_no_border_rect() {
    let (layers, [table]) = lay_out(
        r#"<html><body style="margin: 0">
          <table id="table" style="border-collapse: collapse; border: 4px solid black; background: linear-gradient(red, blue) no-repeat 0 0 / 5px 5px">
            <tr><td style="width: 20px; height: 10px"></td></tr>
          </table>
        </body></html>"#,
        ["table"],
    );
    let commands = Painter::new(Arc::clone(&layers), None).paint_element(table, &state());
    let bordered = commands
        .iter()
        .any(|c| matches!(c, PaintCommand::Rectangle(r) if r.border().widths().iter().any(|w| *w != 0.0)));
    assert!(!bordered, "{commands:?}");
    let empty = commands.iter().any(|c| {
        matches!(c, PaintCommand::Rectangle(r) if r.background().is_none() && r.border().widths().iter().all(|w| *w == 0.0))
    });
    assert!(!empty, "{commands:?}");
}

/// A box snaps to the device pixel grid of the painter's own ratio: two tabs on screen at
/// different zoom levels share no process-wide grid.
#[test]
fn a_box_snaps_to_the_painters_device_pixels() {
    let (layers, [fractional]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="fractional" style="margin-left: 10.3px; width: 20.4px; height: 10px; background: red"></div>
        </body></html>"#,
        ["fractional"],
    );
    let colour_rect = |painter: Painter| {
        painter
            .paint_element(fractional, &state())
            .into_iter()
            .find_map(|c| match c {
                PaintCommand::Rectangle(r) if matches!(r.background(), Some(Brush::Solid(_))) => Some(r.rect()),
                _ => None,
            })
            .expect("a colour rect")
    };
    let at_1x = colour_rect(Painter::new(Arc::clone(&layers), None).with_device_pixel_ratio(1));
    let at_2x = colour_rect(Painter::new(Arc::clone(&layers), None).with_device_pixel_ratio(2));
    assert_eq!((at_1x.x, at_1x.width), (10.0, 21.0));
    assert_eq!((at_2x.x, at_2x.width), (10.5, 20.0));
}
