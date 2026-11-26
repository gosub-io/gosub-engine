# gosub_js_v8

Rust bindings to the V8 JavaScript engine for Gosub. This crate wraps the `v8` crate and
implements the engine-neutral traits of `gosub_js` (the runtime `V8`), and the older
`WebRuntime` trait family from `gosub_webexecutor` until its users have moved — it is
currently the only script-engine implementation in the workspace.

> **Status:** the scripting stack is built but not wired into the engine — no page script
> is executed yet. See [docs/javascript.md](../../docs/javascript.md).

## Entry points

- `V8` — the `gosub_js::Runtime`. `V8::init` starts V8 (jitless, single-threaded,
  flags); `V8Realm` is a realm (an isolate with its own cppgc heap, marking and sweeping
  on the realm's thread) and `V8Scope` its scope. Implemented in `src/js/`, tested against
  `gosub_js` only in `tests/gosub_js_traits.rs`.

- `V8Engine` — zero-sized engine handle; `V8Engine::new()` initializes the V8 platform
  exactly once (guarded, with a fail-fast timeout).
- `V8Context` — the execution context wrapper (`with_default()`, `run(...)` via the
  `WebContext` trait). Everything in V8 needs a context, so the crate threads one through
  its internal `FromContext` / `IntoContext` conversion traits.
- The `WebRuntime` impl maps every associated type: `V8Value`, `V8Object`, `V8Function`,
  `V8FunctionVariadic`, `V8Array`, `V8Compiled`, argument and callback types.

## Structure

One module per trait implementation under `src/v8/`: `context`, `value`, `object`,
`array`, `function`, `compile`. The `gosub_webinterop` proc-macros are exercised
end-to-end against V8 in `src/tests/interop.rs` (which is why that crate appears as a
dev-dependency).

This is the only workspace crate with crate-wide `unsafe_code = "allow"` (it is an FFI
layer; a handful of others relax the workspace `forbid` to `deny` for isolated cases).
The panic-family clippy lints remain denied.

## Trying it

The `run-js` binary lives in the root package: `cargo run --bin run-js -- script.js`.

## Further reading

- [docs/javascript.md](../../docs/javascript.md) — how the four scripting crates stack
  together and the current integration status
- [docs/binaries.md](../../docs/binaries.md) — the `run-js` tool
