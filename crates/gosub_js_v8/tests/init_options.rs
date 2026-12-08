//! V8 is initialized once per process, so options need a test binary of their own.
#![allow(clippy::unwrap_used)]

use gosub_js::{Caught, Ended, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_v8::V8;

/// What `code` evaluates to, as a number.
fn number(realm: &mut <V8 as Runtime>::Realm, code: &str) -> f64 {
    realm.enter(|s| {
        let value = s.evaluate(code, &ScriptOrigin::default()).unwrap();
        s.number_value(value).unwrap()
    })
}

#[test]
fn options_reach_v8_and_the_first_initialization_wins() {
    let options = ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: vec!["--stack-size=400".to_owned()],
    };
    assert_eq!(V8::process_options(), None);
    assert!(V8::init(&options));
    assert!(!V8::init(&ProcessOptions::default()));
    assert_eq!(V8::process_options(), Some(options));

    let mut realm = <V8 as Runtime>::Realm::new(&RealmOptions::default()).unwrap();

    // jitless V8 has no WebAssembly
    assert_eq!(number(&mut realm, "typeof WebAssembly === 'undefined' ? 1 : 0"), 1.0);

    // --stack-size is in KB; the default of about 1 MB gets several times deeper than this
    let depth = number(
        &mut realm,
        "let n = 0; function f() { n++; f(); } try { f() } catch (e) {} n",
    );
    assert!(depth > 100.0 && depth < 20_000.0, "recursion depth {depth}");

    // promises still settle without worker threads
    assert_eq!(
        number(&mut realm, "let v = 0; Promise.resolve(3).then(x => { v = x }); 0"),
        0.0
    );
    realm.enter(|s| s.run_jobs()).unwrap();
    assert_eq!(number(&mut realm, "v"), 3.0);

    heap_limit_ends_an_allocation_loop();
}

// Part of the one test above: it needs the jitless process. With the JIT on, this loop runs
// past the termination request and V8 aborts the process.
fn heap_limit_ends_an_allocation_loop() {
    const HOARD: &str = "(function () { const a = []; for (;;) a.push(new Array(1000).fill(0)); })()";

    let mut realm = <V8 as Runtime>::Realm::new(&RealmOptions {
        heap_limit: Some(32 * 1024 * 1024),
    })
    .unwrap();

    for _ in 0..3 {
        let ended = realm.enter(|s| match s.try_catch(|s| s.evaluate(HOARD, &ScriptOrigin::default())) {
            Err(Caught::Terminated(ended)) => Some(ended),
            _ => None,
        });
        assert_eq!(ended, Some(Ended::OutOfMemory));
        assert_eq!(number(&mut realm, "1 + 1"), 2.0);
    }
}
