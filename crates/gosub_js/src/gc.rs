//! Values that outlive their scope: traced slots for native data, roots for the host.
//!
//! Four cases, four answers:
//!
//! - **Native data holds a JS value** (a listener in its event target, a cached `style`
//!   object): a [`Traced`] slot in the data, reported by the class's [`Trace::trace`]. The
//!   value lives as long as the object whose data holds it, and a cycle through it (a
//!   listener that closes over its own target) is collected like any other.
//! - **The host holds a JS value outside any object** (a timer callback, a pending module
//!   load): a [`Root`]. It lives until the root is dropped. A promise's resolver, for a
//!   promise the host settles later, goes into a [`ResolverRoot`].
//! - **Native data needs to find a JS value without keeping it alive** (a document's
//!   wrappers by node): a [`Weak`]. The value goes when nothing else holds it.
//! - **A root inside native data is a bug**: the data's object would keep itself alive
//!   through it, and every cycle through it leaks until the realm goes. Namespace data is
//!   the exception: the realm keeps it until it goes anyway, so a root there adds no cycle.
//!   It still keeps its value alive: drop a root that is no longer needed.
//!
//! A slot is tied to the data it is made in. A new [`Traced`] is inert: the engine marks the
//! slots it finds in the data handed to [`Scope::new_instance`] (or
//! [`Scope::new_namespace`]),
//! and a store into a slot it did not mark does nothing. Slots added later go into a
//! [`TracedList`] or [`TracedMap`] of that data. Nothing else lets a marked slot leave the
//! data: a `RefCell` or `Rc` with a slot in it does not build (see [`Trace::SLOTS`]), and
//! `#[derive(Trace)]` refuses a type with a `Drop` impl.
//!
//! The collector runs on the realm's thread, at any engine call. So `trace` must not
//! allocate or call into JS. A `RefCell` holds no slot, so its `trace` borrows nothing, and
//! a binding may hold a mutable borrow of its data across an engine call.

// `Trace` and `Traced::mark` are unsafe: see their safety sections
#![allow(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::marker::PhantomPinned;
use std::pin::Pin;
use std::rc::Rc;

use crate::{DomString, Runtime, Scope};

/// One JS value (or none) held by native data. Reported to the collector by the data's
/// [`Trace::trace`]; written and read through
/// [`Scope::store`] and [`Scope::load`].
///
/// A `Traced` does not move once something is stored in it (SpiderMonkey's write barrier
/// remembers its address), so it is used pinned: native data holds it as
/// `Pin<Box<Traced<R>>>` ([`Traced::boxed`]). A slot belongs to the realm of the object
/// whose data holds it, from the moment the engine marks it ([`Scope::store`]).
///
/// A new slot is inert: a store into it does nothing, and a load gives `None`. It takes
/// values once the engine has marked it, which it does to every slot the data's
/// [`Trace::trace`] reports when the data is handed to
/// [`Scope::new_instance`] or [`Scope::new_namespace`]. A slot made anywhere else (alone, in
/// data that is never handed over, in a field that `#[derive(Trace)]` skips) stays inert,
/// so the collector never has to know about it.
pub struct Traced<R: Runtime> {
    slot: R::Slot,
    marked: Cell<bool>,
    _pinned: PhantomPinned,
}

impl<R: Runtime> Traced<R> {
    /// An empty, inert slot.
    pub fn new() -> Self {
        Self {
            slot: R::Slot::default(),
            marked: Cell::new(false),
            _pinned: PhantomPinned,
        }
    }

    /// An empty, inert slot on the heap.
    pub fn boxed() -> Pin<Box<Self>> {
        Box::pin(Self::new())
    }

    /// For engines: what the slot holds.
    pub fn slot(&self) -> &R::Slot {
        &self.slot
    }

    /// For engines: whether the slot takes stores. See [`Traced::mark`].
    pub fn is_marked(&self) -> bool {
        self.marked.get()
    }

    /// For engines: lets the slot take stores. Engines call it from their `Tracer` for every
    /// slot the data reports, once, in [`Scope::new_instance`] or [`Scope::new_namespace`],
    /// and tie the slot to the realm of that call there. [`TracedList`] and [`TracedMap`]
    /// call it for the slots they add; the engine ties such a slot at its first store,
    /// after the list or map has checked the scope's realm against its own marked slot.
    ///
    /// # Safety
    ///
    /// From now until it is dropped, the slot is part of native data that an engine object
    /// owns, and that data's [`Trace::trace`] reports it at every collection. A slot the
    /// collector is not told about is not kept up to date by it, and reading, writing or
    /// dropping it after a collection is undefined behaviour (on V8 a read or write uses a
    /// handle that was freed under it).
    pub unsafe fn mark(&self) {
        self.marked.set(true);
    }
}

impl<R: Runtime> Default for Traced<R> {
    fn default() -> Self {
        Self::new()
    }
}

/// Slots added to native data after it was handed to the engine: an event target's
/// listeners. [`push`](TracedList::push) makes a slot and stores into it;
/// [`remove`](TracedList::remove) drops it. No slot is handed out, so none leaves the list.
///
/// Like a slot, a list takes values only once the engine has marked it in
/// [`Scope::new_instance`] or [`Scope::new_namespace`]; before that, or in a field that
/// `#[derive(Trace)]` skips, `push` does nothing.
pub struct TracedList<R: Runtime> {
    /// Marked with the data; a slot pushed after that is marked too.
    anchor: Traced<R>,
    /// Mutably borrowed only around a `Vec` call, never across an engine call: `trace`
    /// borrows it too.
    slots: RefCell<Vec<Pin<Box<Traced<R>>>>>,
}

impl<R: Runtime> TracedList<R> {
    pub fn new() -> Self {
        Self {
            anchor: Traced::new(),
            slots: RefCell::new(Vec::new()),
        }
    }

    pub fn len(&self) -> usize {
        self.slots.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.borrow().is_empty()
    }

    /// Adds a slot holding `value` at the end. Does nothing when the list is not marked.
    pub fn push<'s>(&self, s: &mut R::Scope<'s>, value: R::Value<'s>) {
        if !self.anchor.is_marked() {
            return;
        }
        check_realm(s, &self.anchor);
        let slot = Traced::boxed();
        // SAFETY: the list is marked, so it is in data an engine object owns and its
        // `trace` reports every slot in it; the slot leaves the list only to be dropped
        unsafe { slot.mark() };
        self.slots.borrow_mut().push(slot);
        let slots = self.slots.borrow();
        if let Some(slot) = slots.last() {
            s.store(slot.as_ref(), Some(value));
        }
    }

    /// The value at `index`; `None` past the end, as for an empty slot.
    pub fn load<'s>(&self, s: &mut R::Scope<'s>, index: usize) -> Option<R::Value<'s>> {
        let slots = self.slots.borrow();
        let slot = slots.get(index)?;
        s.load(slot.as_ref())
    }

    /// Stores `value` (or nothing) over the slot at `index`. Does nothing past the end.
    pub fn set<'s>(&self, s: &mut R::Scope<'s>, index: usize, value: Option<R::Value<'s>>) {
        let slots = self.slots.borrow();
        if let Some(slot) = slots.get(index) {
            s.store(slot.as_ref(), value);
        }
    }

    /// Drops the slot at `index`, with what it holds; the slots after it move up. Does
    /// nothing past the end.
    pub fn remove(&self, index: usize) {
        let removed = {
            let mut slots = self.slots.borrow_mut();
            (index < slots.len()).then(|| slots.remove(index))
        };
        drop(removed);
    }
}

impl<R: Runtime> Default for TracedList<R> {
    fn default() -> Self {
        Self::new()
    }
}

/// Slots by key, added to native data after it was handed to the engine: a document's
/// wrappers by node. As [`TracedList`]: [`insert`](TracedMap::insert) makes a slot and
/// stores into it, [`remove`](TracedMap::remove) drops it, and nothing is stored before the
/// engine has marked the map.
pub struct TracedMap<K, R: Runtime> {
    /// Marked with the data; a slot inserted after that is marked too.
    anchor: Traced<R>,
    /// Mutably borrowed only around a map call, never across an engine call: `trace`
    /// borrows it too. The key's `hash`, `eq` and `drop` run inside that borrow, so a key
    /// that uses the map there panics.
    slots: RefCell<HashMap<K, Pin<Box<Traced<R>>>>>,
}

impl<K: Eq + Hash, R: Runtime> TracedMap<K, R> {
    pub fn new() -> Self {
        Self {
            anchor: Traced::new(),
            slots: RefCell::new(HashMap::new()),
        }
    }

    pub fn len(&self) -> usize {
        self.slots.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.borrow().is_empty()
    }

    /// Stores `value` under `key`, in a new slot or over the one there. Does nothing when
    /// the map is not marked.
    pub fn insert<'s>(&self, s: &mut R::Scope<'s>, key: K, value: R::Value<'s>) {
        if !self.anchor.is_marked() {
            return;
        }
        check_realm(s, &self.anchor);
        let slot: *const Traced<R> = {
            let mut slots = self.slots.borrow_mut();
            let slot = slots.entry(key).or_insert_with(|| {
                let slot = Traced::boxed();
                // SAFETY: the map is marked, so it is in data an engine object owns and its
                // `trace` reports every slot in it; the slot leaves the map only to be dropped
                unsafe { slot.mark() };
                slot
            });
            &**slot
        };
        let slots = self.slots.borrow();
        // SAFETY: the slot is boxed in the map, which `slots` keeps from changing until the
        // store is done; the box was pinned when it was made
        let slot = unsafe { Pin::new_unchecked(&*slot) };
        s.store(slot, Some(value));
        drop(slots);
    }

    /// The value under `key`; `None` when there is none.
    pub fn load<'s>(&self, s: &mut R::Scope<'s>, key: &K) -> Option<R::Value<'s>> {
        let slots = self.slots.borrow();
        let slot = slots.get(key)?;
        s.load(slot.as_ref())
    }

    /// Drops the slot under `key`, with what it holds.
    pub fn remove(&self, key: &K) {
        let removed = self.slots.borrow_mut().remove(key);
        drop(removed);
    }
}

impl<K: Eq + Hash, R: Runtime> Default for TracedMap<K, R> {
    fn default() -> Self {
        Self::new()
    }
}

/// A slot a list or map adds is new to the engine, which ties it to the realm of its first
/// store. Its anchor was tied to the data's realm when the engine marked it, so storing
/// nothing into the anchor first has the engine refuse `s` when it is of another realm.
fn check_realm<R: Runtime>(s: &mut R::Scope<'_>, anchor: &Traced<R>) {
    // SAFETY: the anchor is marked, so it is in data an engine object owns, which stays at
    // one address until it is dropped
    let anchor = unsafe { Pin::new_unchecked(anchor) };
    s.store(anchor, None);
}

/// A JS value kept alive by the host until the root is dropped. Made with
/// [`Scope::root`]. Not for native data other than a namespace's: see the module docs.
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

/// A JS value held without keeping it alive: a cache that must not decide what lives, such
/// as a document's wrappers by node. Made with [`Scope::weak`], read with
/// [`Scope::weak_value`], which gives `None` once the value is collected. Unlike a
/// [`Traced`] slot it needs no tracing, so it may sit anywhere in native data, a `RefCell`
/// included.
///
/// Engines: a weak may be dropped after its realm is gone, and that must be safe, as for
/// [`Root`].
pub struct Weak<R: Runtime> {
    slot: R::WeakSlot,
}

impl<R: Runtime> Weak<R> {
    /// For engines.
    pub fn from_slot(slot: R::WeakSlot) -> Self {
        Self { slot }
    }

    /// For engines.
    pub fn slot(&self) -> &R::WeakSlot {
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
/// and is called by the collector, which may happen at any engine call, and once by
/// [`Scope::new_instance`] or [`Scope::new_namespace`] to mark the slots. It must not
/// allocate, call JS, or skip a slot because a borrow is held.
///
/// Data with no JS values in it implements this with an empty body and `SLOTS = false`.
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
/// undefined behaviour. A slot the value owns stays in it: no `&self` method and no `Drop`
/// impl moves one out.
/// `SLOTS` is false only when the value holds no `Traced`. Data with no `Traced` in it
/// implements this with an empty body.
///
/// ```compile_fail,E0200
/// struct Data;
///
/// impl<R: gosub_js::Runtime> gosub_js::Trace<R> for Data {
///     fn trace(&self, _tracer: &mut R::Tracer<'_>) {}
/// }
/// ```
pub unsafe trait Trace<R: Runtime> {
    /// Whether the value can hold a [`Traced`]. A `RefCell` or `Rc` of a type that can does
    /// not build: a slot could leave the data through it (`borrow_mut().take()`, a clone of
    /// the `Rc` kept elsewhere). The check runs when the data's `trace` is compiled for an
    /// engine, which `new_instance` and `new_namespace` do, so `cargo check` does not report
    /// it, nor does a build of a library that only defines the data: the binary or test that
    /// uses it does.
    ///
    /// Because of it, `Trace` cannot be used as `dyn Trace`: native data that holds one of
    /// several types uses an enum.
    const SLOTS: bool = true;

    fn trace(&self, tracer: &mut R::Tracer<'_>);
}

// SAFETY, for the impls from here on: each reports every slot of what it holds (a map key
// is not reported, and the map's `Trace` makes no slot in one take stores), and the types
// without JS values hold no `Traced`.
unsafe impl<R: Runtime> Trace<R> for Traced<R> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        tracer.trace(self);
    }
}

unsafe impl<R: Runtime> Trace<R> for TracedList<R> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        tracer.trace(&self.anchor);
        for slot in self.slots.borrow().iter() {
            tracer.trace(slot);
        }
    }
}

/// Reports the slots only, so that any key type will do, as for `HashMap`.
unsafe impl<K, R: Runtime> Trace<R> for TracedMap<K, R> {
    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        tracer.trace(&self.anchor);
        for slot in self.slots.borrow().values() {
            tracer.trace(slot);
        }
    }
}

unsafe impl<R: Runtime, T: Trace<R>> Trace<R> for Option<T> {
    const SLOTS: bool = T::SLOTS;

    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        if let Some(value) = self {
            value.trace(tracer);
        }
    }
}

unsafe impl<R: Runtime, T: Trace<R>> Trace<R> for Vec<T> {
    const SLOTS: bool = T::SLOTS;

    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        for value in self {
            value.trace(tracer);
        }
    }
}

unsafe impl<R: Runtime, T: Trace<R>> Trace<R> for Box<T> {
    const SLOTS: bool = T::SLOTS;

    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        (**self).trace(tracer);
    }
}

unsafe impl<R: Runtime, T: Trace<R>> Trace<R> for Pin<Box<T>> {
    const SLOTS: bool = T::SLOTS;

    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        (**self).trace(tracer);
    }
}

/// Holds no slot: a clone of the `Rc` kept outside the data would keep the slot past the
/// data's object, unreported. A list of slots goes in a [`TracedList`] instead.
unsafe impl<R: Runtime, T: Trace<R>> Trace<R> for Rc<T> {
    // checked here, not in `trace`: a cell around this one reads it without tracing it
    const SLOTS: bool = {
        assert!(!T::SLOTS, "a Traced slot in an Rc can outlive its data");
        false
    };

    fn trace(&self, _tracer: &mut R::Tracer<'_>) {
        let _ = Self::SLOTS;
        // compiles `T::trace` without calling it, for the checks of `#[trace(no_slots)]`
        let _: fn(&T, &mut R::Tracer<'_>) = T::trace;
    }
}

/// Holds no slot: `borrow_mut()` would let one be moved out of the data (`take`, `pop`).
/// Slots added later go in a [`TracedList`] or [`TracedMap`]. With no slot to report, this
/// borrows nothing, so a mutable borrow held across an engine call is fine.
unsafe impl<R: Runtime, T: Trace<R>> Trace<R> for RefCell<T> {
    // checked here, not in `trace`: a cell around this one reads it without tracing it
    const SLOTS: bool = {
        assert!(
            !T::SLOTS,
            "a Traced slot in a RefCell can be moved out of its data: use a TracedList or TracedMap"
        );
        false
    };

    fn trace(&self, _tracer: &mut R::Tracer<'_>) {
        let _ = Self::SLOTS;
        // compiles `T::trace` without calling it, for the checks of `#[trace(no_slots)]`
        let _: fn(&T, &mut R::Tracer<'_>) = T::trace;
    }
}

/// Traces the values only, so that any key type will do (a `NodeId` from another crate,
/// which cannot implement `Trace` there). A slot in a key is never marked, so it stays
/// inert.
unsafe impl<R: Runtime, K, V: Trace<R>, S> Trace<R> for HashMap<K, V, S> {
    const SLOTS: bool = V::SLOTS;

    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        for value in self.values() {
            value.trace(tracer);
        }
    }
}

/// Traces the values only, as the `HashMap` impl does.
unsafe impl<R: Runtime, K, V: Trace<R>> Trace<R> for BTreeMap<K, V> {
    const SLOTS: bool = V::SLOTS;

    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        for value in self.values() {
            value.trace(tracer);
        }
    }
}

unsafe impl<R: Runtime, A: Trace<R>, B: Trace<R>> Trace<R> for (A, B) {
    const SLOTS: bool = A::SLOTS || B::SLOTS;

    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        self.0.trace(tracer);
        self.1.trace(tracer);
    }
}

/// Types that hold no JS value.
macro_rules! no_trace {
    ($($t:ty),* $(,)?) => {
        $(unsafe impl<R: Runtime> Trace<R> for $t {
            const SLOTS: bool = false;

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
    const SLOTS: bool = T::SLOTS;

    fn trace(&self, tracer: &mut R::Tracer<'_>) {
        self.get().trace(tracer);
    }
}
