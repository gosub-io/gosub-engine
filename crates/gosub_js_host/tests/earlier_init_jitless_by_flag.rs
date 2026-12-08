//! The engine was started before the host with `--jitless` only among its flags. The engine
//! reports the options as given, so the host cannot confirm jitless and does not take it.
//!
//! Its own process: the engine is started once per process.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use gosub_interface::script::ScriptErrorKind;
use gosub_js::{ProcessOptions, Runtime};
use gosub_js_host::{JsHost, ScriptLimits};
use gosub_js_v8::V8;

#[test]
fn a_host_refuses_an_engine_jitless_only_by_a_flag() {
    assert!(V8::init(&ProcessOptions {
        flags: vec!["--jitless".to_owned()],
        ..Default::default()
    }));

    let error = JsHost::<V8>::new(
        ScriptLimits {
            heap_bytes: 32 * 1024 * 1024,
            single_threaded: false,
        },
        Arc::new(|_, _| {}),
    )
    .err()
    .unwrap();
    assert_eq!(error.kind, ScriptErrorKind::Unavailable);
    assert_eq!(
        error.message,
        "the engine was already started, and is not known to be jitless"
    );
}
