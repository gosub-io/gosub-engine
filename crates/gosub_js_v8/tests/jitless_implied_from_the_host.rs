//! Host flags that `--jitless` implies otherwise, under `--flag-processing-mode=abort-on-error`:
//! V8 checks a flag the command line sets against every implication that changes it, and
//! aborts the process on a conflict, even for a flag only set to its default. So the engine
//! leaves the host's settings of the flags `--jitless` implies out.
//!
//! Its own process: V8 is started once, with these flags.
#![allow(clippy::unwrap_used)]

use gosub_js::{ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_v8::V8;

#[test]
fn flags_jitless_implies_from_the_host_do_not_abort() {
    assert!(<V8 as Runtime>::init(&ProcessOptions {
        jitless: true,
        single_threaded: false,
        flags: vec![
            // directly, through another flag (`--turbofan` off sets `--osr-from-maglev` to 0),
            // by an alias (`--opt` is `--turbofan`), and one V8 158 added (`--stress-maglev`)
            "--flag-processing-mode=abort-on-error --maglev --sparkplug --osr-from-maglev=1 --opt --stress-maglev"
                .to_owned(),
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
