//! Native classes: JS objects backed by Rust data, with members on a shared prototype.
//!
//! A class is a type implementing [`Class`]: a name, an optional parent (a class, or a
//! built-in prototype such as `Error.prototype`), and tables of members. The engine makes
//! its prototype once per realm, on first use, and defines the members on it: an instance
//! costs nothing per property. The words follow WebIDL (attribute, operation, constant), so
//! that the macros can say what the spec says.
//!
//! ```
//! use gosub_js::{Args, Class, ErrorKind, JsResult, Member, Runtime, Scope, Trace};
//!
//! /// The data every instance of `Counter` carries.
//! pub struct CounterData {
//!     count: std::cell::Cell<u32>,
//! }
//!
//! // SAFETY: holds no `Traced`
//! unsafe impl<R: Runtime> Trace<R> for CounterData {
//!     const SLOTS: bool = false;
//!
//!     fn trace(&self, _tracer: &mut R::Tracer<'_>) {}
//! }
//!
//! pub struct Counter;
//!
//! impl<R: Runtime> Class<R> for Counter {
//!     type Data = CounterData;
//!     const NAME: &'static str = "Counter";
//!     const MEMBERS: &'static [Member<R>] = &[
//!         Member::operation("increment", 0, increment::<R>),
//!         Member::readonly_attribute("count", count::<R>),
//!     ];
//! }
//!
//! fn this<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<&'s CounterData> {
//!     let this = args.this();
//!     match s.as_object(this).and_then(|o| s.unwrap::<Counter>(o)) {
//!         Some(data) => Ok(data),
//!         None => Err(s.throw_error(ErrorKind::TypeError, "Illegal invocation")),
//!     }
//! }
//!
//! fn increment<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
//!     let data = this::<R>(s, args)?;
//!     data.count.set(data.count.get() + 1);
//!     Ok(s.undefined())
//! }
//!
//! fn count<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
//!     let data = this::<R>(s, args)?;
//!     Ok(s.number(f64::from(data.count.get())))
//! }
//! ```

use std::any::{Any, TypeId};

use crate::error::JsResult;
use crate::fast::FastPath;
use crate::gc::Trace;
use crate::native::{Args, NativeFn};
use crate::{DomString, Runtime};

/// A native class. Implemented by a marker type per class (`struct Element;`), whose
/// `TypeId` is the class's identity.
///
/// **A class's data is its parent's, or holds it.** `Node`, `Element`, `HTMLElement` all
/// carry the same data (a reference into the document); what differs is the prototype.
/// A class whose data holds its parent's instead (a node's holding an event target's) says
/// so with [`UPCAST`](Class::UPCAST).
/// [`Scope::unwrap::<C>`](crate::Scope::unwrap) hands out `&C::Data` for an instance of `C`
/// or of any class that extends it: the instance's own data, or the part of it that is
/// `C`'s.
///
/// Rust cannot say that `Data` is the parent's, so engines check it, and a mismatch must
/// never reach the cast in `unwrap`. Engines: compare [`ClassInfo::data`] with the parent's
/// when the class is set up, and refuse a class with other data and no `UPCAST`: no
/// prototype and no instance, and an error from the call that needed it (V8 throws a
/// `TypeError` from `new_instance` or `constructor`). `unwrap` compares the data type it
/// ends at with `C::Data` as well and gives `None` when they differ.
///
/// The data is reached as `&Data`, never `&mut`: JS can call back into a binding while it
/// runs. Mutable parts use `Cell` or `RefCell`.
pub trait Class<R: Runtime>: 'static {
    /// What each instance carries. Dropped by the engine when the instance is collected or
    /// the realm goes; `Drop` must not call JS and may run late.
    type Data: Trace<R> + 'static;

    /// The class name: the constructor's `name`, and what `Object.prototype.toString` shows.
    const NAME: &'static str;

    /// The class this one extends: `Some(class_info::<R, Node>)`. Its `Data` must be this
    /// class's `Data`, or be held by it with [`UPCAST`](Class::UPCAST) set; the engine
    /// refuses the class otherwise (see the trait docs).
    const PARENT: Option<fn() -> ClassInfo<R>> = None;

    /// How to reach the parent's data in this class's, for a class whose `Data` is not its
    /// parent's: `Some(upcast::<R, Self, Parent>)`. Ignored when the data is the parent's.
    /// One that does not lead to the parent's data is not refused, as no engine can tell
    /// before it has an instance: `unwrap` as the parent then gives `None`, so the instance
    /// is the parent's by its prototype only and the parent's members refuse it.
    const UPCAST: Option<Upcast> = None;

    /// The built-in prototype this class's prototype inherits from, for a class without a
    /// `PARENT`: `Some(Intrinsic::Error)` for DOMException. The engine takes it from the
    /// realm itself when it sets the class up, never from anything a page can replace. With a
    /// `PARENT` it is ignored: the prototype inherits from the parent's, as WebIDL's "create
    /// an interface prototype object" checks inheritance first.
    const INTRINSIC_PARENT: Option<Intrinsic> = None;

    /// What `new C(...)` does. A constructor that makes an instance calls
    /// [`Scope::new_instance`](crate::Scope::new_instance) and returns it.
    const CONSTRUCTOR: Constructor<R> = Constructor::<R>::Illegal;

    /// Attributes, operations and constants, defined on the prototype.
    const MEMBERS: &'static [Member<R>] = &[];

    /// Static attributes, operations and constants, defined on the constructor.
    const STATICS: &'static [Member<R>] = &[];

    /// Indexed properties (`list[0]`), as WebIDL "supports indexed properties".
    const INDEXED: Option<IndexedProps<R>> = None;

    /// Named properties (`collection.name`), as WebIDL "supports named properties".
    const NAMED: Option<NamedProps<R>> = None;
}

/// A class, without its type: what an engine needs to make its prototype and check its
/// instances. Made by [`class_info`].
pub struct ClassInfo<R: Runtime> {
    /// The class's identity.
    pub id: TypeId,
    /// The data type: the parent's, or one that holds it (`upcast`).
    pub data: TypeId,
    pub name: &'static str,
    pub parent: Option<fn() -> ClassInfo<R>>,
    pub upcast: Option<Upcast>,
    pub intrinsic_parent: Option<Intrinsic>,
    pub constructor: Constructor<R>,
    pub members: &'static [Member<R>],
    pub statics: &'static [Member<R>],
    pub indexed: Option<IndexedProps<R>>,
    pub named: Option<NamedProps<R>>,
}

/// The [`ClassInfo`] of class `C`. Also what [`Class::PARENT`] names.
pub fn class_info<R: Runtime, C: Class<R>>() -> ClassInfo<R> {
    ClassInfo {
        id: TypeId::of::<C>(),
        data: TypeId::of::<C::Data>(),
        name: C::NAME,
        parent: C::PARENT,
        upcast: C::UPCAST,
        intrinsic_parent: C::INTRINSIC_PARENT,
        constructor: C::CONSTRUCTOR,
        members: C::MEMBERS,
        statics: C::STATICS,
        indexed: C::INDEXED,
        named: C::NAMED,
    }
}

/// Data that holds the data of a parent class, as a node's would hold an event target's.
/// Every type holds itself, so a class with its parent's data needs nothing.
pub trait Embeds<P> {
    fn parent_data(&self) -> &P;
}

impl<T> Embeds<T> for T {
    fn parent_data(&self) -> &T {
        self
    }
}

/// Reaches the data of a class's parent from the class's own, given as `dyn Any`; `None`
/// when the data is not the class's. What [`Class::UPCAST`] holds, made by [`upcast`].
pub type Upcast = fn(&dyn Any) -> Option<&dyn Any>;

/// The [`Upcast`] from the data of `C` to that of its parent `P`.
pub fn upcast<R: Runtime, C: Class<R>, P: Class<R>>(data: &dyn Any) -> Option<&dyn Any>
where
    C::Data: Embeds<P::Data>,
{
    let data = data.downcast_ref::<C::Data>()?;
    Some(data.parent_data())
}

/// A built-in prototype of the realm that a class's prototype can inherit from
/// ([`Class::INTRINSIC_PARENT`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intrinsic {
    /// `%Error.prototype%`.
    Error,
}

/// What `new C(...)` does.
pub enum Constructor<R: Runtime> {
    /// Throws a `TypeError` ("Illegal constructor"), as WebIDL interfaces without a
    /// constructor do. The interface object still exists, for `instanceof`.
    Illegal,
    /// Calls the function, with [`Args::new_target`]
    /// set. `length` is the constructor's `length`.
    Native { length: u32, call: NativeFn<R> },
}

/// A member of a class's prototype (or, in [`Class::STATICS`], of its constructor).
pub enum Member<R: Runtime> {
    /// A WebIDL operation: a method.
    Operation {
        name: &'static str,
        /// The function's `length`: the number of required arguments.
        length: u32,
        call: NativeFn<R>,
        flags: MemberFlags,
        fast: Option<&'static FastPath>,
    },
    /// A WebIDL attribute: an accessor property. No setter means `readonly`.
    Attribute {
        name: &'static str,
        get: NativeFn<R>,
        set: Option<NativeFn<R>>,
        flags: MemberFlags,
        fast: Option<&'static FastPath>,
    },
    /// A WebIDL constant: a fixed data property, on the prototype and the constructor.
    Constant { name: &'static str, value: Constant },
}

impl<R: Runtime> Member<R> {
    pub const fn operation(name: &'static str, length: u32, call: NativeFn<R>) -> Self {
        Self::Operation {
            name,
            length,
            call,
            flags: MemberFlags::NONE,
            fast: None,
        }
    }

    pub const fn attribute(name: &'static str, get: NativeFn<R>, set: NativeFn<R>) -> Self {
        Self::Attribute {
            name,
            get,
            set: Some(set),
            flags: MemberFlags::NONE,
            fast: None,
        }
    }

    pub const fn readonly_attribute(name: &'static str, get: NativeFn<R>) -> Self {
        Self::Attribute {
            name,
            get,
            set: None,
            flags: MemberFlags::NONE,
            fast: None,
        }
    }

    pub const fn constant(name: &'static str, value: Constant) -> Self {
        Self::Constant { name, value }
    }

    pub const fn name(&self) -> &'static str {
        match self {
            Self::Operation { name, .. } | Self::Attribute { name, .. } | Self::Constant { name, .. } => name,
        }
    }
}

/// WebIDL extended attributes that change how a member is defined, rather than what it
/// does. What a member does ([`SameObject`], `[PutForwards]`, `[Replaceable]`) is in its
/// functions.
///
/// [`SameObject`]: https://webidl.spec.whatwg.org/#SameObject
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemberFlags {
    /// `[LegacyUnforgeable]`: defined on each instance, not configurable.
    pub unforgeable: bool,
    /// Not enumerable. WebIDL members are enumerable; this is for the few that are not.
    pub hidden: bool,
}

impl MemberFlags {
    pub const NONE: Self = Self {
        unforgeable: false,
        hidden: false,
    };
}

/// The value of a WebIDL constant. Constants are booleans or numbers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Constant {
    Bool(bool),
    Number(f64),
}

// The receiver of these is `args.this()`; `args` holds nothing else, except the value
// for a setter.

/// The length of an instance's indexed properties.
pub type IndexedLength<R> = for<'s> fn(&mut <R as Runtime>::Scope<'s>, &Args<'s, R>) -> JsResult<u32>;
/// The value at an index, or `None` when the index is not supported.
pub type IndexedGetter<R> =
    for<'s> fn(&mut <R as Runtime>::Scope<'s>, &Args<'s, R>, u32) -> JsResult<Option<<R as Runtime>::Value<'s>>>;
/// Sets the value at an index, `args.get(0)`.
pub type IndexedSetter<R> = for<'s> fn(&mut <R as Runtime>::Scope<'s>, &Args<'s, R>, u32) -> JsResult<()>;

/// WebIDL "supports indexed properties": the supported indices are `0..len`.
///
/// Engines build the object's internal methods (`[[GetOwnProperty]]`, `[[DefineOwnProperty]]`,
/// `[[Delete]]`, `[[OwnPropertyKeys]]`) from these, per WebIDL's "legacy platform object"
/// rules. V8: indexed interceptors; SpiderMonkey: a proxy handler, as Servo's DOM proxies.
pub struct IndexedProps<R: Runtime> {
    pub len: IndexedLength<R>,
    pub get: IndexedGetter<R>,
    /// An indexed property setter; `None` makes indexed properties read-only.
    pub set: Option<IndexedSetter<R>>,
}

/// The names an instance supports, in order.
pub type NamedNames<R> = for<'s> fn(&mut <R as Runtime>::Scope<'s>, &Args<'s, R>) -> JsResult<Vec<DomString>>;
/// Whether a name is supported. Runs no JS.
pub type NamedSupports<R> = for<'s> fn(&mut <R as Runtime>::Scope<'s>, &Args<'s, R>, &DomString) -> JsResult<bool>;
/// The value for a name, or `None` when the name is not supported.
pub type NamedGetter<R> =
    for<'s> fn(&mut <R as Runtime>::Scope<'s>, &Args<'s, R>, &DomString) -> JsResult<Option<<R as Runtime>::Value<'s>>>;
/// Sets the value for a name, `args.get(0)`.
pub type NamedSetter<R> = for<'s> fn(&mut <R as Runtime>::Scope<'s>, &Args<'s, R>, &DomString) -> JsResult<()>;
/// Deletes a name; false when it could not be deleted.
pub type NamedDeleter<R> = for<'s> fn(&mut <R as Runtime>::Scope<'s>, &Args<'s, R>, &DomString) -> JsResult<bool>;

/// WebIDL "supports named properties". Engines as for [`IndexedProps`].
pub struct NamedProps<R: Runtime> {
    pub names: NamedNames<R>,
    /// "P is a supported property name of O", which WebIDL asks before it looks at the
    /// prototype chain. Give it when the binding can answer without making the value, e.g.
    /// with a map lookup: a name that is not supported then touches neither `get` nor the
    /// prototype chain. `None` falls back to `get` giving a value, asked after the chain so
    /// that `get` does not run for every method lookup: a name that is not supported still
    /// walks the chain, and a proxy there whose traps throw makes the lookup throw.
    pub supports: Option<NamedSupports<R>>,
    pub get: NamedGetter<R>,
    pub set: Option<NamedSetter<R>>,
    pub delete: Option<NamedDeleter<R>>,
    /// `[LegacyOverrideBuiltIns]`: named properties shadow the prototype's.
    pub override_builtins: bool,
    /// `[LegacyUnenumerableNamedProperties]`.
    pub unenumerable: bool,
}

// The tables are `Copy` so they can sit in consts and be copied into a `ClassInfo`. A
// derive would ask `R: Copy`, which a runtime marker type need not be.
macro_rules! copy_without_bound {
    ($($t:ident),*) => {
        $(
            impl<R: Runtime> Clone for $t<R> {
                fn clone(&self) -> Self {
                    *self
                }
            }
            impl<R: Runtime> Copy for $t<R> {}
        )*
    };
}

copy_without_bound!(Constructor, IndexedProps, NamedProps);
