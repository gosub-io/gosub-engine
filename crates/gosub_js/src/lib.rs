//! The traits JavaScript bindings are written against, once, for any engine.
//!
//! A binding (a DOM interface, a Web API) is generic over a runtime `R: Runtime` and is
//! monomorphised per engine: nothing here is `dyn`, and no engine type appears. An engine
//! crate (`gosub_js_v8`) implements the traits; the `Engines:` paragraphs say how each part
//! maps onto V8 and SpiderMonkey.
//!
//! The model in brief:
//!
//! - **Handles are scoped.** A JS value in Rust is a `Copy` handle such as
//!   [`Runtime::Value`], valid while the [`Scope`] that made it is. See [`runtime`].
//! - **A value kept past its scope is traced or rooted.** Native data holds it in a
//!   [`Traced`] slot and reports it from [`Trace::trace`]; the host holds it in a [`Root`].
//!   See [`gc`].
//! - **Native data sits behind a class.** A [`Class`] is a static description; members are
//!   defined once per realm on the prototype. See [`class`].
//! - **A namespace keeps its data in the realm.** A [`Namespace`] (`console`) has no
//!   instances; its operations reach the realm's data. See [`namespace`].
//! - **Exceptions stay in the engine.** A failed call returns `Err(`[`Thrown`]`)`, passed on
//!   with `?`; [`Scope::try_catch`] says what it was. See [`error`].
//! - **Natives are plain functions**, [`NativeFn`], given the scope and their [`Args`]: no
//!   closures, so nothing a native holds can hide from the collector.
//!
//! What an engine must provide is said on each trait, under "Engines".

pub mod class;
pub mod control;
pub mod convert;
pub mod error;
pub mod fast;
pub mod gc;
pub mod namespace;
pub mod native;
pub mod runtime;

pub use class::{
    class_info, upcast, Class, ClassInfo, Constant, Constructor, Embeds, IndexedProps, Intrinsic, Member, MemberFlags,
    NamedProps, Upcast,
};
pub use control::{ProcessOptions, RealmOptions, ScriptKind, ScriptOrigin, Terminator};
pub use convert::{FromJs, IntoJs};
pub use error::{Caught, Ended, ErrorKind, InitError, JsResult, Position, Thrown, Uncaught};
pub use fast::{FastPath, FastType};
pub use gc::{ResolverRoot, Root, Trace, Traced, TracedList, TracedMap, Tracer, Weak};
pub use gosub_shared::dom_string::DomString;
pub use namespace::Namespace;
pub use native::{Args, NativeFn, RawArgs};
pub use runtime::{Accessor, Import, ObjectClass, PropertyFlags, Realm, Runtime, Scope, ValueKind, WellKnownSymbol};

#[cfg(test)]
mod tests;
