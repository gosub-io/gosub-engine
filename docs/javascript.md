# The JavaScript stack

**Status up front: wired, behind the cargo feature `js`, which is off by default.**
With `js`, `gosub_engine` runs a page's scripts in V8: during the parse inline, `<script src>`,
`defer`, `async` and module scripts; after it timers, event listeners and the scripts the page
inserts, for as long as the document lives (see [Scripts in a tab](#scripts-in-a-tab) and
[After the parse](#after-the-parse)). `TabCommand::ExecuteScript` runs in the page's global
scope and answers with `ScriptResult` or `JavaScriptError`. A page that lives in a renderer
process runs only its parse's scripts, the listeners for the events the parse fires and
`ExecuteScript` (see
[In a renderer process](#in-a-renderer-process)). Without `js` the engine links no JavaScript crate
and no V8; a document still gets its thread (`gosub_script_thread`).
`gosub_html5` has no JS dependency. The other consumer is the `run-js` component tool
(`src/bin/run-js.rs`, see [binaries.md](binaries.md)).

```text
gosub_html5, gosub_engine
   |  ScriptHost (gosub_interface)          source in, plain data out
   v
gosub_script_thread      the page's thread, JavaScript or not; names no engine
   |  HostFactory                           makes the host for the first script
   v
gosub_js_host            the page's host, generic over the runtime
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

`gosub_js` on the [`v8` crate](https://crates.io/crates/v8) 158.1.0: the runtime `V8`, a
realm per isolate. V8 is built without its sandbox (`v8_enable_sandbox`). It is the one
crate in the workspace where `unsafe` is allowed wholesale (the workspace default is
`forbid`): it's an FFI binding layer around V8's C++ API.

## `gosub_js_host` — the page's host

`JsHost<R>` implements `ScriptHost` on a `gosub_js` runtime: one realm per page, jitless,
with the page's heap limit, and on its global object `console`, `DOMException`,
`navigator`, `performance`, `queueMicrotask`, the timers and animation frames,
`requestIdleCallback`, `URL`, `atob`/`btoa`, text encoding, `Blob` and `MessageChannel`.
Once the page lends its document it adds `document`, `window`, `location`, `history`, web
storage, `fetch` and `XMLHttpRequest` (see [The document](#the-document)). It fetches the
scripts the page inserts, its images and its requests on up to six threads of its own, and
keeps the document's module map. It runs on `gosub_script_thread`'s `ScriptThread`, which
holds each script to its time limit. The engine picks the
runtime (`JsHost<gosub_js_v8::V8>`); this crate names no engine.

## `gosub_js_dom` - the DOM bindings

`document`, `Node`, `Element`, `Text`, `Event` and the rest of the DOM a page script
reaches - form controls, `ShadowRoot` and `attachShadow`, custom elements (`customElements`),
`TreeWalker`, `getComputedStyle`, `CSS.supports` and the window's viewport members - bound
with `gosub_js_macros` over a `DomTree` (the engine's `DocumentImpl`). The
realm does not own the document: its owner lends it per call (`Lending`), see
[The document](#the-document).

## `gosub_js_api` — the Web APIs

The Rust implementations of the APIs page scripts call: a near-complete spec `console`
(`log`/`info`/`warn`/`error`/`debug`, `assert`, `table`, `group`/`groupCollapsed`/`groupEnd`,
`count`, `time`/`timeLog`/`timeEnd`, `dir`, `trace`, ...) writing through a pluggable
`Printer`, `DOMException`, the timers, and `navigator`, `performance` and `queueMicrotask`
(`window.rs`), all bound with `gosub_js_macros`. `fetch` and `XMLHttpRequest`, `URL`,
`location`, `history`, web storage, text encoding, base64, `Blob` and `crypto`
(`getRandomValues`, and in a secure context `randomUUID` and `subtle.digest`, only) are
there too, all on a page's
global.

## `gosub_web_platform` — the runtime host

Related but distinct: not the JS engine, the **web event loop**. `WebEventLoop` runs on a
dedicated thread with a Tokio `LocalSet` and provides what the web platform expects around
a script runtime: timers (`WebTimers`, the `setTimeout`/`setInterval` machinery), event
listeners, spawned futures, and `InputEvent` delivery (from `gosub_interface`). Its own
doc comment says it serves "a JS or Lua runtime" — deliberately runtime-agnostic. Nothing
uses it: a page's script thread (`gosub_script_thread::ScriptThread`) runs its timers and fires its
events itself.

## Scripts in a tab

The engine and the parser see scripting through `gosub_interface::script::ScriptHost`:
source text in, plain data out (`ScriptValue`, `ScriptError`). No script value crosses it.
`NullScriptHost` runs nothing.

`gosub_engine::engine::script` picks the host (`page_host`, the only place in the engine
that names `gosub_js_v8`), `gosub_js_host::JsHost<V8>`, which runs on a
`gosub_script_thread::ScriptThread`: each document gets a thread of
its own with one global scope, and the thread goes with the document. The document is
parsed on it, with JavaScript on or off, and once the navigation commits the document half
of the tab's browsing context lives there too (`engine/context/page_thread.rs`): the tab
worker drives it with `PageCommand` data and gets its answers back as data. The host is
made for the first script, or when a parse with JavaScript on (zone and engine-wide) is
done; with JavaScript off none is made. A page the engine serves itself (`gosub:`,
`about:`) is always parsed and rendered in-process, also with process isolation on. V8
runs jitless on the script thread, provided the host is what starts V8 in the process: V8
is initialized once, and an embedder that starts it first with other options (`V8::init`)
keeps those.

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
renderer process. Once the page has a host (its first script), a thread of its own
(`gosub-script-watch`) ends a script, a listener or a timer that runs past
`scripting.max_run_ms`; a page whose scripts never run has no such thread. The script thread becomes the tab's when the
navigation commits, so `ExecuteScript` sees what the page's scripts left. A failing page
script is a `JavaScriptError` event.

The page hears of it through an `error` event at the window, and of a promise rejected without
a handler through `unhandledrejection`. A classic script that came from another origin, or by
way of one, has muted errors (HTML 8.1.4.1): its `error` event says only `Script error.`,
without a URL, line, column or error object. That follows the script that throws, so it holds
in its timers and listeners too. A promise rejected while such a script runs fires nothing,
whoever made the reason; one a promise job rejects by throwing does, as no script is running
then. The console and the `JavaScriptError` event have the whole text. A `<script crossorigin>`
is muted as well: no script is fetched with CORS yet. Module scripts are not muted, nor is what
a script hands to `reportError`, which should be.

A panic in a native function does not unwind into V8: it ends the script, as the time limit
does, without running its `catch` or `finally`. The process and the page go on.

External scripts come through `Html5ParserOptions::script_sources` (`ScriptSource`, the
counterpart of `StylesheetSource`). A blocking `<script src>` is fetched and run at its
end tag; `defer` and `async` scripts are collected and run in document order once the
document is parsed (`async` does not run earlier yet). The `defer` ones wait for the
document's stylesheets, the `async` ones do not. In the engine the parse's
`ParseSheetGate` is the source: every `<script src>` the document scan finds is fetched
once into a per-parse map, and the parser takes it from there, or fetches a `src` the scan
missed. A script that ran gets a `load` event; one that cannot be loaded gets `error` and
is skipped. Script text is read as UTF-8; a `charset` is not looked at.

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

### After the parse

In-process, the script thread runs the page's scripts for as long as the document lives
there. Each call is lent the document by the document half on that thread (see
[The document](#the-document)), and runs on a script's time limit.

- Timers and animation frames run on the wall clock when they are due, at most 64
  callbacks a turn. An animation frame comes every 16 ms of that clock, not with the frames
  the tab paints. `requestIdleCallback` is a timer with a 50 ms deadline.
- `readystatechange`, `DOMContentLoaded` and the window's `load` fire; `load` waits for the
  page's images, and each `img` with a `src` gets `load` or `error` (one without a `src`
  starts no request and gets neither).
- The user's input reaches the page's listeners: `mousedown`, `mouseup`, `click`,
  `dblclick`, `keydown`, `keypress`, `keyup`, `focus`, `blur`, `focusin`, `focusout`,
  `input`, `change` and `submit`, and `hashchange` and `popstate`. A link is followed and a
  form submitted only when no listener canceled the event. A click on a disabled control
  goes no further than what is in the control. `on*` content attributes are
  handlers. Pointer moves, the wheel, scrolling and a resize fire nothing.
- What a script changes in the document is shown: the page is laid out and rendered again.
- A `<script>` a script inserts runs: an inline one at once, one with a `src` once it is
  fetched, with `load` or `error`.
- `fetch` and `XMLHttpRequest` go through the engine's loader with the document's cookies
  and referrer, to the document's own origin over http(s) only: there is no CORS, so
  anything else is a network error and is not sent. A response over 16 MiB is a network
  error. A `GET` for one of the document's `blob:` URLs is answered from the blob itself,
  without the loader or its limit. Bodies are text; no `AbortController`, no synchronous `XMLHttpRequest`.
- `localStorage` and `sessionStorage` are the zone's storage areas for the document's
  origin (session storage per tab), the same the engine sees, 5 Mi UTF-16 code units of keys and values each. Each page
  counts that against its own writes, so pages of one origin together can hold more; the
  zone's file store also refuses a value over 5 MiB of UTF-8. No `storage` event.
- `location`, links, submit buttons and `history` navigate the tab; a document has at most
  50 history entries, and a push past that drops the oldest.
- A script that reaches the heap limit ends the page's scripts for good: no script, timer,
  listener or job of the page runs again.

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

- Only the parse's scripts, the listeners for the events the parse fires (readiness,
  `DOMContentLoaded`, the window's `load`, a script's `load`/`error`) and `ExecuteScript`
  run there. `load` does not wait for images, none being fetched. No timer fires and no user
  input reaches a listener. An inserted script with a `src` and an `img` are not fetched,
  the page's requests are not sent, it has no storage, and what its scripts ask of the tab
  (`location`, `history`) is only logged. No layout is lent: the viewport reads as empty
  and computed styles as nothing.
- The renderer has one thread and may start no other, so there is no script thread and
  no watchdog. A script's time limit is the process's alarm
  (`gosub_sandbox::arm_soft_deadline`): its handler asks V8 to end the script, and if the
  script is still there two seconds later the alarm ends the renderer.
- A document's script output arrives when its renderer has loaded it: with the first
  frame, or with the first `ExecuteScript` when no frame is drawn. That can be after the
  navigation's `Finished`.
- Every full render sends the document to the renderer again, which parses it again: its
  scripts run again, in a new global scope. That is a renderer replaced after a crash, one
  shut down over the memory limit while its tab was hidden, and anything else that rebuilds the whole
  page (a change of device pixel ratio does). An `ExecuteScript` in flight then answers
  with an error.
- An `ExecuteScript` for a page whose renderer went answers with an error and is not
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

Not there yet: `integrity`, the MIME type check on a fetched script.

### The document

The page owns its document; the script realm borrows it. Every call into the host
(`ScriptHost::execute_with`, `microtask_checkpoint_with`, `document_readiness`,
`run_timers_with`, `dispatch_event`, `dispatch_mouse_with`) carries a `Lent`: the document,
to change (`LentDocument::Mut`) or only to read (`LentDocument::Shared`), the page's
interaction state (hover, focus) for selectors such as `:focus`, and its layout
(`LayoutQuery`) for the viewport and `getComputedStyle`. Between calls the realm has
nothing: a script that reaches the document then (a promise job run with nothing lent) gets
an `Error`, "the document is in use by the host". The realm gets `document` at the first
call that lends the document to change, and claims it.

- While the page is parsed, the parser lends the document as parsed so far to each
  script. It pins the nodes it still holds (the open elements, the active formatting
  elements, the head and form pointers) for the call, so a script that removes one does not
  get it freed under the parser.
- `document.readyState` is "loading" during the parse, "interactive" before the deferred
  scripts run and "complete" after; the parser tells the host each step
  (`document_readiness`), with the document lent.
- After the parse the document half on the script thread lends it (`page_lender`) to
  `ExecuteScript`, timers and listeners, always to change. While a render shares the
  document, a script gets a copy, which takes the document's place when the script wrote to
  it. After a change the page is laid out again, and drops interaction state and a hover
  target for nodes that are gone. Events are lent the document only when the page has
  scripts.
- In a renderer process `ExecuteScript` lends nothing yet.
- Setting `document.title` changes the `title` element. The tab's title is read when the
  navigation commits: a title set later does not reach it.
- `document.cookie` is empty and setting it does nothing: the cookie jar does not reach the
  realm yet.

## Not there yet

- A page in a renderer process, which is where a web page goes with process isolation on
  (the default on Linux), runs only its parse's scripts, the listeners for the events the
  parse fires and `ExecuteScript` (see
  [In a renderer process](#in-a-renderer-process)).
- Some properties of elements. The common ones that reflect an attribute are there
  (`gosub_js_dom/src/reflect.rs` has the table); setting one that is not makes a plain JS
  property, and nothing happens. Not there: `form` and `labels` of a control, `autocomplete`
  but on a form, `relList`, the media elements, table cells, lists and `progress`.
- `<base>`: a URL is resolved against the document's own.
- A disabled `fieldset` does not disable the controls in it, and a disabled `link` still
  applies its sheet.
- CORS for scripts: `crossorigin` is not looked at, so a module from another origin runs
  without the server's permission.
- `document.write`, `open` and `close` (see [html5.md](html5.md)); `document.cookie`.
- `alert`, `confirm` and `prompt`.
- `matchMedia`, `IntersectionObserver`, `ResizeObserver` and `MutationObserver`.
- Element geometry: `getBoundingClientRect`, the `offset*`, `client*` and `scroll*`
  sizes, `scrollTo` and `scrollIntoView`.
- Requests to another origin (no CORS mode), `AbortController`, `FormData` and bodies as
  bytes.
- Script-inserted module scripts, import maps and bare specifiers; `integrity`; the MIME
  type check on a fetched script; an `async` script running before the parse ends.
- Workers, WebSockets, a document in an iframe, and `window.open` of another window.
- Customized built-in elements (`extends`), `adoptedStyleSheets` and manual slot
  assignment.
- Web Crypto past `getRandomValues`, `randomUUID` and `subtle.digest`.
- V8's sandbox.

For a taste of the stack working end-to-end today, `cargo run --bin run-js <file.js>`
runs a file on the page's host, `console` included, and prints the result - engine-free.
