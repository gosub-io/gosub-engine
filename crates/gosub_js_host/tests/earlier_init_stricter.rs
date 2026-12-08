//! The engine was started before the host, jitless and single-threaded: a host that allows
//! threads takes it, and so does a single-threaded one.
//!
//! Its own process: the engine is started once per process.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use gosub_interface::script::{ScriptHost, ScriptOrigin, ScriptValue};
use gosub_js::{ProcessOptions, Runtime};
use gosub_js_host::{JsHost, ScriptLimits};
use gosub_js_v8::V8;

#[test]
fn a_host_takes_an_engine_started_with_stricter_options() {
    assert!(V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: vec!["--stack-size=400".to_owned()],
    }));

    for single_threaded in [false, true] {
        let mut host = JsHost::<V8>::new(
            ScriptLimits {
                heap_bytes: 32 * 1024 * 1024,
                single_threaded,
            },
            Arc::new(|_, _| {}),
        )
        .unwrap();
        // no WebAssembly without a JIT
        assert_eq!(
            host.execute("typeof WebAssembly", &ScriptOrigin::default()),
            Ok(ScriptValue::String("undefined".to_owned())),
            "single_threaded: {single_threaded}"
        );
    }
}
