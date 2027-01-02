//! Native functions: Rust called from JS.

use crate::error::JsResult;
use crate::Runtime;

/// A function JS can call: a method, an attribute getter or setter, a constructor, or a
/// free function ([`Scope::new_function`](crate::Scope::new_function)).
///
/// A plain function, never a closure: what a closure captured would be invisible to the
/// collector. State belongs in the receiver's native data
/// ([`Scope::unwrap`](crate::Scope::unwrap)).
///
/// Returning `Err` passes the pending exception on to the caller. A getter's or method's
/// `Ok` value is what JS sees; a setter's is ignored (return `undefined`).
pub type NativeFn<R> = for<'s> fn(&mut <R as Runtime>::Scope<'s>, &Args<'s, R>) -> JsResult<<R as Runtime>::Value<'s>>;

/// The arguments of a native call: the receiver, the arguments, and `new.target`.
///
/// A concrete type over the engine's [`RawArgs`], not the engine's type itself: a
/// higher-ranked `fn` type such as [`NativeFn`] needs `'s` in an input type that is not an
/// associated type, or the compiler cannot tie the result's `'s` to the inputs.
pub struct Args<'s, R: Runtime> {
    raw: R::Args<'s>,
}

impl<'s, R: Runtime> Args<'s, R> {
    /// For engines.
    pub fn new(raw: R::Args<'s>) -> Self {
        Self { raw }
    }

    /// For engines.
    pub fn raw(&self) -> &R::Args<'s> {
        &self.raw
    }

    /// The receiver. An engine may convert it as for a sloppy-mode function: V8 does, so
    /// `undefined` and `null` come as the global object and a primitive as its wrapper.
    /// [`Scope::unwrap`](crate::Scope::unwrap) refuses those as any other wrong receiver.
    /// For an indexed or named property callback, the object whose property it is.
    pub fn this(&self) -> R::Value<'s> {
        self.raw.this()
    }

    pub fn len(&self) -> usize {
        self.raw.count()
    }

    pub fn is_empty(&self) -> bool {
        self.raw.count() == 0
    }

    /// Argument `index`, or `undefined` when there are fewer.
    pub fn get(&self, index: usize) -> R::Value<'s> {
        self.raw.get(index)
    }

    /// The constructor `new` was called on, in a construct call; `None` otherwise.
    pub fn new_target(&self) -> Option<R::Object<'s>> {
        self.raw.new_target()
    }
}

/// What an engine provides for [`Args`].
///
/// Engines: V8 `FunctionCallbackArguments`, or a property callback's arguments for an
/// accessor or interceptor (a setter's value is argument 0); SpiderMonkey `CallArgs`.
pub trait RawArgs<'s, R: Runtime> {
    fn this(&self) -> R::Value<'s>;
    fn count(&self) -> usize;
    /// `undefined` past the last argument.
    fn get(&self, index: usize) -> R::Value<'s>;
    fn new_target(&self) -> Option<R::Object<'s>>;
}
