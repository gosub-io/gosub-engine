//! Host flags that turn `--jitless` off while `jitless` is asked for, under
//! `--flag-processing-mode=abort-on-error`: the engine sets `--jitless` after them, and V8
//! aborts the process when a command line sets a flag both on and off. So the engine leaves
//! the host's settings of it out.
//!
//! Its own process: V8 is started once, with these flags.
#![allow(clippy::unwrap_used)]

use gosub_js::{ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_v8::V8;

#[test]
fn jitless_off_from_the_host_does_not_abort() {
    assert!(<V8 as Runtime>::init(&ProcessOptions {
        jitless: true,
        single_threaded: false,
        flags: vec![
            "--flag-processing-mode=abort-on-error --no-jitless".to_owned(),
            // a bool flag given a value is set before V8 reports the value and ends its parse
            "--nojitless -no_jitless --no-jitless=1".to_owned(),
        ],
    }));
    let mut realm = <V8 as Runtime>::Realm::new(&RealmOptions::default()).unwrap();
    realm.enter(|s| {
        // jitless V8 has no WebAssembly
        let value = s
            .evaluate("typeof WebAssembly === 'undefined'", &ScriptOrigin::default())
            .unwrap();
        assert_eq!(s.boolean_value(value), Some(true), "V8 runs with the JIT on");
    });
}
