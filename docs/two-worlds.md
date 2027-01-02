# The two worlds: the DOM and the pipeline's view of it

There is **one document**: the DOM the HTML parser builds and scripts change. The render pipeline does not use its types. It reads the DOM through an adapter, which answers in the pipeline's own types and adds the boxes CSS generates. So there are two sets of document types, in different crates, but not two documents to keep in sync. This page explains what each side is, where the seam between them sits, and which code runs when.

> **Layout is no longer part of the split.** This page used to describe *three* duplicated concerns — document, style, *and* layout — because `gosub_taffy` implemented the interface-world layout traits and shipped its own `TaffyLayouter` alongside the pipeline's. Both are gone: the crate was removed, and with it the now-unimplemented `gosub_interface::layout` / `HasLayouter` traits. There is exactly one layouter, and it lives in the pipeline.

## World 1: the interface world (parsing and styles)

`gosub_interface` defines trait families for the engine's components, tied together by `ModuleConfiguration`: a config type `C` names concrete implementations as associated types, checked at compile time (no runtime registry). The configuration names exactly three components:

| Associated type | Trait | Implementation | Crate |
|-----------------|-------|----------------|-------|
| `Document` | `Document` | arena DOM | `gosub_html5` |
| `HtmlParser` | `Html5Parser` | spec-conformant tokenizer + tree builder | `gosub_html5` |
| `CssSystem` | `CssSystem` | tokenizer, parser, selector matcher, cascade | `gosub_css3` |

This is the world where **parsing happens**. When a tab loads a page, the engine parses HTML into `C::Document` and stylesheets into `C::CssSystem` stylesheets. Generic engine code only ever sees the traits.

`gosub_interface` hosts other contracts too — `FontSystem`, and the `RenderBackend` / `CompositorSink` backend contracts under `render/`. Those are *not* part of this split: they are shared by both sides and live in `gosub_interface` only so a config can name a backend without inverting the dependency direction. See [interface.md](interface.md).

## World 2: the pipeline world (rendering)

`gosub_render_pipeline` (everything documented under [render-pipeline/](render-pipeline/README.md)) has its **own document types** under `src/common/document/`: `Node`, `NodeType` and `ElementData` in `node.rs`. They are a view, not a second tree. `PipelineDocument::get_node_by_id` builds a `Node` from the DOM each time it is asked for one, and the `RenderTree` stores node ids, not nodes. Changing a `Node` does not change the document.

It has no style model of its own. Style is `gosub_interface::style::ComputedStyle`, a typed struct with one field per property the pipeline reads, built once per element by the CSS crate. HTML presentational attributes are not its business either: `bgcolor`, `width`, `cellspacing` and `cellpadding` are mapped to CSS declaration text by the HTML crate (`Document::presentational_hints`, implemented in `gosub_html5`) and cascaded by the CSS crate like any other author-level declaration.

The library depends on neither `gosub_html5` nor `gosub_css3`, only on the `gosub_interface` traits. Its tests do use both: they parse HTML with `html_compile` and go through the same adapter as the engine.

The pipeline also owns the **only** layouter in the workspace: `layouter/taffy.rs`'s `TaffyLayouter`, behind the pipeline-local `CanLayout` trait (documented in [render-pipeline/layout.md](render-pipeline/layout.md)), plus its `gosub_lattice` table bridge in `layouter/table.rs`. There is no counterpart in world 1 anymore, so a search for `TaffyLayouter` now has exactly one answer.

## The seam: `PipelineDocument` + `GosubDocumentAdapter`

The two worlds meet in one file: [`common/document/pipeline_doc.rs`](../crates/gosub_render_pipeline/src/common/document/pipeline_doc.rs).

**`PipelineDocument`** is the narrow trait the whole pipeline consumes. `GosubDocumentAdapter` is its only implementation. It covers tree navigation (`root`/`children`/`parent`), node classification (`node_kind`/`tag_name`), and style: `computed_style(id) -> Arc<ComputedStyle>`, one struct in which every field already holds a value: the element's own, the one it inherited, or the property's initial. A `declared` set on the side answers the separate question of whether the element's own cascade said anything about a property, which a handful of readers need.

**`GosubDocumentAdapter<C: HasDocument>`** implements that trait over an `Arc<C::Document>` from world 1. It is where the two sides are joined:

-   **Lazy computed styles**: on first `computed_style` for a node, the adapter runs world 1's CSS selector matching (`C::CssSystem`), caches the resulting property map, and converts it into a `ComputedStyle` against the parent's. Nothing is computed for nodes the pipeline never asks about. The map is kept alongside the struct: the cascade's own questions (custom-property scope, which origin won a declaration) and `getComputedStyle` still read it.
-   **Value translation**: `CssPropertyMap::computed_style` in gosub_css3 is the one place a CSS value becomes a typed field — colours, display keywords, lengths, grid track lists.
-   **Inline styles**: the `style=""` attribute is an ordinary stylesheet at inline specificity, cascaded by the CSS crate like any other.
-   **Generated boxes**: `::before`, `::after` and `::marker` have no DOM node, and neither do the anonymous boxes CSS puts around stray table parts. The adapter gives them *synthetic* `NodeId`s (bit-encoded: flag bits + the id of the owner or first member) and builds them lazily. The rest of the pipeline treats them as ordinary nodes.
-   **Invalidation**: `clear_style_cache` drops every cached style, `invalidate_style_for_nodes` only those of the named nodes. Their descendants' styles go too when an inherited custom property changed, but not when only another inherited value did, such as `color`: the descendants then keep the old value. A caller that changes one of those has to name the descendants as well, or clear the cache.

The engine keeps the adapter, and with it the style cache, across frames. In process it sits on `DocumentState` (`crates/gosub_engine/src/engine/context/document.rs`), in a renderer process on `RetainedPage` (`fork_server/renderer.rs`). Two things can make it out of date:

-   **A script changes what the page shows.** While a render holds the document, the script writes to a copy, which then takes the document's place. `DocumentState` drops the adapter, and the next pass makes a new one from the new document (`lend`).
-   **The document is the same but its styles are not**, because of `:hover`, say, or a new viewport size. The adapter stays and the styles have to be invalidated. `DocumentState` does that from the accumulated damage, before each rebuild (`invalidate_damaged_styles`). A change that is not in the damage paints with the old styles.

A rebuild hands the adapter to the pipeline's render-tree builder:

``` rust
let adapter = self.prepare_adapter()?;            // the kept one, or a new one
let mut render_tree = RenderTree::new(adapter);   // world 2 from here on
```

Everything upstream of that line is world 1; everything downstream is world 2.

## The full picture

``` text
        WORLD 1 (gosub_interface traits)          │            WORLD 2 (pipeline types)
                                                  │
  HTML  ──► gosub_html5 ──► C::Document ──┐       │
                                          ├──► GosubDocumentAdapter ──► RenderTree ──► layout
  CSS   ──► gosub_css3  ──► stylesheets ──┘       │   (PipelineDocument)              ──► … ──► pixels
                                                  │
                                                  │   layouter/taffy.rs (the only layouter)
```

## What each side calls it

| Concept | World 1 | World 2 |
|---------|---------|---------|
| Document | `C::Document`, the arena DOM: the only stored document tree | `Node`/`NodeType` under `common/document/`, built from the DOM on request |
| Style | `CssSystem` property maps; general | `ComputedStyle`, built from the map; one typed field per property |
| Node identity | `gosub_shared::node::NodeId` | same `NodeId`, plus synthetic ids for generated boxes |
| Layout | *(none)* | `layouter/taffy.rs`, `CanLayout`, `PipelineTableTree` |

Layout is listed only to head off an old assumption: `gosub_interface` has **no** layout contract. `layout.rs` (`Layouter<C>`, `LayoutTree<C>`, `LayoutNode`, `LayoutCache`, `Layout`, `TextLayout`/`HasTextLayout`) and the `HasLayouter` view were removed once `gosub_taffy` — their only implementor — went away. Adding or swapping a layouter today means implementing the pipeline's `CanLayout`.

## Why it is this way

The pipeline needs a tree the DOM does not have: shadow trees flattened, generated boxes added, `display` known. The adapter is the one place that makes it, so the layouter and the painter do not each work it out, and the DOM holds no boxes that are not in the document.

The cost is small but real:

-   `get_node_by_id` copies the text or the attributes of the node on every call. Code that needs one answer should ask for that (`node_kind`, `tag_name`, `attribute`, `computed_style`).
-   A new CSS property needs a field on `ComputedStyle` and the arm that fills it, in `gosub_css3`.

There is no second property table, no second inheritance walk and no second parser of the `style` attribute.
