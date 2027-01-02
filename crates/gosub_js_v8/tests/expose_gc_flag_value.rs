//! `--expose-gc` after a flag that takes a value, with no `=` between them: V8 reads it as
//! that flag's value, not as a flag. The engine still exposes `gc()` as asked, so that
//! `collect_garbage_for_testing` does not reach V8's "Must use --expose-gc" check, which
//! aborts the process.
//!
//! Its own process: V8 is started once, with these flags.
#![allow(clippy::unwrap_used, clippy::panic)]

use gosub_js::{ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_v8::V8;

#[test]
fn expose_gc_as_the_value_of_the_flag_before_it() {
    assert!(<V8 as Runtime>::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: vec!["--logfile --expose-gc".to_owned()],
    }));
    let mut realm = <V8 as Runtime>::Realm::new(&RealmOptions::default()).unwrap();
    realm.enter(|s| {
        assert!(s.collect_garbage_for_testing());
        let origin = ScriptOrigin {
            url: "gc.js".to_owned(),
            ..Default::default()
        };
        let code = "if (typeof gc !== 'function') throw new Error('no gc()'); gc();";
        if s.try_catch(|s| s.evaluate(code, &origin)).is_err() {
            panic!("gc() is not exposed");
        }
    });
}
