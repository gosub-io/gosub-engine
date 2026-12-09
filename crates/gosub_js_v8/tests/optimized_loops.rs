//! Loops that V8 optimizes still see a termination request, from the terminator and from the
//! heap limit. With the JIT on, and with the host asking for Turboshaft's loop unrolling, which
//! the engine leaves out of the host's flags and turns off.
//!
//! Its own process: V8 is started once, with these flags.
#![allow(clippy::unwrap_used)]

use std::sync::mpsc;
use std::time::Duration;

use gosub_js::{Caught, Ended, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_v8::V8;

// fewer than 5000 elements: with Turboshaft's loop unrolling on, `fill` costs the enclosing
// loop its stack check
const SPIN: &str = "(function () { for (;;) new Array(1000).fill(0); })()";
const HOARD: &str = "(function () { const a = []; for (;;) a.push(new Array(1000).fill(0)); })()";

fn init() {
    // whichever test comes first starts V8
    <V8 as Runtime>::init(&ProcessOptions {
        flags: vec!["--turboshaft-loop-unrolling".to_owned()],
        ..ProcessOptions::default()
    });
}

fn ended(s: &mut <V8 as Runtime>::Scope<'_>, code: &str) -> Option<Ended> {
    match s.try_catch(|s| s.evaluate(code, &ScriptOrigin::default())) {
        Err(Caught::Terminated(ended)) => Some(ended),
        _ => None,
    }
}

#[test]
fn the_terminator_stops_an_optimized_loop() {
    init();
    let (terminator_tx, terminator_rx) = mpsc::channel();
    let (ended_tx, ended_rx) = mpsc::channel();
    // the realm on a thread of its own: a loop that is not stopped keeps that thread, not
    // this one
    std::thread::spawn(move || {
        let mut realm = <V8 as Runtime>::Realm::new(&RealmOptions::default()).unwrap();
        terminator_tx.send(realm.terminator()).unwrap();
        ended_tx.send(realm.enter(|s| ended(s, SPIN))).unwrap();
    });
    let terminator = terminator_rx.recv().unwrap();

    // long enough for V8 to replace the running loop with Turbofan code
    std::thread::sleep(Duration::from_secs(1));
    assert!(terminator.terminate());
    assert_eq!(
        ended_rx.recv_timeout(Duration::from_secs(10)),
        Ok(Some(Ended::Requested)),
        "the loop was not stopped"
    );
}

#[test]
fn the_heap_limit_ends_an_optimized_allocation_loop() {
    init();
    // big enough for the loop to be replaced with Turbofan code before it gets there
    let mut realm = <V8 as Runtime>::Realm::new(&RealmOptions {
        heap_limit: Some(32 * 1024 * 1024),
    })
    .unwrap();

    for _ in 0..3 {
        assert_eq!(realm.enter(|s| ended(s, HOARD)), Some(Ended::OutOfMemory));
        let two = realm.enter(|s| {
            let value = s.evaluate("1 + 1", &ScriptOrigin::default()).unwrap();
            s.number_value(value)
        });
        assert_eq!(two, Some(2.0));
    }
}
