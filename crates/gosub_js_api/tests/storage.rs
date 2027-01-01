//! `Storage`, `localStorage` and `sessionStorage`, and `requestIdleCallback`, on V8.

// panics are how a test helper fails
#![allow(clippy::panic)]

use std::cell::RefCell;
use std::rc::Rc;

use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_api::storage::{self, Areas, Storage, StorageArea, StorageError};
use gosub_js_api::{dom_exception, timers, window};
use gosub_js_v8::V8;

fn realm() -> <V8 as Runtime>::Realm {
    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: Vec::new(),
    });
    match <V8 as Runtime>::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    }
}

fn origin() -> ScriptOrigin {
    ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    }
}

/// An area two realms can share, as two loads of a page share the engine's.
#[derive(Clone, Default)]
struct Shared(Rc<RefCell<Storage>>);

impl StorageArea for Shared {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn key(&self, index: usize) -> Option<String> {
        StorageArea::key(&*self.0, index)
    }
    fn get_item(&self, key: &str) -> Option<String> {
        StorageArea::get_item(&*self.0, key)
    }
    fn set_item(&self, key: &str, value: &str) -> Result<(), StorageError> {
        StorageArea::set_item(&*self.0, key, value)
    }
    fn remove_item(&self, key: &str) {
        StorageArea::remove_item(&*self.0, key);
    }
    fn clear(&self) {
        StorageArea::clear(&*self.0);
    }
}

fn areas(local: &Shared, session: &Shared) -> Areas {
    Areas {
        local: Box::new(local.clone()),
        session: Box::new(session.clone()),
    }
}

/// Each script is true on a realm with storage over `areas`.
fn check(areas: Option<Areas>, scripts: &[&str]) {
    realm().enter(|s| {
        let installed = s.try_catch(|s| {
            dom_exception::install::<V8>(s)?;
            storage::install::<V8>(s, areas)
        });
        if installed.is_err() {
            panic!("install failed");
        }
        for script in scripts {
            match s.try_catch(|s| s.evaluate(script, &origin())) {
                Ok(value) => assert!(s.to_boolean(value), "{script}"),
                Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
                Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
            }
        }
    });
}

#[test]
fn local_storage_keeps_items() {
    let (local, session) = (Shared::default(), Shared::default());
    check(
        Some(areas(&local, &session)),
        &[
            "localStorage instanceof Storage",
            "localStorage.getItem('a') === null",
            "localStorage.setItem('a', 1); localStorage.getItem('a') === '1'",
            "localStorage.setItem('b', 'two'); localStorage.length === 2",
            "localStorage.key(0) === 'a' && localStorage.key(1) === 'b' && localStorage.key(2) === null",
            "localStorage.removeItem('a'); localStorage.getItem('a') === null && localStorage.length === 1",
            "localStorage.clear(); localStorage.length === 0",
            "localStorage.setItem('kept', 'yes'); true",
        ],
    );
    assert_eq!(local.0.borrow().get_item("kept"), Some("yes"));
    assert!(session.0.borrow().is_empty(), "localStorage wrote to the session area");
}

#[test]
fn session_storage_is_its_own_area() {
    let (local, session) = (Shared::default(), Shared::default());
    check(
        Some(areas(&local, &session)),
        &[
            "sessionStorage instanceof Storage && sessionStorage !== localStorage",
            "sessionStorage.setItem('k', 'v'); sessionStorage.getItem('k') === 'v'",
            "localStorage.getItem('k') === null",
        ],
    );
    assert_eq!(session.0.borrow().get_item("k"), Some("v"));
}

/// A second realm over the same area, as a reload gets, reads what the first wrote.
#[test]
fn items_outlive_the_realm_that_wrote_them() {
    let (local, session) = (Shared::default(), Shared::default());
    check(
        Some(areas(&local, &session)),
        &["localStorage.setItem('visits', '1'); true"],
    );
    check(
        Some(areas(&local, &session)),
        &["localStorage.getItem('visits') === '1'"],
    );
}

#[test]
fn a_set_past_the_quota_throws_quota_exceeded_error() {
    let local = Shared(Rc::new(RefCell::new(Storage::with_quota(4))));
    check(
        Some(areas(&local, &Shared::default())),
        &[
            "localStorage.setItem('ab', 'cd'); true",
            "try { localStorage.setItem('e', 'f'); false } \
             catch (e) { e instanceof DOMException && e.name === 'QuotaExceededError' }",
            "localStorage.getItem('e') === null && localStorage.getItem('ab') === 'cd'",
        ],
    );
}

/// HTML 12.2.2: a document with an opaque origin gets no storage.
#[test]
fn without_areas_storage_throws_security_error() {
    check(
        None,
        &[
            "typeof Storage === 'function'",
            "'localStorage' in globalThis",
            "try { localStorage; false } \
             catch (e) { e instanceof DOMException && e.name === 'SecurityError' }",
            "try { sessionStorage.getItem('a'); false } \
             catch (e) { e instanceof DOMException && e.name === 'SecurityError' }",
        ],
    );
}

#[test]
fn keys_are_named_properties() {
    let (local, session) = (Shared::default(), Shared::default());
    check(
        Some(areas(&local, &session)),
        &[
            "localStorage.prop = 5; localStorage['with space'] = 'x'; true",
            "localStorage.getItem('prop') === '5' && localStorage.prop === '5' && 'prop' in localStorage",
            "Object.keys(localStorage).sort().join() === 'prop,with space' && localStorage.length === 2",
            "delete localStorage.prop && localStorage.getItem('prop') === null && !('prop' in localStorage)",
            "sessionStorage.s = 1; sessionStorage.getItem('s') === '1' && localStorage.s === undefined",
        ],
    );
    assert_eq!(StorageArea::get_item(&*local.0, "with space"), Some("x".to_owned()));
}

#[test]
fn a_key_named_like_a_member_does_not_hide_it() {
    check(
        Some(areas(&Shared::default(), &Shared::default())),
        &[
            "localStorage.setItem('getItem', 'a'); localStorage.setItem('length', 'b'); true",
            "typeof localStorage.getItem === 'function' && localStorage.length === 2",
            "localStorage.getItem('length') === 'b'",
        ],
    );
}

#[test]
fn storage_is_not_a_constructor() {
    check(
        Some(areas(&Shared::default(), &Shared::default())),
        &["try { new Storage(); false } catch (e) { e instanceof TypeError }"],
    );
}

/// Runs the virtual clock's timers until none is left.
fn run_timers(s: &mut <V8 as Runtime>::Scope<'_>) {
    loop {
        match timers::run_next::<V8>(s, |s| s.run_jobs()) {
            Ok(true) => {}
            Ok(false) => break,
            Err(ended) => panic!("run_next: {ended}"),
        }
    }
}

#[test]
fn an_idle_callback_runs_as_a_task_and_can_be_canceled() {
    realm().enter(|s| {
        let installed = s.try_catch(|s| {
            window::install_performance::<V8>(s)?;
            timers::install::<V8>(s)?;
            window::install_idle_callbacks::<V8>(s)
        });
        if installed.is_err() {
            panic!("install failed");
        }
        let script = "globalThis.seen = [];
            requestIdleCallback(function (deadline) {
                seen.push(deadline.didTimeout === false
                    && deadline.timeRemaining() > 0 && deadline.timeRemaining() <= 50);
            });
            const gone = requestIdleCallback(function () { seen.push('canceled ran'); });
            cancelIdleCallback(gone);
            seen.push('sync');
            typeof gone === 'number'";
        match s.try_catch(|s| s.evaluate(script, &origin())) {
            Ok(value) => assert!(s.to_boolean(value)),
            Err(e) => panic!("{}", caught(e)),
        }
        run_timers(s);
        match s.try_catch(|s| {
            let value = s.evaluate("seen.join()", &origin())?;
            s.to_string(value)
        }) {
            Ok(seen) => assert_eq!(seen, "sync,true"),
            Err(e) => panic!("{}", caught(e)),
        }
        let refused = s.try_catch(|s| s.evaluate("requestIdleCallback(1)", &origin()));
        assert!(
            matches!(refused, Err(Caught::Exception { .. })),
            "a callback that is not a function"
        );
    });
}

fn caught(caught: Caught<'_, V8>) -> String {
    match caught {
        Caught::Exception { message, .. } => message,
        Caught::Terminated(ended) => ended.to_string(),
    }
}
