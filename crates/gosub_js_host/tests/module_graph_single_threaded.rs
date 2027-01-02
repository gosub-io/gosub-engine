//! A single-threaded host fetches a module graph on the calling thread: a renderer may start
//! no thread, and one that tries dies of it.
//!
//! Its own process: the engine is started once per process.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::thread::{self, ThreadId};

use gosub_interface::script::{ScriptHost, ScriptOrigin};
use gosub_js_host::{JsHost, ScriptLimits};
use gosub_js_v8::V8;
use parking_lot::Mutex;

#[test]
fn a_single_threaded_host_fetches_the_module_graph_on_its_own_thread() {
    let mut host = JsHost::<V8>::new(
        ScriptLimits {
            heap_bytes: 32 * 1024 * 1024,
            single_threaded: true,
        },
        Arc::new(|_, _| {}),
    )
    .unwrap();

    let on: Mutex<Vec<(String, ThreadId)>> = Mutex::default();
    let fetch = |url: &str| {
        on.lock().push((url.to_owned(), thread::current().id()));
        Some(match url {
            "https://example.test/a.js" => "import './c.js'; export const a = 1;".to_owned(),
            _ => String::new(),
        })
    };
    let origin = ScriptOrigin {
        url: "https://example.test/page.html".to_owned(),
        ..ScriptOrigin::default()
    };
    let module = host.fetch_module_graph(Some("import './a.js'; import './b.js';"), &origin, &fetch);

    assert!(module.is_some());
    let mut urls: Vec<_> = on.lock().iter().map(|(url, _)| url.clone()).collect();
    urls.sort();
    assert_eq!(
        urls,
        [
            "https://example.test/a.js",
            "https://example.test/b.js",
            "https://example.test/c.js"
        ]
    );
    let here = thread::current().id();
    assert!(on.lock().iter().all(|(_, id)| *id == here), "{:?}", on.lock());
}
