use crate::grid::SectionGrid;
use crate::model::TableModel;
use crate::sizing::rows::{effective_border, read_padding};
use crate::types::{CollapsedBorders, CssLength, CssProp, TableSizing};
use crate::TableTree;
use std::collections::HashMap;

/// Per-column width specs from `<colgroup>`/`<col>` elements, in document
/// order, expanded by their `span` attributes. A `<colgroup>` without `<col>`
/// children contributes its own width once per column it spans. Columns not
/// covered by any col element are simply absent from the returned vec.
pub fn column_specs<T: TableTree>(tree: &T, model: &TableModel<T::NodeId>) -> Vec<CssLength> {
    let mut specs = Vec::new();
    for group in &model.column_groups {
        if let (true, Some(node)) = (group.columns.is_empty(), group.node) {
            let span = tree.attr_usize(node, "span").unwrap_or(1).max(1);
            let w = tree.css_length(node, CssProp::Width);
            specs.extend(std::iter::repeat_n(w, span));
        } else {
            for &col in &group.columns {
                let span = tree.attr_usize(col, "span").unwrap_or(1).max(1);
                let w = tree.css_length(col, CssProp::Width);
                specs.extend(std::iter::repeat_n(w, span));
            }
        }
    }
    specs
}

/// Compute column widths and the used table width.
///
/// `table-layout: fixed` (CSS 2 §17.5.2.1): widths come from `<col>` elements
/// first, then from the cells of the first row (a colspan cell's width divides
/// evenly over its columns); content is never measured. Remaining space is
/// split equally over the width-less columns.
///
/// `table-layout: auto` (CSS 2 §17.5.2.2): every cell contributes its
/// min-content and max-content width (via [`TableTree::cell_intrinsic_widths`])
/// and any specified width to its column(s); colspan cells distribute their
/// requirement over the spanned columns. The used table width is the explicit
/// width (floored at the min-content total) or, when auto, shrink-to-fit
/// between the min- and max-content totals capped by `fit_width`.
/// Columns then grow from their min toward their max, with any extra space
/// distributed over the auto columns.
///
/// Returns `(column_widths, used_table_width)`.
#[allow(clippy::too_many_arguments)]
pub fn compute_column_widths<T: TableTree>(
    tree: &mut T,
    n_cols: usize,
    explicit_table_width: Option<f64>,
    // The containing block's width, which percentages resolve against.
    available_width: f64,
    // What an auto table may fill: the caller's width limit less the table's own edges.
    fit_width: f64,
    border_spacing_x: f64,
    grids: &[&SectionGrid<T::NodeId>],
    sizing: TableSizing,
    col_specs: &[CssLength],
    collapsed_borders: &HashMap<T::NodeId, CollapsedBorders>,
    // CAPMIN: the caption's minimum border-box width. CSS 2 §17.5.2 makes the used
    // table width the greater of the width the columns require and CAPMIN, in both
    // layout modes. 0.0 when there is no caption.
    capmin: f64,
) -> (Vec<f64>, f64) {
    if n_cols == 0 {
        return (Vec::new(), explicit_table_width.unwrap_or(0.0).max(capmin).max(0.0));
    }

    // Total space consumed by border-spacing gutters.
    let spacing_total = (n_cols as f64 + 1.0) * border_spacing_x;

    if sizing == TableSizing::Fixed {
        let table_width = explicit_table_width.unwrap_or(fit_width).max(capmin);
        let available = (table_width - spacing_total).max(0.0);
        let widths = fixed_column_widths(tree, n_cols, available, grids, col_specs, collapsed_borders);
        // CSS 2 §17.5.2.1: never narrower than its columns and their spacing.
        let table_width = table_width.max(widths.iter().sum::<f64>() + spacing_total);
        return (widths, table_width);
    }

    // Percentages resolve against the explicit table width when there is one. In an auto
    // table a percentage column is a share of the width the table ends up with
    // (css-tables-3 §3.9.3), so the shares are kept apart in `percent` until that width is
    // known; see `percent_widened_max` for how they widen it.
    let auto_table = explicit_table_width.is_none();
    let percent_basis = explicit_table_width.unwrap_or(available_width);

    let mut min = vec![0.0_f64; n_cols];
    let mut max = vec![0.0_f64; n_cols];
    let mut spec: Vec<Option<f64>> = vec![None; n_cols];
    let mut percent = vec![0.0_f64; n_cols];

    for (i, s) in col_specs.iter().take(n_cols).enumerate() {
        match *s {
            CssLength::Percent(p) if auto_table => percent[i] = p / 100.0,
            s => {
                if let Some(px) = s.resolve(percent_basis) {
                    spec[i] = Some(px);
                }
            }
        }
    }

    // Single-column cells contribute directly; colspan cells are collected and
    // distributed afterwards, shortest spans first.
    let mut spanners: Vec<(usize, usize, f64, f64, Option<f64>, f64)> = Vec::new();
    for grid in grids {
        for cell in grid.cells() {
            let (min_c, max_c) = tree.cell_intrinsic_widths(cell.node);
            let max_c = max_c.max(min_c);
            // A length claims the cell's border box; a percentage is the column's share and
            // already is one (css-tables-3 §3.9.2).
            let (w, share) = match tree.css_length(cell.node, CssProp::Width) {
                CssLength::Percent(p) if auto_table => (None, p / 100.0),
                CssLength::Percent(p) => (Some(p / 100.0 * percent_basis), 0.0),
                len => (
                    len.resolve(percent_basis)
                        .map(|w| cell_border_box_width(tree, cell.node, w, collapsed_borders)),
                    0.0,
                ),
            };
            if cell.colspan == 1 {
                let c = cell.col;
                min[c] = min[c].max(min_c);
                max[c] = max[c].max(max_c);
                if let Some(w) = w {
                    spec[c] = Some(spec[c].map_or(w, |prev| prev.max(w)));
                }
                percent[c] = percent[c].max(share);
            } else {
                spanners.push((cell.col, cell.colspan, min_c, max_c, w, share));
            }
        }
    }

    // What the columns want from their own cells and `<col>`s, a set width included, before
    // spanning cells add to it: a spanning cell's percentage is shared out by it.
    let own_max: Vec<f64> = (0..n_cols)
        .map(|c| spec[c].map_or(max[c].max(min[c]), |s| s.max(min[c])))
        .collect();
    spanners.sort_by_key(|s| s.1);
    // The percentages as the shorter spans left them: the cells of one span length each share
    // theirs out from these, and a column keeps the largest share it is given.
    let mut shorter = percent.clone();
    let mut span = 0;
    for (col, colspan, min_c, max_c, w, share) in spanners {
        if colspan != span {
            shorter = percent.clone();
            span = colspan;
        }
        let range = col..(col + colspan).min(n_cols);
        if range.is_empty() {
            continue;
        }
        // The spanning cell runs across the gutters between its columns.
        let gutters = border_spacing_x * range.len().saturating_sub(1) as f64;
        distribute_deficit(&mut min, range.clone(), min_c - gutters, &max);
        distribute_deficit(&mut max, range.clone(), max_c - gutters, &min);
        // A specified width on a spanning cell divides evenly over columns
        // that have no specified width of their own.
        if let Some(w) = w {
            let open: Vec<usize> = range.clone().filter(|&c| spec[c].is_none()).collect();
            if open.len() == range.len() {
                let share = (w - gutters) / open.len() as f64;
                for c in open {
                    spec[c] = Some(share.max(0.0));
                }
            }
        }
        // A spanning cell's percentage, less what its columns already have, goes to those of them
        // that have none, by their own max-content widths, or equally when those are all 0
        // (css-tables-3 §3.8.3).
        let rest = share - range.clone().map(|c| shorter[c]).sum::<f64>();
        let open: Vec<usize> = range.filter(|&c| shorter[c] == 0.0).collect();
        if rest > 0.0 && !open.is_empty() {
            let weight: f64 = open.iter().map(|&c| own_max[c]).sum();
            for &c in &open {
                let given = if weight > 0.0 {
                    rest * own_max[c] / weight
                } else {
                    rest / open.len() as f64
                };
                percent[c] = percent[c].max(given);
            }
        }
    }

    // The shares of all columns together never pass 100%: a later column gets what the earlier
    // ones left (css-tables-3 §3.8.3).
    let mut taken = 0.0;
    for p in &mut percent {
        *p = p.min(1.0 - taken).max(0.0);
        taken += *p;
    }

    // A specified width cannot shrink a column below its min-content width; a
    // specified column contributes that fixed width as both its min and max.
    let contrib_min: Vec<f64> = (0..n_cols).map(|c| spec[c].map_or(min[c], |s| s.max(min[c]))).collect();
    let contrib_max: Vec<f64> = (0..n_cols)
        .map(|c| spec[c].map_or(max[c].max(min[c]), |s| s.max(min[c])))
        .collect();
    let cmin: f64 = contrib_min.iter().sum();

    // With no intrinsic information at all shrink-to-fit would collapse the table -
    // fill the available width instead. Only for mock trees using the intrinsics
    // stub: a measuring implementor's all-zero result means genuinely empty cells,
    // which DO shrink to fit (an empty auto table is CAPMIN/spacing wide, CSS 2
    // §17.5.2.2).
    let has_intrinsic = tree.measures_intrinsics() || max.iter().any(|&m| m > 0.0) || min.iter().any(|&m| m > 0.0);

    let used_width = match explicit_table_width {
        Some(w) => w.max(cmin + spacing_total),
        None if !has_intrinsic => fit_width,
        // Shrink-to-fit: as wide as the content wants, capped by the containing
        // block, but never below the min-content total.
        None => (percent_widened_max(&contrib_max, &percent) + spacing_total)
            .min(fit_width)
            .max(cmin + spacing_total),
    }
    .max(capmin);

    // Distribute the inner width: start every column at its min contribution,
    // grow toward the max contributions, then hand any extra to auto columns.
    let inner = (used_width - spacing_total).max(0.0);
    if percent.iter().any(|&p| p > 0.0) {
        let constrained: Vec<bool> = spec.iter().map(Option::is_some).collect();
        let widths = percent_column_widths(inner, &contrib_min, &contrib_max, &percent, &constrained);
        return (widths, used_width);
    }
    let mut widths = contrib_min.clone();
    let mut extra = inner - cmin;
    if extra > 0.0 {
        let growth: Vec<f64> = (0..n_cols).map(|c| contrib_max[c] - contrib_min[c]).collect();
        let growth_total: f64 = growth.iter().sum();
        if growth_total > 0.0 {
            let g = extra.min(growth_total);
            for c in 0..n_cols {
                widths[c] += g * growth[c] / growth_total;
            }
            extra -= g;
        }
        if extra > 0.0 {
            // Space beyond every column's max: prefer auto columns, weighted by
            // their max-content width so content-heavy columns absorb more.
            let autos: Vec<usize> = (0..n_cols).filter(|&c| spec[c].is_none()).collect();
            let targets = if autos.is_empty() { (0..n_cols).collect() } else { autos };
            let weight_total: f64 = targets.iter().map(|&c| contrib_max[c]).sum();
            if weight_total > 0.0 {
                for &c in &targets {
                    widths[c] += extra * contrib_max[c] / weight_total;
                }
            } else {
                let equal = extra / targets.len() as f64;
                for &c in &targets {
                    widths[c] += equal;
                }
            }
        }
    }

    (widths, used_width)
}

/// The max-content width of an auto table's columns, widened so its percentage columns can have
/// their share: as wide as each percentage column's max-content width over its percentage, and
/// as the other columns' max-content widths over what the percentages leave, without bound when
/// they leave nothing. This is what browsers do (Blink's `ComputeGridInlineMinMax`);
/// css-tables-3 §3.9.1 does not widen GRIDMAX, which gives a percentage column no more than its
/// min-content width whenever the content fits.
fn percent_widened_max(max: &[f64], percent: &[f64]) -> f64 {
    let total: f64 = max.iter().sum();
    let percent_sum: f64 = percent.iter().sum();
    if percent_sum <= 0.0 {
        return total;
    }
    let from_percent_columns = (0..max.len())
        .filter(|&c| percent[c] > 0.0)
        .map(|c| max[c] / percent[c])
        .fold(0.0, f64::max);
    let others: f64 = (0..max.len()).filter(|&c| percent[c] == 0.0).map(|c| max[c]).sum();
    let from_others = match others {
        o if o <= 0.0 => 0.0,
        _ if percent_sum >= 1.0 => f64::INFINITY,
        o => o / (1.0 - percent_sum),
    };
    total.max(from_percent_columns).max(from_others)
}

/// The column widths of an auto table with percentage columns, from the sizing guesses of
/// css-tables-3 §3.9.3: every column at its min-content width; then each percentage column at
/// its share of `inner`, never below its min-content width; then the other columns at their
/// max-content width as well. `inner` is interpolated between the two guesses around it. Past
/// the last one the excess goes to the columns §3.9.3.2 names, in its order: unconstrained
/// columns without a percentage, then constrained ones, then the percentage columns.
fn percent_column_widths(inner: f64, min: &[f64], max: &[f64], percent: &[f64], constrained: &[bool]) -> Vec<f64> {
    let n_cols = min.len();
    let share: Vec<f64> = (0..n_cols)
        .map(|c| {
            if percent[c] > 0.0 {
                (percent[c] * inner).max(min[c])
            } else {
                min[c]
            }
        })
        .collect();
    let full: Vec<f64> = (0..n_cols)
        .map(|c| if percent[c] > 0.0 { share[c] } else { max[c] })
        .collect();
    let sum = |v: &[f64]| v.iter().sum::<f64>();
    if inner <= sum(min) {
        return min.to_vec();
    }
    for (low, high) in [(min, share.as_slice()), (share.as_slice(), full.as_slice())] {
        let (from, to) = (sum(low), sum(high));
        if inner <= to {
            let t = if to > from { (inner - from) / (to - from) } else { 1.0 };
            return (0..n_cols).map(|c| low[c] + t * (high[c] - low[c])).collect();
        }
    }

    let mut widths = full;
    let excess = inner - sum(&widths);
    let pick = |f: &dyn Fn(usize) -> bool| -> Vec<usize> { (0..n_cols).filter(|&c| f(c)).collect() };
    let plain = |c: usize| percent[c] == 0.0;
    let rules: [(Vec<usize>, Option<&[f64]>); 5] = [
        (pick(&|c| !constrained[c] && plain(c) && max[c] > 0.0), Some(max)),
        (pick(&|c| !constrained[c] && plain(c)), None),
        (pick(&|c| constrained[c] && plain(c) && max[c] > 0.0), Some(max)),
        (pick(&|c| percent[c] > 0.0), Some(percent)),
        ((0..n_cols).collect(), None),
    ];
    if let Some((targets, weights)) = rules.into_iter().find(|(targets, _)| !targets.is_empty()) {
        let total = weights.map_or(targets.len() as f64, |w| targets.iter().map(|&c| w[c]).sum());
        for &c in &targets {
            widths[c] += excess * weights.map_or(1.0, |w| w[c]) / total;
        }
    }
    widths
}

/// The border-box width of a cell whose `width` property is `width`: padding and borders (halved
/// under collapse) are added unless `box-sizing: border-box` already counts them.
fn cell_border_box_width<T: TableTree>(
    tree: &T,
    node: T::NodeId,
    width: f64,
    collapsed_borders: &HashMap<T::NodeId, CollapsedBorders>,
) -> f64 {
    let border = effective_border(tree, node, collapsed_borders);
    let padding = read_padding(tree, node);
    let edges = padding.left + padding.right + border.left + border.right;
    // Px(1.0) = `box-sizing: border-box`. The content box floors at zero, so the border box
    // never drops below the edges.
    if tree.css_length(node, CssProp::BoxSizing) == CssLength::Px(1.0) {
        return width.max(edges);
    }
    width + edges
}

/// Raise the values in `range` so they sum to at least `required`. The deficit
/// is split proportionally to `weights` (content-heavy columns absorb more),
/// equally when the weights are all zero.
fn distribute_deficit(vals: &mut [f64], range: std::ops::Range<usize>, required: f64, weights: &[f64]) {
    let current: f64 = vals[range.clone()].iter().sum();
    if required <= current {
        return;
    }
    let deficit = required - current;
    let weight_total: f64 = weights[range.clone()].iter().sum();
    if weight_total > 0.0 {
        for c in range {
            vals[c] += deficit * weights[c] / weight_total;
        }
    } else {
        let equal = deficit / range.len() as f64;
        for c in range {
            vals[c] += equal;
        }
    }
}

/// The fixed table layout algorithm: column widths are fully determined by
/// `<col>` elements and the first row's cells - later rows and content play no
/// part, which is what makes fixed layout single-pass and overflow-prone.
#[allow(clippy::too_many_arguments)]
fn fixed_column_widths<T: TableTree>(
    tree: &T,
    n_cols: usize,
    available: f64,
    grids: &[&SectionGrid<T::NodeId>],
    col_specs: &[CssLength],
    collapsed_borders: &HashMap<T::NodeId, CollapsedBorders>,
) -> Vec<f64> {
    let mut explicit: Vec<Option<f64>> = vec![None; n_cols];

    // Percentages resolve against the space actually available to columns:
    // the table width minus the border-spacing gutters (CSS 2 §17.5.2.1
    // "minus borders or cell spacing").
    for (i, spec) in col_specs.iter().take(n_cols).enumerate() {
        if let Some(px) = spec.resolve(available) {
            explicit[i] = Some(px);
        }
    }

    // First non-empty row: cell widths claim any columns the col elements left
    // open. A colspan cell's width divides evenly over its columns.
    'outer: for grid in grids {
        for row_idx in 0..grid.n_rows {
            let mut found_any = false;
            for cell in grid.cells_in_row(row_idx) {
                found_any = true;
                let Some(w) = tree.css_length(cell.node, CssProp::Width).resolve(available) else {
                    continue;
                };
                // The column gets the cell's border-box (CSS 2 §17.5.2.1 as clarified on
                // www-style).
                let outer = cell_border_box_width(tree, cell.node, w, collapsed_borders);
                let share = outer / cell.colspan as f64;
                let end = (cell.col + cell.colspan).min(n_cols);
                for slot in &mut explicit[cell.col..end] {
                    slot.get_or_insert(share);
                }
            }
            if found_any {
                break 'outer;
            }
        }
    }

    let set_total: f64 = explicit.iter().flatten().sum();
    let auto_cols: Vec<usize> = (0..n_cols).filter(|&c| explicit[c].is_none()).collect();

    if !auto_cols.is_empty() {
        // Remaining space divides EQUALLY over the auto columns (fixed layout
        // has no content information to weight by).
        let equal = (available - set_total).max(0.0) / auto_cols.len() as f64;
        for c in auto_cols {
            explicit[c] = Some(equal);
        }
    } else if set_total > 0.0 && set_total < available {
        // Every column has a width but they under-fill the table: scale up
        // pro-rata so the columns span the full table width.
        let scale = available / set_total;
        for w in explicit.iter_mut().flatten() {
            *w *= scale;
        }
    }
    // set_total > available: keep the specified widths; the table overflows.

    explicit.iter().map(|w| w.unwrap_or(0.0)).collect()
}
