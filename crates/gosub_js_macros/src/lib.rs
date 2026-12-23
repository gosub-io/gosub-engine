//! `#[interface]`: a WebIDL interface written as an annotated Rust impl block, turned into a
//! [`gosub_js::Class`] and the natives behind its members. `#[namespace]` does the same for
//! a WebIDL namespace, a [`gosub_js::Namespace`] (see [Namespaces](#namespaces)).
//!
//! The vocabulary is WebIDL's, so a binding reads like the IDL it transcribes, and an IDL
//! front end could later emit the same annotations. The generated code is generic over
//! `R: gosub_js::Runtime` and uses only `gosub_js`; nothing in it is `dyn`.
//!
//! # The surface
//!
//! ```text
//! #[interface(name = "Element", extends = Node, data = NodeData)]
//! impl Element { ... }
//! ```
//!
//! On an inherent impl block of the class's marker type. All arguments are optional:
//!
//! - `name`: the interface name; the type's name when left out.
//! - `extends`: the parent interface, `interface Element : Node`.
//! - `prototype`: the built-in prototype the interface prototype object inherits from, for
//!   an interface without `extends`: `prototype = Error` for DOMException, as WebIDL says
//!   ([`Class::INTRINSIC_PARENT`](gosub_js::Class::INTRINSIC_PARENT)). `Error` is the only one.
//! - `data`: the [`Class::Data`](gosub_js::Class::Data) type. Without it the data is the
//!   parent's, or, for an interface without a parent, the type itself (which then
//!   implements [`Trace`](gosub_js::Trace)). The runtime parameter is `R`:
//!   `data = NodeData<R>`. With `extends` too, it is the parent's, or holds it and says so
//!   with [`Embeds`](gosub_js::Embeds); the class then gets
//!   [`UPCAST`](gosub_js::Class::UPCAST), so the parent's members find their data in it.
//!   Checked at compile time:
//!
//!   ```
//!   # use gosub_js::Embeds;
//!   # use gosub_js_macros::{interface, Trace};
//!   #[derive(Trace)]
//!   pub struct TargetData;
//!   #[derive(Trace)]
//!   pub struct NodeData {
//!       target: TargetData,
//!   }
//!   impl Embeds<TargetData> for NodeData {
//!       fn parent_data(&self) -> &TargetData { &self.target }
//!   }
//!   pub struct EventTarget;
//!   pub struct Node;
//!   pub struct Element;
//!
//!   #[interface(data = TargetData)]
//!   impl EventTarget {}
//!
//!   #[interface(extends = EventTarget, data = NodeData)]
//!   impl Node {}
//!
//!   // the parent's data
//!   #[interface(extends = Node, data = NodeData)]
//!   impl Element {}
//!   ```
//!
//!   A `Deref` to the parent's data is not enough (stable rustdoc does not check the error
//!   code):
//!
//!   ```compile_fail,E0277
//!   # use gosub_js_macros::{interface, Trace};
//!   #[derive(Trace)]
//!   pub struct Inner;
//!   #[derive(Trace)]
//!   pub struct Outer(Inner);
//!   impl std::ops::Deref for Outer {
//!       type Target = Inner;
//!       fn deref(&self) -> &Inner { &self.0 }
//!   }
//!   pub struct Parent;
//!   pub struct Child;
//!
//!   #[interface(data = Inner)]
//!   impl Parent {}
//!
//!   #[interface(extends = Parent, data = Outer)]
//!   impl Child {}
//!   ```
//!
//! Members, on the methods and consts of the block:
//!
//! | Rust | WebIDL |
//! |---|---|
//! | `#[attribute]` `fn foo`, with a plain method `fn set_foo` | `attribute T foo;` |
//! | `#[attribute(readonly)]` | `readonly attribute T foo;` |
//! | `#[operation]` | `T foo(...);` |
//! | `#[static_attribute]`, `#[static_attribute(readonly)]` | `static attribute T foo;` |
//! | `#[static_operation]` | `static T foo(...);` |
//! | `#[constant]` on an associated `const` | `const T FOO = ...;` |
//! | `#[constructor]` | `constructor(...);` |
//!
//! JS names are the Rust names in camel case (`tag_name` is `tagName`, `r#type` is `type`);
//! `name = "..."` on a member says otherwise (`#[operation(name = "getElementsByTagName")]`).
//! Constants keep their Rust name.
//!
//! Extended attributes, next to the member attribute:
//!
//! - `#[legacy_unforgeable]`: `[LegacyUnforgeable]`, through
//!   [`MemberFlags::unforgeable`](gosub_js::MemberFlags).
//! - `#[same_object(cache = field)]`: `[SameObject]`, on a readonly attribute of an object
//!   type, not a primitive or nullable one; of the runtime's handles, `R::Object<'s>`, not
//!   `R::Value<'s>` (`any`). The first object the getter returns is kept in
//!   `field` of the data, a `Pin<Box<Traced<R>>>` that the data's `Trace` reports, and
//!   every read returns that object from then on. A getter that reads its own attribute
//!   before it returns runs again for that read; both reads still get the object that was
//!   kept first.
//! - Not supported yet, and an error rather than ignored: `#[ce_reactions]`,
//!   `#[replaceable]`, `#[put_forwards = "..."]`, `#[legacy_lenient_this]`,
//!   `#[legacy_lenient_setter]`, `#[lenient_setter]`, `#[new_object]`, `#[stringifier]`,
//!   and on arguments `#[clamp]`, `#[enforce_range]`, `#[legacy_null_to_empty_string]`.
//!   Overloads (two operations of one name) are an error too; a static and a regular
//!   operation of one name are not overloads, and are allowed.
//!
//! A member under `#[cfg(...)]` is bound only when its method is compiled; so is one under
//! a `#[cfg_attr]` that gives a `#[cfg]`. A setter carries the same `#[cfg]`s as its
//! getter. Two members of one name, or two constructors, under different `#[cfg]`s fail
//! the build only where both are configured in.
//! The arguments of a member take no `#[cfg]`; put it on the method.
//!
//! # Methods
//!
//! - **Receiver.** A regular member takes the instance's data first: `&self` when the
//!   interface is its own data, `this: &Data` otherwise. A call on anything else throws a
//!   `TypeError`. Static members and the constructor take none.
//! - **Scope.** A method that needs the scope takes `s: &mut R::Scope<'s>`, anywhere after
//!   the receiver, and is then generic over the runtime: `fn f<'s, R: Runtime>(...)`.
//! - **Receiver object.** A regular member of an interface whose steps need the object it
//!   was called on, not only its data (`dispatchEvent` makes it the event's target), takes
//!   `#[this] object: R::Object<'s>`, anywhere after the receiver. It is not a JS argument.
//!   A namespace member has none: its `this` is not looked at.
//! - **new.target.** A constructor whose steps need the constructor `new` was called on (the
//!   HTML element constructors look it up in the custom element registry) takes
//!   `#[new_target] target: R::Object<'s>`. It is not a JS argument.
//! - **Arguments** convert with [`FromJs`](gosub_js::FromJs), in order. A call with fewer
//!   than the required arguments throws a `TypeError`, as WebIDL says.
//!   - `#[optional] x: Option<T>`: `optional T x`; `None` when missing or `undefined`.
//!   - `#[optional(default = expr)] x: T`: `optional T x = expr`. `expr` is evaluated
//!     as if written in the impl block, so `Self` is the interface and the names it uses
//!     are the module's; a string literal goes through `Into`, so it can be a `String`
//!     or a `DomString`.
//!   - `#[variadic] xs: Vec<T>`: `T... xs`, the last argument.
//!   - A plain `Option<T>` is a required nullable argument, `T? x`.
//!   - A plain `Vec<T>` is `sequence<T> x`: any iterable object, read through
//!     `Symbol.iterator`, each element converted to `T`; a `TypeError` for anything else, a
//!     string primitive included. The whole sequence is held; a binding that keeps only part
//!     of it takes `R::Value<'s>` and reads it with [`gosub_js::convert::sequence`]. A `Vec`
//!     of handles (`sequence<any>`, `sequence<object>`) is not supported yet.
//!   - `R::Value<'s>` (`any`) is passed as it is; `R::Object<'s>` and `R::Function<'s>`
//!     are checked (a `TypeError` otherwise) but not converted. An `Option` of one is
//!     nullable: `null` and `undefined` are `None`. That holds for an optional or
//!     variadic one as well: `#[optional] x: Option<Option<R::Object<'s>>>` is
//!     `optional object? x`.
//! - **Return** converts with [`IntoJs`](gosub_js::IntoJs); `()` is `undefined`, and a
//!   runtime handle (`R::Value<'s>`, `R::Object<'s>`, ...) is returned as it is, an
//!   `Option` of one as `null` for `None`.
//!   `Result<T, Thrown>` (`JsResult<T>`) throws on `Err`: return what the scope's `throw_*`
//!   gave. `gosub_js`'s `Thrown`, that is:
//!
//!   ```
//!   # use gosub_js::{Runtime, Trace};
//!   # use gosub_js_macros::interface;
//!   pub struct Thrown(gosub_js::Thrown);
//!   impl From<Thrown> for gosub_js::Thrown {
//!       fn from(thrown: Thrown) -> Self { thrown.0 }
//!   }
//!   pub struct Element;
//!   # unsafe impl<R: Runtime> Trace<R> for Element { const SLOTS: bool = false; fn trace(&self, _: &mut R::Tracer<'_>) {} }
//!
//!   #[interface]
//!   impl Element {
//!       #[operation]
//!       fn f(&self) -> Result<u32, gosub_js::Thrown> { Ok(1) }
//!   }
//!   ```
//!
//!   not another one that converts into it:
//!
//!   ```compile_fail,E0308
//!   # use gosub_js::{Runtime, Trace};
//!   # use gosub_js_macros::interface;
//!   pub struct Thrown(gosub_js::Thrown);
//!   impl From<Thrown> for gosub_js::Thrown {
//!       fn from(thrown: Thrown) -> Self { thrown.0 }
//!   }
//!   pub struct Element;
//!   # unsafe impl<R: Runtime> Trace<R> for Element { const SLOTS: bool = false; fn trace(&self, _: &mut R::Tracer<'_>) {} }
//!
//!   #[interface]
//!   impl Element {
//!       #[operation]
//!       fn f(&self) -> Result<u32, Thrown> { Ok(1) }
//!   }
//!   ```
//! - **Attribute setter**: `fn set_foo(this, value: T)`, returning `()` or `JsResult<()>`.
//!   A call without the value sets it from `undefined`, as WebIDL says: there is no
//!   argument count to check, only the receiver.
//! - **Constructor** returns the new instance's data (or `JsResult` of it); the instance
//!   is made with [`Scope::new_instance`](gosub_js::Scope::new_instance). A call without
//!   `new` throws a `TypeError`. A constructor that stores JS values in the instance's slots
//!   (which take values only once the instance exists) makes it itself with
//!   `s.new_instance::<Self>(data)` and returns it as `R::Object<'s>`.
//!
//! # Example
//!
//! ```
//! use std::cell::RefCell;
//!
//! use gosub_js::{DomString, ErrorKind, JsResult, Runtime, Scope};
//! use gosub_js_macros::{interface, Trace};
//!
//! /// What every node carries: `Node` and `Element` share it.
//! #[derive(Trace)]
//! pub struct NodeData {
//!     name: DomString,
//!     id: RefCell<DomString>,
//! }
//!
//! pub struct Node;
//! pub struct Element;
//!
//! // interface Node {
//! //   const unsigned short ELEMENT_NODE = 1;
//! //   readonly attribute DOMString nodeName;
//! // };
//! #[interface(data = NodeData)]
//! impl Node {
//!     #[constant]
//!     pub const ELEMENT_NODE: u16 = 1;
//!
//!     #[attribute(readonly)]
//!     fn node_name(this: &NodeData) -> DomString {
//!         this.name.clone()
//!     }
//! }
//!
//! // interface Element : Node {
//! //   constructor(DOMString name);
//! //   attribute DOMString id;
//! //   boolean matches(DOMString selectors);
//! //   static boolean isValidName(DOMString name, optional boolean strict = false);
//! // };
//! #[interface(extends = Node)]
//! impl Element {
//!     #[constructor]
//!     fn constructor(name: DomString) -> NodeData {
//!         NodeData { name, id: RefCell::default() }
//!     }
//!
//!     #[attribute]
//!     fn id(this: &NodeData) -> DomString {
//!         this.id.borrow().clone()
//!     }
//!
//!     fn set_id(this: &NodeData, value: DomString) {
//!         *this.id.borrow_mut() = value;
//!     }
//!
//!     #[operation]
//!     fn matches<'s, R: Runtime>(this: &NodeData, s: &mut R::Scope<'s>, selectors: DomString) -> JsResult<bool> {
//!         match selectors.as_str().and_then(|selectors| selectors.strip_prefix('#')) {
//!             Some(id) => Ok(*this.id.borrow() == *id),
//!             None => Err(s.throw_error(ErrorKind::SyntaxError, "only #id is supported")),
//!         }
//!     }
//!
//!     #[static_operation]
//!     fn is_valid_name(name: DomString, #[optional(default = false)] strict: bool) -> bool {
//!         name.as_str()
//!             .is_some_and(|name| !name.is_empty() && (!strict || name.chars().all(|c| c.is_ascii_alphanumeric())))
//!     }
//! }
//! ```
//!
//! # Namespaces
//!
//! ```text
//! #[namespace(name = "console", data = ConsoleData)]
//! impl Console { ... }
//! ```
//!
//! A namespace (`console`, `CSS`) has no instances: the host makes its object once per
//! realm with [`Scope::new_namespace`](gosub_js::Scope::new_namespace), and its members are
//! callable detached, `const log = console.log; log("x")`. The arguments are `name` and
//! `data`, as for an interface, and `empty_prototype`
//! ([`Namespace::EMPTY_PROTOTYPE`](gosub_js::Namespace::EMPTY_PROTOTYPE), which `console`
//! needs); there is no `extends` or `prototype`.
//!
//! The members are those of an interface, less what WebIDL leaves out of a namespace:
//! `#[operation]`, `#[attribute(readonly)]` and `#[constant]`. A constructor, static
//! members and a writable attribute are errors. So are `#[legacy_unforgeable]` and
//! `#[same_object]`, which the macro does not support on a namespace (WebIDL allows
//! `[SameObject]` on a namespace attribute, and does not forbid `[LegacyUnforgeable]` on a
//! namespace operation).
//!
//! A member takes the data as an interface's regular member does, `&self` or
//! `this: &Data`, but the data is the realm's ([`Scope::namespace`](gosub_js::Scope::namespace)),
//! not the receiver's: `this` is not looked at. In a realm without the namespace the call
//! throws a `TypeError`.
//!
//! ```
//! use std::cell::Cell;
//!
//! use gosub_js_macros::{namespace, Trace};
//!
//! #[derive(Trace)]
//! pub struct Counter {
//!     count: Cell<u32>,
//! }
//!
//! // namespace counter {
//! //   const unsigned short STEP = 1;
//! //   readonly attribute unsigned long count;
//! //   undefined tick();
//! // };
//! #[namespace(name = "counter")]
//! impl Counter {
//!     #[constant]
//!     pub const STEP: u16 = 1;
//!
//!     #[attribute(readonly)]
//!     fn count(&self) -> u32 {
//!         self.count.get()
//!     }
//!
//!     #[operation]
//!     fn tick(&self) {
//!         self.count.set(self.count.get() + u32::from(Self::STEP));
//!     }
//! }
//! ```

mod generate;
mod parse;
mod trace;

use proc_macro::TokenStream;
use quote::ToTokens;

use crate::parse::Definition;

/// Turns an impl block into a WebIDL interface. See the [crate docs](crate).
#[proc_macro_attribute]
pub fn interface(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(Definition::Interface, attr.into(), item.into()).into()
}

/// Turns an impl block into a WebIDL namespace. See [Namespaces](crate#namespaces).
#[proc_macro_attribute]
pub fn namespace(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(Definition::Namespace, attr.into(), item.into()).into()
}

/// A [`Trace`](gosub_js::Trace) impl that reports every field of a struct, or of each
/// variant of an enum, so a binding writes no `unsafe impl Trace`.
///
/// ```
/// use std::cell::{Cell, RefCell};
/// use std::pin::Pin;
///
/// use gosub_js::{Runtime, Traced, TracedList};
/// use gosub_js_macros::Trace;
///
/// #[derive(Trace)]
/// pub struct Listeners<R: Runtime> {
///     list: TracedList<R>,
///     style: Pin<Box<Traced<R>>>,
///     fired: Cell<u32>,
///     names: RefCell<Vec<String>>,
///     #[trace(skip)]
///     printer: Box<dyn Fn(&str)>,
/// }
/// ```
///
/// Every field that is not skipped must be `Trace`. A type with a parameter bounded by
/// `Runtime` gets the impl for that runtime; one without gets it for every runtime. The
/// derive sees only the tokens, so the bound has to read `Runtime` (`gosub_js::Runtime` is
/// fine): under an alias (`use gosub_js::Runtime as JsRuntime`) the parameter is not found and
/// the impl does not compile. A type parameter that a reported field uses is bounded by
/// `Trace` as well, also where only a map key uses it (`HashMap<K, Traced<R>>`), which the
/// map's `Trace` does not need: such a type writes its `unsafe impl Trace` by hand.
///
/// `#[trace(skip)]` leaves a field out, for a type that is not `Trace` and cannot be (one
/// from another crate). A slot in a skipped field is never marked, so it stays inert (see
/// [`Traced`](gosub_js::Traced)).
///
/// A slot under a `RefCell` or an `Rc` could leave the data, so such a field does not build
/// once the data is used with an engine (see [`Trace::SLOTS`](gosub_js::Trace::SLOTS)):
///
/// ```compile_fail,E0080
/// use std::cell::RefCell;
/// use std::pin::Pin;
///
/// use gosub_js::{Runtime, Trace, Traced};
/// use gosub_js_macros::Trace;
/// use gosub_js_v8::V8;
///
/// #[derive(Trace)]
/// struct Data<R: Runtime> {
///     // `slot.borrow_mut().take()` would move the slot out
///     slot: RefCell<Option<Pin<Box<Traced<R>>>>>,
/// }
///
/// fn trace(data: &Data<V8>, tracer: &mut <V8 as Runtime>::Tracer<'_>) {
///     data.trace(tracer);
/// }
///
/// let _ = trace as fn(&_, &mut _);
/// ```
///
/// ```compile_fail,E0080
/// use std::pin::Pin;
/// use std::rc::Rc;
///
/// use gosub_js::{Runtime, Trace, Traced};
/// use gosub_js_macros::Trace;
/// use gosub_js_v8::V8;
///
/// #[derive(Trace)]
/// struct Data<R: Runtime> {
///     // a clone of the `Rc` kept elsewhere would keep the slot past the data
///     shared: Rc<Pin<Box<Traced<R>>>>,
/// }
///
/// fn trace(data: &Data<V8>, tracer: &mut <V8 as Runtime>::Tracer<'_>) {
///     data.trace(tracer);
/// }
///
/// let _ = trace as fn(&_, &mut _);
/// ```
///
/// Nor does a slot under cells inside each other (`Rc<RefCell<..>>`, `RefCell<Rc<..>>`):
///
/// ```compile_fail,E0080
/// use std::cell::RefCell;
/// use std::pin::Pin;
/// use std::rc::Rc;
///
/// use gosub_js::{Runtime, Trace, Traced};
/// use gosub_js_macros::Trace;
/// use gosub_js_v8::V8;
///
/// #[derive(Trace)]
/// struct Data<R: Runtime> {
///     shared: Rc<RefCell<Option<Pin<Box<Traced<R>>>>>>,
/// }
///
/// fn trace(data: &Data<V8>, tracer: &mut <V8 as Runtime>::Tracer<'_>) {
///     data.trace(tracer);
/// }
///
/// let _ = trace as fn(&_, &mut _);
/// ```
///
/// ```compile_fail,E0080
/// use std::cell::RefCell;
/// use std::pin::Pin;
/// use std::rc::Rc;
///
/// use gosub_js::{Runtime, Trace, Traced};
/// use gosub_js_macros::Trace;
/// use gosub_js_v8::V8;
///
/// #[derive(Trace)]
/// struct Data<R: Runtime> {
///     shared: RefCell<Rc<Pin<Box<Traced<R>>>>>,
/// }
///
/// fn trace(data: &Data<V8>, tracer: &mut <V8 as Runtime>::Tracer<'_>) {
///     data.trace(tracer);
/// }
///
/// let _ = trace as fn(&_, &mut _);
/// ```
///
/// A `RefCell` or `Rc` of data with no slot is fine, and its `trace` borrows nothing, so a
/// mutable borrow may be held across an engine call:
///
/// ```
/// use std::cell::RefCell;
/// use std::rc::Rc;
///
/// use gosub_js::{Runtime, Trace};
/// use gosub_js_macros::Trace;
/// use gosub_js_v8::V8;
///
/// #[derive(Trace)]
/// struct Data {
///     names: RefCell<Vec<String>>,
///     shared: Rc<RefCell<String>>,
/// }
///
/// fn trace(data: &Data, tracer: &mut <V8 as Runtime>::Tracer<'_>) {
///     Trace::<V8>::trace(data, tracer);
/// }
///
/// let _ = trace as fn(&_, &mut _);
/// ```
///
/// A type that contains itself (a tree node with its children) cannot work out `SLOTS` from
/// its fields: the answer depends on itself, and under a `RefCell` or `Rc` (its own fields'
/// included, such as `Vec<Rc<Node>>`) rustc stops with E0391 "cycle detected". `#[trace(no_slots)]` on the type says it holds no slot instead;
/// each reported field is checked against that when the type's `trace` is compiled:
///
/// ```
/// use std::cell::RefCell;
///
/// use gosub_js::{Runtime, Trace};
/// use gosub_js_macros::Trace;
/// use gosub_js_v8::V8;
///
/// #[derive(Trace)]
/// #[trace(no_slots)]
/// struct Node {
///     name: String,
///     children: Vec<Node>,
/// }
///
/// #[derive(Trace)]
/// struct Data {
///     tree: RefCell<Node>,
/// }
///
/// fn trace(data: &Data, tracer: &mut <V8 as Runtime>::Tracer<'_>) {
///     Trace::<V8>::trace(data, tracer);
/// }
///
/// let _ = trace as fn(&_, &mut _);
/// ```
///
/// ```compile_fail,E0080
/// use std::cell::RefCell;
///
/// use gosub_js::{Runtime, Trace, Traced};
/// use gosub_js_macros::Trace;
/// use gosub_js_v8::V8;
///
/// #[derive(Trace)]
/// #[trace(no_slots)]
/// struct Node<R: Runtime> {
///     slot: Option<Traced<R>>,
///     next: Option<Box<Node<R>>>,
/// }
///
/// #[derive(Trace)]
/// struct Data<R: Runtime> {
///     head: RefCell<Node<R>>,
/// }
///
/// fn trace(data: &Data<V8>, tracer: &mut <V8 as Runtime>::Tracer<'_>) {
///     data.trace(tracer);
/// }
///
/// let _ = trace as fn(&_, &mut _);
/// ```
///
/// A type that derives `Trace` has no `Drop` impl: `drop(&mut self)` could move a slot out
/// of the data. A field's own `Drop` is fine.
///
/// ```compile_fail,E0119
/// use gosub_js::{Runtime, Traced};
/// use gosub_js_macros::Trace;
///
/// #[derive(Trace)]
/// struct Data<R: Runtime> {
///     slot: Option<Traced<R>>,
/// }
///
/// impl<R: Runtime> Drop for Data<R> {
///     fn drop(&mut self) {}
/// }
/// ```
///
/// A field that is neither `Trace` nor skipped is an error:
///
/// ```compile_fail,E0277
/// use gosub_js::{Runtime, Traced};
/// use gosub_js_macros::Trace;
///
/// struct NotTrace;
///
/// #[derive(Trace)]
/// pub struct Data<R: Runtime> {
///     slot: Traced<R>,
///     other: NotTrace,
/// }
/// ```
///
/// So is a type parameter that a reported field uses, where it is not `Trace`; one used only
/// in a skipped field is not bounded:
///
/// ```
/// use gosub_js::{Runtime, Trace};
/// use gosub_js_macros::Trace;
///
/// struct NotTrace;
///
/// #[derive(Trace)]
/// struct Pair<A, B> {
///     traced: A,
///     #[trace(skip)]
///     skipped: B,
/// }
///
/// fn is_trace<R: Runtime, T: Trace<R>>() {}
///
/// fn check<R: Runtime>() {
///     is_trace::<R, Pair<u32, NotTrace>>();
/// }
/// ```
///
/// ```compile_fail,E0277
/// use gosub_js::{Runtime, Trace};
/// use gosub_js_macros::Trace;
///
/// struct NotTrace;
///
/// #[derive(Trace)]
/// struct Pair<A, B> {
///     traced: A,
///     #[trace(skip)]
///     skipped: B,
/// }
///
/// fn is_trace<R: Runtime, T: Trace<R>>() {}
///
/// fn check<R: Runtime>() {
///     is_trace::<R, Pair<NotTrace, u32>>();
/// }
/// ```
#[proc_macro_derive(Trace, attributes(trace))]
pub fn derive_trace(item: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(item as syn::DeriveInput);
    match trace::derive(input) {
        Ok(out) => out.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// The block, stripped of the macro's attributes, then the generated code or the errors.
fn expand(
    definition: Definition,
    attr: proc_macro2::TokenStream,
    item: proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
    let mut block: syn::ItemImpl = match syn::parse2(item) {
        Ok(block) => block,
        Err(e) => return e.to_compile_error(),
    };
    // read the block even when the arguments are wrong, so its attributes are stripped
    let (args, args_error) = match parse::interface_args(definition, attr) {
        Ok(args) => (args, None),
        Err(e) => (parse::InterfaceArgs::default(), Some(e)),
    };
    let result = parse::interface(definition, args, &mut block);
    parse::strip_param_attrs(&mut block);

    let mut out = block.into_token_stream();
    match (result, args_error) {
        (Ok(interface), None) => out.extend(generate::generate(&interface)),
        (Ok(_), Some(e)) => out.extend(e.to_compile_error()),
        (Err(mut e), args_error) => {
            if let Some(args_error) = args_error {
                e.combine(args_error);
            }
            out.extend(e.to_compile_error());
        }
    }
    out
}

#[cfg(test)]
mod tests;
