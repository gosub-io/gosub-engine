//! Host flags that turn `--single-threaded` off while `single_threaded` is asked for, under
//! `--flag-processing-mode=abort-on-error`: the engine sets `--single-threaded` after them,
//! and V8 aborts the process when a command line sets a flag both on and off. So the engine
//! leaves the host's settings of it out.
//!
//! Its own process: V8 is started once, with these flags.
#![allow(clippy::unwrap_used)]

use gosub_js::{ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_v8::V8;

#[test]
fn single_threaded_off_from_the_host_does_not_abort() {
    assert!(<V8 as Runtime>::init(&ProcessOptions {
        jitless: false,
        single_threaded: true,
        flags: vec![
            "--flag-processing-mode=abort-on-error --allow-natives-syntax --no-single-threaded".to_owned(),
            // a bool flag given a value is set before V8 reports the value and ends its parse
            "--no_single_threaded -nosingle-threaded --no-single-threaded=1".to_owned(),
        ],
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
