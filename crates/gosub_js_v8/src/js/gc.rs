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
    /// The realm that first stored to the slot, 0 before that. Kept once the slot is
    /// emptied: the data that holds the slot is still traced by that realm only.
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
        let current = self.realm.get();
        if current != 0 && current != realm {
            // the slot is traced by another realm's collector, and what it holds is in
            // that realm's isolate
            broken("a traced slot was stored to from another realm");
        }
        self.realm.set(realm);
        // SAFETY: see the type: nothing else reads or writes the reference meanwhile.
        unsafe { (*self.reference.get()).reset(scope, value) }
    }

    /// `None` when empty, or stored to in another realm.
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

/// Reports traced slots to the cppgc visitor while it marks. Without a visitor, it marks
/// the slots of data that `new_instance` or `new_namespace` is wrapping instead
/// ([`Traced::mark`]).
pub struct V8Tracer<'t>(pub(crate) Option<&'t mut v8::cppgc::Visitor>);

impl gosub_js::Tracer<V8> for V8Tracer<'_> {
    fn trace(&mut self, slot: &Traced<V8>) {
        match &mut self.0 {
            // SAFETY: the collector runs on the realm's thread and never inside a `set`.
            Some(visitor) => visitor.trace(unsafe { &*slot.slot().reference.get() }),
            // SAFETY: only `wrap` makes a tracer without a visitor, for the data it
            // hands to the object, whose `GarbageCollected::trace` reports the same slots
            None => unsafe { slot.mark() },
        }
    }
}
