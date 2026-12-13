//! What `Traced`, `Root` and `Tracer` hold on V8.

use std::cell::{Cell, UnsafeCell};

use gosub_js::Traced;

use crate::js::realm::broken;
use crate::js::V8;

/// The inside of a [`Traced`]: a `TracedReference`, reported to cppgc by the data that
/// holds it.
///
/// Written only through a scope (`Scope::store`), read by the scope and by the collector.
/// Both run on the realm's thread, and the collector does not run while a write is in
/// progress, so no two accesses overlap.
pub struct V8TracedSlot {
    reference: UnsafeCell<v8::TracedReference<v8::Value>>,
    /// The realm whose data holds the slot, 0 before it is known: set when `wrap` marks
    /// the slot, or by the first store into a slot a `TracedList` or `TracedMap` adds. Kept
    /// once the slot is emptied: the data is still traced by that realm only.
    realm: Cell<u64>,
}

impl Default for V8TracedSlot {
    fn default() -> Self {
        Self {
            reference: UnsafeCell::new(v8::TracedReference::empty()),
            realm: Cell::new(0),
        }
    }
}

impl V8TracedSlot {
    pub(crate) fn set(&self, scope: &v8::PinScope<'_, '_>, realm: u64, value: Option<v8::Local<'_, v8::Value>>) {
        self.tie(realm);
        // SAFETY: see the type: nothing else reads or writes the reference meanwhile.
        unsafe { (*self.reference.get()).reset(scope, value) }
    }

    /// Ties the slot to `realm`, or checks that it is tied to it already.
    pub(crate) fn tie(&self, realm: u64) {
        let current = self.realm.get();
        if current != 0 && current != realm {
            // the slot is traced by another realm's collector, and what it holds is in
            // that realm's isolate
            broken("a traced slot was stored to from another realm");
        }
        self.realm.set(realm);
    }

    /// `None` when empty, or tied to another realm.
    pub(crate) fn get<'s>(&self, scope: &v8::PinScope<'s, '_>, realm: u64) -> Option<v8::Local<'s, v8::Value>> {
        if self.realm.get() != realm {
            return None;
        }
        // SAFETY: as in `set`.
        unsafe { (*self.reference.get()).get(scope) }
    }
}

/// The inside of a [`Root`](gosub_js::Root): a `Global`, and the realm that made it.
pub struct V8RootSlot {
    pub(crate) realm: u64,
    pub(crate) value: v8::Global<v8::Value>,
}

/// The inside of a [`Weak`](gosub_js::Weak): a weak `Global`, and the realm that made it.
/// `v8::Weak` checks its isolate on drop, so one dropped after the realm is safe.
pub struct V8WeakSlot {
    pub(crate) realm: u64,
    pub(crate) value: v8::Weak<v8::Value>,
}

/// Given to [`Trace::trace`](gosub_js::Trace::trace), for one of two passes ([`Pass`]).
pub struct V8Tracer<'t>(pub(crate) Pass<'t>);

/// `Collect` reports the slots to the cppgc visitor while it marks. `Mark` is `wrap`'s pass
/// over the data that `new_instance` or `new_namespace` hands to an object: it marks each
/// slot ([`Traced::mark`]) and ties it to the realm of that object.
pub(crate) enum Pass<'t> {
    Collect(&'t mut v8::cppgc::Visitor),
    Mark(u64),
}

impl gosub_js::Tracer<V8> for V8Tracer<'_> {
    fn trace(&mut self, slot: &Traced<V8>) {
        match &mut self.0 {
            // SAFETY: the collector runs on the realm's thread and never inside a `set`.
            Pass::Collect(visitor) => visitor.trace(unsafe { &*slot.slot().reference.get() }),
            Pass::Mark(realm) => {
                slot.slot().tie(*realm);
                // SAFETY: only `wrap` marks, for the data it hands to the object, whose
                // `GarbageCollected::trace` reports the same slots
                unsafe { slot.mark() }
            }
        }
    }
}
