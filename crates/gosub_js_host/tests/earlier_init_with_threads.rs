//! The engine was started before the host, jitless but with threads: a single-threaded host
//! does not take it, one that allows threads does.
//!
//! Its own process: the engine is started once per process.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use gosub_interface::script::{ScriptErrorKind, ScriptHost, ScriptOrigin, ScriptValue};
use gosub_js::{ProcessOptions, Runtime};
use gosub_js_host::{JsHost, ScriptLimits};
use gosub_js_v8::V8;

fn limits(single_threaded: bool) -> ScriptLimits {
    ScriptLimits {
        heap_bytes: 32 * 1024 * 1024,
        single_threaded,
    }
}

#[test]
fn a_single_threaded_host_refuses_an_engine_with_threads() {
    assert!(V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: false,
        ..Default::default()
    }));

    let error = JsHost::<V8>::new(limits(true), Arc::new(|_, _| {})).err().unwrap();
    assert_eq!(error.kind, ScriptErrorKind::Unavailable);
    assert_eq!(
        error.message,
        "the engine was already started, and is not known to be single_threaded"
    );

    // the same options as its own
    let mut host = JsHost::<V8>::new(limits(false), Arc::new(|_, _| {})).unwrap();
    assert_eq!(
        host.execute("1 + 1", &ScriptOrigin::default()),
        Ok(ScriptValue::Number(2.0))
    );
}
