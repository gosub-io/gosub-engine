//! The runtime: its handle types, a realm per document, and the scope everything runs in.
//!
//! # Handles
//!
//! Every JS value in Rust is a `Copy` handle (`R::Value<'s>`, `R::Object<'s>`, ...) that is
//! valid while the [`Scope`] that made it is. Code generic over the runtime reads:
//!
//! ```
//! use gosub_js::{JsResult, Runtime, Scope};
//!
//! fn greet<'s, R: Runtime>(s: &mut R::Scope<'s>, name: &str) -> JsResult<R::Value<'s>> {
//!     let text = s.string(&format!("hello, {name}"))?;
//!     Ok(text.into())
//! }
//! ```
//!
//! Every method takes the scope `&mut`: any call may run the collector, and on an engine
//! with a moving collector (SpiderMonkey) objects move. A handle survives that; nothing
//! here hands out a raw pointer.
//!
//! A child scope ([`Scope::nested`]) cannot use a handle of its parent, nor give one back:
//! to generic code `R::Value<'s>` and `R::Value<'t>` are different types. The parent's
//! values go in through [`Scope::nested_with`], one value comes out through
//! [`Scope::nested_escape`].
//!
//! A value needed after its scope ends goes into a [`Traced`] slot (held
//! by native data) or a [`Root`] (held by the host); a promise's resolver that a later task
//! settles goes into a [`ResolverRoot`]. Anything else is a bug the
//! borrow checker catches: a handle cannot outlive `'s`.

use std::pin::Pin;

use crate::class::Class;
use crate::control::{ProcessOptions, RealmOptions, ScriptOrigin, Terminator};
use crate::error::{Caught, Ended, ErrorKind, InitError, JsResult, Thrown, Uncaught};
use crate::gc::{ResolverRoot, Root, Traced, Tracer, Weak};
use crate::namespace::Namespace;
use crate::native::{NativeFn, RawArgs};
use crate::DomString;

/// A JavaScript engine, as a family of types. Implemented by a marker type per engine
/// (`gosub_js_v8::V8`); bindings are generic over it.
///
/// Engines: every handle type is a cheap `Copy` value tied to its scope's lifetime. On V8
/// that is `v8::Local<'s, T>`; on SpiderMonkey a handle into a rooted vector the scope owns,
/// released in LIFO order when the scope ends.
pub trait Runtime: Sized + 'static {
    /// Any value.
    type Value<'s>: Copy;
    /// An object, functions included.
    type Object<'s>: Copy + Into<Self::Value<'s>>;
    /// A callable object.
    type Function<'s>: Copy + Into<Self::Value<'s>> + Into<Self::Object<'s>>;
    type String<'s>: Copy + Into<Self::Value<'s>>;
    type Promise<'s>: Copy + Into<Self::Value<'s>> + Into<Self::Object<'s>>;
    /// Settles the promise it was made with ([`Scope::new_promise`]).
    type Resolver<'s>: Copy;
    /// The arguments of a native call, wrapped in [`Args`](crate::Args).
    type Args<'s>: RawArgs<'s, Self>;

    /// Where code runs. See [`Scope`].
    type Scope<'s>: Scope<'s, Self>;
    /// One global object with its own built-ins: a document's.
    type Realm: Realm<Self>;
    type Terminator: Terminator;

    /// What a [`Traced`] holds. Engines: V8 `TracedReference`, SpiderMonkey `Heap<Value>`.
    type Slot: Default + 'static;
    /// What a [`Root`] holds. Engines: V8 `Global`, SpiderMonkey `PersistentRooted`.
    type RootSlot: 'static;
    /// What a [`Weak`] holds. Engines: V8 a weak `Global`, SpiderMonkey `WeakHeapPtr` with a
    /// sweep hook.
    type WeakSlot: 'static;
    /// Handed to [`Trace::trace`](crate::Trace::trace) while the collector marks.
    type Tracer<'t>: Tracer<Self>;

    /// Starts the engine, once per process; the first call wins. Returns false when the
    /// engine was already started, in which case `options` had no effect.
    ///
    /// Engines: called from any thread, before the first realm. Ignore free-form flags the
    /// engine does not know. A set `jitless` or `single_threaded` is a restriction the host
    /// relies on (a sandboxed renderer): an engine that cannot honour it does not start, and
    /// panics instead of returning.
    fn init(options: &ProcessOptions) -> bool;

    /// The options of the [`init`](Runtime::init) that started the engine; `None` before
    /// that. A host that relies on a restriction checks here when its own `init` came too
    /// late.
    ///
    /// Engines: the options as given, also when a flag in `flags` restricts the engine
    /// further. Known before an `init` that waited for another one returns.
    fn process_options() -> Option<ProcessOptions>;
}

/// A realm: one global object and its built-ins. The host makes one per document and runs
/// all of the document's scripts in it.
///
/// Engines: V8 gives each realm its own isolate (so heap limits and termination are per
/// realm); SpiderMonkey has one context per thread and a global per realm. A realm is
/// `!Send`: it is used on the thread that made it.
pub trait Realm<R: Runtime>: Sized {
    fn new(options: &RealmOptions) -> Result<Self, InitError>;

    /// Runs `f` in a scope of this realm. Plain data comes out, no handle.
    ///
    /// Not while a scope of another realm is open on this thread: the handles of both would
    /// be alive, and nothing in their types tells them apart.
    ///
    /// Engines: refuse that (abort the process, as an engine does on a broken invariant).
    /// On V8 a handle of one isolate used in another is undefined behaviour.
    ///
    /// Engines: enter the realm (V8: the isolate and its context; SpiderMonkey: the global's
    /// realm) for the duration, and leave it again however `f` returns.
    ///
    /// Engines: when `f` returns, run the work the engine left for later on this thread, so
    /// that [`Scope::weak`] hooks have run by then. V8: the isolate's platform tasks, which
    /// include `FinalizationRegistry` cleanups; they run before the promise jobs `f` left,
    /// and with no checkpoint after them (GOS-758).
    fn enter<T>(&mut self, f: impl for<'s> FnOnce(&mut R::Scope<'s>) -> T) -> T;

    /// Ends the realm's running script from any thread.
    fn terminator(&self) -> R::Terminator;

    /// Drops a termination request that has not ended a script yet. Called before each
    /// script, so a request that came too late for one is not taken by the next.
    ///
    /// Only requests made before the call are dropped. The host stops the previous script's
    /// watchdog (or makes it unable to call [`Terminator::terminate`]) before calling this;
    /// a request made after it ends the next script.
    fn forget_termination(&mut self);

    /// Drops the queued jobs without running any of them: all of them, whoever queued them
    /// since the last [`Scope::run_jobs`]. For the host, after a script that was ended: there
    /// is no telling what its jobs would do. Jobs queued after this run at the next
    /// checkpoint, and so does a reaction to a promise that is settled after this: it is
    /// queued only then.
    ///
    /// Engines: V8 has no call that empties a queue. Give the context a microtask queue of
    /// its own and replace it (`Context::SetMicrotaskQueue`). A checkpoint with a
    /// termination request pending does not drop them: V8 sees the request only once a job
    /// enters JS, and a native job (a host function as a `then` handler) runs first.
    fn drop_jobs(&mut self);

    /// Whether a script of this realm reached [`RealmOptions::heap_limit`], at any time. What
    /// the realm keeps stays in its heap, so it may reach the limit again.
    ///
    /// On V8: set when its near-heap-limit callback ends a script.
    fn reached_heap_limit(&self) -> bool {
        false
    }
}

/// An `import()` a script made, for the host to load ([`Scope::take_imports`]).
pub struct Import<R: Runtime> {
    /// As the script wrote it.
    pub specifier: String,
    /// The URL of the script that made the call, which a relative specifier is resolved
    /// against; empty when the engine does not know it (code made by `eval`).
    pub referrer: String,
    /// Settles the promise `import()` returned.
    pub resolver: ResolverRoot<R>,
}

/// What kind of value a handle holds, without converting it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueKind {
    Undefined,
    Null,
    Boolean,
    Number,
    BigInt,
    String,
    Symbol,
    /// Callable.
    Function,
    /// Any other object.
    Object,
}

/// The built-in an object is, by its internal slots: not by its prototype or
/// `Symbol.toStringTag`, which a page can change.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ObjectClass {
    /// None of the others: a plain object, a class instance, a function, ...
    Ordinary,
    /// An array. A proxy for one is not.
    Array,
    Error,
    /// A date, with its time value: milliseconds since the epoch, NaN for an invalid date.
    Date(f64),
    RegExp,
    /// A `Number`, `String`, `Boolean`, `BigInt` or `Symbol` object, with the kind of the
    /// primitive it holds.
    Boxed(ValueKind),
    Map {
        size: usize,
    },
    Set {
        size: usize,
    },
    Promise,
    /// Any other built-in with internal slots (a typed array, an `ArrayBuffer`, a `WeakMap`,
    /// a generator, ...): its keys say little about it.
    Other,
}

/// A symbol every realm has, which [`Scope::symbol`] gives and [`Scope::get_key`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WellKnownSymbol {
    /// `Symbol.iterator`.
    Iterator,
    /// `Symbol.toStringTag`.
    ToStringTag,
}

/// A scope of a realm. Everything that touches JS goes through one.
///
/// A scope is never made directly: [`Realm::enter`] gives one, a native receives one, and
/// [`Scope::nested`] opens one inside another. Handles made in a scope live as long as it.
///
/// Calls that run JS or can throw return [`JsResult`]. `Err(Thrown)` means an exception is
/// pending (or the script is being ended); pass it on with `?`.
///
/// Engines: on V8 this wraps the pinned handle scope (`PinScope`) the call runs in. V8's
/// second scope lifetime is collapsed into `'s`, which is sound because `HandleScope<'i>` is
/// covariant in `'i` and pinned. On SpiderMonkey it wraps the `JSContext` with a rooted
/// vector for the handles.
pub trait Scope<'s, R: Runtime> {
    fn undefined(&mut self) -> R::Value<'s>;
    fn null(&mut self) -> R::Value<'s>;
    fn boolean(&mut self, value: bool) -> R::Value<'s>;
    fn number(&mut self, value: f64) -> R::Value<'s>;
    /// Fails (with a pending `RangeError`) only for a string longer than the engine allows.
    fn string(&mut self, value: &str) -> JsResult<R::String<'s>>;
    /// A string of `value`'s code units, lone surrogates included. Fails as [`Scope::string`].
    fn dom_string(&mut self, value: &DomString) -> JsResult<R::String<'s>>;

    fn kind(&mut self, value: R::Value<'s>) -> ValueKind;
    /// The number in `value`, if it is one. No conversion.
    fn number_value(&mut self, value: R::Value<'s>) -> Option<f64>;
    /// The boolean in `value`, if it is one. No conversion.
    fn boolean_value(&mut self, value: R::Value<'s>) -> Option<bool>;
    /// The description of `value`, if it is a symbol: a string, or undefined for `Symbol()`.
    /// Read from the symbol, not through `Symbol.prototype.description`, so never runs JS.
    fn symbol_description(&mut self, value: R::Value<'s>) -> Option<R::Value<'s>>;
    fn as_object(&mut self, value: R::Value<'s>) -> Option<R::Object<'s>>;
    fn as_function(&mut self, value: R::Value<'s>) -> Option<R::Function<'s>>;
    fn as_string(&mut self, value: R::Value<'s>) -> Option<R::String<'s>>;
    /// Which built-in `object` is. Never runs JS.
    fn class(&mut self, object: R::Object<'s>) -> ObjectClass;
    /// The target of a proxy, null for a revoked one; `None` when `object` is no proxy. Never
    /// runs JS.
    fn proxy_target(&mut self, object: R::Object<'s>) -> Option<R::Value<'s>>;
    /// The primitive in a `Number`, `String`, `Boolean`, `BigInt` or `Symbol` object, as its
    /// internal slot holds it; `None` for any other object, a proxy for one included. Runs
    /// nothing a page can replace: not `valueOf`, `toString` or `Symbol.toPrimitive`. Fails only
    /// when the script is being ended or the stack is exhausted.
    fn boxed_primitive(&mut self, object: R::Object<'s>) -> JsResult<Option<R::Value<'s>>>;
    /// The prototype of `object`, `None` when it is null. Never runs JS: a proxy has none, its
    /// `getPrototypeOf` trap is not called.
    fn prototype(&mut self, object: R::Object<'s>) -> Option<R::Object<'s>>;
    /// Whether `function` is a class constructor (`class K {}`), as its source text shows. Never
    /// runs JS.
    fn is_class_constructor(&mut self, function: R::Function<'s>) -> bool;

    /// ECMAScript ToBoolean. Never runs JS.
    fn to_boolean(&mut self, value: R::Value<'s>) -> bool;
    /// ECMAScript ToNumber. Can run JS (`valueOf`), so it can throw.
    fn to_number(&mut self, value: R::Value<'s>) -> JsResult<f64>;
    /// ECMAScript ToString, as Rust text. Can run JS (`toString`), so it can throw. A lone
    /// surrogate comes out as U+FFFD.
    fn to_string(&mut self, value: R::Value<'s>) -> JsResult<String>;
    /// `value` as a console shows one that was thrown ("Uncaught TypeError: ..."), as
    /// [`Caught::Exception`](crate::Caught::Exception) has it. Never runs JS.
    fn thrown_text(&mut self, value: R::Value<'s>) -> String;
    /// ECMAScript ToString, with its code units kept: a lone surrogate stays. Can run JS, as
    /// [`Scope::to_string`].
    fn to_dom_string(&mut self, value: R::Value<'s>) -> JsResult<DomString>;
    /// The text of a string. Never runs JS.
    fn string_text(&mut self, value: R::String<'s>) -> String;
    /// `a === b`.
    fn strict_equals(&mut self, a: R::Value<'s>, b: R::Value<'s>) -> bool;

    /// The realm's global object.
    fn global(&mut self) -> R::Object<'s>;
    /// One of the realm's well-known symbols.
    fn symbol(&mut self, symbol: WellKnownSymbol) -> R::Value<'s>;
    /// `{}`.
    fn new_object(&mut self) -> JsResult<R::Object<'s>>;
    /// An array of `values`.
    fn new_array(&mut self, values: &[R::Value<'s>]) -> JsResult<R::Object<'s>>;
    /// `object[key]`, getters and proxies included.
    fn get(&mut self, object: R::Object<'s>, key: &str) -> JsResult<R::Value<'s>>;
    /// `object[key] = value`, setters included. Fails where strict-mode code would throw.
    fn set(&mut self, object: R::Object<'s>, key: &str, value: R::Value<'s>) -> JsResult<()>;
    /// `Reflect.set(object, key, value)`: false where the write is refused (a read-only
    /// property, a getter without a setter), as sloppy-mode code would ignore it. Setters and
    /// proxy traps that throw still fail.
    fn try_set(&mut self, object: R::Object<'s>, key: &str, value: R::Value<'s>) -> JsResult<bool>;
    fn get_index(&mut self, object: R::Object<'s>, index: u32) -> JsResult<R::Value<'s>>;
    fn set_index(&mut self, object: R::Object<'s>, index: u32, value: R::Value<'s>) -> JsResult<()>;
    /// `Object.keys(object)`: an array of its own enumerable string keys. A proxy's traps
    /// run, so it can throw.
    fn keys(&mut self, object: R::Object<'s>) -> JsResult<R::Object<'s>>;
    /// An array of `object`'s own enumerable symbol keys, as `Object.getOwnPropertySymbols`
    /// filtered by `propertyIsEnumerable` gives them. A proxy's traps run, so it can throw.
    fn symbol_keys(&mut self, object: R::Object<'s>) -> JsResult<R::Object<'s>>;
    /// The first `max` entries of a map or set, in insertion order, as the built-in
    /// `entries` gives them: key and value for a map, the value twice for a set. Empty for
    /// any other object, a proxy for a map included. Never runs JS: the object's own
    /// `entries` or `Symbol.iterator`, which a page can replace, is not called.
    fn entries(&mut self, object: R::Object<'s>, max: usize) -> JsResult<Vec<(R::Value<'s>, R::Value<'s>)>>;
    /// `object[key]`, getters and proxies included. `key` is a string or symbol; anything else
    /// is converted to a string, which can run JS.
    fn get_key(&mut self, object: R::Object<'s>, key: R::Value<'s>) -> JsResult<R::Value<'s>>;
    /// `Object.hasOwn(object, key)`, `key` as in [`get_key`](Scope::get_key). A proxy's trap
    /// runs, so it can throw.
    fn has_own_key(&mut self, object: R::Object<'s>, key: R::Value<'s>) -> JsResult<bool>;
    /// The value of `object`'s own data property `key` (`key` as in
    /// [`has_own_key`](Scope::has_own_key)); `None` when it has none, or has an accessor there,
    /// whose getter does not run. A proxy's trap runs, so it can throw.
    fn own_value(&mut self, object: R::Object<'s>, key: R::Value<'s>) -> JsResult<Option<R::Value<'s>>>;
    /// What `object`'s own accessor property `key` has (`key` as in
    /// [`has_own_key`](Scope::has_own_key)); `None` for a data property, no property, or an
    /// accessor with neither a getter nor a setter. No getter runs. A proxy's trap runs, so it
    /// can throw.
    fn own_accessor(&mut self, object: R::Object<'s>, key: R::Value<'s>) -> JsResult<Option<Accessor>>;
    /// `Object.prototype.propertyIsEnumerable.call(object, key)`: whether `object` has an own
    /// enumerable property `key` (`key` as in [`has_own_key`](Scope::has_own_key)). A proxy's
    /// trap runs, so it can throw.
    fn is_own_enumerable(&mut self, object: R::Object<'s>, key: R::Value<'s>) -> JsResult<bool>;
    /// `key in object`.
    fn has(&mut self, object: R::Object<'s>, key: &str) -> JsResult<bool>;
    /// `Object.hasOwn(object, key)`: an own property, enumerable or not. A proxy's traps
    /// run, so it can throw.
    fn has_own(&mut self, object: R::Object<'s>, key: &str) -> JsResult<bool>;
    /// `delete object[key]`; false when the property could not be deleted.
    fn delete(&mut self, object: R::Object<'s>, key: &str) -> JsResult<bool>;
    /// Defines a data property, as `Object.defineProperty` with a value would.
    fn define(&mut self, object: R::Object<'s>, key: &str, value: R::Value<'s>, flags: PropertyFlags) -> JsResult<()>;
    /// `Reflect.setPrototypeOf(object, prototype)`, `None` being `null`: false when the
    /// prototype could not be changed (a non-extensible object, a cycle, `Object.prototype`).
    /// A proxy's trap runs, so it can throw. Nothing a page can replace is called.
    fn set_prototype(&mut self, object: R::Object<'s>, prototype: Option<R::Object<'s>>) -> JsResult<bool>;

    /// A function object that calls `call`. `length` is its `length` property.
    ///
    /// Engines: one trampoline for all natives, which finds `call` in the function's own
    /// data (V8: `FunctionBuilder::data`; SpiderMonkey: a reserved slot or `JSJitInfo`).
    fn new_function(&mut self, name: &str, length: u32, call: NativeFn<R>) -> JsResult<R::Function<'s>>;
    /// `f.call(this, ...args)`.
    fn call(&mut self, f: R::Function<'s>, this: R::Value<'s>, args: &[R::Value<'s>]) -> JsResult<R::Value<'s>>;
    /// `new f(...args)`.
    fn construct(&mut self, f: R::Function<'s>, args: &[R::Value<'s>]) -> JsResult<R::Object<'s>>;

    /// Compiles and runs a classic script. A syntax error is thrown like any exception.
    fn evaluate(&mut self, source: &str, origin: &ScriptOrigin) -> JsResult<R::Value<'s>>;

    /// Compiles module `source` and keeps it in the realm as the module `key`, which names it
    /// from then on; `origin.url` is its `import.meta.url`. `resolve` gives the key of the
    /// module each import specifier names. Answers with those keys, in source order, each
    /// once. A source that does not parse throws its `SyntaxError`, a specifier `resolve` has
    /// no key for a `TypeError`; nothing is kept then.
    ///
    /// Engines: V8 `script_compiler::compile_module`; SpiderMonkey `JS::CompileModule`. An
    /// engine without modules throws a `TypeError`.
    fn compile_module(
        &mut self,
        _key: &str,
        _source: &str,
        _origin: &ScriptOrigin,
        _resolve: &dyn Fn(&str) -> Option<String>,
    ) -> JsResult<Vec<String>> {
        Err(self.throw_error(ErrorKind::TypeError, "modules are not supported"))
    }
    /// Links module `key` to the modules it imports, and theirs, all compiled before, and
    /// evaluates what of that graph was not evaluated yet. Answers with the promise of the
    /// evaluation, which a top-level `await` keeps pending. Throws a link error, and what the
    /// evaluation threw before it was settled: the promise is then rejected and counts as
    /// handled, so it is not reported a second time.
    fn evaluate_module(&mut self, _key: &str) -> JsResult<R::Promise<'s>> {
        Err(self.throw_error(ErrorKind::TypeError, "modules are not supported"))
    }
    /// The namespace object of module `key`, once it is linked.
    fn module_namespace(&mut self, _key: &str) -> JsResult<R::Object<'s>> {
        Err(self.throw_error(ErrorKind::TypeError, "modules are not supported"))
    }
    /// The `import()` calls since the last call, oldest first. Each one's promise stays
    /// pending until the host settles it through the import's resolver.
    ///
    /// Engines: V8 the isolate's dynamic import callback. One that keeps none gives nothing,
    /// and `import()` rejects there.
    fn take_imports(&mut self) -> Vec<Import<R>> {
        Vec::new()
    }

    /// Throws `value`. Returns the [`Thrown`] to pass on:
    /// `return Err(s.throw(value))`.
    fn throw(&mut self, value: R::Value<'s>) -> Thrown;
    /// Throws a new built-in error with `message`: `return Err(s.throw_error(...))`.
    fn throw_error(&mut self, kind: ErrorKind, message: &str) -> Thrown;

    /// Runs `f` and catches what it threw. For the host, and for bindings the spec tells to
    /// "report the exception" and go on (each event listener, each timer callback).
    ///
    /// A [`Caught::Terminated`] must be passed on, not handled: map it back to
    /// `Err(Thrown)` (`Err(ended.into())`). The termination stays requested until the outermost call returns
    /// (see [`Terminator`]).
    fn try_catch<T>(&mut self, f: impl FnOnce(&mut Self) -> JsResult<T>) -> Result<T, Caught<'s, R>>;

    /// Runs `f` in a child scope; its handles are released when it returns. For loops that
    /// make many short-lived values. Plain data comes out.
    fn nested<T>(&mut self, f: impl for<'t> FnOnce(&mut R::Scope<'t>) -> T) -> T;
    /// As [`nested`](Scope::nested), with `values` of this scope given to `f` as handles of
    /// the child: `s.nested_with([event, listener], |inner, [event, listener]| ...)`. A handle
    /// captured from outside cannot be used with `inner`; its type names the outer scope.
    ///
    /// Engines: give back the same values. On V8 a parent's `Local` is good in a child
    /// scope, so only the lifetime shortens. On SpiderMonkey the parent's rooted vector
    /// outlives the child, so its handles stay rooted.
    fn nested_with<T, const N: usize>(
        &mut self,
        values: [R::Value<'s>; N],
        f: impl for<'t> FnOnce(&mut R::Scope<'t>, [R::Value<'t>; N]) -> T,
    ) -> T;
    /// As [`nested_with`](Scope::nested_with), and the value `f` returns comes out as a handle
    /// of this scope; the child's other handles are released. Nothing comes out when `f`
    /// fails.
    ///
    /// `f` gets the child as `&'t mut`: Rust lets a closure return an `R::Value<'t>` only
    /// when `'t` is in a reference among its arguments.
    ///
    /// Engines: V8 runs `f` in an `EscapableHandleScope` and escapes the value; SpiderMonkey
    /// truncates the child's rooted vector and roots the value in the parent's.
    fn nested_escape<const N: usize>(
        &mut self,
        values: [R::Value<'s>; N],
        f: impl for<'t> FnOnce(&'t mut R::Scope<'t>, [R::Value<'t>; N]) -> JsResult<R::Value<'t>>,
    ) -> JsResult<R::Value<'s>>;

    /// A new instance of class `C` carrying `data`. The class's prototype is made on first
    /// use in this realm and kept.
    ///
    /// The slots `data` reports are marked here, and from then on take stores
    /// ([`Traced`]); a slot stored to before the call holds nothing after it.
    ///
    /// Engines: put `data` in the engine's heap, tied to the object, so the collector traces
    /// it ([`Trace`](crate::Trace)) and drops it with the object (V8: a cppgc object through
    /// `Object::wrap`; SpiderMonkey: a reserved slot, with trace and finalize hooks). Before
    /// that, once, trace `data` with a `Tracer` that marks each slot it is given
    /// ([`Traced::mark`](crate::Traced::mark)), ties it to this realm, and reports nothing to
    /// the collector.
    ///
    /// Engines: called from a class's constructor native, the instance a `new` expression
    /// gets the prototype WebIDL's "internally create a new object implementing the
    /// interface" gives it: `new.target.prototype` when that is an object, so
    /// `class Sub extends C {}` gives `Sub.prototype`; otherwise `C`'s prototype in
    /// `new.target`'s realm. An exception from reading `new.target.prototype` is passed on.
    /// The engine does this for the first such instance as it makes it (V8 has read the
    /// prototype for the call's receiver before the native runs, and that read throws there).
    fn new_instance<C: Class<R>>(&mut self, data: C::Data) -> JsResult<R::Object<'s>>;
    /// The data of `object`, if it is an instance of `C` or of a class that extends `C`.
    /// `None` for anything else, ordinary objects included.
    ///
    /// The reference is good for `'s`: the object is alive while its handle is, and the
    /// engine must keep the data at one address for as long as the object lives, through
    /// any collection.
    ///
    /// The data is the instance's own, or, where a class between the instance's and `C`
    /// carries other data than its parent ([`Class::UPCAST`](crate::Class::UPCAST)), the
    /// part of it that is `C`'s.
    ///
    /// Engines: check that the object is native at all before reading it (V8's
    /// `Object::unwrap` reads any object as a wrapper), then the class chain, in constant
    /// time (each class knows its depth and ancestors). Only where the data changes between
    /// the instance's class and `C` does it walk the classes between, upcasting at each change.
    fn unwrap<C: Class<R>>(&mut self, object: R::Object<'s>) -> Option<&'s C::Data>;
    /// The constructor of class `C` in this realm (the interface object), for the host to
    /// put on the global: `Node`, `Element`, ...
    fn constructor<C: Class<R>>(&mut self) -> JsResult<R::Function<'s>>;

    /// The namespace object of `N` in this realm, for the host to put on the global
    /// (`console`). The realm keeps `data` until it is dropped, for the namespace's
    /// operations to reach with [`Scope::namespace`]. Once per realm: a second call throws a
    /// `TypeError` and drops its `data`.
    ///
    /// The slots `data` reports are marked here, as in [`Scope::new_instance`]; a slot
    /// stored to before the call holds nothing after it.
    ///
    /// Engines: make the object as WebIDL's "create a namespace object" does: an ordinary
    /// object whose prototype is `Object.prototype` (or, with
    /// [`Namespace::EMPTY_PROTOTYPE`](crate::Namespace::EMPTY_PROTOTYPE), a new empty object
    /// whose prototype is `Object.prototype`), with the members as own properties,
    /// operations that are not constructors and check no receiver, and a `@@toStringTag` of
    /// [`Namespace::NAME`](crate::Namespace::NAME). Mark and trace the data as
    /// [`Scope::new_instance`] does, and keep it reachable for the realm's life, also when no
    /// script can reach the object. Refuse (with a `TypeError`) a member with a setter or
    /// flagged `unforgeable`.
    fn new_namespace<N: Namespace<R>>(&mut self, data: N::Data) -> JsResult<R::Object<'s>>;
    /// The data of namespace `N` in this realm; `None` before [`Scope::new_namespace`].
    ///
    /// The reference is good for `'s`: the realm keeps the data at one address until it is
    /// dropped.
    fn namespace<N: Namespace<R>>(&mut self) -> Option<&'s N::Data>;

    /// Puts `value` (or nothing) in a traced slot. Does nothing when the slot is not marked:
    /// it is not in data handed to [`Scope::new_instance`] or [`Scope::new_namespace`] (see
    /// [`Traced`]).
    ///
    /// A slot belongs to the realm whose [`Scope::new_instance`] or [`Scope::new_namespace`]
    /// marked it. A slot a [`TracedList`](crate::TracedList) or
    /// [`TracedMap`](crate::TracedMap) adds belongs to the realm of its list or map. The data
    /// that holds a slot is traced by that realm only, so only that realm stores into it.
    ///
    /// Engines: refuse a slot that is not marked
    /// ([`Traced::is_marked`](crate::Traced::is_marked)) before anything else. This is where
    /// the write barrier goes. Check the slot's realm, and tie a slot that has none yet (one
    /// a list or map added) to this one: a store from another realm is a broken invariant
    /// (V8 aborts: a handle of one isolate cannot be reset from another).
    fn store(&mut self, slot: Pin<&Traced<R>>, value: Option<R::Value<'s>>);
    /// The slot's value; `None` when it is empty or belongs to another realm.
    ///
    /// Engines: check the slot's realm, as for [`Scope::rooted`].
    fn load(&mut self, slot: Pin<&Traced<R>>) -> Option<R::Value<'s>>;
    /// Keeps `value` alive until the root is dropped. For the host only: a root in native
    /// data keeps that data's object alive through itself, and leaks every cycle through it.
    /// Namespace data, which the realm keeps for its whole life, may hold one.
    fn root(&mut self, value: R::Value<'s>) -> Root<R>;
    /// The rooted value; `None` for a root another realm made.
    ///
    /// Engines: check the root's realm. On V8 a handle of one isolate used in another is
    /// undefined behaviour.
    fn rooted(&mut self, root: &Root<R>) -> Option<R::Value<'s>>;
    /// Keeps `resolver` alive until the root is dropped, so a later task can settle its
    /// promise: the host's side of an async call (a fetch, a timer). For the host only, as
    /// [`Scope::root`].
    ///
    /// Only a resolver of [`Scope::new_promise`] goes in, not a promise, so a promise script
    /// made cannot be settled through the root:
    ///
    /// ```compile_fail,E0308
    /// use gosub_js::{ResolverRoot, Runtime, Scope};
    ///
    /// fn keep<'s, R: Runtime>(s: &mut R::Scope<'s>, promise: R::Promise<'s>) -> ResolverRoot<R> {
    ///     s.root_resolver(promise)
    /// }
    /// ```
    ///
    /// Engines: give [`Runtime::Resolver`] a type that no promise or other value converts
    /// into; that is what keeps a script's promise out of the root.
    fn root_resolver(&mut self, resolver: R::Resolver<'s>) -> ResolverRoot<R>;
    /// The rooted resolver; `None` for a root another realm made.
    ///
    /// Engines: check the root's realm, as for [`Scope::rooted`].
    fn rooted_resolver(&mut self, root: &ResolverRoot<R>) -> Option<R::Resolver<'s>>;
    /// Holds `value` without keeping it alive. After the collector has freed the value,
    /// `collected` runs once, on the realm's thread, at a time the engine picks: it may run
    /// late, during an engine call, or not at all (when the realm goes first). It gets no
    /// scope and must not call into the engine; it runs only while the `Weak` lives.
    ///
    /// Engines: run `collected` outside the marking, as V8's second-pass weak callback does,
    /// and by the time the `enter` in which the collector freed the value returns.
    fn weak(&mut self, value: R::Value<'s>, collected: Box<dyn FnOnce()>) -> Weak<R>;
    /// The value, while it lives; `None` once it is collected, or for a `Weak` another realm
    /// made.
    fn weak_value(&mut self, weak: &Weak<R>) -> Option<R::Value<'s>>;

    /// Queues `f` as a microtask (`queueMicrotask`).
    fn enqueue_job(&mut self, f: R::Function<'s>);
    /// Runs the queued jobs, the ones they queue included. Called by the host only, at a
    /// microtask checkpoint. An exception in a job does not stop the others; termination
    /// does, and is returned.
    fn run_jobs(&mut self) -> Result<(), Ended>;
    /// What no script caught since the last call: exceptions jobs threw, and promises that
    /// were rejected without a handler and have none yet, oldest first. A promise that got
    /// a handler before this call is not in it.
    ///
    /// Engines: V8 a message listener and the promise reject callback. One that keeps none
    /// gives nothing, and the host reports nothing.
    fn take_uncaught(&mut self) -> Vec<Uncaught<'s, R>> {
        Vec::new()
    }
    /// A new pending promise and what settles it.
    fn new_promise(&mut self) -> JsResult<R::Resolver<'s>>;
    fn promise(&mut self, resolver: R::Resolver<'s>) -> R::Promise<'s>;
    fn resolve(&mut self, resolver: R::Resolver<'s>, value: R::Value<'s>) -> JsResult<()>;
    fn reject(&mut self, resolver: R::Resolver<'s>, reason: R::Value<'s>) -> JsResult<()>;
}

/// The functions of an accessor property, as [`Scope::own_accessor`] finds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accessor {
    Getter,
    Setter,
    /// A getter and a setter.
    Both,
}

/// The attributes of a property made with [`Scope::define`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropertyFlags {
    pub writable: bool,
    pub enumerable: bool,
    pub configurable: bool,
}

impl PropertyFlags {
    /// What an assignment would make: writable, enumerable, configurable.
    pub const DEFAULT: Self = Self {
        writable: true,
        enumerable: true,
        configurable: true,
    };
    /// A WebIDL constant: enumerable, neither writable nor configurable.
    pub const CONSTANT: Self = Self {
        writable: false,
        enumerable: true,
        configurable: false,
    };
}
