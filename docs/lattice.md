# Lattice: the table layout engine (`gosub_lattice`)

Taffy covers flexbox, grid, and block layout — but not CSS tables. `gosub_lattice` fills that gap: a standalone implementation of the CSS table layout algorithm that works *in conjunction with* a general layout engine rather than replacing it. Taffy (or any host) lays out everything, tables included, as ordinary boxes; lattice then recomputes the table grid geometry — column widths, row heights, cell positions — and writes it back, while delegating the layout *inside* each cell right back to the host engine.

## The `TableTree` adapter

Lattice knows nothing about DOM types, style storage, or which layout engine hosts it. All I/O goes through the `TableTree` trait (`lib.rs`), generic over the host's node-id type:

| Method | Direction | Purpose |
|--------|-----------|---------|
| `children`, `table_role`, `css_length`, `attr_usize`, `border_style`, `vertical_align` | read | tree structure, `display: table-*` roles, lengths, `colspan`/`rowspan`, border styles, cell alignment |
| `cell_intrinsic_widths(id) -> (min, max)` | **callback into the host** | the cell's min-content and max-content width |
| `layout_cell(id, available_width) -> height` | **callback into the host** | lay out the cell's children with the host engine and report their content height |
| `layout_cell_at_height(id, width, height)` | **callback into the host** | lay them out again once the cell's height is known, for percentage heights inside it |
| `cell_baseline(id)` | read | the cell's first-line baseline, after `layout_cell` |
| `set_layout(id, CellLayout)` | write | computed position/size for groups, rows, cells and the caption |
| `set_cell_padding`, `set_collapsed_*`, `set_cell_layers`, `set_cell_clip` | write | resolved padding, collapsed borders and how they paint, the row and column backgrounds under a cell, and clipping for `visibility: collapse` |

The callbacks are the cooperation points with Taffy: lattice does grid geometry, the host engine does everything inside the cells. All but the first four reads, `set_layout` and `layout_cell` have a default, so a small host can leave them out.

One adapter exists in the workspace: **`PipelineTableTree`** (`gosub_render_pipeline/src/layouter/table.rs`). Tables are first laid out by Taffy as ordinary blocks (wrong positions, but cell text is measured correctly), then `post_process_tables` runs lattice over every `display: table` node in two passes — pre-order so column widths flow top-down into nested tables, reverse post-order so heights flow bottom-up out of them. See [render-pipeline/layout.md](render-pipeline/layout.md#tables-the-lattice-write-back).

(`gosub_taffy` used to carry a second, interface-world adapter; that crate has been removed — see [the two worlds](two-worlds.md).)

## The algorithm (`compute_table_layout`)

One call per table; returns the table's `(width, height)` (the caller positions the table itself in the surrounding flow). `compute_table_layout_within` is the same for a table whose percentages and whose room come from different widths, as an absolutely positioned one's do.

1.  **Model building** (`model.rs`) - walk the subtree into a typed `TableModel`: caption, column groups, and header/body/footer row groups, classified by `display` role. The CSS 2.1 §17.2.1 anonymous-box fixups are applied here: a bare row directly under the table gets an anonymous body group, a bare cell under a group gets an anonymous row. Only the first header and the first footer group move to the top and bottom; later ones stay where they are, as body groups.
2.  **Grid placement** (`grid.rs`) - per section, resolve each source cell to a concrete `(row, col)` slot with effective `colspan`/`rowspan` (rowspan clamped to its section, so nothing spans out of a `<thead>`; `rowspan=0` is the rest of the section).
3.  **Collapsed borders** (`collapse.rs`, only under `border-collapse: collapse`) - cut every grid line into segments, one per row or column it runs along, and give each to the winner among the borders that meet on it: cells, rows, row groups, columns, column groups and the table. This runs before any sizing, because each cell reserves half of its collapsed borders as its own.
4.  **Column widths** (`sizing/columns.rs`)
    -   `table-layout: fixed`: widths come from the `<col>` elements, then from the first row's cells; content is never measured, and what is left is split equally over the columns without a width.
    -   `table-layout: auto`: every cell gives its column its min-content and max-content width and any width set on it, and a `colspan` cell spreads its own over the columns it covers, shortest spans first. An auto table shrinks to fit: as wide as its content wants, no wider than its room, never narrower than the min-content total. Columns start at their minimum, grow toward their maximum, and what is left goes to the columns without a width. Percentage columns take their share of the table's width.
    -   `min-width` and `max-width` lay the columns out again at the limit, and a caption's minimum width is a floor in both modes.
5.  **Row heights** (`sizing/rows.rs`) - `layout_cell(inner_width)` asks the host to lay out each cell's children at the now-final column width. A row is as tall as the tallest of its own `height` and its cells, where a cell's `height` is a *minimum*, and cells with `vertical-align: baseline` line up first. Cells with `rowspan > 1` come after that, shortest spans first: what one needs beyond its rows is spread equally over them. A `height` on the table that is taller than the rows is then shared out over them.
6.  **Placement** (`compute.rs`) - sections render header -> body -> footer regardless of source order, per CSS, and the caption goes above or below them by `caption-side`. Groups are positioned relative to the table, rows relative to their group, cells relative to their row. Rows and columns with `visibility: collapse` take no space. Everything is written back through `set_layout` as *relative* positions - the adapter converts to absolute coordinates (the pipeline's does so in `apply_positions`).

## Trying it standalone

The crate is self-contained enough to play with in isolation:

-   `mock.rs` provides a `MockTable` builder implementing `TableTree` with no DOM at all — it powers the unit tests.
-   `cargo run --bin table_console -p gosub_lattice` renders demo tables (spans, explicit widths, headers/footers) as ASCII grids in the terminal — handy for eyeballing algorithm changes without a browser build.

`LATTICE_DEBUG=1` in the environment prints each table's width and column widths to stderr.

## Current limitations

-   Only the first caption of a table is laid out.
-   A percentage `height` on a cell counts as `auto`.
-   In auto layout, a width set on a `colspan` cell is used only when none of the columns it covers has a width of its own.
-   A `rowspan` cell takes no part in baseline alignment.
-   A run of several children that are not table parts shares one anonymous cell, but only the first of them is measured and placed (`model.rs`). The render pipeline builds the anonymous boxes itself before lattice runs, so this is a limit for other hosts.
