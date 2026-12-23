# gosub_js_v8

Rust bindings to the V8 JavaScript engine for Gosub. This crate wraps the `v8` crate and
implements the engine-neutral traits of `gosub_js` (the runtime `V8`) — it is currently the
only script-engine implementation in the workspace, and the only crate that may use `v8`
(`deny.toml`).

## Entry points

- `V8` — the `gosub_js::Runtime`. `V8::init` starts V8 (jitless, single-threaded,
  flags); `V8Realm` is a realm (an isolate with its own cppgc heap, marking and sweeping
  on the realm's thread) and `V8Scope` its scope. Implemented in `src/js/`, tested against
  `gosub_js` only in `tests/gosub_js_traits.rs`.
- `V8Engine` — starts the V8 platform exactly once (guarded, with a fail-fast timeout);
  what `V8::init` calls. `V8Terminator` ends a realm's script from any thread.

## Structure

`src/js/` implements `gosub_js`; `src/v8.rs` starts V8, and `src/v8/control.rs` holds the
terminator and the heap limit a realm installs.

This is the only workspace crate with crate-wide `unsafe_code = "allow"` (it is an FFI
layer; a handful of others relax the workspace `forbid` to `deny` for isolated cases).
The panic-family clippy lints remain denied.

## Trying it

The `run-js` binary lives in the root package: `cargo run --bin run-js -- script.js`.

## Further reading

- [docs/javascript.md](../../docs/javascript.md) — how the scripting crates stack
  together and the current integration status
- [docs/binaries.md](../../docs/binaries.md) — the `run-js` tool
