# Gosub crates

The engine is a Cargo workspace split into focused crates. Each crate owns one concern; the `gosub_engine` crate is the unified entry point that ties them together for downstream users.

## Entry point

### gosub_engine

The primary public API. Exposes `GosubEngine`, the `Zone`/`Tab` model, the async networking stack, cookie and storage isolation, and the `EngineEvent` / `TabCommand` event bus. This is what you depend on if you are building a user agent or embedding the browser engine.

See [`examples/hello-world.rs`](../examples/hello-world.rs) for a minimal integration example, [`configuration.md`](configuration.md) for how to choose a render backend, and [`zones-and-tabs.md`](zones-and-tabs.md) for the zone/tab runtime model.

------------------------------------------------------------------------

## Parsing

### gosub_html5

HTML5 tokenizer and parser. Produces a `Document` / DOM tree. Conforms to the HTML5 spec, including error recovery. Also holds the `Document`, `Node`, and related DOM types. See [`html5.md`](html5.md) for the tokenizer/tree-builder structure and the html5lib test harness.

### gosub_css3

CSS3 tokenizer and parser. Parses stylesheets into a `CssStylesheet` (rules, selectors, declarations). Includes a property-value syntax checker for validating CSS property values against their formal grammar. See [`css.md`](css.md) for the full parse → match → cascade → computed-value flow.

------------------------------------------------------------------------

## Layout and rendering

### gosub_lattice

CSS table layout engine — handles the table layout algorithm that Taffy does not cover. See [`lattice.md`](lattice.md) for the algorithm and the `TableTree` adapter contract.

### gosub_render_pipeline

The render pipeline. Converts the DOM + CSSOM into a render tree with resolved styles and positions, runs the paint stages, tiles the output, and composites it. Render backends plug in here; this is the crate they implement against.

It also owns the workspace's only layouter — flexbox / grid / block boxes via the [Taffy](https://github.com/DioxusLabs/taffy) library, plus its own inline-run layout and the `gosub_lattice` table write-back. It works over its own document/style types rather than the `gosub_interface` ones; see [`two-worlds.md`](two-worlds.md) for that split and the adapter that joins it to the parse side.

### gosub_fontmanager

Font loading and management. Provides the font system abstraction used for text shaping / measurement by layout and shared with the render backends for drawing. See [fonts.md](fonts.md) for the full picture (font systems vs text rasterizers).

### gosub_svg

SVG document support backed by `usvg` and optionally `resvg`.

------------------------------------------------------------------------

## Render backends

Each backend implements the `RenderBackend` trait against `gosub_render_pipeline`. You select one at compile time via the engine config — see [`configuration.md`](configuration.md).

### gosub_renderer_cairo

Cairo render backend (CPU), with Pango text rendering. Used by the `winit-cairo`, `gtk4-cairo`, and `egui-cairo` examples.

### gosub_renderer_skia

Skia render backend (CPU or GPU). Used by the `*-skia` and `*-skia-gpu` examples.

### gosub_renderer_vello

Vello / wgpu render backend (GPU). Generic over a `WgpuContextProvider`. Used by the `winit-vello` and `egui-vello` examples.

### gosub_winit

winit + wgpu window presentation glue for the Vello backend: creates the surface, hands the
`WgpuContextProvider` to `gosub_renderer_vello`, and presents each frame. Used by the
`winit-vello` example.

### gosub_renderer_dynamic

Runtime-selectable backend that bundles Cairo, Skia, and Vello behind a single `RenderBackend`, chosen at runtime via feature flags rather than at the type level.

------------------------------------------------------------------------

## Networking

### gosub-sonar (external)

The async networking stack: streaming HTTP fetcher with priority queues, inflight coalescing, and redirect handling. It lives in its own project, [**gosub-sonar**](https://github.com/gosub-io/gosub-sonar), and is consumed from crates.io by `gosub_engine` (and by the other crates for one-shot fetches). Engine-specific networking concerns that sonar does not know about — UA decision requests, rich resource classification, request-reference tracking — live in `gosub_engine::net`.

### gosub_dns

Name resolution for the engine: the `Resolver` trait, `lookup` (the one entry point, which answers IP literals and `localhost` itself) `System`, the operating system's resolver, and `DnsConfig` with `build`, which turn the `dns.*` settings into the resolver (one that refuses every name when the settings are wrong). `gosub_engine` holds one resolver per process and asks it only through `net::ssrf::ReachPolicy`, which refuses a name with any answer beyond the document's address space; it is also the only resolver sonar gets. clippy bans name lookups outside this crate (`clippy.toml`).

------------------------------------------------------------------------

## Process isolation

See [`process-isolation.md`](process-isolation.md) for the process model these crates serve. Both are optional dependencies of `gosub_engine`.

### gosub_sandbox

OS-level privilege capping for the engine's child processes: syscall filters, namespaces, Landlock and child-process spawning, with backends for Linux, macOS and Windows. Elsewhere (Android included) its lockdowns exit any child rather than run it unconfined, and the engine keeps everything in-process.

### gosub_ipc

The transport between the broker and its children: byte channels, length-framed messages, file descriptor passing, and shared memory for rendered tiles and response bodies.

------------------------------------------------------------------------

## JavaScript

See [`javascript.md`](javascript.md) for how these crates stack together. With the cargo feature `js` (off by default) the engine runs a page's scripts in V8; a page's script thread (`gosub_script_thread`) runs its timers and fires its events (a page in a renderer process has no timers or input events).

### gosub_js_v8

Rust bindings to the V8 JavaScript engine.

### gosub_js_host

The page script host: a `ScriptHost` generic over a `gosub_js` runtime, with the page's globals. Names no script engine; the engine picks `gosub_js_v8`.

### gosub_script_thread

The thread a page lives on: its document is parsed there and kept there, and its script host, if it has one, is made there for the first script, with a watch that holds each script to its time limit. Links no JavaScript, so an engine without `js` still has a thread per document.

### gosub_js_dom

The DOM bindings page scripts see: `document`, nodes, elements, events, selectors and styles, over the engine's document, which its owner lends the realm per call.

### gosub_js_api

Implementations of browser Web APIs (console, timers, fetch/XHR, URL, location, history, storage, text encoding, Blob, crypto, navigator, performance, ...) that are callable from JavaScript inside the engine.

------------------------------------------------------------------------

## Infrastructure

### gosub_shared

Shared types, error types, byte streams, and geometry primitives used throughout the workspace. Nearly every other crate depends on this.

### gosub_interface

Trait definitions for the major engine components (render backend, layout, CSS system, font system, document, etc.). Crates implement these traits; `gosub_engine` wires them together. See [`interface.md`](interface.md) for the trait families and type-erasure seams, and [`configuration.md`](configuration.md) for how `ModuleConfiguration` / `RenderConfiguration` use them.

### gosub_config

Configuration store. Supports multiple backends (SQLite, JSON) and provides a key/value API for engine and UA settings.

### gosub_web_platform

Web platform event loop implementation: timers and event listeners around a JS or Lua runtime. Nothing in the engine uses it.

------------------------------------------------------------------------

## Dependency overview

Arrows point from a crate to the crates that depend on it (i.e. build/data flows upward). `gosub_shared` underlies nearly everything and most of its edges are omitted for clarity.

``` mermaid
flowchart TD
    shared("gosub_shared")
    interface("gosub_interface")
    config("gosub_config")
    net("gosub-sonar (external)")
    dns("gosub_dns")
    css3("gosub_css3")
    html5("gosub_html5")
    svg("gosub_svg")
    lattice("gosub_lattice")
    fontmgr("gosub_fontmanager")
    pipeline("gosub_render_pipeline")
    cairo("gosub_renderer_cairo")
    skia("gosub_renderer_skia")
    vello("gosub_renderer_vello")
    dynamic("gosub_renderer_dynamic")
    engine("gosub_engine ★")
    v8("gosub_js_v8")
    jshost("gosub_js_host")
    scriptthread("gosub_script_thread")
    jsdom("gosub_js_dom")
    jsapi("gosub_js_api")
    webplatform("gosub_web_platform")
    ipc("gosub_ipc")
    sandbox("gosub_sandbox")

    shared --> interface
    net --> interface
    shared --> net
    shared --> config
    interface --> css3
    css3 --> html5
    net --> html5
    html5 --> svg
    shared --> lattice
    interface --> fontmgr

    interface --> pipeline
    fontmgr --> pipeline
    lattice --> pipeline
    html5 --> pipeline
    css3 --> pipeline
    net --> pipeline

    pipeline --> cairo
    pipeline --> skia
    pipeline --> vello
    pipeline --> dynamic
    cairo --> dynamic
    skia --> dynamic
    vello --> dynamic

    html5 --> engine
    css3 --> engine
    net --> engine
    dns --> engine
    interface --> engine
    fontmgr --> engine
    pipeline --> engine
    ipc --> sandbox
    ipc --> engine
    sandbox --> engine

    shared --> jsapi
    interface --> scriptthread
    scriptthread --> jshost
    scriptthread --> engine
    interface --> jshost
    jsapi --> jshost
    jsapi --> jsdom
    html5 --> jsdom
    jsdom --> jshost
    jshost --> engine
    v8 --> engine
    interface --> webplatform
```

★ = primary entry point for downstream users
