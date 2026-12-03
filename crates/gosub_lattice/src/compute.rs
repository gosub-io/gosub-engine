use crate::geo::{Point, Size};
use anyhow::Result;
use std::collections::HashMap;

use crate::collapse::{self, CellEdges, EmptySlots};
use crate::grid::{build_section_grid, PlacedCell, SectionGrid};
use crate::model::{build_model, RowGroup};
use crate::sizing::columns::{column_specs, compute_column_widths};
use crate::sizing::rows::{
    compute_row_heights, distribute_table_height, effective_border, read_border, read_margin_against, read_padding,
    read_padding_against, SectionRows,
};
use crate::types::{
    BorderCollapse, BoxEdges, CellLayer, CellLayout, CollapsedBorders, CssLength, CssProp, EmptySlotPaint, TableSizing,
};
use crate::TableTree;

/// A length property of `node` in px, a percentage resolved against `basis`; `None` for `auto`
/// and `none`.
fn specified_length<T: TableTree>(tree: &T, node: T::NodeId, prop: CssProp, basis: f64) -> Option<f64> {
    match tree.css_length(node, prop) {
        CssLength::Px(w) => Some(w),
        CssLength::Percent(p) => Some(p / 100.0 * basis),
        _ => None,
    }
}

/// The table's specified height, before its own edges come off: `height` (`auto` as 0), capped by
/// `max-height` and then floored by `min-height`, so the minimum wins (CSS 2 §10.7). Percentages
/// are of `basis`, the containing block's height; without one they count as `auto` and `none`, and
/// a percentage `min-height` as 0.
fn specified_table_height<T: TableTree>(tree: &T, table: T::NodeId, basis: Option<f64>) -> f64 {
    let length = |prop| match tree.css_length(table, prop) {
        CssLength::Px(h) => Some(h),
        CssLength::Percent(p) => basis.map(|basis| p / 100.0 * basis),
        _ => None,
    };
    let mut h = length(CssProp::Height).unwrap_or(0.0);
    if let Some(max) = length(CssProp::MaxHeight) {
        h = h.min(max);
    }
    if let Some(min) = length(CssProp::MinHeight) {
        h = h.max(min);
    }
    h
}

/// Entry point for the CSS table layout algorithm.
///
/// Reads the table structure from `tree` starting at `table_node`, computes
/// positions for every table-internal node (groups, rows, cells), and writes
/// them back via [`TableTree::set_layout`].
///
/// Returns `(content_width, content_height)` - the border-box size that the
/// table occupies.  The caller is responsible for writing the table node's own
/// layout (its position in the surrounding flow).
///
/// `available_height` is the containing block's height when it is definite, which percentage
/// heights on the table resolve against; `None` makes them count as `auto` (CSS 2 §10.5).
pub fn compute_table_layout<T: TableTree>(
    tree: &mut T,
    table_node: T::NodeId,
    available_width: f64,
    available_height: Option<f64>,
) -> Result<(f64, f64)> {
    let model = build_model(tree, table_node);
    let collapse = model.border_collapse == BorderCollapse::Collapse;
    // Collapsed borders have no gutters; adjacent cells share their border
    // instead (realized below by overlapping their boxes).
    let (spacing_x, spacing_y) = if collapse { (0.0, 0.0) } else { model.border_spacing };

    // Build per-section grids
    let header_grids: Vec<SectionGrid<T::NodeId>> = model
        .header_groups
        .iter()
        .map(|g| build_section_grid(&g.rows))
        .collect();

    let body_grids: Vec<SectionGrid<T::NodeId>> =
        model.row_groups.iter().map(|g| build_section_grid(&g.rows)).collect();

    let footer_grids: Vec<SectionGrid<T::NodeId>> = model
        .footer_groups
        .iter()
        .map(|g| build_section_grid(&g.rows))
        .collect();

    // Determine column count across all sections
    let n_cols = header_grids
        .iter()
        .chain(body_grids.iter())
        .chain(footer_grids.iter())
        .map(|g| g.n_cols)
        .max()
        .unwrap_or(0);

    // A table's specified size is its border box whenever `box-sizing` says so, which the
    // user-agent sheet does for every table (the HTML rendering section's `table` rule). The
    // extents this returns are the grid's, so a specified size loses the table's own edges
    // first: the border and padding under the separated model, and the perimeter border halves
    // under collapse (below), where the table has no padding and its border joined the grid's.
    let border_box = matches!(tree.css_length(table_node, CssProp::BoxSizing), CssLength::Px(v) if v == 1.0);
    // The table's own padding, a percentage of which is of the containing block's width.
    let table_padding = read_padding_against(tree, table_node, available_width);
    let (own_edges_x, own_edges_y) = if border_box && !collapse {
        let (border, padding) = (read_border(tree, table_node), table_padding);
        (
            border.horizontal() + padding.horizontal(),
            border.vertical() + padding.vertical(),
        )
    } else {
        (0.0, 0.0)
    };

    // A caption-only table still needs CAPMIN and the caption's own layout, and rows without
    // cells still have heights of their own to lay out, so both take the full path with an
    // empty grid.
    let has_rows = header_grids
        .iter()
        .chain(body_grids.iter())
        .chain(footer_grids.iter())
        .any(|g| g.n_rows > 0);
    if n_cols == 0 && model.caption.is_none() && !has_rows {
        // No grid, but the element's specified size still applies (§17.5.2/3: the used
        // size is the greater of the specified size and the grid extent - zero here).
        // Extents are content-box; the caller wraps border and padding around them.
        // `max-width` and then `min-width` clamp it as they do a grid (CSS 2 §10.4).
        let length = |prop| specified_length(tree, table_node, prop, available_width);
        let mut w = length(CssProp::Width).unwrap_or(0.0);
        if let Some(max) = length(CssProp::MaxWidth) {
            w = w.min(max);
        }
        if let Some(min) = length(CssProp::MinWidth) {
            w = w.max(min);
        }
        let w = (w - own_edges_x).max(0.0);
        let h = (specified_table_height(tree, table_node, available_height) - own_edges_y).max(0.0);
        return Ok((w, h));
    }

    // Explicit widths from <colgroup>/<col> elements. Under fixed layout the
    // col elements can define columns beyond those implied by any cell.
    let col_specs = column_specs(tree, &model);
    let n_cols = if model.sizing == TableSizing::Fixed {
        n_cols.max(col_specs.len())
    } else {
        n_cols
    };

    // Colspans may reach into columns other sections define, but never past
    // the table's last column (n_cols excludes phantom trailing columns).
    let mut header_grids = header_grids;
    let mut body_grids = body_grids;
    let mut footer_grids = footer_grids;
    for grid in header_grids
        .iter_mut()
        .chain(body_grids.iter_mut())
        .chain(footer_grids.iter_mut())
    {
        grid.clamp_colspans(n_cols);
    }

    // Resolve the explicit table width, if any; auto tables shrink-to-fit
    // inside `compute_column_widths`. The table's own edges come off a border-box
    // width further down, once the collapsed perimeter is known.
    let specified_table_width = specified_length(tree, model.node, CssProp::Width, available_width);
    let min_table_width = specified_length(tree, model.node, CssProp::MinWidth, available_width);
    let max_table_width = specified_length(tree, model.node, CssProp::MaxWidth, available_width);

    // Column widths
    let all_grids: Vec<&SectionGrid<T::NodeId>> = header_grids
        .iter()
        .chain(body_grids.iter())
        .chain(footer_grids.iter())
        .collect();

    // Border-conflict resolution (collapse only) runs BEFORE any sizing:
    // every cell's layout border becomes half the resolved boundary width, so
    // intrinsic measurement, row heights and cell boxes must all use the
    // collapse geometry. The implementor is notified so its layout engine
    // agrees.
    let (collapsed_borders, collapsed_edges, empty_slots) = if collapse {
        let groups: Vec<Option<T::NodeId>> = model
            .header_groups
            .iter()
            .chain(model.row_groups.iter())
            .chain(model.footer_groups.iter())
            .map(|g| g.node)
            .collect();
        let resolved = collapse::resolve(tree, &model, n_cols, &all_grids, &groups);
        for (&node, cb) in &resolved.borders {
            tree.set_collapsed_cell_borders(node, cb.layout);
        }
        (resolved.borders, resolved.cells, resolved.empty_slots)
    } else {
        (HashMap::new(), HashMap::new(), HashMap::new())
    };

    // CAPMIN: the caption's minimum outer width. CSS 2 §17.5.2 floors the used
    // table width at it in both layout modes (an empty table with a 100px caption is
    // still 100px wide). Intrinsics are border-box; a specified width is content-box,
    // so it gains the caption's own border and padding. Percentage margins count as
    // zero here: the width they resolve against is the one being worked out.
    let capmin = match model.caption {
        Some(cap) => {
            let intrinsic_min = tree.cell_intrinsic_widths(cap).0;
            let specified = match tree.css_length(cap, CssProp::Width) {
                CssLength::Px(w) => w + read_border(tree, cap).horizontal() + read_padding(tree, cap).horizontal(),
                _ => 0.0,
            };
            intrinsic_min.max(specified) + read_margin_against(tree, cap, 0.0).horizontal()
        }
        None => 0.0,
    };

    // Under collapse the table's border box spans OUTER border edge to outer border
    // edge (matching browsers): the perimeter cells' outer border halves live inside
    // the table box, not in its margin. Grow the box by the widest perimeter half on
    // each side and shift the grid inward to make room.
    let perimeter = if collapse {
        let halves = perimeter_halves::<T>(&collapsed_borders, &empty_slots, n_cols, &all_grids);
        tree.set_collapsed_table_borders(table_node, halves);
        halves
    } else {
        BOX_EDGES_ZERO
    };
    let own_edges_x = if border_box && collapse {
        perimeter.left + perimeter.right
    } else {
        own_edges_x
    };
    let explicit_table_width = specified_table_width.map(|w| (w - own_edges_x).max(0.0));

    // An auto table shrinks to fit its containing block with its whole border box, whatever
    // `box-sizing` says, so the grid is capped at what is left after the table's own edges.
    // Percentages still resolve against the containing block itself.
    let fit_edges_x = if collapse {
        perimeter.left + perimeter.right
    } else {
        read_border(tree, table_node).horizontal() + table_padding.horizontal()
    };
    let fit_width = (available_width - fit_edges_x).max(0.0);

    // The caption sits outside the table box, in the wrapper box around it (CSS 2 §17.4), which
    // is as wide as the table's border box. Positions here are relative to the table's content
    // box under the separated model, so the caption is placed out past the table's own border
    // and padding; under collapse they are relative to the border box already. CAPMIN floors
    // that border-box width, so the grid only has to make up what the edges do not.
    let caption_edges = if collapse {
        BOX_EDGES_ZERO
    } else {
        let (border, padding) = (read_border(tree, table_node), table_padding);
        crate::types::BoxEdges {
            top: border.top + padding.top,
            right: border.right + padding.right,
            bottom: border.bottom + padding.bottom,
            left: border.left + padding.left,
        }
    };

    let columns = |tree: &mut T, explicit: Option<f64>| {
        compute_column_widths(
            tree,
            n_cols,
            explicit,
            available_width,
            fit_width,
            spacing_x,
            &all_grids,
            model.sizing,
            &col_specs,
            &collapsed_borders,
            (capmin - fit_edges_x).max(0.0),
        )
    };
    // `max-width` and then `min-width` clamp the tentative width by laying the table out again
    // at the limit as its width (CSS 2 §10.4). A width under the grid's minimum still gives the
    // grid's minimum, so a table never shrinks below its content for `max-width`.
    let limit = |w: f64| (w - own_edges_x).max(0.0);
    let (mut col_widths, mut table_width) = columns(tree, explicit_table_width);
    if let Some(max) = max_table_width.map(limit) {
        if table_width > max {
            (col_widths, table_width) = columns(tree, Some(max));
        }
    }
    if let Some(min) = min_table_width.map(limit) {
        if table_width < min {
            (col_widths, table_width) = columns(tree, Some(min));
        }
    }

    if std::env::var_os("LATTICE_DEBUG").is_some() {
        eprintln!(
            "lattice: table {:?} n_cols={} table_width={} col_widths={:?}",
            table_node, n_cols, table_width, col_widths
        );
    }

    let table_width = table_width + perimeter.left + perimeter.right;

    // Precompute cumulative column x-offsets (relative to the row's left edge).
    // col_x[i] = x of the left edge of column i (within a row). Under collapse
    // the cells sit flush (spacing 0) and conflict resolution (collapse.rs) decides
    // which cell paints each shared border.
    let mut col_x = col_x_offsets(&col_widths, spacing_x);
    for x in &mut col_x {
        *x += perimeter.left;
    }
    let grid_left = col_x.first().copied().unwrap_or(0.0);
    let grid_width = match (col_x.last(), col_widths.last()) {
        (Some(&x), Some(&w)) => x + w - grid_left,
        _ => 0.0,
    };

    // A cell's percentage padding resolves against the grid's width, the columns and the gutters
    // between them, as Blink and Gecko do (WPT css-tables/tentative/padding-percentage.html);
    // css-tables-3 leaves it open. It is resolved once here, for measuring, placing and the
    // implementor alike. Intrinsic widths took it as zero (css-sizing-3 section 5.2.1).
    let mut cell_padding: HashMap<T::NodeId, BoxEdges> = HashMap::new();
    for cell in all_grids.iter().flat_map(|grid| grid.cells()) {
        let padding = read_padding_against(tree, cell.node, grid_width);
        tree.set_cell_padding(cell.node, padding);
        cell_padding.insert(cell.node, padding);
    }

    // Row heights per section
    //
    // `compute_row_heights` takes `&mut tree` so it can call `layout_cell` to
    // run the normal layout engine inside each cell.  We use for-loops rather
    // than iterator combinators because a closure can't hold `&mut tree` while
    // the model is also borrowed.
    let mut content_heights: HashMap<T::NodeId, f64> = HashMap::new();
    let mut baseline_shifts: HashMap<T::NodeId, f64> = HashMap::new();

    let mut header_heights: Vec<Vec<f64>> = Vec::with_capacity(header_grids.len());
    for grid in &header_grids {
        header_heights.push(compute_row_heights(
            tree,
            grid,
            &col_widths,
            spacing_x,
            spacing_y,
            &cell_padding,
            &mut content_heights,
            &collapsed_borders,
            &mut baseline_shifts,
        ));
    }

    let mut body_heights: Vec<Vec<f64>> = Vec::with_capacity(body_grids.len());
    for grid in &body_grids {
        body_heights.push(compute_row_heights(
            tree,
            grid,
            &col_widths,
            spacing_x,
            spacing_y,
            &cell_padding,
            &mut content_heights,
            &collapsed_borders,
            &mut baseline_shifts,
        ));
    }

    let mut footer_heights: Vec<Vec<f64>> = Vec::with_capacity(footer_grids.len());
    for grid in &footer_grids {
        footer_heights.push(compute_row_heights(
            tree,
            grid,
            &col_widths,
            spacing_x,
            spacing_y,
            &cell_padding,
            &mut content_heights,
            &collapsed_borders,
            &mut baseline_shifts,
        ));
    }

    // The table's specified height is a minimum for the grid, the rows taking the difference.
    // It is the table box's alone: a caption sits outside it. Like the width, a border-box height
    // loses the table's own edges first, which under collapse are the perimeter border halves.
    let own_edges_y = if border_box && collapse {
        perimeter.top + perimeter.bottom
    } else {
        own_edges_y
    };
    let unplaced_height = match specified_table_height(tree, table_node, available_height) {
        h if h > 0.0 => {
            let mut sections: Vec<SectionRows<'_, T::NodeId>> = header_grids
                .iter()
                .zip(header_heights.iter_mut())
                .map(|(grid, heights)| SectionRows {
                    grid,
                    heights,
                    body: false,
                })
                .chain(
                    body_grids
                        .iter()
                        .zip(body_heights.iter_mut())
                        .map(|(grid, heights)| SectionRows {
                            grid,
                            heights,
                            body: true,
                        }),
                )
                .chain(
                    footer_grids
                        .iter()
                        .zip(footer_heights.iter_mut())
                        .map(|(grid, heights)| SectionRows {
                            grid,
                            heights,
                            body: false,
                        }),
                )
                .collect();
            distribute_table_height(&*tree, &mut sections, (h - own_edges_y).max(0.0), spacing_y)
        }
        _ => 0.0,
    };

    // Caption: a block in the table wrapper, measured like a cell at its used width; placed
    // above (default) or below the grid per `caption-side`. Its margins stay inside the
    // table wrapper box (CSS 2 §17.4), so `caption_height` is the margin-box height. That box,
    // as wide as the table's border box, is its containing block: its percentage margins and
    // padding resolve against it.
    let caption_bottom = model
        .caption
        .map(|cap| matches!(tree.css_length(cap, CssProp::CaptionSide), CssLength::Px(v) if v == 1.0))
        .unwrap_or(false);
    let caption_outer_width = table_width + caption_edges.left + caption_edges.right;
    let caption_margin = model.caption.map_or(BOX_EDGES_ZERO, |cap| {
        read_margin_against(tree, cap, caption_outer_width)
    });
    let caption_padding = model.caption.map_or(BOX_EDGES_ZERO, |cap| {
        read_padding_against(tree, cap, caption_outer_width)
    });
    let (caption_width, caption_left) = model.caption.map_or((0.0, 0.0), |cap| {
        caption_box(tree, cap, caption_outer_width, caption_margin, caption_padding)
    });
    let caption_height = match model.caption {
        Some(cap) => {
            let border = read_border(tree, cap);
            let padding = caption_padding;
            tree.set_cell_padding(cap, padding);
            let inner_w = (caption_width - border.horizontal() - padding.horizontal()).max(0.0);
            let content_h = tree.layout_cell(cap, inner_w);
            let explicit_h = match tree.css_length(cap, CssProp::Height) {
                CssLength::Px(px) => px,
                _ => 0.0,
            };
            content_h.max(explicit_h) + border.vertical() + padding.vertical() + caption_margin.vertical()
        }
        None => 0.0,
    };

    // Apply positions
    //
    //    Per CSS: sections are rendered in the order header -> body -> footer,
    //    regardless of their source position. Positions go out relative to the node's DOM
    //    parent (group to table, row to group, cell to row); an anonymous group or row has no
    //    node, so its offset folds into its children.
    //
    //    Groups and rows span the columns, not the gutters or the perimeter border around them:
    //    their backgrounds are positioned against that box (css-tables-3 §5.3.2).
    // Y offset of the next group, relative to the table. Vertically the table is one
    // flat stack of rows: one gutter above the first row, one between any two adjacent
    // rows (also across group boundaries), one below the last. Groups therefore carry
    // only the (n_rows - 1) *internal* gutters; the shared boundary gutters live here.
    // Without rows there is nothing to put a gutter around, and a group without rows adds
    // none of its own.
    let top_gutter = if has_rows { spacing_y } else { 0.0 };
    let mut group_y = if caption_bottom { 0.0 } else { caption_height } + top_gutter + perimeter.top;
    let grid_top = group_y;
    let mut grid_bottom = grid_top;

    // Every cell with the row group and row layers under it; the column layers need the grid's
    // bottom and are added after the last group.
    let mut cell_layers: Vec<RowLayers<T::NodeId>> = Vec::new();

    #[allow(clippy::type_complexity)]
    let section_data: &[(&[RowGroup<T::NodeId>], &[SectionGrid<T::NodeId>], &[Vec<f64>])] = &[
        (&model.header_groups, &header_grids, &header_heights),
        (&model.row_groups, &body_grids, &body_heights),
        (&model.footer_groups, &footer_grids, &footer_heights),
    ];

    for (groups, grids, heights) in section_data {
        for ((group, grid), row_heights) in groups.iter().zip(grids.iter()).zip(heights.iter()) {
            let row_y = row_y_offsets(row_heights, spacing_y);
            let group_height = section_height(row_heights, &row_y);
            let group_box = (Point::new(grid_left, group_y), Size::new(grid_width, group_height));

            if let Some(node) = group.node {
                tree.set_layout(
                    node,
                    CellLayout {
                        position: group_box.0,
                        size: group_box.1,
                        border: BOX_EDGES_ZERO,
                        padding: BOX_EDGES_ZERO,
                        content_offset_y: 0.0,
                    },
                );
            }

            let placement = Placement {
                row_heights,
                row_y: &row_y,
                col_x: &col_x,
                col_widths: &col_widths,
                grid_left,
                grid_width,
                group_y,
                group_box,
                cell_padding: &cell_padding,
            };
            place_rows(
                tree,
                group,
                grid,
                &placement,
                &content_heights,
                &collapsed_borders,
                &collapsed_edges,
                &empty_slots,
                &baseline_shifts,
                &mut cell_layers,
            );

            if grid.n_rows > 0 {
                grid_bottom = group_y + group_height;
                group_y += group_height + spacing_y;
            }
        }
    }

    // Column groups and columns run from the first row's top to the last row's bottom.
    let columns = column_parts(tree, &model, n_cols);
    let grid_height = grid_bottom - grid_top;
    let col_box = |first: usize, last: usize| {
        let x = col_x.get(first).copied().unwrap_or(0.0);
        let right = col_x.get(last).copied().unwrap_or(0.0) + col_widths.get(last).copied().unwrap_or(0.0);
        (Point::new(x, grid_top), Size::new(right - x, grid_height))
    };
    for (cell, col, row_layers) in cell_layers {
        let mut layers = Vec::with_capacity(row_layers.len() + 2);
        if let Some(part) = columns.get(col) {
            if let Some((node, first, last)) = part.group {
                let (position, size) = col_box(first, last);
                layers.push(CellLayer { node, position, size });
            }
            if let Some(node) = part.column {
                let (position, size) = col_box(col, col);
                layers.push(CellLayer { node, position, size });
            }
        }
        layers.extend(row_layers);
        tree.set_cell_layers(cell, layers);
    }

    // A top caption's height is already part of group_y; a bottom caption
    // extends the table below the grid.
    let mut total_height = group_y + unplaced_height + perimeter.bottom;
    if let Some(cap) = model.caption {
        let y = if caption_bottom {
            total_height + caption_edges.bottom
        } else {
            -caption_edges.top
        };
        let border = read_border(tree, cap);
        tree.set_layout(
            cap,
            CellLayout {
                position: Point::new(-caption_edges.left + caption_left, y + caption_margin.top),
                size: Size::new(caption_width, caption_height - caption_margin.vertical()),
                border,
                padding: caption_padding,
                content_offset_y: 0.0,
            },
        );
        if caption_bottom {
            total_height += caption_height;
        }
    }

    Ok((table_width, total_height))
}

/// The caption's border-box width and its left margin, laid out as a block in the table wrapper
/// box, which is `wrapper_width` wide (CSS 2 §17.4, §10.3.3, §10.4). `margin` has its `auto`
/// sides as zero; `padding` is resolved against the wrapper. Over-constrained, `margin-right`
/// gives way.
fn caption_box<T: TableTree>(
    tree: &T,
    cap: T::NodeId,
    wrapper_width: f64,
    margin: BoxEdges,
    padding: BoxEdges,
) -> (f64, f64) {
    let edges = read_border(tree, cap).horizontal() + padding.horizontal();
    let border_box = matches!(tree.css_length(cap, CssProp::BoxSizing), CssLength::Px(v) if v == 1.0);
    let length =
        |prop| specified_length(tree, cap, prop, wrapper_width).map(|w| if border_box { w } else { w + edges });
    let mut width = length(CssProp::Width).unwrap_or(wrapper_width - margin.horizontal());
    if let Some(max) = length(CssProp::MaxWidth) {
        width = width.min(max);
    }
    if let Some(min) = length(CssProp::MinWidth) {
        width = width.max(min);
    }
    let width = width.max(edges);

    let free = wrapper_width - margin.horizontal() - width;
    let auto = |prop| tree.css_length(cap, prop) == CssLength::Auto;
    let left = match (auto(CssProp::MarginLeft), auto(CssProp::MarginRight)) {
        _ if free <= 0.0 => margin.left,
        (true, true) => free / 2.0,
        (true, false) => free,
        _ => margin.left,
    };
    (width, left)
}

/// A cell, the column it starts in, and the row group and row layers under it.
type RowLayers<N> = (N, usize, Vec<CellLayer<N>>);

/// Where one row group's rows and cells go: the table's column geometry and the group's place.
/// Every position here is relative to the table.
struct Placement<'a, N> {
    row_heights: &'a [f64],
    row_y: &'a [f64],
    col_x: &'a [f64],
    col_widths: &'a [f64],
    grid_left: f64,
    grid_width: f64,
    group_y: f64,
    group_box: (Point, Size),
    /// Each cell's padding, percentages resolved.
    cell_padding: &'a HashMap<N, BoxEdges>,
}

/// Write layouts for every row and cell within one section, and collect each cell's row group
/// and row layers into `cell_layers`.
///
/// Positions are relative to the nearest ANCESTOR WITH A NODE (the consumer resolves them
/// along the DOM parent chain): an anonymous group or row passes its own offset on to its
/// children.
#[allow(clippy::too_many_arguments)]
fn place_rows<T: TableTree>(
    tree: &mut T,
    group: &RowGroup<T::NodeId>,
    grid: &SectionGrid<T::NodeId>,
    at: &Placement<'_, T::NodeId>,
    content_heights: &HashMap<T::NodeId, f64>,
    collapsed_borders: &HashMap<T::NodeId, CollapsedBorders>,
    collapsed_edges: &HashMap<T::NodeId, CellEdges<T::NodeId>>,
    empty_slots: &EmptySlots<T::NodeId>,
    baseline_shifts: &HashMap<T::NodeId, f64>,
    cell_layers: &mut Vec<RowLayers<T::NodeId>>,
) {
    let group_origin = if group.node.is_some() {
        at.group_box.0
    } else {
        Point::ZERO
    };

    let mut row_boxes = Vec::with_capacity(group.rows.len());
    for (row_idx, row) in group.rows.iter().enumerate() {
        let row_box = (
            Point::new(at.grid_left, at.group_y + at.row_y[row_idx]),
            Size::new(at.grid_width, at.row_heights[row_idx]),
        );
        row_boxes.push(row_box);

        if let Some(node) = row.node {
            tree.set_layout(
                node,
                CellLayout {
                    position: Point::new(row_box.0.x - group_origin.x, row_box.0.y - group_origin.y),
                    size: row_box.1,
                    border: BOX_EDGES_ZERO,
                    padding: BOX_EDGES_ZERO,
                    content_offset_y: 0.0,
                },
            );
            if let Some(slots) = empty_slots.get(&node) {
                let paint = slots
                    .iter()
                    .map(|(c, edges)| EmptySlotPaint {
                        x: at.col_x.get(*c).copied().unwrap_or(0.0) - at.grid_left,
                        width: at.col_widths.get(*c).copied().unwrap_or(0.0),
                        paint: edges.paint(at.col_x, at.col_widths, at.row_y, at.row_heights, *c, row_idx),
                    })
                    .collect();
                tree.set_collapsed_row_paint(node, paint);
            }
        }

        // Cells of an anonymous row hang off the group (or table) in the DOM.
        let cell_parent = if row.node.is_some() { row_box.0 } else { group_origin };
        for cell in grid.cells_in_row(row_idx) {
            place_cell(
                tree,
                cell,
                at,
                cell_parent,
                content_heights,
                collapsed_borders,
                collapsed_edges,
                baseline_shifts,
            );
        }
    }

    // A cell takes the layers of the group and the row it originates in.
    for cell in grid.cells() {
        let mut layers = Vec::with_capacity(2);
        if let Some(node) = group.node {
            layers.push(CellLayer {
                node,
                position: at.group_box.0,
                size: at.group_box.1,
            });
        }
        if let (Some(node), Some(&(position, size))) = (
            group.rows.get(cell.row).and_then(|row| row.node),
            row_boxes.get(cell.row),
        ) {
            layers.push(CellLayer { node, position, size });
        }
        cell_layers.push((cell.node, cell.col, layers));
    }
}

/// Write the layout for one placed cell. `parent` is the table-relative origin of the cell's DOM
/// parent.
#[allow(clippy::too_many_arguments)]
fn place_cell<T: TableTree>(
    tree: &mut T,
    cell: &PlacedCell<T::NodeId>,
    at: &Placement<'_, T::NodeId>,
    parent: Point,
    content_heights: &HashMap<T::NodeId, f64>,
    collapsed_borders: &HashMap<T::NodeId, CollapsedBorders>,
    collapsed_edges: &HashMap<T::NodeId, CellEdges<T::NodeId>>,
    baseline_shifts: &HashMap<T::NodeId, f64>,
) {
    let (row_heights, row_y, col_x, col_widths) = (at.row_heights, at.row_y, at.col_x, at.col_widths);
    // Extents come from the offset tables so gutters (separate borders) and
    // overlaps (collapsed borders) are both handled: a spanning cell runs from
    // its first column/row's start to its last column/row's end.
    let last_col = (cell.col + cell.colspan - 1).min(col_widths.len().saturating_sub(1));
    let x = col_x.get(cell.col).copied().unwrap_or(0.0);
    let cell_width = col_x.get(last_col).copied().unwrap_or(0.0) + col_widths.get(last_col).copied().unwrap_or(0.0) - x;

    let last_row = (cell.row + cell.rowspan - 1).min(row_heights.len().saturating_sub(1));
    let cell_row_y = row_y.get(cell.row).copied().unwrap_or(0.0);
    let cell_height =
        row_y.get(last_row).copied().unwrap_or(0.0) + row_heights.get(last_row).copied().unwrap_or(0.0) - cell_row_y;
    let y = at.group_y + cell_row_y;

    let border = effective_border(tree, cell.node, collapsed_borders);
    let padding = at.cell_padding.get(&cell.node).copied().unwrap_or_default();

    // vertical-align: shift the cell's children down within the free space
    // between its content and its (row-driven) height.
    let inner_h = (cell_height - border.vertical() - padding.vertical()).max(0.0);
    let inner_w = (cell_width - border.horizontal() - padding.horizontal()).max(0.0);
    let content_h = tree
        .layout_cell_at_height(cell.node, inner_w, inner_h)
        .or_else(|| content_heights.get(&cell.node).copied())
        .unwrap_or(0.0);
    let free = (inner_h - content_h).max(0.0);
    let content_offset_y = match tree.vertical_align(cell.node) {
        crate::types::VerticalAlign::Top => 0.0,
        crate::types::VerticalAlign::Middle => free / 2.0,
        crate::types::VerticalAlign::Bottom => free,
        // Shift down so the first-line baseline meets the row baseline; a cell with
        // no line box (no shift entry) stays at the top.
        crate::types::VerticalAlign::Baseline => baseline_shifts.get(&cell.node).copied().unwrap_or(0.0),
    };

    tree.set_layout(
        cell.node,
        CellLayout {
            position: Point::new(x - parent.x, y - parent.y),
            size: Size::new(cell_width, cell_height),
            border,
            padding,
            content_offset_y,
        },
    );
    if let Some(edges) = collapsed_edges.get(&cell.node) {
        let paint = edges.paint(col_x, col_widths, row_y, row_heights, cell.col, cell.row);
        tree.set_collapsed_cell_paint(cell.node, paint);
    }
}

/// The column group and column element of one column, if any.
struct ColumnPart<N> {
    /// The column group with the first and last column it covers.
    group: Option<(N, usize, usize)>,
    column: Option<N>,
}

/// Which `<colgroup>` and `<col>` each of the first `n_cols` columns belongs to, expanded by
/// `span` the way [`column_specs`] expands their widths.
fn column_parts<T: TableTree>(
    tree: &T,
    model: &crate::model::TableModel<T::NodeId>,
    n_cols: usize,
) -> Vec<ColumnPart<T::NodeId>> {
    let mut parts: Vec<ColumnPart<T::NodeId>> = Vec::new();
    for group in &model.column_groups {
        let first = parts.len();
        if let (true, Some(node)) = (group.columns.is_empty(), group.node) {
            let span = tree.attr_usize(node, "span").unwrap_or(1).max(1);
            parts.extend((0..span).map(|_| ColumnPart {
                group: None,
                column: None,
            }));
        } else {
            for &col in &group.columns {
                let span = tree.attr_usize(col, "span").unwrap_or(1).max(1);
                parts.extend((0..span).map(|_| ColumnPart {
                    group: None,
                    column: Some(col),
                }));
            }
        }
        let last = parts.len().saturating_sub(1).min(n_cols.saturating_sub(1));
        if let Some(node) = group.node {
            for part in &mut parts[first..] {
                part.group = Some((node, first, last));
            }
        }
    }
    parts.truncate(n_cols);
    parts
}

// Offset helpers

/// `col_x[i]` = x of the left edge of column `i` within a row, in px.
/// Accounts for the border-spacing gutter to the left of each column
/// (zero under `border-collapse`, where cells sit flush).
fn col_x_offsets(col_widths: &[f64], spacing_x: f64) -> Vec<f64> {
    let mut offsets = Vec::with_capacity(col_widths.len());
    let mut x = spacing_x;
    for &w in col_widths {
        offsets.push(x);
        x += w + spacing_x;
    }
    offsets
}

/// `row_y[i]` = y of the top edge of row `i` within its group, in px.
/// The first row starts at 0 - the gutter above it belongs to the table
/// (or to the previous group's bottom boundary), not to this group.
fn row_y_offsets(row_heights: &[f64], spacing_y: f64) -> Vec<f64> {
    let mut offsets = Vec::with_capacity(row_heights.len());
    let mut y = 0.0;
    for &h in row_heights {
        offsets.push(y);
        y += h + spacing_y;
    }
    offsets
}

/// Total height of a section: from the top of the first row to the bottom of
/// the last (gutters are baked into `row_y`). Boundary gutters (above the
/// first row / below the last) are added by the caller when stacking groups,
/// so they are not counted here.
fn section_height(row_heights: &[f64], row_y: &[f64]) -> f64 {
    match (row_y.last(), row_heights.last()) {
        (Some(&y), Some(&h)) => y + h,
        _ => 0.0,
    }
}

/// The widest outer border half on each side of a collapsed table: the halves that
/// stick out beyond the grid and become part of the table's border box. Empty slots count
/// as the cells css-tables-3 fills them with.
fn perimeter_halves<T: TableTree>(
    collapsed: &HashMap<T::NodeId, CollapsedBorders>,
    empty_slots: &EmptySlots<T::NodeId>,
    n_cols: usize,
    grids: &[&SectionGrid<T::NodeId>],
) -> crate::types::BoxEdges {
    let mut out = BOX_EDGES_ZERO;
    let last_grid = grids.iter().rposition(|g| g.n_rows > 0);
    let first_grid = grids.iter().position(|g| g.n_rows > 0);
    for (gi, grid) in grids.iter().enumerate() {
        for (row, node) in grid.row_nodes.iter().enumerate() {
            let Some(slots) = node.and_then(|node| empty_slots.get(&node)) else {
                continue;
            };
            for (col, slot) in slots {
                let halves = slot.halves();
                if *col == 0 {
                    out.left = out.left.max(halves.left);
                }
                if col + 1 >= n_cols {
                    out.right = out.right.max(halves.right);
                }
                if Some(gi) == first_grid && row == 0 {
                    out.top = out.top.max(halves.top);
                }
                if Some(gi) == last_grid && row + 1 >= grid.n_rows {
                    out.bottom = out.bottom.max(halves.bottom);
                }
            }
        }
        for cell in grid.cells() {
            let Some(cb) = collapsed.get(&cell.node) else { continue };
            if cell.col == 0 {
                out.left = out.left.max(cb.layout.left);
            }
            if cell.col + cell.colspan >= n_cols {
                out.right = out.right.max(cb.layout.right);
            }
            if Some(gi) == first_grid && cell.row == 0 {
                out.top = out.top.max(cb.layout.top);
            }
            if Some(gi) == last_grid && cell.row + cell.rowspan >= grid.n_rows {
                out.bottom = out.bottom.max(cb.layout.bottom);
            }
        }
    }
    out
}

// Zero-value BoxEdges constant (avoids Default derive noise in call sites).
const BOX_EDGES_ZERO: crate::types::BoxEdges = crate::types::BoxEdges {
    top: 0.0,
    right: 0.0,
    bottom: 0.0,
    left: 0.0,
};
