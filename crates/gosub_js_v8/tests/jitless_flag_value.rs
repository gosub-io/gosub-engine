//! `--jitless` and `--single-threaded` after a host flag that takes a value and has no `=`:
//! V8 must not read the first of them as that flag's value.
//!
//! Its own process: V8 is started once, with these flags.
#![allow(clippy::unwrap_used)]

use gosub_js::{ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_v8::V8;

#[test]
fn jitless_after_a_flag_that_takes_a_value() {
    assert!(<V8 as Runtime>::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: vec!["--allow-natives-syntax --logfile".to_owned()],
    }));
    let mut realm = <V8 as Runtime>::Realm::new(&RealmOptions::default()).unwrap();
    realm.enter(|s| {
        // jitless V8 has no WebAssembly
        let value = s
            .evaluate("typeof WebAssembly === 'undefined'", &ScriptOrigin::default())
            .unwrap();
        assert_eq!(s.boolean_value(value), Some(true), "V8 runs with the JIT on");
        // `--single-threaded` turns concurrent recompilation off
        let value = s
            .evaluate("%IsConcurrentRecompilationSupported()", &ScriptOrigin::default())
            .unwrap();
        assert_eq!(s.boolean_value(value), Some(false), "V8 runs with background tasks");
    });
}
