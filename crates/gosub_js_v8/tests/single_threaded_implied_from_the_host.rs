//! Host flags that `--single-threaded` implies otherwise, under
//! `--flag-processing-mode=exit-on-error`: V8 checks a flag the command line sets against
//! every implication that changes it, and ends the process on a conflict. So the engine
//! leaves the host's settings of the flags `--single-threaded` implies out, with the value of
//! one that takes a value.
//!
//! Its own process: V8 is started once, with these flags.
#![allow(clippy::unwrap_used)]

use gosub_js::{ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_v8::V8;

#[test]
fn flags_single_threaded_implies_from_the_host_do_not_abort() {
    assert!(<V8 as Runtime>::init(&ProcessOptions {
        jitless: false,
        single_threaded: true,
        flags: vec![
            // directly, and through `--single-threaded-gc`
            "--flag-processing-mode=exit-on-error --concurrent-recompilation --concurrent-marking".to_owned(),
            // a flag with a value, as the next word: the flag after it is still read
            "--wasm-num-compilation-tasks 4 --allow-natives-syntax".to_owned(),
        ],
    }));
    let mut realm = <V8 as Runtime>::Realm::new(&RealmOptions::default()).unwrap();
    realm.enter(|s| {
        // read only with `--allow-natives-syntax`, which comes after the dropped value
        let value = s
            .evaluate("%IsConcurrentRecompilationSupported()", &ScriptOrigin::default())
            .unwrap();
        assert_eq!(s.boolean_value(value), Some(false), "V8 runs with background tasks");
    });
}
