//! The thread a page lives on.
//!
//! [`ScriptThread`] is a page's own thread: its document is parsed there and, once the
//! navigation commits, the engine keeps the document there for as long as it lives. A page
//! with scripts has its [`ScriptHost`](gosub_interface::script::ScriptHost) there too, made
//! for the first script, with a watch that ends a script that runs too long.
//!
//! Names no script engine and links none: an engine built without JavaScript has the same
//! thread per document, and no host is ever made on it. `gosub_js_host` makes the host.

mod thread;

pub use thread::{
    fire_event, page_listens, unavailable, DocumentParse, ErrorSink, HostFactory, Lender, ScriptTask, ScriptThread,
    Scripts, Slot, Task,
};
