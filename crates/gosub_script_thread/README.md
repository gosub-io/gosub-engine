# gosub_script_thread

The thread a page lives on. Each document gets a `ScriptThread`: it is parsed there and the
engine keeps it there for as long as it lives. A page with scripts has its `ScriptHost` on the
same thread, made for its first script, and a watch that ends a script past its time limit.

It names no script engine and links none, so an engine built without the `js` feature still
has a thread per document and no JavaScript at all. The host on V8 is `gosub_js_host`'s.

See [docs/javascript.md](../../docs/javascript.md).
