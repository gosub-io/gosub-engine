//! Boxes snap to the pixel grid of the scale their tiles are rasterized at, which need not be a
//! whole number: at 1.5 device px per CSS px an edge lands on a multiple of 2/3 CSS px.

use std::sync::Arc;

use super::overflow_clip::{lay_out, state};
use crate::common::geo::Rect;
use crate::painter::commands::PaintCommand;
use crate::painter::Painter;

/// The rect of every rectangle painted for the page, at `scale`.
fn painted(html: &str, scale: f64) -> Vec<Rect> {
    let (layers, []) = lay_out(html, []);
    Painter::new(layers, None)
        .with_scale(scale)
        .paint_all(&state())
        .into_iter()
        .filter_map(|command| match command {
            PaintCommand::Rectangle(r) => Some(r.rect()),
            _ => None,
        })
        .collect()
}

/// Whether `v` CSS px is a whole number of device px at `scale`.
fn on_grid(v: f64, scale: f64) -> bool {
    ((v * scale) - (v * scale).round()).abs() < 1e-6
}

#[test]
fn a_box_edge_snaps_to_the_grid_of_a_fractional_scale() {
    let html = r#"<html><body style="margin: 0">
        <div id="d" style="margin-left: 10.4px; width: 20.4px; height: 10px; background: red"></div>
    </body></html>"#;
    let (layers, [div]) = lay_out(html, ["d"]);
    let at = |scale: f64| {
        Painter::new(Arc::clone(&layers), None)
            .with_scale(scale)
            .paint_element(div, &state())
            .into_iter()
            .find_map(|command| match command {
                PaintCommand::Rectangle(r) => Some(r.rect()),
                _ => None,
            })
            .expect("the div's background")
    };
    // 10.4 x 1.5 = 15.6 rounds to 16 device px, 30.8 x 1.5 = 46.2 to 46.
    let r = at(1.5);
    assert!((r.x - 16.0 / 1.5).abs() < 1e-9, "{r:?}");
    assert!((r.x + r.width - 46.0 / 1.5).abs() < 1e-9, "{r:?}");
    // A zoom tile is drawn past the tab's range: at 6, 62.4 and 184.8 device px.
    let r = at(6.0);
    assert!((r.x - 62.0 / 6.0).abs() < 1e-9, "{r:?}");
    assert!((r.x + r.width - 185.0 / 6.0).abs() < 1e-9, "{r:?}");
    // At 1 the same box snaps to whole CSS px.
    let r = at(1.0);
    assert_eq!((r.x, r.width), (10.0, 21.0));
}

#[test]
fn collapsed_borders_snap_to_the_grid_of_a_fractional_scale() {
    let html = r#"<html><body style="margin: 0">
        <table style="border-collapse: collapse; margin-left: 3.3px">
          <tr><td style="border: 1px solid black; width: 17.3px; height: 9.1px"></td>
              <td style="border: 3px solid black; width: 11.7px; height: 9.1px"></td></tr>
          <tr><td style="border: 1px solid black; width: 17.3px; height: 9.1px"></td>
              <td style="border: 1px solid black; width: 11.7px; height: 9.1px"></td></tr>
        </table>
    </body></html>"#;
    let edges = |scale: f64| -> Vec<f64> {
        painted(html, scale)
            .into_iter()
            .flat_map(|r| [r.x, r.y, r.x + r.width, r.y + r.height])
            .collect()
    };
    let at = edges(1.5);
    assert!(!at.is_empty());
    for edge in at {
        assert!(on_grid(edge, 1.5), "{edge} is off the 1.5 grid");
    }
    // Snapped for 1 instead, the same table is not on it.
    assert!(edges(1.0).into_iter().any(|edge| !on_grid(edge, 1.5)));
}
