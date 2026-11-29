//! The collector traces and drops native data on the realm's thread only, also when the
//! platform has worker threads to mark and sweep on: `Trace` impls and drops borrow
//! `RefCell`s, which a concurrent marker or sweeper would race with.
//!
//! Its own process: V8 is started with worker threads here, and the collections are the
//! ones allocation pressure brings, not forced ones, which the other tests use.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::cell::RefCell;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::thread::ThreadId;

use gosub_js::{
    Args, Class, ErrorKind, JsResult, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin, Trace, Traced,
};
use gosub_js_v8::V8;

static REALM_THREAD: OnceLock<ThreadId> = OnceLock::new();
static TRACED: AtomicUsize = AtomicUsize::new(0);
static TRACED_ELSEWHERE: AtomicUsize = AtomicUsize::new(0);
static DROPPED: AtomicUsize = AtomicUsize::new(0);
static DROPPED_ELSEWHERE: AtomicUsize = AtomicUsize::new(0);

fn count(all: &AtomicUsize, elsewhere: &AtomicUsize) {
    all.fetch_add(1, Ordering::Relaxed);
    if REALM_THREAD.get() != Some(&std::thread::current().id()) {
        elsewhere.fetch_add(1, Ordering::Relaxed);
    }
}

struct Listeners<R: Runtime> {
    list: RefCell<Vec<Pin<Box<Traced<R>>>>>,
}

// SAFETY: reports its list, which holds every slot it has
unsafe impl<R: Runtime> Trace<R> for Listeners<R> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        count(&TRACED, &TRACED_ELSEWHERE);
        self.list.trace(tracer);
    }
}

impl<R: Runtime> Drop for Listeners<R> {
    fn drop(&mut self) {
        count(&DROPPED, &DROPPED_ELSEWHERE);
    }
}

struct Target;

impl<R: Runtime> Class<R> for Target {
    type Data = Listeners<R>;
    const NAME: &'static str = "Target";
}

/// `makeTarget(listener)`: a target with `listener` in its one slot.
fn make_target<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let target = s.new_instance::<Target>(Listeners {
        list: RefCell::new(Vec::new()),
    })?;
    let Some(listeners) = s.unwrap::<Target>(target) else {
        return Err(s.throw_error(ErrorKind::TypeError, "not a Target"));
    };
    // SAFETY: the slot is in the target's list before it is stored to, the list is reported
    // by `Listeners::trace`, and the slot never leaves it
    listeners.list.borrow_mut().push(unsafe { Traced::boxed() });
    let list = listeners.list.borrow();
    if let Some(slot) = list.last() {
        s.store(slot.as_ref(), Some(args.get(0)));
    }
    Ok(target.into())
}

fn check_collections_stay_on_the_realm_thread<R: Runtime>() {
    REALM_THREAD.set(std::thread::current().id()).unwrap();
    assert!(R::init(&ProcessOptions {
        jitless: true,
        single_threaded: false,
        flags: Vec::new(),
    }));
    let mut realm = R::Realm::new(&RealmOptions::default()).unwrap();
    realm.enter(|s| {
        let function = s.new_function("makeTarget", 1, make_target::<R>).unwrap();
        let global = s.global();
        s.set(global, "makeTarget", function.into()).unwrap();
        // every 10th target is kept, so that marking has data to trace
        let code = "globalThis.kept = [];
                    for (let i = 0; i < 1000000; i++) {
                        const t = makeTarget(() => i);
                        if (i % 10 === 0) kept.push(t);
                    }";
        let origin = ScriptOrigin {
            url: "pressure.js".to_owned(),
            ..Default::default()
        };
        if s.try_catch(|s| s.evaluate(code, &origin)).is_err() {
            panic!("the allocation loop threw");
        }
    });
    // the collections the loop brought, before the realm drops the rest
    let traced = TRACED.load(Ordering::Relaxed);
    let dropped = DROPPED.load(Ordering::Relaxed);
    assert!(traced > 0, "no collection traced any data");
    assert!(dropped > 0, "no collection dropped any data");
    drop(realm);

    let traced = TRACED.load(Ordering::Relaxed);
    let dropped = DROPPED.load(Ordering::Relaxed);
    let traced_elsewhere = TRACED_ELSEWHERE.load(Ordering::Relaxed);
    let dropped_elsewhere = DROPPED_ELSEWHERE.load(Ordering::Relaxed);
    assert_eq!(
        traced_elsewhere, 0,
        "{traced_elsewhere} of {traced} traces ran on another thread"
    );
    assert_eq!(
        dropped_elsewhere, 0,
        "{dropped_elsewhere} of {dropped} drops ran on another thread"
    );
}

#[test]
fn collections_stay_on_the_realm_thread() {
    check_collections_stay_on_the_realm_thread::<V8>();
}
