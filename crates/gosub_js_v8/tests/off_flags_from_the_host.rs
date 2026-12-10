//! Host flags that set `--concurrent-sparkplug`, `--maglev-build-code-on-background` or
//! `--turboshaft-loop-unrolling`, which the engine turns off after them, under
//! `--flag-processing-mode=abort-on-error`: V8 aborts the process when a command line sets a
//! flag both on and off, so the engine leaves the host's settings of these out.
//!
//! Its own process: V8 is started once, with these flags.
#![allow(clippy::unwrap_used)]

use gosub_js::{ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_v8::V8;

#[test]
fn off_flags_from_the_host_do_not_abort() {
    assert!(<V8 as Runtime>::init(&ProcessOptions {
        jitless: false,
        single_threaded: false,
        flags: vec![
            "--flag-processing-mode=abort-on-error --concurrent-sparkplug --maglev-build-code-on-background".to_owned(),
            "--turboshaft-loop-unrolling".to_owned(),
            // a bool flag given a value is set before V8 reports the value and ends its parse
            "--concurrent_sparkplug -maglev_build_code_on_background --concurrent-sparkplug=false".to_owned(),
        ],
    }));
    let mut realm = <V8 as Runtime>::Realm::new(&RealmOptions::default()).unwrap();
    realm.enter(|s| {
        let value = s.evaluate("1 + 1", &ScriptOrigin::default()).unwrap();
        assert_eq!(s.number_value(value), Some(2.0));
    });
}
