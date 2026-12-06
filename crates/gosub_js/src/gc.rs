//! Values that outlive their scope: traced slots for native data, roots for the host.
//!
//! Three cases, three answers:
//!
//! - **Native data holds a JS value** (a listener in its event target, a cached `style`
//!   object): a [`Traced`] slot in the data, reported by the class's [`Trace::trace`]. The
//!   value lives as long as the object whose data holds it, and a cycle through it (a
//!   listener that closes over its own target) is collected like any other.
//! - **The host holds a JS value outside any object** (a timer callback, a pending module
//!   load): a [`Root`]. It lives until the root is dropped. A promise's resolver, for a
//!   promise the host settles later, goes into a [`ResolverRoot`].
//! - **A root inside native data is a bug**: the data's object would keep itself alive
//!   through it, and every cycle through it leaks until the realm goes. Namespace data is
//!   the exception: the realm keeps it until it goes anyway, so a root there (`console`'s
//!   original `String`) adds no cycle. It still keeps its value alive: drop a root that is
//!   no longer needed.
//!
//! The collector runs on the realm's thread, at any engine call. So `trace` must not
//! allocate or call into JS, and a binding never holds a mutable `RefCell` borrow of its
//! data across an engine call: `trace` borrows the same data, and that `borrow()` panics
//! inside the collector's callback, where a panic cannot unwind, so the process aborts. A
//! shared borrow is fine (`s.store(list.borrow()[i].as_ref(), ...)`).

// `Trace` and the constructors of `Traced` are unsafe: see their safety sections
#![allow(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::marker::PhantomPinned;
use std::pin::Pin;
use std::rc::Rc;

use crate::{DomString, Runtime};

/// One JS value (or none) held by native data. Reported to the collector by the data's
/// [`Trace::trace`]; written and read through
/// [`Scope::store`](crate::Scope::store) and [`Scope::load`](crate::Scope::load).
///
/// A `Traced` does not move once something is stored in it (SpiderMonkey's write barrier
/// remembers its address), so it is used pinned: native data holds it as
/// `Pin<Box<Traced<R>>>` ([`Traced::boxed`]), alone or in a list. A slot holding a value
/// belongs to the realm that stored it ([`Scope::store`](crate::Scope::store)).
///
/// Making one is `unsafe`: a slot the collector is not told about is not kept up to date
/// by it, and reading, writing or dropping it after a collection is undefined behaviour
/// (on V8 a read or write uses a handle that was freed under it). See the safety sections
/// of [`Traced::new`] and [`Trace`].
pub struct Traced<R: Runtime> {
    slot: R::Slot,
    _pinned: PhantomPinned,
}

impl<R: Runtime> Traced<R> {
    /// An empty slot.
    ///
    /// # Safety
    ///
    /// From the first [`Scope::store`](crate::Scope::store) into it until it is dropped, the
    /// slot is part of native data that an engine object owns
    /// ([`Scope::new_instance`](crate::Scope::new_instance)), and that data's
    /// [`Trace::trace`] reports it at every collection. So it is not stored to before the
    /// data is handed to the engine, and it does not outlive the data: a
    /// `Pin<Box<Traced<R>>>` removed from a list is dropped, not kept, and data shared
    /// through an `Rc` keeps no clone outside the engine's object.
    /// Nor is it part of a map key: the `Trace` of `HashMap` and `BTreeMap` reports only the
    /// values. Nor is it in a field that `#[derive(Trace)]` skips (`#[trace(skip)]`).
    ///
    /// Like [`Pin::new_unchecked`], this is a promise about what later code does with the
    /// slot, not only about this call.
    ///
    /// ```compile_fail,E0133
    /// fn slot<R: gosub_js::Runtime>() {
    ///     let _ = gosub_js::Traced::<R>::boxed();
    /// }
    /// ```
    pub unsafe fn new() -> Self {
        Self {
            slot: R::Slot::default(),
            _pinned: PhantomPinned,
        }
    }

    /// An empty slot on the heap, for lists.
    ///
    /// # Safety
    ///
    /// As for [`Traced::new`].
    pub unsafe fn boxed() -> Pin<Box<Self>> {
        // SAFETY: the caller's promise is the same
        Box::pin(unsafe { Self::new() })
    }

    /// For engines: what the slot holds.
    pub fn slot(&self) -> &R::Slot {
        &self.slot
    }
}

/// A JS value kept alive by the host until the root is dropped. Made with
/// [`Scope::root`](crate::Scope::root). Not for native data other than a namespace's: see
/// the module docs.
///
/// Engines: a root may be dropped after its realm is gone, and that must be safe (V8's
/// `Global` checks its isolate handle on drop).
pub struct Root<R: Runtime> {
    slot: R::RootSlot,
}

impl<R: Runtime> Root<R> {
    /// For engines.
    pub fn from_slot(slot: R::RootSlot) -> Self {
        Self { slot }
    }

    /// For engines.
    pub fn slot(&self) -> &R::RootSlot {
        &self.slot
    }
}

/// A promise's resolver, kept by the host until the root is dropped, so that a later task
/// can settle the promise (a fetch, a timer). Made with
/// [`Scope::root_resolver`](crate::Scope::root_resolver) from a resolver of
/// [`Scope::new_promise`](crate::Scope::new_promise). Not for native data, as for [`Root`].
pub struct ResolverRoot<R: Runtime> {
    root: Root<R>,
}

impl<R: Runtime> ResolverRoot<R> {
    /// For engines.
    ///
    /// # Safety
    ///
    /// `root` holds a resolver, rooted by the engine's `Scope::root_resolver`: the engine
    /// reads it back as one without checking.
    pub unsafe fn from_root(root: Root<R>) -> Self {
        Self { root }
    }

    /// For engines.
    pub fn root(&self) -> &Root<R> {
        &self.root
    }
}

/// Reports what the collector has to keep alive.
///
/// Engines: given to [`Trace::trace`] while marking. V8: a wrapper around the cppgc
/// `Visitor`; SpiderMonkey: around the `JSTracer`, calling `JS::TraceEdge`.
pub trait Tracer<R: Runtime> {
    fn trace(&mut self, slot: &Traced<R>);
}

/// Native data that holds JS values. `trace` reports every [`Traced`] slot the data owns,
/// and is called by the collector, which may happen at any engine call. It must not
/// allocate, call JS, or skip a slot because a borrow is held.
///
/// Data with no JS values in it implements this with an empty body.
///
/// Bindings derive it: `#[derive(Trace)]` from `gosub_js_macros` reports every field, so
/// no `unsafe impl` is written for the usual case.
///
/// Engines: call it from the class's trace hook (V8: `GarbageCollected::trace` of the cppgc
/// object holding the data; SpiderMonkey: `JSClassOps::trace`).
///
/// # Safety
///
/// `trace` reports every [`Traced`] the value owns, at every call, without exception: a
/// slot it leaves out is not kept up to date by the collector, and using it afterwards is
/// undefined behaviour. Data with no `Traced` in it implements this with an empty body.
///
/// ```compile_fail,E0200
/// struct Data;
///
/// impl<R: gosub_js::Runtime> gosub_js::Trace<R> for Data {
///     fn trace(&self, _tracer: &mut R::Tracer<'_>) {}
/// }
/// ```
pub unsafe trait Trace<R: Runtime> {
    fn trace(&self, tracer: &mut R::Tracer<'_>);
}

// SAFETY, for the impls from here on: each reports every slot of what it holds (a map key
// holds none, by the contract of `Traced::new`), and the types without JS values hold no
// `Traced`.
unsafe impl<R: Runtime> Trace<R> for Traced<R> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        tracer.trace(self);
    }
}

unsafe impl<R: Runtime, T: Trace<R>> Trace<R> for Option<T> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        if let Some(value) = self {
            value.trace(tracer);
        }
    }
}

unsafe impl<R: Runtime, T: Trace<R>> Trace<R> for Vec<T> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        for value in self {
            value.trace(tracer);
        }
    }
}

unsafe impl<R: Runtime, T: Trace<R> + ?Sized> Trace<R> for Box<T> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        (**self).trace(tracer);
    }
}

unsafe impl<R: Runtime, T: Trace<R> + ?Sized> Trace<R> for Pin<Box<T>> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        (**self).trace(tracer);
    }
}

unsafe impl<R: Runtime, T: Trace<R> + ?Sized> Trace<R> for Rc<T> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        (**self).trace(tracer);
    }
}

/// Borrows the data. A binding never holds a mutable borrow across an engine call; if one
/// does, this `borrow()` panics in the collector's callback and the process aborts.
unsafe impl<R: Runtime, T: Trace<R> + ?Sized> Trace<R> for RefCell<T> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        self.borrow().trace(tracer);
    }
}

/// Traces the values only, so that any key type will do (a `NodeId` from another crate,
/// which cannot implement `Trace` there). A key holds no `Traced`: see [`Traced::new`].
unsafe impl<R: Runtime, K, V: Trace<R>, S> Trace<R> for HashMap<K, V, S> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        for value in self.values() {
            value.trace(tracer);
        }
    }
}

/// Traces the values only, as the `HashMap` impl does.
unsafe impl<R: Runtime, K, V: Trace<R>> Trace<R> for BTreeMap<K, V> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        for value in self.values() {
            value.trace(tracer);
        }
    }
}

unsafe impl<R: Runtime, A: Trace<R>, B: Trace<R>> Trace<R> for (A, B) {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        self.0.trace(tracer);
        self.1.trace(tracer);
    }
}

/// Types that hold no JS value.
macro_rules! no_trace {
    ($($t:ty),* $(,)?) => {
        $(unsafe impl<R: Runtime> Trace<R> for $t {
            fn trace(&self, _tracer: &mut R::Tracer<'_>) {}
        })*
    };
}

no_trace!(
    (),
    bool,
    u8,
    u16,
    u32,
    u64,
    usize,
    i8,
    i16,
    i32,
    i64,
    isize,
    f32,
    f64,
    char,
    String,
    DomString,
    &'static str
);

unsafe impl<R: Runtime, T: Copy + Trace<R>> Trace<R> for Cell<T> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        self.get().trace(tracer);
    }
}
