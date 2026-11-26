//! What `Traced`, `Root` and `Tracer` hold on V8.

use std::cell::UnsafeCell;

use gosub_js::Traced;

use crate::js::V8;

/// The inside of a [`Traced`]: a `TracedReference`, reported to cppgc by the data that
/// holds it.
///
/// Written only through a scope (`Scope::store`), read by the scope and by the collector.
/// Both run on the realm's thread, and the collector does not run while a write is in
/// progress, so no two accesses overlap.
pub struct V8TracedSlot(UnsafeCell<v8::TracedReference<v8::Value>>);

impl Default for V8TracedSlot {
    fn default() -> Self {
        Self(UnsafeCell::new(v8::TracedReference::empty()))
    }
}

impl V8TracedSlot {
    pub(crate) fn set(&self, scope: &v8::PinScope<'_, '_>, value: Option<v8::Local<'_, v8::Value>>) {
        // SAFETY: see the type: nothing else reads or writes the reference meanwhile.
        unsafe { (*self.0.get()).reset(scope, value) }
    }

    pub(crate) fn get<'s>(&self, scope: &v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::Value>> {
        // SAFETY: as in `set`.
        unsafe { (*self.0.get()).get(scope) }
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
        self.0.trace(unsafe { &*slot.slot().0.get() });
    }
}
