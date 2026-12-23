//! `--single-threaded` after a host flag that takes a value and has no `=`, with the JIT on:
//! V8 must not read it as that flag's value. The platform has no worker threads then, so V8
//! must not plan background tasks for them.
//!
//! Its own process: V8 is started once, with these flags.
#![allow(clippy::unwrap_used)]

use gosub_js::{ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_v8::V8;

#[test]
fn single_threaded_after_a_flag_that_takes_a_value() {
    assert!(<V8 as Runtime>::init(&ProcessOptions {
        jitless: false,
        single_threaded: true,
        flags: vec!["--allow-natives-syntax --logfile".to_owned()],
    }));
    let mut realm = <V8 as Runtime>::Realm::new(&RealmOptions::default()).unwrap();
    realm.enter(|s| {
        // `--single-threaded` turns concurrent recompilation off
        let value = s
            .evaluate("%IsConcurrentRecompilationSupported()", &ScriptOrigin::default())
            .unwrap();
        assert_eq!(s.boolean_value(value), Some(false), "V8 runs with background tasks");
    });
}
