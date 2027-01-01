//! WebIDL namespaces: a plain object of operations, with no instances and no receiver.
//!
//! `console` and `CSS` are namespaces. Their operations are called detached
//! (`const log = console.log; log("x")`), so they cannot find their state through `this`
//! as a class's members do. The state is the realm's instead: the host makes the
//! namespace object once per realm with [`Scope::new_namespace`](crate::Scope::new_namespace),
//! which keeps the data, and the operations reach it with
//! [`Scope::namespace`](crate::Scope::namespace).
//!
//! ```
//! use std::cell::Cell;
//!
//! use gosub_js::{Args, ErrorKind, JsResult, Member, Namespace, Runtime, Scope, Trace};
//!
//! pub struct Calls(Cell<u32>);
//!
//! // SAFETY: holds no `Traced`
//! unsafe impl<R: Runtime> Trace<R> for Calls {
//!     const SLOTS: bool = false;
//!
//!     fn trace(&self, _tracer: &mut R::Tracer<'_>) {}
//! }
//!
//! pub struct Counter;
//!
//! impl<R: Runtime> Namespace<R> for Counter {
//!     type Data = Calls;
//!     const NAME: &'static str = "counter";
//!     const MEMBERS: &'static [Member<R>] = &[Member::operation("tick", 0, tick::<R>)];
//! }
//!
//! fn tick<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
//!     let Some(calls) = s.namespace::<Counter>() else {
//!         return Err(s.throw_error(ErrorKind::TypeError, "counter: the namespace is not set up in this realm"));
//!     };
//!     calls.0.set(calls.0.get() + 1);
//!     Ok(s.undefined())
//! }
//! ```

use crate::class::Member;
use crate::gc::Trace;
use crate::Runtime;

/// A WebIDL namespace. Implemented by a marker type per namespace, whose `TypeId` is its
/// identity in a realm.
pub trait Namespace<R: Runtime>: 'static {
    /// The realm's state for the namespace. Kept by the realm from
    /// [`Scope::new_namespace`](crate::Scope::new_namespace) until the realm is dropped;
    /// `Drop` must not call JS.
    type Data: Trace<R> + 'static;

    /// The namespace's identifier, also what `Object.prototype.toString` shows.
    const NAME: &'static str;

    /// Operations, readonly attributes and constants, defined on the namespace object.
    /// An attribute with a setter is refused, as WebIDL has no writable namespace attribute;
    /// so is a member flagged `unforgeable`, which is not supported on a namespace.
    const MEMBERS: &'static [Member<R>] = &[];

    /// The object's prototype is a new empty object, whose prototype is `Object.prototype`,
    /// instead of `Object.prototype` itself. The Console Standard asks this of `console`, for
    /// historical web compatibility (section 1, "Namespace console").
    const EMPTY_PROTOTYPE: bool = false;
}
