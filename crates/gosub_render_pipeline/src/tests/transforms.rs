//! `transform`, `translate`, `rotate`, `scale` and `transform-origin`: where a box paints and
//! where it is hit. Layout boxes stay where layout put them; the transform is applied on the way to
//! the page.

use std::sync::Arc;

use gosub_interface::affine::Affine;

use super::overflow_clip::{lay_out, state};
use crate::common::geo::Rect;
use crate::layering::clip::Step;
use crate::layering::layer::LayerList;
use crate::layouter::LayoutElementId;
use crate::painter::commands::PaintCommand;
use crate::painter::Painter;

fn border_box(layers: &LayerList, id: LayoutElementId) -> Rect {
    layers
        .layout_tree
        .get_node_by_id(id)
        .expect("laid out")
        .box_model
        .border_box
}

/// The element's transforms composed, layout to page.
fn transform(layers: &LayerList, id: LayoutElementId) -> Affine {
    layers
        .placement(id)
        .and_then(|p| p.transform())
        .unwrap_or_else(|| panic!("no transform on {id:?}"))
}

/// Within float error: style values are f32.
fn close(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).abs() < 1e-3 && (a.1 - b.1).abs() < 1e-3
}

fn close_rect(a: Rect, b: Rect) -> bool {
    close((a.x, a.y), (b.x, b.y)) && close((a.width, a.height), (b.width, b.height))
}

/// rotate(90deg) about the centre of a 100x20 box at (0, 100): (x, y) -> (x', y') with the centre
/// (50, 110) fixed.
#[test]
fn a_rotated_box_paints_through_its_matrix() {
    let (layers, [rotated]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="rotated" style="margin-top: 100px; width: 100px; height: 20px; background: red; transform: rotate(90deg)"></div>
        </body></html>"#,
        ["rotated"],
    );
    let m = transform(&layers, rotated);
    assert!(close(m.apply(50.0, 110.0), (50.0, 110.0)), "{m:?}");
    assert!(close(m.apply(0.0, 100.0), (60.0, 60.0)), "{m:?}");
    assert!(close(m.apply(100.0, 120.0), (40.0, 160.0)), "{m:?}");

    let commands = Painter::new(Arc::clone(&layers), None).paint_element(rotated, &state());
    assert!(
        matches!(commands.first(), Some(PaintCommand::PushTransform(t)) if *t == m),
        "{commands:?}"
    );
    assert!(
        matches!(commands.last(), Some(PaintCommand::PopTransform)),
        "{commands:?}"
    );
}

#[test]
fn scale_skew_and_matrix_map_the_border_box() {
    let cases = [
        // (transform, transform-origin, page box of the 100x50 border box at (0, 0))
        ("scale(2)", "0 0", Rect::new(0.0, 0.0, 200.0, 100.0)),
        ("scale(2)", "50% 50%", Rect::new(-50.0, -25.0, 200.0, 100.0)),
        ("scale(2, 0.5)", "right bottom", Rect::new(-100.0, 25.0, 200.0, 25.0)),
        ("skewX(45deg)", "0 0", Rect::new(0.0, 0.0, 150.0, 50.0)),
        ("matrix(1, 0, 0, 1, 30, 40)", "0 0", Rect::new(30.0, 40.0, 100.0, 50.0)),
        (
            "translate(10px, 20px) scale(2)",
            "0 0",
            Rect::new(10.0, 20.0, 200.0, 100.0),
        ),
        (
            "scale(2) translate(10px, 20px)",
            "0 0",
            Rect::new(20.0, 40.0, 200.0, 100.0),
        ),
        ("rotate(180deg)", "0 0", Rect::new(-100.0, -50.0, 100.0, 50.0)),
        ("translateX(50%)", "0 0", Rect::new(50.0, 0.0, 100.0, 50.0)),
    ];
    for (value, origin, expected) in cases {
        let (layers, [el]) = lay_out(
            &format!(
                r#"<html><body style="margin: 0">
                  <div id="el" style="width: 100px; height: 50px; transform: {value}; transform-origin: {origin}"></div>
                </body></html>"#
            ),
            ["el"],
        );
        let page = layers.to_page(el, border_box(&layers, el));
        assert!(close_rect(page, expected), "{value} @ {origin}: {page:?}");
    }
}

/// 3D functions compose in 3D before the result is flattened: a rotation about x conjugates a z
/// scale or translation into y. Flattened one by one, `rotateX(90deg)` alone flattens the box to
/// a line.
#[test]
fn three_d_functions_compose_before_they_flatten() {
    let cases = [
        (
            "rotateX(90deg) scale3d(1, 1, 2) rotateX(-90deg)",
            Rect::new(0.0, 0.0, 100.0, 100.0),
        ),
        (
            "rotateX(90deg) scaleZ(2) rotateX(-90deg)",
            Rect::new(0.0, 0.0, 100.0, 100.0),
        ),
        (
            "rotateX(-90deg) translateZ(30px) rotateX(90deg)",
            Rect::new(0.0, 30.0, 100.0, 50.0),
        ),
        ("rotateY(180deg)", Rect::new(-100.0, 0.0, 100.0, 50.0)),
        (
            "matrix3d(2, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 5, 6, 7, 1)",
            Rect::new(5.0, 6.0, 200.0, 50.0),
        ),
    ];
    for (value, expected) in cases {
        let (layers, [el]) = lay_out(
            &format!(
                r#"<html><body style="margin: 0">
                  <div id="el" style="width: 100px; height: 50px; transform: {value}; transform-origin: 0 0"></div>
                </body></html>"#
            ),
            ["el"],
        );
        let page = layers.to_page(el, border_box(&layers, el));
        assert!(close_rect(page, expected), "{value}: {page:?}");
    }
}

/// css-transforms-2 §6: translate, then rotate, then scale, then `transform`, all about the
/// origin. Point (x, y) -> (10 - 2y, 2x + 10) for the values below.
#[test]
fn the_separate_properties_apply_before_transform() {
    let (layers, [el]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="el" style="width: 100px; height: 100px; transform-origin: 0 0;
            translate: 10px 0; rotate: 90deg; scale: 2; transform: translateX(5px)"></div>
        </body></html>"#,
        ["el"],
    );
    let m = transform(&layers, el);
    assert!(close(m.apply(0.0, 0.0), (10.0, 10.0)), "{m:?}");
    assert!(close(m.apply(1.0, 0.0), (10.0, 12.0)), "{m:?}");
    assert!(close(m.apply(0.0, 1.0), (8.0, 10.0)), "{m:?}");
}

/// The reference box is the border box: percentages and the origin take padding and border, with
/// either box-sizing.
#[test]
fn percentages_resolve_against_the_border_box() {
    for (sizing, width) in [("content-box", 130.0), ("border-box", 100.0)] {
        let (layers, [el]) = lay_out(
            &format!(
                r#"<html><body style="margin: 0">
                  <div id="el" style="box-sizing: {sizing}; width: 100px; height: 10px; padding: 10px;
                    border: 5px solid; transform: translateX(50%)"></div>
                </body></html>"#
            ),
            ["el"],
        );
        let page = layers.to_page(el, border_box(&layers, el));
        assert!(close((page.x, page.width), (width / 2.0, width)), "{sizing}: {page:?}");
    }
}

/// A child's transform applies inside its parent's.
#[test]
fn nested_transforms_compose() {
    let (layers, [child]) = lay_out(
        r#"<html><body style="margin: 0">
          <div style="width: 100px; height: 100px; transform: scale(2); transform-origin: 0 0">
            <div id="child" style="margin-left: 20px; width: 10px; height: 10px; transform: translateX(5px)"></div>
          </div>
        </body></html>"#,
        ["child"],
    );
    let page = layers.to_page(child, border_box(&layers, child));
    assert!(close_rect(page, Rect::new(50.0, 0.0, 20.0, 20.0)), "{page:?}");
}

/// A plain inline box is not transformable (css-transforms-1 §2); an inline-block is.
#[test]
fn a_plain_inline_box_ignores_its_transform() {
    let (layers, [inline, block]) = lay_out(
        r#"<html><body style="margin: 0">
          <span id="inline" style="transform: translateX(50px)">a</span>
          <span id="block" style="display: inline-block; transform: translateX(50px)">b</span>
        </body></html>"#,
        ["inline", "block"],
    );
    assert!(layers.placement(inline).and_then(|p| p.transform()).is_none());
    let b = border_box(&layers, block);
    assert!(close_rect(
        layers.to_page(block, b),
        Rect::new(b.x + 50.0, b.y, b.width, b.height)
    ));
}

/// An overflow clip outside the transform is applied in page coordinates, one inside it in the
/// transformed element's.
#[test]
fn clips_and_transforms_keep_their_order() {
    let (layers, [outer_clip, rotated, wide]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="outer" style="overflow: hidden; width: 300px; height: 300px">
            <div id="rotated" style="overflow: hidden; width: 100px; height: 100px; transform: rotate(45deg)">
              <div id="wide" style="width: 300px; height: 10px; background: red"></div>
            </div>
          </div>
        </body></html>"#,
        ["outer", "rotated", "wide"],
    );
    let placement = layers.placement(wide).expect("placed");
    assert!(
        matches!(&*placement.steps, [Step::Clip(c), Step::Transform(_)] if close_rect(*c, border_box(&layers, outer_clip))),
        "{placement:?}"
    );
    assert_eq!(placement.clip, Some(border_box(&layers, rotated)));

    let commands = Painter::new(Arc::clone(&layers), None).paint_element(wide, &state());
    let kinds: Vec<_> = commands
        .iter()
        .filter_map(|c| match c {
            PaintCommand::PushClip(_) => Some("clip"),
            PaintCommand::PushTransform(_) => Some("transform"),
            PaintCommand::PopClip => Some("/clip"),
            PaintCommand::PopTransform => Some("/transform"),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, ["clip", "transform", "clip", "/clip", "/transform", "/clip"]);
}

/// A clip inside a transform is in the transformed box's coordinates: a 0.4px wide overflow box
/// scaled up 100 times shows 40px of its child, so its clip must not round to whole pixels first.
#[test]
fn a_clip_inside_a_scale_keeps_its_fraction() {
    let (layers, [child]) = lay_out(
        r#"<html><body style="margin: 0">
          <div style="overflow: hidden; width: 0.4px; height: 0.4px; transform: scale(100); transform-origin: 0 0">
            <div id="child" style="width: 10px; height: 10px; background: red"></div>
          </div>
        </body></html>"#,
        ["child"],
    );
    let commands = Painter::new(Arc::clone(&layers), None).paint_element(child, &state());
    let clip = commands
        .iter()
        .find_map(|c| match c {
            PaintCommand::PushClip(rect) => Some(*rect),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a clip: {commands:?}"));
    assert!(close_rect(clip, Rect::new(0.0, 0.0, 0.4, 0.4)), "{clip:?}");
    let m = transform(&layers, child);
    assert!(close(m.apply(clip.width, clip.height), (40.0, 40.0)), "{m:?}");
}

/// A point hits a rotated box where it shows, not where it was laid out.
#[test]
fn a_rotated_box_is_hit_where_it_shows() {
    let (layers, [rotated]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="rotated" style="margin-top: 100px; width: 100px; height: 20px; transform: rotate(90deg)"></div>
        </body></html>"#,
        ["rotated"],
    );
    // Hit testing takes the margin box (0, 0, 100, 120); rotated it covers x 40..160, y 60..160.
    assert_eq!(layers.find_element_at(50.0, 150.0, 0.0, 0.0), Some(rotated));
    assert_ne!(layers.find_element_at(20.0, 110.0, 0.0, 0.0), Some(rotated));
}

/// A translated box is hit where it moved to, and a scale(0) box nowhere.
#[test]
fn translated_and_flattened_boxes_are_hit_where_they_show() {
    let (layers, [moved, flat]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="moved" style="width: 50px; height: 50px; transform: translate(100px, 0)"></div>
          <div id="flat" style="width: 50px; height: 50px; transform: scale(0)"></div>
        </body></html>"#,
        ["moved", "flat"],
    );
    assert_eq!(layers.find_element_at(120.0, 20.0, 0.0, 0.0), Some(moved));
    assert_ne!(layers.find_element_at(20.0, 20.0, 0.0, 0.0), Some(moved));
    assert_ne!(layers.find_element_at(25.0, 75.0, 0.0, 0.0), Some(flat));
}

/// The clip of a transformed box cuts its children where the box shows.
#[test]
fn a_clip_inside_a_transform_cuts_hits_where_it_shows() {
    let (layers, [wide]) = lay_out(
        r#"<html><body style="margin: 0">
          <div style="margin: 200px; overflow: hidden; width: 100px; height: 100px; transform: rotate(90deg)">
            <div id="wide" style="width: 300px; height: 10px"></div>
          </div>
        </body></html>"#,
        ["wide"],
    );
    let m = transform(&layers, wide);
    let (x, y) = m.apply(250.0, 205.0);
    assert_eq!(layers.find_element_at(x, y, 0.0, 0.0), Some(wide));
    let (x, y) = m.apply(350.0, 205.0);
    assert_ne!(layers.find_element_at(x, y, 0.0, 0.0), Some(wide));
}

/// Pointer points for drags map back through the transform, clipped off or not.
#[test]
fn page_points_map_back_to_layout() {
    let (layers, [el]) = lay_out(
        r#"<html><body style="margin: 0">
          <div style="overflow: hidden; width: 100px; height: 100px">
            <div id="el" style="width: 100px; height: 100px; transform: scale(2); transform-origin: 0 0"></div>
          </div>
        </body></html>"#,
        ["el"],
    );
    assert_eq!(layers.to_layout(el, 300.0, 40.0), Some((150.0, 20.0)));
    assert_eq!(layers.to_local(el, 300.0, 40.0), None, "clipped off");
    assert_eq!(layers.to_local(el, 40.0, 40.0), Some((20.0, 20.0)));
}

/// A box in a layer of its own gets the tiles it shows in, not those of its layout box.
#[test]
fn a_promoted_box_is_tiled_where_it_shows() {
    use crate::common::geo::Dimension;
    use crate::tiler::TileList;

    let (layers, [moved]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="moved" style="position: absolute; top: 100px; left: 0; width: 100px; height: 100px;
            background: green; transform: translateY(200px)"></div>
          <div style="height: 1000px"></div>
        </body></html>"#,
        ["moved"],
    );
    let mut tiles = TileList::new((*layers).clone(), Dimension::new(256.0, 256.0));
    tiles.generate();
    let rows: Vec<f64> = tiles
        .get_tiles_for_element(moved)
        .into_iter()
        .filter_map(|id| tiles.get_tile(id).map(|t| t.rect.y))
        .collect();
    assert_eq!(rows, [256.0], "shown at y 300..400, in the second row of tiles");
}

/// A table's transform moves its wrapper box, captions and all: the origin and percentages refer
/// to the wrapper, not the grid.
#[test]
fn a_tables_transform_refers_to_its_wrapper_box() {
    let (layers, [table, caption]) = lay_out(
        r#"<html><body style="margin: 0">
          <table id="table" style="transform: scale(2); transform-origin: 0 0">
            <caption id="caption">Hello</caption>
            <tr><td>there</td></tr>
          </table>
        </body></html>"#,
        ["table", "caption"],
    );
    let top = layers
        .layout_tree
        .get_node_by_id(caption)
        .unwrap()
        .box_model
        .margin_box
        .y;
    let grid = border_box(&layers, table);
    assert!(grid.y > top, "the caption is above the grid");
    let page = layers.to_page(table, grid);
    assert!(
        close((page.y, page.height), (top + 2.0 * (grid.y - top), 2.0 * grid.height)),
        "{page:?}"
    );
}

/// An inline box made block-level - positioned out of flow, floated, or a flex or grid item - is
/// transformable; an inline box in a line is not, whether or not a sheet declared its `display`.
#[test]
fn blockified_inline_boxes_are_transformed() {
    let cases = [
        (
            r#"<span id="el" style="position: absolute; transform: translateX(50px)">x</span>"#,
            true,
        ),
        (
            r#"<span id="el" style="position: fixed; transform: translateX(50px)">x</span>"#,
            true,
        ),
        (
            r#"<span id="el" style="float: left; transform: translateX(50px)">x</span>"#,
            true,
        ),
        (
            r#"<div style="display: flex"><span id="el" style="transform: translateX(50px)">x</span></div>"#,
            true,
        ),
        (
            r#"<div style="display: grid"><span id="el" style="transform: translateX(50px)">x</span></div>"#,
            true,
        ),
        (
            r#"<p>a <span id="el" style="display: inline; transform: translateX(50px)">x</span> b</p>"#,
            false,
        ),
        (
            r#"<p>a <em id="el" style="transform: translateX(50px)">x</em> b</p>"#,
            false,
        ),
        (
            r#"<p>a <canvas id="el" width="10" height="10" style="transform: translateX(50px)"></canvas> b</p>"#,
            true,
        ),
        (
            r#"<p>a <video id="el" width="10" height="10" style="transform: translateX(50px)"></video> b</p>"#,
            true,
        ),
        (
            r#"<p>a <iframe id="el" width="10" height="10" style="transform: translateX(50px)"></iframe> b</p>"#,
            true,
        ),
        (
            r#"<p>a <img id="el" src="missing.png" width="10" height="10" style="transform: translateX(50px)"> b</p>"#,
            true,
        ),
        (
            r#"<p>a <a id="el" href="/" style="transform: translateX(50px)">x</a> b</p>"#,
            false,
        ),
    ];
    for (body, transformed) in cases {
        let html = format!(r#"<html><body style="margin: 0">{body}</body></html>"#);
        let (layers, [el]) = lay_out(&html, ["el"]);
        let has = layers.placement(el).and_then(|p| p.transform()).is_some();
        assert_eq!(has, transformed, "{body}");
    }
}

/// A collapsed table paints its borders in an overlay laid out as a second element of the same
/// box: it moves with the table's transform, once, captions and all.
#[test]
fn a_collapsed_tables_border_overlay_moves_with_the_table() {
    use crate::layouter::ElementContext;
    let (layers, [table]) = lay_out(
        r#"<html><body style="margin: 0">
          <table id="table" style="border-collapse: collapse; border: 2px solid; transform: scale(2); transform-origin: 0 0">
            <caption>Hello</caption>
            <tr><td>there</td></tr>
          </table>
        </body></html>"#,
        ["table"],
    );
    let dom = layers.layout_tree.get_node_by_id(table).unwrap().dom_node_id;
    let parts: Vec<_> = layers
        .layout_tree
        .arena
        .values()
        .filter(|el| el.dom_node_id == dom)
        .collect();
    let overlay = parts
        .iter()
        .find(|el| matches!(el.context, ElementContext::TableBorderOverlay(_)))
        .expect("a border overlay")
        .id;
    let table = parts
        .iter()
        .find(|el| !matches!(el.context, ElementContext::TableBorderOverlay(_)))
        .expect("the table")
        .id;
    assert_eq!(transform(&layers, overlay), transform(&layers, table));
}

/// The borders a positioned cell or row paints move as the table does, once, and are clipped as
/// the table is, by the table's `overflow` in the table's own coordinates.
#[test]
fn the_borders_a_positioned_cell_paints_move_with_the_table() {
    use crate::layering::clip::page_transform;
    use crate::layouter::ElementContext;
    let (layers, [outer, table, cell, row]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="outer" style="overflow: hidden; width: 300px; height: 300px">
            <table id="table" style="border-collapse: collapse; overflow: hidden; transform: rotate(30deg)">
              <tr><td id="cell" style="position: relative; border: 6px solid blue">a</td></tr>
              <tr id="row" style="opacity: 0.5"><td style="border: 4px solid">b</td></tr>
            </table>
          </div>
        </body></html>"#,
        ["outer", "table", "cell", "row"],
    );
    let tree = &layers.layout_tree;
    // The table's DOM node also names its overlays.
    let dom = tree.get_node_by_id(table).unwrap().dom_node_id;
    let table = tree
        .arena
        .values()
        .find(|el| el.dom_node_id == dom && !matches!(el.context, ElementContext::TableBorderOverlay(_)))
        .expect("the table")
        .id;
    let t = transform(&layers, table);
    for owner in [cell, row] {
        let overlay = tree
            .get_node_by_id(owner)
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
            .expect("the part paints its cells' borders");
        let placement = layers.placement(overlay).expect("placed");
        assert!(
            matches!(&*placement.steps, [Step::Clip(c), Step::Transform(m)] if close_rect(*c, border_box(&layers, outer)) && *m == t),
            "{placement:?}"
        );
        assert_eq!(placement.clip, Some(border_box(&layers, table)));
        assert_eq!(page_transform(tree, overlay), Some(t));
    }
}

/// A transformed cell's collapsed borders move with its background, whether its own part of the
/// table paints them (positioned) or the table does, and so do those of a cell in a transformed
/// row. The table's own transform applies once.
#[test]
fn the_collapsed_borders_of_a_transformed_cell_move_with_it() {
    use crate::layouter::ElementContext;
    let cases = [
        ("", "", "position: relative; transform: translateX(40px)"),
        ("", "", "transform: translateX(40px)"),
        ("", "position: relative; transform: translateY(10px)", ""),
        ("", "transform: translateY(10px)", ""),
        (
            "",
            "transform: translateY(10px)",
            "position: relative; transform: rotate(10deg)",
        ),
        (
            "transform: translateX(100px)",
            "",
            "position: relative; transform: translateX(40px)",
        ),
        ("transform: translateX(100px)", "", "position: relative"),
        ("transform: translateX(100px)", "", "transform: scale(2)"),
    ];
    for (table, tr, cell) in cases {
        let (layers, [cell_id]) = lay_out(
            &format!(
                r#"<html><body style="margin: 0">
                  <table style="border-collapse: collapse; {table}"><tr style="{tr}">
                    <td id="cell" style="border: 6px solid blue; {cell}">a</td><td style="border: 4px solid">b</td>
                  </tr></table>
                </body></html>"#
            ),
            ["cell"],
        );
        let overlay = layers
            .layout_tree
            .arena
            .values()
            .find(|el| matches!(&el.context, ElementContext::TableBorderOverlay(cells) if cells.contains(&cell_id)))
            .expect("an overlay paints the cell's borders")
            .id;
        // The transforms in force where the cell's top border is painted.
        let commands = Painter::new(Arc::clone(&layers), None).paint_element(overlay, &state());
        let mut stack: Vec<Affine> = Vec::new();
        let mut painted = None;
        for command in &commands {
            match command {
                PaintCommand::PushTransform(m) => stack.push(*m),
                PaintCommand::PopTransform => {
                    stack.pop();
                }
                PaintCommand::Rectangle(r) if r.border().widths()[0] == 6.0 => {
                    painted = Some(stack.iter().copied().reduce(Affine::then));
                    break;
                }
                _ => {}
            }
        }
        let painted = painted.expect("the top border is painted");
        let fill = layers.placement(cell_id).and_then(|p| p.transform());
        assert_eq!(
            painted, fill,
            "table '{table}', row '{tr}', cell '{cell}': {commands:?}"
        );
    }
}

/// A transform that flattens the plane (no inverse) is not displayed: nothing of the box or what
/// is under it is painted, tiled, hit or counted in the page.
#[test]
fn a_flattening_transform_shows_nothing() {
    use crate::common::geo::Dimension;
    use crate::tiler::TileList;
    let (layers, [flat, inner]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="flat" style="width: 100px; height: 50px; background: red; transform: matrix(1, 1, 1, 1, 0, 0)">
            <div id="inner" style="width: 2000px; height: 10px; background: red"></div>
          </div>
        </body></html>"#,
        ["flat", "inner"],
    );
    let painter = Painter::new(Arc::clone(&layers), None);
    assert!(painter.paint_element(flat, &state()).is_empty());
    assert!(painter.paint_element(inner, &state()).is_empty());
    assert_eq!(layers.to_local(flat, 30.0, 30.0), None);
    assert!(
        layers.layout_tree.root_dimension.width <= 800.0,
        "{:?}",
        layers.layout_tree.root_dimension
    );
    let mut tile_list = TileList::from_arc(Arc::clone(&layers), Dimension::new(256.0, 256.0));
    tile_list.generate();
    assert!(tile_list.get_tiles_for_element(flat).is_empty());
    assert!(tile_list.get_tiles_for_element(inner).is_empty());
}

/// A scaled box's shadow gets the tiles it shows in, though the box itself does not reach them.
#[test]
fn a_scaled_shadow_is_tiled_where_it_shows() {
    use crate::common::geo::Dimension;
    use crate::tiler::TileList;

    let (layers, [el]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="el" style="position: absolute; top: 0; left: 0; width: 10px; height: 20px;
            background: green; box-shadow: 0 40px 0 red; transform-origin: 0 0; transform: scale(10)"></div>
          <div style="height: 1000px"></div>
        </body></html>"#,
        ["el"],
    );
    let mut tiles = TileList::new((*layers).clone(), Dimension::new(256.0, 256.0));
    tiles.generate();
    let mut rows: Vec<f64> = tiles
        .get_tiles_for_element(el)
        .into_iter()
        .filter_map(|id| tiles.get_tile(id).map(|t| t.rect.y))
        .collect();
    rows.sort_by(f64::total_cmp);
    rows.dedup();
    // The box shows at y 0..200, its shadow at 400..600.
    assert_eq!(rows, [0.0, 256.0, 512.0]);
}

/// A table column and a column group are not transformable (css-transforms-1 §2); `math` is an
/// atomic inline, so it is.
#[test]
fn columns_are_not_transformed() {
    let cases = [
        (
            r#"<table><col id="el" style="transform: translateX(50px)"><tr><td>x</td></tr></table>"#,
            false,
        ),
        (
            r#"<table><colgroup id="el" style="transform: translateX(50px)"><col></colgroup><tr><td>x</td></tr></table>"#,
            false,
        ),
        (
            r#"<table><tr id="el" style="transform: translateX(50px)"><td>x</td></tr></table>"#,
            true,
        ),
        (
            r#"<p>a <math id="el" style="transform: translateX(50px)"><mi>x</mi></math> b</p>"#,
            true,
        ),
    ];
    for (body, transformed) in cases {
        let html = format!(r#"<html><body style="margin: 0">{body}</body></html>"#);
        let (layers, [el]) = lay_out(&html, ["el"]);
        let has = layers.placement(el).and_then(|p| p.transform()).is_some();
        assert_eq!(has, transformed, "{body}");
    }
}

/// `matrix3d` with a w row of (0, 0, 0, 2) maps the plane to half size: w is the same all over
/// it, so it divides out.
#[test]
fn a_constant_w_divides_out() {
    let (layers, [el]) = lay_out(
        r#"<html><body style="margin: 0"><div id="el" style="width: 100px; height: 100px; transform-origin: 0 0;
          transform: matrix3d(1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 2)"></div></body></html>"#,
        ["el"],
    );
    let page = layers.to_page(el, border_box(&layers, el));
    assert!(close_rect(page, Rect::new(0.0, 0.0, 50.0, 50.0)), "{page:?}");
}

/// The z of `transform-origin` counts once the transform turns z into the plane: turned 60deg
/// about y, about an origin 100px towards the viewer, the box moves 100px x sin 60deg left.
#[test]
fn the_origin_z_moves_a_turn_about_y() {
    let (layers, [near, flat]) = lay_out(
        r#"<html><body style="margin: 0">
          <div id="near" style="width: 100px; height: 100px; transform-origin: 0 0 100px; transform: rotateY(60deg)"></div>
          <div id="flat" style="width: 100px; height: 100px; transform-origin: 0 0; transform: rotateY(60deg)"></div>
        </body></html>"#,
        ["near", "flat"],
    );
    let near_x = layers.to_page(near, border_box(&layers, near)).x;
    let flat_x = layers.to_page(flat, border_box(&layers, flat)).x;
    assert!((flat_x - 0.0).abs() < 1e-3, "{flat_x}");
    assert!(
        (near_x - (flat_x - 100.0 * 60f64.to_radians().sin())).abs() < 1e-2,
        "{near_x}"
    );
}
