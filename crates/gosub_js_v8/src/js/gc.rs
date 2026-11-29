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
    /// The realm whose isolate the reference is in, 0 while empty.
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
            // the reference belongs to another isolate, which this one cannot reset
            broken("a traced slot was stored to from another realm");
        }
        self.realm.set(if value.is_some() { realm } else { 0 });
        // SAFETY: see the type: nothing else reads or writes the reference meanwhile.
        unsafe { (*self.reference.get()).reset(scope, value) }
    }

    /// `None` when empty, or set in another realm.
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

/// Reports traced slots to the cppgc visitor while it marks.
pub struct V8Tracer<'t>(pub(crate) &'t mut v8::cppgc::Visitor);

impl gosub_js::Tracer<V8> for V8Tracer<'_> {
    fn trace(&mut self, slot: &Traced<V8>) {
        // SAFETY: the collector runs on the realm's thread and never inside a `set`.
        self.0.trace(unsafe { &*slot.slot().reference.get() });
    }
}
