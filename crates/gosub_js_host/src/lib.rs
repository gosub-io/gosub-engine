//! The page script host.
//!
//! [`JsHost`] is the [`ScriptHost`](gosub_interface::script::ScriptHost) the engine and the
//! parser run page scripts through, written once against `gosub_js` and generic over its
//! runtime: one realm per page, with `console` on its global object, and the page's limits.
//! [`ScriptThread`] (`gosub_script_thread`'s) is the thread a page's host lives on.
//!
//! Names no script engine. The engine picks one: `JsHost<gosub_js_v8::V8>`.

mod console;
mod host;
mod modules;
#[cfg(test)]
mod thread_on_v8;

pub use gosub_interface::script::{ConsoleSink, ScriptLimits};
pub use gosub_js_dom::Lending;
pub use gosub_script_thread::{
    fire_event, page_listens, unavailable, DocumentParse, ErrorSink, HostFactory, Lender, ScriptTask, ScriptThread,
    Scripts, Slot, Task,
};
pub use host::JsHost;
