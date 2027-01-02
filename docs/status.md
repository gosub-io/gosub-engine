# What the engine can do today

One section per component: what works, and what does not work yet. The README's Status list is
the short version.

Checked on 2027-01-02 against `main` at 50464e82. The CSS benchmark and memory figures date from
2026-09-22; the WPT figures are those of [wpt.md](wpt.md). Where a number can be regenerated, the
command is next to it. Anything without a command is a reading of the code and will drift.

5,755 tests pass, none fail, 10 ignored (`cargo test --workspace`).

The CSS parser validates 666 properties against generated grammars. 125 typed fields reach
layout and paint. Accepting a declaration and acting on it are different things, so the sections
below say which of the two they mean.


## HTML5 parser - `gosub_html5`

**Works.** 3,313 of 3,317 html5lib tree-construction tests pass - **99.88%**
(`cargo run --bin html5-parser-test`). That is the full spec tokenizer state machine, the
insertion-mode tree builder, foreign content (SVG and MathML), the adoption agency algorithm,
fragment parsing via `parse_fragment`, character references, and the error positions html5lib
checks. Shadow DOM: attachment, the sealed root, flat-tree traversal, and 21 dedicated tests.
The arena DOM behind it is what the rest of the engine reads. An XHTML response is rendered, and
any other XML one is shown as text.

**Not yet.** The parser is one-shot: it takes a complete byte stream and returns a document.
There is no incremental or push-driven mode, so a caller cannot feed it chunks as they arrive
off the network. `document.write` is not implemented. UTF-16 private-use surrogates are not
handled. The html5lib suite parses whole documents, so it covers none of this.


## CSS - `gosub_css3`

**Works.** The parser covers the css-syntax grammar and validates declarations against property
definitions generated from webref merged with MDN - 666 properties, plus selectors and at-rules
(`crates/gosub_css3/resources/definitions/`). Selector matching is right-to-left and backtracks
through descendant and sibling combinators. The cascade handles origins, specificity, `!important`,
and the shadow-tree tiebreak. Custom properties and `var()` resolve, including fallbacks and
nesting, and a declaration an unresolvable `var()` makes invalid computes as `unset`. `@property`
registers a custom property's initial value and whether it inherits (its `syntax` is not checked).
Shorthands expand and reset the longhands they do not mention. The math functions are essentially
complete: `calc()`, `min`/`max`/`clamp`, `round`/`mod`/`rem`, the trig family, `abs`/`sign`,
`pow`/`sqrt`/`hypot`, `exp`/`log`, evaluated with correct type rules and range clamping at
computed-value time. `@media` conditions evaluate, `calc()` included. Style rules nest. Counters
work (`counter-reset`, `counter-increment`, `counter-set`, `counter()`, `counters()`). `var()`,
`attr()` and `light-dark()` substitute wherever they stand, inside another function's arguments
included. HTML presentational hints (`bgcolor`, `width`, `cellspacing`, `cellpadding`) cascade as
author-level, specificity-zero declarations ahead of the author sheets.

The bottom half of the crate was rebuilt in September 2026. A declaration is validated and its
shorthand expanded once per rule, not once per matched element (`matcher/expansion.rs`). The
cascade is keyed by generated property ids (`matcher/property_ids.rs`, regenerated with
`cargo run -p generate_definitions -- --property-ids`). Its product is one typed `ComputedStyle`
(`crates/gosub_interface/src/style.rs`), built once per element by `matcher/computed_style.rs`
with its field groups shared with the parent where nothing was declared, and read directly by
layout, paint and `getComputedStyle`. Inherited values travel by a chain, not by copying into
every child. Candidate rules come from a selector index split by pseudo-element and attribute
name, and an ancestor bloom filter drops the selectors whose ancestors an element does not have
before the matcher walks. On the benchmark fixtures (`cargo bench -p gosub_render_pipeline
--bench style`, measured on a dedicated Apple M1) the cascade on a 1,225-element page under an
18,537-rule real-world sheet went from 183 ms to 21 ms, and the five-stage pipeline on the
wikipedia fixture from 246 ms to 84 ms. The dev tools `style_dump` and `render_dump`
(`cargo run -p gosub_render_pipeline --example ...`) write every element's property map and
the layout and paint output for 30 fixture pages; every step of the rebuild was gated on those
being byte-identical, or on each difference being attributed to a spec clause.

Memory was the second half of the work, measured with `memory_dump`
(`cargo run --release -p gosub_render_pipeline --example memory_dump`), which reports where a
page's memory goes with shared allocations counted once and states what fraction of the page's
real cost the rows account for. On the wikipedia fixture under the 18,537-rule sheet, peak
resident memory fell from 152.6 MB to 48.7 MB. Six changes account for it, and none of them
altered a byte of either dump. The CSS property definitions used to occupy 60 MB before a page
was parsed, because resolution inlined each named type into every property referencing it and
into every other type: the resolved types are now shared behind an `Arc` and the named-type map
is freed once resolution is done, taking that to 3.7 MB and making the cascade faster, since the
grammar now fits in cache. Parsing a sheet used to build the whole AST before converting any of
it; each top-level rule is now converted as it is parsed and its nodes dropped, which took
parsing the document and its stylesheets from 72.9 MB to about 16 MB, and the 2.2 MB sheet alone
from 111 ms to under 70 ms. A declared value is shared
with every element its rule matches rather than deep-copied into each one, and identical values
are pooled across the rules of a sheet (`value_pool.rs`). `CssColor` packs its components rather
than holding four `Option<f64>`, which shrank `CssValue` - the largest variant of which is a
colour - from 72 bytes to 48, and with it every declaration and property in the engine. A
selector list is one allocation rather than four. And the lists a parsed sheet holds are sized
as they are built rather than doubled into: a `Vec` that grows by doubling left 18,241 rules in
32,768 slots and 37,706 declarations in 85,136, 6.1 MB of slots nothing ever filled.

For scale, Firefox 156 loading the same DOM and the same sheet - headless, fresh profile,
content-process `Private_Dirty` over three runs each of a blank page, the DOM alone and the DOM
with the sheet - spends 8.0 MB on the DOM and 25.3 MB on the stylesheet, 33.3 MB for the page.
This engine spends 41.8 MB above its own baseline for the same page, and that buys no layout, no
painting and no script engine, all of which sit inside Firefox's figure. The two rows that are
directly comparable both favour this engine: its DOM is about a seventh of Firefox's (1.15 MB
against 8.0) and its parsed stylesheet about half (11.4 MB against 25.3). What it spends and a
browser does not is the state kept per element: every declaration that reached a property is
retained, losers included, so that `revert` can ask what the cascade would have said without an
origin, where a browser applies the declarations into the computed style and drops them. That,
with the 665-entry property slot table every element carries, is about 16 MB.

The same measurement against Chromium 152 does not resolve: its renderer baseline is around
215 MB for a blank headless page with a ten-megabyte spread between runs, so the page's cost
sits inside the noise - one run of the page measured below a run of the blank. A Chromium figure
would need its memory-infra tracing, which reports per-component allocator dumps rather than
process totals.

**Not yet.** `:dir()`, `:host-context()` and the legacy `:-webkit-any()`/`:-moz-any()` parse but
are stored as their text and fall to the matcher's catch-all
(`crates/gosub_css3/src/matcher/styling.rs`); `:not()`, the `:nth-*()` family, `:is()`,
`:where()`, `:has()`, `:lang()` and `:host()` are matched, and the lists of `:is()` and
`:where()` are forgiving. Outside them, an unknown pseudo-class without an argument keeps its
rule, which never matches, where the spec drops the rule.
`:active` is hardcoded false.
`:visited` is hardcoded false to avoid leaking browsing history. `@keyframes`, `@container`,
`@scope`, `@page` and `@starting-style` parse and are dropped. Some computed-value questions are
still answered when the typed struct is built rather than in the crate's computed stage -
`ch`/`ex`/`lh`/`ic`, `currentColor` outside the `*-color` properties and the physical-to-logical
inset mapping - so `getComputedStyle` reports the unresolved form for those. A hovered
element whose inherited `color` changes leaves its descendants' cached styles stale: subtree
invalidation compares only custom properties. The CSS WPT component stands at 5,010 of 10,369
subtests (`WPT_ROOT=... make wpt-css`). 2,909 of those passes compare `""` with `""` and say
nothing of the engine (see [wpt.md](wpt.md)), so 2,101 are real. The property-parsing suites stand at 10,407 of 22,880
(`make wpt-css-parsing`). Most of what the second fails are `-computed` suites: the runner
lends no layout, so `getComputedStyle` gives `""` there.


## Layout and paint - `gosub_render_pipeline`

**Works.** 125 typed fields reach layout and paint. The list is the `pub` fields of the group
structs behind `ComputedStyle` in `crates/gosub_interface/src/style.rs` - grep that for the
current set. It
covers the box model, flex, grid (including `grid-template-areas`), `order` for both, floats
with document-order band resolution, absolute and fixed positioning, `position: sticky`, overflow
clipping, borders and radii, backgrounds (`background-origin` and `background-clip` included) and
linear gradients, `box-shadow`, outlines, opacity and `mix-blend-mode`, `visibility` (paint and
hit testing; `collapse` drops table tracks), `display: contents` and `flow-root`, list markers
(`list-style-image` included), and the text properties, among them `text-indent`, `text-shadow`,
the colour, thickness and offset of text decorations, `overflow-wrap`, `word-break` and
`text-overflow`. `transform`, `translate`, `rotate`, `scale` and `transform-origin` paint and are
hit tested; 3D functions are composed in 3D and then flattened to the plane. `clip-path: inset()`
clips.
Pages lay out at their `<meta name="viewport">` width on mobile, and a visual viewport gives
pinch zoom over the composited GPU tiles. Block layout, flex and grid come from Taffy; inline content is emulated with
anonymous flex containers; CSS tables go to `gosub_lattice` through the `TableTree` adapter.
After layout: paint, layer promotion, tiling, rasterization, and compositing.

**Not yet.** No 3D rendering: `perspective` changes nothing, and elements share no 3D space. No
transitions or animations; nothing in the pipeline reads either property. No `filter`,
`backdrop-filter`, masks or multi-column layout. Radial, conic and repeating gradients and
`image-set()` are not painted. Only the page scrolls: a box with `overflow: auto` or `scroll`
clips what it holds, to a square box whatever its `border-radius`, and what is past the edge
cannot be reached. `clip-path` draws no shape but `inset()`, and drops its `round`.
No writing modes, so vertical text and RTL block flow are absent. The logical box properties
(`margin-inline-*`, `padding-block-*`, `border-inline-*`, `border-start-start-radius`, the
`inset-*` pair) are mapped onto the physical sides as horizontal-tb, ltr would place them, with
the logical and physical spellings of one side cascading as one property - see `side_value` in
`crates/gosub_css3/src/matcher/computed_style.rs`. `direction: rtl` does not flip them.


## Render backends

**Works.** Null (headless), Cairo (CPU, Pango text), Skia (CPU and GPU via OpenGL), Vello
(GPU via wgpu), and a dynamic backend that picks at runtime. Each has its own example across
three window toolkits - winit, GTK4 and egui - and `bin/gosub-screenshot` renders full pages
without a window or a GPU.


## Fonts - `gosub_fontmanager`

**Works.** Two backend families that stay consistent through one shared font collection: font
systems that measure text for layout (Pango, Parley, Skia) and text rasterizers that draw
glyphs. Web fonts load through the resource pipeline, so `@font-face` works
(`engine/resource_pipeline/webfonts.rs`).


## Images, SVG and media

**Works.** Raster images (PNG, JPEG, GIF, WebP, BMP and ICO) decode through the `image` crate, with
a lenient PNG retry for files whose checksums other browsers also ignore. SVG parses to a
`usvg::Tree`, either from a standalone document or from an `<svg>` subtree of an HTML document,
whose elements take the page's CSS, and the backends rasterize it. An `<img>` with `srcset`
(density and width descriptors, `sizes`) or in a `<picture>` (`<source>` with `media` and `type`)
shows the candidate HTML's source selection picks for the viewport and device pixel ratio, at that
candidate's density. `object-fit` and `object-position` place a raster `<img>` in its content box;
an SVG `<img>` still fills its box.

**Not yet.** Still frames only: an animated GIF renders its first frame. No AVIF. Lazy images
(`loading="lazy"`, `sizes="auto"`) load like any other. `<canvas>` and `<iframe>` get a box and
nothing in it. There is no audio or video - `TabCommand::PlayMedia` and `PauseMedia` are declared
in the API and not handled by the tab worker.


## Networking - `gosub-sonar` 0.22 (external crate) and `gosub_dns`

The networking stack lives in its own project and is consumed from crates.io, where it carries
its own documentation.

**Works.** Four priority lanes with global and per-origin connection limits, coalescing of
identical in-flight requests with fan-out and per-subscriber cancellation, buffered or streamed
bodies with automatic decompression and timeouts. The web platform policies are applied on every
redirect hop: CORS with preflights and response tainting, referrer policy, mixed content,
`Sec-Fetch-*`, HSTS, and credential stripping across origins. HTTP caching per RFC 9111 with
`ETag`/`Last-Modified` revalidation and `Vary`. Auth challenges, pluggable DNS for SSRF policies,
proxies (HTTP and SOCKS), TLS error overrides. It also compiles for wasm on top of the browser's
`fetch()`. Inside the engine, `http`, `https`, `data` and `file` URLs all resolve, and so do
`gemini` (certificates trusted on first use and pinned per zone, client certificates the embedder
adds), `gopher` and `finger`; each of the last three has a `net.<scheme>.enabled` setting. There is
a decision hub for asking the embedder about TLS failures and downloads. A download is offered at
the response headers, spooled while the user decides, and can be cancelled while it runs. The
engine adds an SSRF policy over three address spaces, so a page cannot reach a more private one,
and opaque-response blocking (ORB). Names resolve through `gosub_dns`: the system's resolver, name
servers of your own, DNS over HTTPS or DNS over TLS (`dns.mode`), with a table of overrides, a
cache, and a question to the user before a failing DoH or DoT server is passed over for the
system's resolver. A tab can turn its HTTP cache off. A document's referrer policy comes from its
`Referrer-Policy` header and its `<meta name="referrer">`, and every request it makes -
subresources, links and forms - sends the `Referer` that policy allows. A link's `referrerpolicy`
and `rel="noreferrer"`, a form's `rel="noreferrer"`, and the `referrerpolicy` of an `<img>`,
`<script>` or `<link>` the document scan finds override it.

**Not yet.** No HTTP/3 or QUIC. No Content Security Policy. No WebSockets -
`ResourceKind::WebSocket` exists as a classification and nothing implements it. An element's
`referrerpolicy` is not honoured for a subresource the document scan misses, for any subresource of
a page a renderer process parses, or on `<area>`; a fetch a stylesheet makes uses the document, not
the sheet, as referrer.


## Process isolation

**Works, on Linux.** Untrusted parsing and rendering run in sandboxed child processes of the
embedder's process (the broker): a network process, a cookie vault, a localStorage process, a
throwaway process per decoded image, and a fork server that forks one resident renderer per (zone,
site). They are on by default on Linux for an embedder that calls
`child_process::dispatch_with::<C>()` (plain `dispatch()` cannot run the fork server);
`security.process_isolation` and the five `security.*` settings under it turn them off or on one by
one. The renderers also need a tile rasterizer from the embedder's configuration
(`forked_tile_rasterizer`); without one, pages render in the broker. A renderer that crashes leaves
its tab blank and raises `EngineEvent::RendererCrashed`; page content never falls back to rendering
in the broker. The whole design, and how to observe and test it, is in
[process-isolation.md](process-isolation.md); [security-assessment.md](security-assessment.md)
reads it as an attacker would.

**Not yet.** Renderer processes are Linux only. The network and decoder processes have macOS and
Windows sandbox backends but stay off there until those have run in CI; set them explicitly to
try them. Android has no sandbox backend, so everything runs in-process there. Font systems that
read font files while shaping (Pango, Skia) get a fresh renderer per render rather than a
resident one, and only when the embedder opts in. Same-site tabs share a renderer and wait on
each other's renders. Tiles cross the process boundary as CPU pixels.


## JavaScript

**Works in-process, behind the cargo feature `js` (off by default).** With `js`, page
scripts and `TabCommand::ExecuteScript` run in V8 158, jitless. In-process a document has a
thread of its own, where the document half of the tab lives too, and runs its parse's
scripts (classic, `defer`, `async`, modules), then timers and animation frames, listeners
for the user's clicks, keys, focus and form input, and the scripts it inserts; it has
`fetch` and `XMLHttpRequest` (same-origin only), web storage, `location` and `history`,
custom elements and shadow roots, and what its scripts change in the document is rendered
(see [javascript.md](javascript.md)). The crates: `gosub_js` (the engine-neutral traits),
`gosub_js_macros` (binding macros), `gosub_js_v8` (V8), `gosub_js_host` (the page's host),
`gosub_script_thread` (the page's thread, with or without JavaScript), `gosub_js_dom` (the DOM bindings and events), `gosub_js_api` (console, timers,
fetch, URL, location, history, storage, text encoding, base64, Blob, crypto, DOMException,
navigator, performance), and `gosub_web_platform` (event loop, timers, listeners; not used).

**Not yet.** A page in a renderer process (process isolation, the default on Linux) runs
only its parse's scripts, the listeners for the events the parse fires and `ExecuteScript`:
no timers, input events, requests or storage there,
and scripts get no layout data (the page itself is laid out). Nowhere: requests to another origin (no CORS mode), `document.write`,
`document.cookie`, `alert`/`confirm`/`prompt`, `matchMedia` and the observers, element
geometry (`getBoundingClientRect` and the like), workers, WebSockets, and V8's sandbox.

The WPT harness (`gosub-wpt`) runs on V8 with `gosub_js_dom`, the bindings the browser runs.


## Embedder API - `gosub_engine`

**Works.** `GosubEngine` is generic over a configuration type naming every swappable component,
with `DefaultRenderConfig<Backend, FontSystem, Compositor>` as the ready-made choice. Underneath
it: zones as isolated profiles with their own cookies and storage, tabs as independent async worker
tasks, and an event bus. 32 `EngineEvent` variants flow out and 35 `TabCommand` variants flow in;
`unstable-api` adds 11 and 8 more, and test builds add five `TabCommand` variants (`CrashForTest`
and the document-thread probes). Navigation, history (which can be saved and restored in a new
tab), hit testing, mouse and keyboard input, text editing, downloads, clipboard, cursor and focus
changes, and the picker protocol for `<input type=color|date|time>` all work end to end - the
embedder opens the platform's own picker and answers with `PickerChanged`/`PickerClosed`. Each
document carries its own security state, reported with `SecurityChanged`; page scale and the visual
viewport are reported with `PageScaleChanged` and `VisualViewportChanged`; a navigation reports its
HTML parse errors and the CSS it dropped (`NavigationEvent::Diagnostics`). `Zone::detach_tab` frees
a tab's slot without waiting for its worker.

**Not yet.** The eight `TabCommand` variants behind `unstable-api` are declared and never
handled; they reach the worker's catch-all and log `received unhandled command`. They are
`SetCookie`, `ClearCookies`, `SetStorageItem`, `RemoveStorageItem`, `ClearStorage`,
`PlayMedia`, `PauseMedia` and `DumpDomTree`. Cookies and storage are
reachable through the zone services instead, so only the per-tab shortcut is missing. Media
has nothing behind it.
Regenerate the list by diffing the enum against the arms in `engine/tab/worker.rs`.

Form controls render and accept input: `<textarea>`, `<select>`, and `<input>` as text (every
type that edits as text, `password`, `email`, `url` and `number` included), `checkbox`, `radio`,
`button`, `submit`, `reset`, `file`, `range`, `color` and the date and time types. `<progress>`
and `<meter>` render. A form is checked against its constraints before it is submitted
(`FormInvalid`), and `multipart/form-data` is supported. Text can be selected inside a control,
not on the page.


## Cookies and storage

**Works.** A cookie jar with a persistent SQLite-backed store and per-zone isolation, with
partitioning policy configurable per zone. localStorage and sessionStorage both have in-memory
implementations; localStorage also has a SQLite store. Storage changes raise `StorageChanged`.
Cookie dates and lifetimes follow RFC 6265bis: `Expires` by its cookie-date algorithm,
`Max-Age` as delta-seconds, a past date deletes the cookie, and no cookie lives past 400 days.
Every SQLite store - cookies, localStorage, places, the config store, gemini's known hosts and
client identities - opens with an optional SQLCipher key (feature `sqlcipher`). On Linux the
cookie jars and file-backed localStorage live in their own processes (see Process isolation).


## Conformance

The numbers live in [wpt.md](wpt.md) and are regenerated with `make wpt-update`, so they are not
repeated here. The engine passes over half of the gated DOM and HTML suites and around a quarter
of the CSS2 reftests. The whole testharness corpus has not been measured since the harness moved
to V8; on QuickJS it was about 2%.

That sits next to 99.88% on html5lib. The difference is the scripting and the Web APIs, not the
parsing.
