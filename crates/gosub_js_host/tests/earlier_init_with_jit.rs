//! The engine was started before the host, with the JIT on and threads: no host takes it.
//!
//! Its own process: the engine is started once per process.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use gosub_interface::script::ScriptErrorKind;
use gosub_js::{ProcessOptions, Runtime};
use gosub_js_host::{JsHost, ScriptLimits};
use gosub_js_v8::V8;

fn host_error(single_threaded: bool) -> (ScriptErrorKind, String) {
    let error = JsHost::<V8>::new(
        ScriptLimits {
            heap_bytes: 32 * 1024 * 1024,
            single_threaded,
        },
        Arc::new(|_, _| {}),
    )
    .err()
    .unwrap();
    (error.kind, error.message)
}

#[test]
fn a_host_refuses_an_engine_started_with_the_jit() {
    assert!(V8::init(&ProcessOptions::default()));

    assert_eq!(
        host_error(false),
        (
            ScriptErrorKind::Unavailable,
            "the engine was already started, and is not known to be jitless".to_owned()
        )
    );
    assert_eq!(
        host_error(true),
        (
            ScriptErrorKind::Unavailable,
            "the engine was already started, and is not known to be jitless and single_threaded".to_owned()
        )
    );
}
