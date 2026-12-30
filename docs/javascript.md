# The JavaScript stack

**Status up front: a first slice is wired.**
With the cargo feature `js`, `gosub_engine` runs `TabCommand::ExecuteScript` in V8 for a
page that lives in the engine's own process and answers with `ScriptResult` or
`JavaScriptError` (see [Scripts in a tab](#scripts-in-a-tab)). Page scripts run during the parse: inline, `<script src>`, `defer` and `async`. Without `js` the engine does not link V8.
`gosub_html5` has no JS dependency. The other consumer is the `run-js` component tool
(`src/bin/run-js.rs`, see [binaries.md](binaries.md)).

```text
gosub_html5, gosub_engine
   |  ScriptHost (gosub_interface)          source in, plain data out
   v
gosub_js_host            the page's host and its thread, generic over the runtime
   |  gosub_js::Runtime                     the engine-neutral traits
   +--> gosub_js_dom     the DOM bindings: document, nodes, elements, events
   +--> gosub_js_api     Web APIs in plain Rust (console, ...), bound with gosub_js_macros
   v
gosub_js_v8              gosub_js on V8; the only crate that uses V8
```

## `gosub_js` — the engine-neutral traits

What bindings and the host are written against, once, for any engine: a runtime with
scoped handles, realms, native classes, exceptions, a job queue, termination and a heap
limit. Generic, never `dyn`. See the crate docs.

## `gosub_js_macros` — the bindings generator

A proc-macro crate. `#[interface]` on an impl block turns its operations and attributes
into a `gosub_js` class, with WebIDL argument conversion, and `#[namespace]` into a
namespace (`console`); `#[derive(Trace)]` reports the JS values native data holds.

## `gosub_js_v8` — the only implementation

`gosub_js` on the [`v8` crate](https://crates.io/crates/v8): the runtime `V8`, a realm per
isolate. It is the one crate in the workspace where `unsafe` is allowed wholesale (the
workspace default is `forbid`): it's an FFI binding layer around V8's C++ API.

## `gosub_js_host` — the page's host

`JsHost<R>` implements `ScriptHost` on a `gosub_js` runtime: one realm per page, jitless,
with the page's heap limit, and on its global object `console`, `DOMException`,
`navigator`, `performance`, `queueMicrotask`, the timers and, once the page lends its
document, `document` and `window` (see [The document](#the-document)). `ScriptThread` is the
thread a page's host runs on, with the time limit of each script. The engine picks the
runtime (`JsHost<gosub_js_v8::V8>`); this crate names no engine.

## `gosub_js_dom` - the DOM bindings

`document`, `Node`, `Element`, `Text`, `Event` and the rest of the DOM a page script
reaches, bound with `gosub_js_macros` over a `DomTree` (the engine's `DocumentImpl`). The
realm does not own the document: its owner lends it per call (`Lending`), see
[The document](#the-document).

## `gosub_js_api` — the Web APIs

The Rust implementations of the APIs page scripts call: a near-complete spec `console`
(`log`/`info`/`warn`/`error`/`debug`, `assert`, `table`, `group`/`groupCollapsed`/`groupEnd`,
`count`, `time`/`timeLog`/`timeEnd`, `dir`, `trace`, ...) writing through a pluggable
`Printer`, `DOMException`, the timers, and `navigator`, `performance` and `queueMicrotask`
(`window.rs`), all bound with `gosub_js_macros`. Fetch headers, URL, location, storage and
text encoding are there too, but not on a page's global yet.

## `gosub_web_platform` — the runtime host

Related but distinct: not the JS engine, the **web event loop**. `WebEventLoop` runs on a
dedicated thread with a Tokio `LocalSet` and provides what the web platform expects around
a script runtime: timers (`WebTimers`, the `setTimeout`/`setInterval` machinery), event
listeners, spawned futures, and `InputEvent` delivery (from `gosub_interface`). Its own
doc comment says it serves "a JS or Lua runtime" — deliberately runtime-agnostic. This is
the piece a tab would own, and the runtime would plug into it.

## Scripts in a tab

The engine and the parser see scripting through `gosub_interface::script::ScriptHost`:
source text in, plain data out (`ScriptValue`, `ScriptError`). No script value crosses it.
`NullScriptHost` runs nothing.

`gosub_engine::engine::script` picks the host (`page_host`, the only place in the engine
that names `gosub_js_v8`), `gosub_js_host::JsHost<V8>`, which runs on a
`gosub_js_host::ScriptThread`: each document gets a thread of
its own with one global scope, dropped when the tab commits another document. With
JavaScript on (zone and engine-wide), the thread is started by the parse, which runs on
it, or by the first `ExecuteScript`. The host is made for the first script; a parse that
ran no script lets the thread go, and the next script starts one again. With JavaScript
off the document is parsed on the blocking pool and no thread starts. V8 runs jitless on
the script thread, provided the host is what starts V8 in the process: V8 is initialized
once, and an embedder that starts it first with other options (`V8::init`) keeps
those.

| Setting | Meaning |
|---|---|
| `ZoneConfig::javascript_enabled` | Off: nothing runs in the zone, and its documents parse with scripting disabled: `<noscript>` content is markup and is shown, and `@media (scripting)` is false. |
| `scripting.javascript_enabled` | The same switch, engine-wide. Both have to be on. |
| `scripting.max_run_ms` | A script still running after this long is terminated. Its promise jobs count toward the same limit. |
| `scripting.heap_limit_bytes` | Heap size per page at which a script is ended. |

`console` is on the global object: `gosub_js_api`'s console, bound with
`gosub_js_macros` as a WebIDL namespace and put there by `gosub_js_host`, so
`const log = console.log; log("x")` logs. A symbol prints as `Symbol(description)`, read
from the symbol itself, so a page that replaces the global `String` does not change it.
Each line goes out as a `ConsoleMessage` (level, text, URL of the script that wrote it) on
the engine's console stream (`GosubEngine::subscribe_console_events`, not the event bus, so
a page that logs in a loop cannot push navigation or crash events out of it) and into the
engine's log under the target `console`. Arguments are stringified as `String(value)` does
it. One call passes on at most 64 KiB of text, the mark included: the argument that goes
over is cut and ends in `... (cut)`, and the arguments after it are left out.

Inline classic scripts run while the page is parsed. `Html5ParserOptions::scripts` takes a
`ScriptHost`; the parser calls it at each `</script>` (HTML and SVG) with the element's
text, after the stylesheets before it have settled, and runs a microtask checkpoint when
no script is left on the stack. Not run as inline: a script with a `src` (see below).
Not run at all: a `type` that is neither
JavaScript nor `module`, a `nomodule` classic script, a script in a `<template>` or a
fragment, and anything when scripting is disabled. A script that fails does not stop the
parse. In-process, the engine
parses a document whose scripts run on the script thread of that document
(`DocumentScripts`), and the parser calls the host there directly, as it does in a
renderer process. A thread of its own (`gosub-script-watch`) watches the parse and ends a
script that runs past `scripting.max_run_ms`. The script thread becomes the tab's when the
navigation commits, so `ExecuteScript` sees what the page's scripts left. A failing page
script is a `JavaScriptError` event.

External scripts come through `Html5ParserOptions::script_sources` (`ScriptSource`, the
counterpart of `StylesheetSource`). A blocking `<script src>` is fetched and run at its
end tag; `defer` and `async` scripts are collected and run in document order once the
document is parsed (`async` does not run earlier yet). The `defer` ones wait for the
document's stylesheets, the `async` ones do not. In the engine the parse's
`ParseSheetGate` is the source: every `<script src>` the document scan finds is fetched
once into a per-parse map, and the parser takes it from there, or fetches a `src` the scan
missed. A script that cannot be loaded is logged and skipped. Script text is read as
UTF-8; a `charset` is not looked at.

A `<script type="module">`, inline or with a `src`, is deferred unless it is `async`, and runs
in document order with the `defer` scripts. Its graph is fetched first
(`ScriptHost::fetch_module_graph`, with the parse's `ScriptSource`, a level of imports at a
time on up to six threads), outside the script's time; then it is linked and evaluated
(`ScriptHost::execute_module_with`) on the script's time. The host keeps the document's
module map, so each URL is fetched and evaluated once. A specifier is a URL or a path that
starts with `/`, `./` or `../`, resolved against the importing module (an inline module:
the document); a bare name and import maps are not supported. A graph with a module that
cannot be had fires `error` at the element and runs nothing; a module that does not parse is
reported when the script runs. `import.meta.url` is the module's URL and top-level `await`
works. `import()` is loaded on the host's fetch threads after the parse and settles with the
module's namespace. Modules are fetched as classic scripts are: no CORS check, and the
response's MIME type is not looked at. Script-inserted module scripts do not run yet.

### In a renderer process

With process isolation the page lives in a resident renderer, and so do its scripts
(`fork_server/scripts.rs`). `ToRenderer::Navigate` carries the tab's limits
(`ScriptSettings`, `None` when JavaScript is off); the renderer gives the document a host
and parses it with that host and with a `ScriptSource` that fetches through the broker.
`ToRenderer::ExecuteScript` runs a script in the document a tab shows. What scripts say
comes back as `FromRenderer::Script` messages ahead of the closing `Rendered` - console
lines, errors, a result as JSON text - and the tab worker passes them on as it does for a
page it parsed itself: console lines on the console stream, the rest as events. They are
a renderer's claims: bounded in number and size (`MAX_SCRIPT_REPORTS`, `MAX_SCRIPT_TEXT`)
and passed on as data.

Differences from a page parsed in the broker:

- The renderer has one thread and may start no other, so there is no script thread and
  no watchdog. A script's time limit is the process's alarm
  (`gosub_sandbox::arm_soft_deadline`): its handler asks V8 to end the script, and if the
  script is still there two seconds later the alarm ends the renderer.
- A document's script output arrives when its renderer has loaded it: with the first
  frame, or with the first `ExecuteScript` when no frame is drawn. That can be after the
  navigation's `Finished`.
- Every full render sends the document to the renderer again, which parses it again: its
  scripts run again, in a new global scope. That is a renderer replaced after a crash, a
  page let go of past the retained-page limit, and anything else that rebuilds the whole
  page (a change of device pixel ratio does). An `ExecuteScript` in flight then answers
  with an error.
- An `ExecuteScript` for a page the renderer let go of answers with an error and is not
  run again, and so do the ones sent before that answer came. The page is loaded again
  before the next one after it.
- A page's stylesheets do not hold its scripts back there; nothing a script can do shows
  the difference yet.
- The heap limit is capped at a quarter of the renderer's memory limit.
- Each document has its own isolate, not one isolate per process with a context each.
- A one-shot renderer (fork server without a pool, exec per render) runs no scripts.

V8 under the renderer's confinement: `uname` and `prlimit64` on itself are allowed;
`pkey_alloc` is answered `ENOSYS`; opening `/proc/self/maps`, `/etc/localtime`,
`/sys/devices/system/cpu/cpu0/tsc_freq_khz` or `.../cpu0/cpufreq/cpuinfo_max_freq` is
answered `EACCES` (V8, abseil and libc have fallbacks); the time zone is settled before the
lockdown (`gosub_sandbox::prime_time_zone`); `RLIMIT_AS` is 64 GiB, for the address space
V8 reserves and never commits. No executable memory, no threads.

Not there yet: modules, `integrity`, the MIME type check on a fetched script.

### The document

The page owns its document; the script realm borrows it. Every call into the host
(`ScriptHost::execute_with`, `microtask_checkpoint_with`, `document_readiness`) carries a
`Lent`: the document, to change (`LentDocument::Mut`) or only to read
(`LentDocument::Shared`), and the page's interaction state (hover, focus) for selectors such
as `:focus`. Between calls the realm has nothing: a script that reaches the document then
(a promise job run with nothing lent) gets an `Error`, "the document is in use by the host".
The realm gets `document` at the first call that lends the document to change, and claims
it.

- While the page is parsed, the parser lends the document as parsed so far to each
  script. It pins the nodes it still holds (the open elements, the active formatting
  elements, the head and form pointers) for the call, so a script that removes one does not
  get it freed under the parser.
- `document.readyState` is "loading" during the parse, "interactive" before the deferred
  scripts run and "complete" after; the parser tells the host each step
  (`document_readiness`), with the document lent.
- `ExecuteScript` on the tab's script thread lends the document to change while the page
  holds the only reference to it, that is before its first render. After that the renderer
  shares it, and a script may read it but not change it (GOS-787). After a script changed
  the document the page drops interaction state and a hover target for nodes that are gone.
- In a renderer process `ExecuteScript` lends nothing yet.
- Setting `document.title` does nothing.
- `document.cookie` is empty and setting it does nothing: the cookie jar does not reach the
  realm yet.
- Timers can be set and cleared, but no callback runs: there is no event loop (GOS-790).

## What wiring it up would take

The intended flow: the parser encounters `<script>` → the tab's `WebEventLoop` hosts a
`gosub_js` runtime (concretely `gosub_js_v8`) → the script calls `gosub_js_api` APIs exposed
through `gosub_js_macros` bindings → timers and listeners keep running on the event loop between
scripts. The missing links today, in rough order of size:

1. **DOM bindings** - `gosub_js_dom` gives page scripts `document` while the page is
   parsed (see [The document](#the-document)); changes made after the first render do not
   reach the screen yet.
2. **Engine integration** - with `js` the engine runs a page's scripts (see
   [Scripts in a tab](#scripts-in-a-tab)), but no `WebEventLoop` runs beside them, so
   there are no timers or event listeners yet.
   `document.write`-style parse reentrancy is unwired (see [html5.md](html5.md)).
3. **API surface** - `console`, `navigator`, `performance`, `queueMicrotask` and the timers
   are on the global; `fetch`, `location`, storage and the rest of the platform follow the
   same pattern.

For a taste of the stack working end-to-end today, `cargo run --bin run-js <file.js>`
runs a file on the page's host, `console` included, and prints the result — engine-free.
