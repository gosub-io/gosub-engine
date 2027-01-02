//! `Realm` on V8: an isolate, its cppgc heap and one context.

use std::any::TypeId;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use gosub_js::{InitError, Position, Realm, RealmOptions};

use crate::js::class::ClassEntry;
use crate::js::scope::{message_text, V8Scope};
use crate::js::V8;
use crate::v8::{buffer_allocator, HeapLimit};
use crate::{V8Engine, V8Terminator};

static NEXT_REALM: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// The realm whose scope is open on this thread, if any.
    static OPEN: Cell<Option<u64>> = const { Cell::new(None) };
}

/// A realm: one isolate with its own heap, limits and termination, and one context in it.
/// Made with [`Realm::new`] after [`Runtime::init`](gosub_js::Runtime::init).
pub struct V8Realm {
    // dropped before the isolate
    context: v8::Global<v8::Context>,
    // The context's microtask queue, its own so that it can be dropped (`drop_jobs`).
    // Dropped before the isolate, whose heap holds it.
    jobs: v8::MicrotaskQueueHandle,
    // Never replaced: the realm's state and handles belong to this one.
    isolate: v8::OwnedIsolate,
    id: u64,
}

/// What the realm's scopes share, in an isolate slot.
pub(crate) struct RealmState {
    pub(crate) id: u64,
    /// How many natives are running, one inside the other.
    pub(crate) in_callback: Cell<usize>,
    pub(crate) heap: Option<Rc<HeapLimit>>,
    /// A call went past the heap limit and returned or threw, and was failed for it
    /// (`V8Scope::take_hit_past_limit`): the outermost try-catch reports it as
    /// `Ended::OutOfMemory`.
    pub(crate) ran_out: Cell<bool>,
    /// Such a call left the limit raised: the host's next call into V8 puts it back first
    /// (`V8Scope::settle`).
    pub(crate) restore_due: Cell<bool>,
    /// A call at the host's level came back terminated, and the termination was not taken
    /// yet (`V8Scope::take_termination`, or the end of `enter`). Until then a hit on the heap
    /// limit is V8's to report, not one a call went past (`V8Scope::take_hit_past_limit`).
    pub(crate) ended: Cell<bool>,
    /// A native panicked, and the script that called it is being ended for it.
    pub(crate) panicked: Cell<bool>,
    /// For each class constructor running, innermost last: its class, its depth, and the
    /// prototype its first instance takes, until that instance is made.
    pub(crate) constructing: RefCell<Vec<Constructing>>,
    /// The classes set up so far, by class id.
    pub(crate) classes: RefCell<HashMap<TypeId, Rc<ClassEntry>>>,
    /// The namespace objects, by namespace id. Held for the realm's life: their data is
    /// handed out for as long as a scope is open (`class::namespace`).
    pub(crate) namespaces: RefCell<HashMap<TypeId, v8::Global<v8::Object>>>,
    /// `Reflect.set`, as the realm started with it.
    pub(crate) reflect_set: v8::Global<v8::Function>,
    /// `Reflect.setPrototypeOf`, as the realm started with it.
    pub(crate) reflect_set_prototype_of: v8::Global<v8::Function>,
    /// `Object.prototype`, as the realm started with it.
    pub(crate) object_prototype: v8::Global<v8::Value>,
    /// `%Error.prototype%`, for a class whose prototype inherits from it.
    pub(crate) error_prototype: v8::Global<v8::Value>,
    /// The `valueOf` of each boxed primitive's prototype, as the realm started with it.
    pub(crate) value_of: ValueOf,
    /// What no script caught, until the host takes it (`Scope::take_uncaught`). Pushed by the
    /// isolate's message listener and promise reject callback, which run no JS.
    pub(crate) uncaught: RefCell<Vec<Pending>>,
    /// The length of their messages and URLs, in UTF-16 units: copies outside the heap, as
    /// [`import_units`](Self::import_units).
    pub(crate) uncaught_units: Cell<usize>,
    /// The modules compiled so far, by the key the host gave each (`Scope::compile_module`).
    pub(crate) modules: RefCell<HashMap<String, ModuleEntry>>,
    /// The `import()` calls the host has not taken yet (`Scope::take_imports`).
    pub(crate) imports: RefCell<Vec<PendingImport>>,
    /// The length of their specifiers and referrers, in UTF-16 units: copies outside the
    /// heap, which its limit does not see.
    pub(crate) import_units: Cell<usize>,
}

/// The most `import()` calls the host has not taken yet ([`RealmState::imports`]); one more is
/// rejected.
const PENDING_IMPORTS_MOST: usize = 4096;

/// The most UTF-16 units of specifier and referrer they may hold together
/// ([`RealmState::import_units`]).
const PENDING_IMPORT_UNITS_MOST: usize = 4 * 1024 * 1024;

/// The most exceptions and rejections kept for the host ([`RealmState::uncaught`]); what
/// comes after is not reported.
const UNCAUGHT_MOST: usize = 4096;

/// The most UTF-16 units of message and URL they may hold together
/// ([`RealmState::uncaught_units`]). A single longer one is not reported either.
const UNCAUGHT_UNITS_MOST: usize = 4 * 1024 * 1024;

/// One entry of [`RealmState::modules`].
pub(crate) struct ModuleEntry {
    pub(crate) module: v8::Global<v8::Module>,
    /// Its identity hash, to find the entry of a module V8 hands to a callback.
    pub(crate) hash: std::num::NonZeroI32,
    /// Its `import.meta.url`.
    pub(crate) url: String,
    /// The key of the module each of its import specifiers names.
    pub(crate) imports: HashMap<String, String>,
}

impl RealmState {
    /// The entry of `module`, which a callback was handed.
    pub(crate) fn module_entry<'a>(
        modules: &'a HashMap<String, ModuleEntry>,
        scope: &v8::PinScope<'_, '_>,
        module: v8::Local<'_, v8::Module>,
    ) -> Option<&'a ModuleEntry> {
        let hash = module.get_identity_hash();
        modules
            .values()
            .find(|entry| entry.hash == hash && v8::Local::new(scope, &entry.module) == module)
    }
}

/// One entry of [`RealmState::imports`].
pub(crate) struct PendingImport {
    pub(crate) specifier: String,
    pub(crate) referrer: String,
    pub(crate) resolver: v8::Global<v8::PromiseResolver>,
}

/// One entry of [`RealmState::uncaught`].
pub(crate) enum Pending {
    Exception {
        value: v8::Global<v8::Value>,
        message: String,
        position: Position,
    },
    Rejection {
        promise: v8::Global<v8::Promise>,
        reason: v8::Global<v8::Value>,
        muted: bool,
    },
}

/// The built-in `valueOf` of `Number.prototype`, `String.prototype`, ... Each gives the
/// primitive in its internal slot and calls nothing (thisNumberValue and the like).
pub(crate) struct ValueOf {
    pub(crate) number: v8::Global<v8::Function>,
    pub(crate) string: v8::Global<v8::Function>,
    pub(crate) boolean: v8::Global<v8::Function>,
    pub(crate) big_int: v8::Global<v8::Function>,
    pub(crate) symbol: v8::Global<v8::Function>,
}

/// A class constructor that is running, until its first instance takes new.target's
/// prototype (`class::new_instance`).
pub(crate) struct Constructing {
    pub(crate) class: TypeId,
    /// `in_callback` inside the constructor's native: a native it calls in turn is deeper.
    pub(crate) depth: usize,
    pub(crate) pending: Option<v8::Global<v8::Value>>,
}

impl RealmState {
    pub(crate) fn of(isolate: &v8::Isolate) -> Rc<Self> {
        match isolate.get_slot::<Rc<Self>>() {
            Some(state) => Rc::clone(state),
            // a scope of this crate is only ever opened on a realm's isolate
            None => broken("a scope without a realm"),
        }
    }
}

/// An invariant of this crate does not hold: stop, as V8 does in that case.
pub(crate) fn broken(what: &str) -> ! {
    log::error!("gosub_js_v8: {what}");
    std::process::abort()
}

/// The thread's claim on an open scope, released when the scope ends.
struct Open;

impl Open {
    fn claim(realm: u64) -> Self {
        OPEN.with(|open| {
            if open.get().is_some_and(|other| other != realm) {
                // the handles of both realms would be alive, and nothing in their types
                // tells them apart
                broken("a realm was entered while a scope of another realm was open");
            }
            open.set(Some(realm));
        });
        Self
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        OPEN.with(|open| open.set(None));
    }
}

/// The isolate is the thread's current one while this lives.
///
/// Holds V8's pointer to the isolate, not a pointer to the realm's `OwnedIsolate`: the
/// scopes in `enter` borrow that mutably while this lives.
struct Entered(v8::UnsafeRawIsolatePtr);

impl Entered {
    fn new(isolate: &mut v8::Isolate) -> Self {
        // SAFETY: left again in `drop`, in the reverse order of entering
        unsafe { isolate.enter() };
        // SAFETY: only turned back into an `Isolate` in `drop`, while the isolate lives
        Self(unsafe { isolate.as_raw_isolate_ptr() })
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        // SAFETY: entered in `new`; the isolate outlives this guard, which lives in a
        // function that borrows the realm
        unsafe { v8::Isolate::from_raw_isolate_ptr(self.0).exit() }
    }
}

impl V8Realm {
    fn make(options: &RealmOptions) -> Result<Self, InitError> {
        let Some(platform) = V8Engine::platform() else {
            return Err(InitError("V8 is not initialized: call `V8::init` first".to_owned()));
        };
        // marks and sweeps on this thread, inside engine calls, never concurrently
        let heap = v8::cppgc::Heap::create(
            platform,
            v8::cppgc::HeapCreateParams {
                marking_support: v8::cppgc::MarkingType::Atomic,
                sweeping_support: v8::cppgc::SweepingType::Atomic,
            },
        );
        let mut params = v8::CreateParams::default().cpp_heap(heap);
        let buffer_refused = Arc::new(AtomicBool::new(false));
        if let Some(limit) = options.heap_limit {
            // array buffers live outside the heap: they get a limit of the same size
            params = params
                .heap_limits(0, limit)
                .array_buffer_allocator(buffer_allocator(limit, Arc::clone(&buffer_refused)));
        }
        let mut isolate = v8::Isolate::new(params);
        isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
        // jobs run when the host checkpoints (`Scope::run_jobs`), not when a script returns
        let jobs = v8::MicrotaskQueue::new(&mut isolate, v8::MicrotasksPolicy::Explicit);

        let heap_limit = options.heap_limit;
        let made = {
            v8::scope!(let scope, &mut isolate);
            let options = v8::ContextOptions {
                microtask_queue: Some(std::ptr::from_ref::<v8::MicrotaskQueue>(&jobs).cast_mut()),
                ..Default::default()
            };
            let context = v8::Context::new(scope, options);
            let scope = &mut v8::ContextScope::new(scope, context);
            let object_prototype = v8::Object::new(scope).get_prototype(scope);
            let error_prototype = error_prototype(scope);
            let set = reflect(scope, "set");
            let set_prototype_of = reflect(scope, "setPrototypeOf");
            let value_of = value_of(scope);
            let guarded = match heap_limit {
                Some(limit) => limit_resizable_buffers(scope, limit),
                None => Some(()),
            };
            set.zip(set_prototype_of)
                .filter(|_| guarded.is_some())
                .zip(object_prototype)
                .zip(error_prototype)
                .zip(value_of)
                .map(
                    |((((set, set_prototype_of), object_prototype), error_prototype), value_of)| {
                        (
                            v8::Global::new(scope, context),
                            v8::Global::new(scope, set),
                            v8::Global::new(scope, set_prototype_of),
                            v8::Global::new(scope, object_prototype),
                            v8::Global::new(scope, error_prototype),
                            value_of,
                        )
                    },
                )
        };
        let Some((context, reflect_set, reflect_set_prototype_of, object_prototype, error_prototype, value_of)) = made
        else {
            return Err(InitError("the realm's context could not be set up".to_owned()));
        };

        // installed once nothing can fail, so the state that owns it outlives the callback
        let heap = options
            .heap_limit
            .map(|_| HeapLimit::install(&mut isolate, buffer_refused));
        let id = NEXT_REALM.fetch_add(1, Ordering::Relaxed);
        isolate.set_slot(Rc::new(RealmState {
            id,
            in_callback: Cell::new(0),
            ran_out: Cell::new(false),
            restore_due: Cell::new(false),
            ended: Cell::new(false),
            panicked: Cell::new(false),
            heap,
            constructing: RefCell::new(Vec::new()),
            classes: RefCell::new(HashMap::new()),
            namespaces: RefCell::new(HashMap::new()),
            reflect_set,
            reflect_set_prototype_of,
            object_prototype,
            error_prototype,
            value_of,
            uncaught: RefCell::new(Vec::new()),
            uncaught_units: Cell::new(0),
            modules: RefCell::new(HashMap::new()),
            imports: RefCell::new(Vec::new()),
            import_units: Cell::new(0),
        }));
        isolate.add_message_listener(on_message);
        isolate.set_promise_reject_callback(on_reject);
        isolate.set_host_import_module_dynamically_callback(import_dynamically);
        isolate.set_host_initialize_import_meta_object_callback(import_meta);
        // V8 enters an isolate when it is made. Left here, and entered for each use:
        // another realm on this thread may be used in between.
        // SAFETY: it is the current isolate, having just been made
        unsafe { isolate.exit() };

        Ok(Self {
            context,
            jobs,
            isolate,
            id,
        })
    }
}

/// An exception nobody caught reached V8's top level: one a job threw. Kept for the host.
/// Exceptions in the host's own calls are caught by its `TryCatch`, which reports none here.
unsafe extern "C" fn on_message(message: v8::Local<v8::Message>, exception: v8::Local<v8::Value>) {
    v8::callback_scope!(unsafe scope, message);
    let Some(state) = scope.get_slot::<Rc<RealmState>>().cloned() else {
        return;
    };
    // counted before anything is copied
    let url = message
        .get_script_resource_name(scope)
        .and_then(|name| v8::Local::<v8::String>::try_from(name).ok());
    let units = state.uncaught_units.get() + message.get(scope).length() + url.map_or(0, |url| url.length());
    if state.uncaught.borrow().len() >= UNCAUGHT_MOST || units > UNCAUGHT_UNITS_MOST {
        log::debug!("too many uncaught exceptions: one is not reported");
        return;
    }
    state.uncaught_units.set(units);
    let (text, position) = message_text(scope, message);
    state.uncaught.borrow_mut().push(Pending::Exception {
        value: v8::Global::new(scope, exception),
        message: text,
        position,
    });
}

/// A promise was rejected without a handler, or got its first handler after that (HTML
/// 8.1.7.3, the "about-to-be-notified rejected promises list").
unsafe extern "C" fn on_reject(message: v8::PromiseRejectMessage) {
    v8::callback_scope!(unsafe scope, &message);
    let promise = message.get_promise();
    let Some(state) = scope.get_slot::<Rc<RealmState>>().cloned() else {
        return;
    };
    match message.get_event() {
        v8::PromiseRejectEvent::PromiseRejectWithNoHandler => {
            if state.uncaught.borrow().len() >= UNCAUGHT_MOST {
                log::debug!("too many unhandled rejections: one is not reported");
                return;
            }
            let reason = message.get_value().unwrap_or_else(|| v8::undefined(scope).into());
            // of the script running now, whichever made the reason: a message about a value
            // that is no error is placed where the code is
            let nothing = v8::undefined(scope).into();
            let muted = v8::Exception::create_message(scope, nothing).is_opaque();
            state.uncaught.borrow_mut().push(Pending::Rejection {
                promise: v8::Global::new(scope, promise),
                reason: v8::Global::new(scope, reason),
                muted,
            });
        }
        v8::PromiseRejectEvent::PromiseHandlerAddedAfterReject => {
            state.uncaught.borrow_mut().retain(|pending| match pending {
                Pending::Rejection { promise: kept, .. } => v8::Local::new(scope, kept) != promise,
                Pending::Exception { .. } => true,
            });
        }
        _ => {}
    }
}

/// A script called `import()`: the promise it gets stays pending until the host has loaded the
/// module and settles it (`Scope::take_imports`). Runs no JS.
fn import_dynamically<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    _options: v8::Local<'s, v8::Data>,
    resource_name: v8::Local<'s, v8::Value>,
    specifier: v8::Local<'s, v8::String>,
    _attributes: v8::Local<'s, v8::FixedArray>,
) -> Option<v8::Local<'s, v8::Promise>> {
    let resolver = v8::PromiseResolver::new(scope)?;
    let state = scope.get_slot::<Rc<RealmState>>()?.clone();
    // code made by `eval` or `new Function` has no name
    let name = resource_name
        .is_string()
        .then(|| resource_name.to_string(scope))
        .flatten();
    // counted before anything is copied
    let units = state.import_units.get() + specifier.length() + name.map_or(0, |name| name.length());
    if state.imports.borrow().len() >= PENDING_IMPORTS_MOST || units > PENDING_IMPORT_UNITS_MOST {
        let message = v8::String::new(scope, "import(): too many imports pending")?;
        let error = v8::Exception::type_error(scope, message);
        resolver.reject(scope, error)?;
        return Some(resolver.get_promise(scope));
    }
    state.import_units.set(units);
    let referrer = name.map(|name| name.to_rust_string_lossy(scope)).unwrap_or_default();
    state.imports.borrow_mut().push(PendingImport {
        specifier: specifier.to_rust_string_lossy(scope),
        referrer,
        resolver: v8::Global::new(scope, resolver),
    });
    Some(resolver.get_promise(scope))
}

/// The first read of a module's `import.meta`: its `url` is the URL the host compiled it as.
unsafe extern "C" fn import_meta(
    context: v8::Local<v8::Context>,
    module: v8::Local<v8::Module>,
    meta: v8::Local<v8::Object>,
) {
    v8::callback_scope!(unsafe scope, context);
    let Some(state) = scope.get_slot::<Rc<RealmState>>().cloned() else {
        return;
    };
    let modules = state.modules.borrow();
    let Some(entry) = RealmState::module_entry(&modules, scope, module) else {
        return;
    };
    let (Some(key), Some(url)) = (v8::String::new(scope, "url"), v8::String::new(scope, &entry.url)) else {
        return;
    };
    let _ = meta.create_data_property(scope, key.into(), url.into());
}

/// `%Error.prototype%` of a new context: the prototype of an error V8 makes, without
/// reading the global `Error`.
fn error_prototype<'s>(scope: &v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::Value>> {
    let message = v8::String::empty(scope);
    v8::Exception::error(scope, message)
        .to_object(scope)?
        .get_prototype(scope)
}

/// Makes a resizable or growable buffer whose `maxByteLength` is past `limit` a `RangeError`.
/// V8 reserves such a buffer's memory itself, outside the realm's array buffer allocator
/// (`buffer_allocator`), and aborts for one of 32 GiB or more unless told otherwise
/// (`V8Engine::initialize_with`). So the limit holds per buffer here, not for all of them.
///
/// The constructors are wrapped where they are reachable: on the global and as their
/// prototype's `constructor`, so that `instanceof`, subclasses and `slice` go through the
/// wrapper too. What the wrapper uses is taken before any script runs, so a page cannot swap
/// it out. The length is converted first and the option read once (ECMA-262 25.1.4.1), and
/// both are handed on as numbers. `Function.prototype.toString` of a wrapper has no name:
/// `function () { [native code] }`.
fn limit_resizable_buffers(scope: &mut v8::PinScope<'_, '_>, limit: usize) -> Option<()> {
    const LIMIT: &str = r#"(limit) => {
        const construct = Reflect.construct;
        const trunc = Math.trunc;
        const Range = RangeError;
        for (const name of ["ArrayBuffer", "SharedArrayBuffer"]) {
            const Buffer = globalThis[name];
            if (typeof Buffer !== "function") continue;
            // no prototype: a trap a page puts on Object.prototype would be the handler's,
            // and a `get` trap is handed the constructor itself
            const limited = new Proxy(Buffer, {
                __proto__: null,
                construct(target, args, newTarget) {
                    const length = +(args.length > 0 ? args[0] : undefined);
                    const index = trunc(length) || 0;
                    // not an index: the constructor throws before it reads the option
                    if (args.length < 2 || !(index >= 0 && index <= 2 ** 53 - 1)) {
                        return construct(target, [length], newTarget);
                    }
                    const options = args[1];
                    if (options === null || (typeof options !== "object" && typeof options !== "function")) {
                        return construct(target, [length], newTarget);
                    }
                    const option = options.maxByteLength;
                    if (option === undefined) {
                        return construct(target, [length], newTarget);
                    }
                    const max = +option;
                    if (trunc(max) > limit) {
                        throw new Range(`${name}: maxByteLength is past the page's limit`);
                    }
                    return construct(target, [length, { maxByteLength: max }], newTarget);
                },
            });
            // same attributes: only the value changes
            Object.defineProperty(globalThis, name, { value: limited });
            Object.defineProperty(Buffer.prototype, "constructor", { value: limited });
        }
    }"#;
    let code = v8::String::new(scope, LIMIT)?;
    let install: v8::Local<v8::Function> = v8::Script::compile(scope, code, None)?.run(scope)?.try_into().ok()?;
    let limit = v8::Number::new(scope, limit as f64);
    let receiver = v8::undefined(scope);
    install.call(scope, receiver.into(), &[limit.into()])?;
    Some(())
}

/// `Reflect[name]` of a new context, before any script ran in it.
fn reflect<'s>(scope: &v8::PinScope<'s, '_>, name: &str) -> Option<v8::Local<'s, v8::Function>> {
    let global = scope.get_current_context().global(scope);
    let key = v8::String::new(scope, "Reflect")?;
    let reflect: v8::Local<v8::Object> = global.get(scope, key.into())?.try_into().ok()?;
    let key = v8::String::new(scope, name)?;
    reflect.get(scope, key.into())?.try_into().ok()
}

fn value_of(scope: &v8::PinScope<'_, '_>) -> Option<ValueOf> {
    let global = scope.get_current_context().global(scope);
    let built_in = |name: &str| -> Option<v8::Global<v8::Function>> {
        let key = v8::String::new(scope, name)?;
        let constructor: v8::Local<v8::Object> = global.get(scope, key.into())?.try_into().ok()?;
        let key = v8::String::new(scope, "prototype")?;
        let prototype: v8::Local<v8::Object> = constructor.get(scope, key.into())?.try_into().ok()?;
        let key = v8::String::new(scope, "valueOf")?;
        let f: v8::Local<v8::Function> = prototype.get(scope, key.into())?.try_into().ok()?;
        Some(v8::Global::new(scope, f))
    };
    Some(ValueOf {
        number: built_in("Number")?,
        string: built_in("String")?,
        boolean: built_in("Boolean")?,
        big_int: built_in("BigInt")?,
        symbol: built_in("Symbol")?,
    })
}

impl Realm<V8> for V8Realm {
    fn new(options: &RealmOptions) -> Result<Self, InitError> {
        Self::make(options)
    }

    fn enter<T>(&mut self, f: impl for<'s> FnOnce(&mut V8Scope<'s>) -> T) -> T {
        let _open = Open::claim(self.id);
        let _entered = Entered::new(&mut self.isolate);
        // dropped after the scopes below, also when `f` panics
        // SAFETY: only turned back into an `Isolate` in `Restore::drop`, while the realm lives
        let _restore = Restore(unsafe { self.isolate.as_raw_isolate_ptr() });

        let out = {
            v8::scope!(let scope, &mut self.isolate);
            let context = v8::Local::new(scope, &self.context);
            let scope = &mut v8::ContextScope::new(scope, context);
            let scope: &mut v8::PinScope<'_, '_> = scope;
            // SAFETY: the realm's context is entered, and its isolate has the realm's state.
            f(unsafe { V8Scope::from_pin(scope) })
        };
        run_tasks(&self.isolate);
        out
    }

    fn terminator(&self) -> V8Terminator {
        V8Terminator::new(&self.isolate)
    }

    fn reached_heap_limit(&self) -> bool {
        let state = RealmState::of(&self.isolate);
        state.heap.as_ref().is_some_and(|heap| heap.reached())
    }

    fn forget_termination(&mut self) {
        // a heap limit that was hit is put back when `enter` ends, so only the request is left
        self.isolate.cancel_terminate_execution();
    }

    fn drop_jobs(&mut self) {
        let _entered = Entered::new(&mut self.isolate);
        let jobs = v8::MicrotaskQueue::new(&mut self.isolate, v8::MicrotasksPolicy::Explicit);
        {
            v8::scope!(let scope, &mut self.isolate);
            // not entered: V8 does not swap the queue of an entered context
            let context = v8::Local::new(scope, &self.context);
            context.set_microtask_queue(&jobs);
        }
        // the old queue goes with its jobs, none of them run
        self.jobs = jobs;
    }
}

/// Runs the tasks V8 left for the isolate's thread, when `enter` ends: no scope is open and
/// no JS is on the stack, as in a browser between two tasks. Without this they wait for the
/// next collection, which runs what it finds pending first.
///
/// Among them: the second-pass weak callbacks of a collection V8 started on its own (the
/// `collected` hooks of [`Scope::weak`]), V8's own collection and memory reducer steps, and
/// `FinalizationRegistry` cleanups, which call script: they run before the promise jobs the
/// script left, no checkpoint follows them and an exception there is reported to no one
/// (GOS-758). A task that is not due yet stays queued.
fn run_tasks(isolate: &v8::Isolate) {
    let Some(platform) = V8Engine::platform() else {
        return;
    };
    while v8::Platform::pump_message_loop(&platform, isolate, false) {}
}

/// Puts the heap limit back, when `enter` ends, if a script ran into it. A termination
/// nothing caught is cleared by V8 when the outermost call returns; the limit it raised to
/// let the script unwind is not. Nor is it for a call that went past the limit and returned
/// (`V8Scope::take_hit_past_limit`), when the host made no further call into V8 that put it
/// back (`V8Scope::settle`). Holds V8's pointer to the isolate, as [`Entered`] does.
struct Restore(v8::UnsafeRawIsolatePtr);

impl Drop for Restore {
    fn drop(&mut self) {
        // SAFETY: made in `enter` from the realm's isolate, which outlives this; the scopes
        // that borrowed it are gone, and no JS is on the stack
        let isolate = &mut unsafe { v8::Isolate::from_raw_isolate_ptr(self.0) };
        let state = RealmState::of(isolate);
        state.restore_due.set(false);
        state.ended.set(false);
        state.panicked.set(false);
        if let Some(heap) = &state.heap {
            heap.restore(isolate);
        }
    }
}

impl Drop for V8Realm {
    fn drop(&mut self) {
        // An isolate is dropped as the current one, which it leaves itself.
        // SAFETY: not left again; `OwnedIsolate::drop` exits it
        unsafe { self.isolate.enter() };
        if let Some(state) = self.isolate.remove_slot::<Rc<RealmState>>() {
            // the near-heap-limit callback points into the state
            if let Some(heap) = &state.heap {
                heap.uninstall(&mut self.isolate);
            }
            drop(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use gosub_js::{
        Args, Caught, Ended, JsResult, Realm, RealmOptions, Runtime, Scope, ScriptOrigin, Terminator, Thrown,
    };

    use super::{RealmState, V8Realm};
    use crate::js::V8;
    use crate::V8Engine;

    const FILL: &str =
        "(function () { const a = []; for (let i = 0; i < 1024; i++) a.push(new Array(4000).fill(i)); })()";

    fn ended<R: Runtime>(s: &mut R::Scope<'_>, code: &str) -> Option<Ended> {
        match s.try_catch(|s| s.evaluate(code, &ScriptOrigin::default())) {
            Err(Caught::Terminated(ended)) => Some(ended),
            _ => None,
        }
    }

    thread_local! {
        static STOP: RefCell<Option<Box<dyn Fn() -> bool>>> = const { RefCell::new(None) };
        static SEEN: Cell<Option<Ended>> = const { Cell::new(None) };
    }

    /// Asks for its own end, and passes on what its try-catch saw.
    fn stop_and_spin<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
        STOP.with(|stop| stop.borrow().as_ref().map(|stop| stop()));
        SEEN.set(ended::<R>(s, "for (;;) {}"));
        Err(Thrown::pending())
    }

    #[test]
    fn the_heap_limit_is_reached_on_the_realms_thread_only() {
        // a new function each round, called until Sparkplug compiles it: code is built while
        // the heap is at V8's smallest limit
        const COMPILE: &str = "(function () { const a = []; for (let i = 0; ; i++) { \
            const body = 'for (let k = 0; k < 3; k++) s = (s * 31 + k) | 0;'.repeat(20); \
            const f = new Function('x', 'let s = x;' + body + 'return s + ' + i); \
            for (let j = 0; j < 10; j++) f(j); \
            a.push(new Array(200).fill(i)); \
        } })()";

        V8Engine::initialize();
        // realms on several threads at once: with one at a time, a worker's compile lands on the
        // limit only now and then
        std::thread::scope(|threads| {
            for _ in 0..16 {
                threads.spawn(|| {
                    let mut realm = V8Realm::new(&RealmOptions {
                        heap_limit: Some(64 * 1024),
                    })
                    .unwrap();
                    for _ in 0..3 {
                        assert_eq!(realm.enter(|s| ended::<V8>(s, COMPILE)), Some(Ended::OutOfMemory));
                    }
                    let state = RealmState::of(&realm.isolate);
                    assert_eq!(state.heap.as_ref().unwrap().reached_off_thread(), 0);
                });
            }
        });
    }

    #[test]
    fn the_heap_limit_is_put_back_where_v8_had_it() {
        // as for a context (v8/control.rs): the realm's state holds the limit, `enter` puts it back
        V8Engine::initialize();
        let mut realm = V8Realm::new(&RealmOptions {
            heap_limit: Some(8 * 1024 * 1024),
        })
        .unwrap();
        let limit = |realm: &mut V8Realm| realm.isolate.get_heap_statistics().heap_size_limit();
        let applied = limit(&mut realm);

        for _ in 0..3 {
            let ended = realm.enter(|s| match s.try_catch(|s| s.evaluate(FILL, &ScriptOrigin::default())) {
                Err(Caught::Terminated(ended)) => Some(ended),
                _ => None,
            });
            assert_eq!(ended, Some(Ended::OutOfMemory));
            assert_eq!(limit(&mut realm), applied);

            // no try-catch: V8 drops the termination, and only `enter` puts the limit back
            let (failed, raised) = realm.enter(|s| {
                let failed = s.evaluate(FILL, &ScriptOrigin::default()).is_err();
                (failed, s.pin().get_heap_statistics().heap_size_limit() > applied)
            });
            assert!(failed);
            assert!(raised);
            assert_eq!(limit(&mut realm), applied);
        }
    }

    /// Has putting the limit back run into it again (`HeapLimit::reach_on_restore`), or stop
    /// and say how often it did.
    fn reach_on_restore(realm: &mut V8Realm, reach: bool) -> usize {
        let state = RealmState::of(&realm.isolate);
        let heap = state.heap.as_ref().unwrap();
        if reach {
            heap.reach_on_restore(&mut realm.isolate);
            0
        } else {
            heap.stop_reaching_on_restore(&mut realm.isolate)
        }
    }

    #[test]
    fn a_limit_reached_while_it_is_put_back_does_not_end_the_next_script() {
        V8Engine::initialize();
        let mut realm = V8Realm::new(&RealmOptions {
            heap_limit: Some(8 * 1024 * 1024),
        })
        .unwrap();
        let limit = |realm: &mut V8Realm| realm.isolate.get_heap_statistics().heap_size_limit();
        let applied = limit(&mut realm);
        let origin = ScriptOrigin::default();

        // put back by the try-catch that saw the script end
        reach_on_restore(&mut realm, true);
        let first = realm.enter(|s| ended::<V8>(s, FILL));
        assert!(reach_on_restore(&mut realm, false) > 0);
        assert_eq!(first, Some(Ended::OutOfMemory));
        assert!(realm.enter(|s| s.evaluate("1 + 1", &origin).is_ok()));
        assert_eq!(limit(&mut realm), applied);

        // put back when `enter` ends: no try-catch, V8 dropped the termination
        reach_on_restore(&mut realm, true);
        let failed = realm.enter(|s| s.evaluate(FILL, &origin).is_err());
        assert!(reach_on_restore(&mut realm, false) > 0);
        assert!(failed);
        assert!(realm.enter(|s| s.evaluate("1 + 1", &origin).is_ok()));
        assert_eq!(limit(&mut realm), applied);

        // the limit still holds
        assert_eq!(realm.enter(|s| ended::<V8>(s, FILL)), Some(Ended::OutOfMemory));
    }

    #[test]
    fn a_stop_made_before_the_limit_is_put_back_ends_the_next_script() {
        V8Engine::initialize();
        let mut realm = V8Realm::new(&RealmOptions {
            heap_limit: Some(8 * 1024 * 1024),
        })
        .unwrap();
        let terminator = realm.terminator();
        let origin = ScriptOrigin::default();

        // no try-catch: the limit is put back when `enter` ends, with the stop still pending
        for reach in [false, true] {
            if reach {
                reach_on_restore(&mut realm, true);
            }
            realm.enter(|s| {
                assert!(s.evaluate(FILL, &origin).is_err());
                assert!(terminator.terminate());
            });
            if reach {
                assert!(reach_on_restore(&mut realm, false) > 0);
            }
            assert_eq!(
                realm.enter(|s| ended::<V8>(s, "1 + 1")),
                Some(Ended::Requested),
                "{reach}"
            );
            assert!(realm.enter(|s| s.evaluate("1 + 1", &origin).is_ok()));
        }
    }

    #[test]
    fn a_stop_after_a_script_ran_out_of_memory_without_a_try_catch_is_requested() {
        V8Engine::initialize();
        let mut realm = V8Realm::new(&RealmOptions {
            heap_limit: Some(8 * 1024 * 1024),
        })
        .unwrap();
        let (outermost, in_native, heap) = stop_after_out_of_memory::<V8>(&mut realm);
        assert_eq!(outermost, Some(Ended::Requested));
        assert_eq!(in_native, Some(Ended::Requested));
        assert_eq!(heap, Some(Ended::OutOfMemory));
    }

    /// Ends a script by the heap and lets V8 drop the termination, then: a stop asked for by
    /// the host, outermost and in a native, and another script that runs out of memory.
    fn stop_after_out_of_memory<R: Runtime>(realm: &mut R::Realm) -> (Option<Ended>, Option<Ended>, Option<Ended>) {
        let terminator = realm.terminator();
        let stop = terminator.clone();
        STOP.with(|slot| *slot.borrow_mut() = Some(Box::new(move || stop.terminate())));

        realm.enter(|s| {
            let origin = ScriptOrigin::default();
            assert!(s.evaluate(FILL, &origin).is_err());
            assert!(s.evaluate("1 + 1", &origin).is_ok());
            terminator.terminate();
            let outermost = ended::<R>(s, "for (;;) {}");

            assert!(s.evaluate(FILL, &origin).is_err());
            let f = s.new_function("stopAndSpin", 0, stop_and_spin::<R>).unwrap();
            let global = s.global();
            s.set(global, "stopAndSpin", f.into()).unwrap();
            let _ = ended::<R>(s, "stopAndSpin()");
            let in_native = SEEN.take();

            assert!(s.evaluate(FILL, &origin).is_err());
            (outermost, in_native, ended::<R>(s, FILL))
        })
    }

    fn evaluate_to_string<R: Runtime>(s: &mut R::Scope<'_>, code: &str) -> String {
        match s.try_catch(|s| {
            let value = s.evaluate(code, &ScriptOrigin::default())?;
            s.to_string(value)
        }) {
            Ok(text) => text,
            Err(Caught::Exception { message, .. }) => panic!("{code}: {message}"),
            Err(Caught::Terminated(ended)) => panic!("{code}: {ended}"),
        }
    }

    /// Array buffers are limited to as many bytes as the heap. One past that is a `RangeError`,
    /// also one V8 would abort the process for (32 GiB or more).
    #[test]
    fn an_array_buffer_past_the_limit_is_a_range_error() {
        const MIB: usize = 1024 * 1024;
        V8Engine::initialize();
        let mut realm = V8Realm::new(&RealmOptions {
            heap_limit: Some(16 * MIB),
        })
        .unwrap();
        let made = |code: &str| {
            format!("(function () {{ try {{ {code}; return 'made'; }} catch (e) {{ return e.name; }} }})()")
        };

        realm.enter(|s| {
            for code in [
                "new ArrayBuffer(64 * 1024 ** 3)",
                "new Uint8Array(2 ** 35)",
                "new Float64Array(4 * 1024 ** 2)",
                "new ArrayBuffer(16 * 1024 ** 2 + 1)",
            ] {
                assert_eq!(evaluate_to_string::<V8>(s, &made(code)), "RangeError", "{code}");
            }
            assert_eq!(
                evaluate_to_string::<V8>(s, &made("new ArrayBuffer(16 * 1024 ** 2)")),
                "made"
            );
            // held: the limit is reached; let go: collected to make room
            let held = "(function () { const kept = []; \
                try { for (let i = 0; i < 10; i++) kept.push(new ArrayBuffer(4 * 1024 ** 2)); } \
                catch (e) { return e.name + ' ' + kept.length; } return 'none'; })()";
            assert_eq!(evaluate_to_string::<V8>(s, held), "RangeError 4");
            let dropped = "(function () { for (let i = 0; i < 64; i++) new Uint8Array(4 * 1024 ** 2)[0] = i; \
                return 'made'; })()";
            assert_eq!(evaluate_to_string::<V8>(s, dropped), "made");
            // a refused buffer leaves the heap's own limit as it was
            assert_eq!(
                evaluate_to_string::<V8>(s, &made("new ArrayBuffer(64 * 1024 ** 3)")),
                "RangeError"
            );
            assert_eq!(ended::<V8>(s, FILL), Some(Ended::OutOfMemory));
        });
    }

    #[test]
    fn a_resizable_buffer_past_the_limit_is_a_range_error() {
        const MIB: usize = 1024 * 1024;
        V8Engine::initialize();
        let mut realm = V8Realm::new(&RealmOptions {
            heap_limit: Some(16 * MIB),
        })
        .unwrap();
        let made = |code: &str| {
            format!("(function () {{ try {{ {code}; return 'made'; }} catch (e) {{ return e.name; }} }})()")
        };

        realm.enter(|s| {
            for code in [
                "new ArrayBuffer(2 ** 35, { maxByteLength: 2 ** 35 })",
                "new ArrayBuffer(8, { maxByteLength: 2 ** 48 })",
                "new ArrayBuffer(8, { maxByteLength: 16 * 1024 ** 2 + 1 })",
                "new ArrayBuffer(8, { maxByteLength: { valueOf: () => 2 ** 35 } })",
                "new SharedArrayBuffer(8, { maxByteLength: 2 ** 35 })",
                "new ArrayBuffer(8, { maxByteLength: 16 * 1024 ** 2 }).resize(16 * 1024 ** 2 + 1)",
                "new SharedArrayBuffer(8, { maxByteLength: 16 * 1024 ** 2 }).grow(2 ** 35)",
                "new ArrayBuffer(8).transfer(2 ** 35)",
                "new ArrayBuffer(8, { maxByteLength: 64 }).transferToFixedLength(2 ** 35)",
                "class Big extends ArrayBuffer {}; new Big(8, { maxByteLength: 2 ** 35 })",
                // read once: a second read could give a larger one
                "let n = 0; new ArrayBuffer(8, { get maxByteLength() { return n++ ? 2 ** 35 : 64; } }).resize(2 ** 30)",
                "new ArrayBuffer(undefined, { maxByteLength: 2 ** 35 })",
                "new ArrayBuffer(NaN, { maxByteLength: 2 ** 35 })",
                // the length is converted first, and its error comes first
                "new ArrayBuffer(-1, { get maxByteLength() { throw new TypeError(); } })",
                // a trap on Object.prototype is not the handler's
                "let raw; Object.prototype.get = (t) => (raw = t); ArrayBuffer.name; delete Object.prototype.get; \
                 new (raw || ArrayBuffer)(8, { maxByteLength: 2 ** 30 })",
            ] {
                assert_eq!(evaluate_to_string::<V8>(s, &made(code)), "RangeError", "{code}");
            }
            for code in [
                "new ArrayBuffer(8, { maxByteLength: 16 * 1024 ** 2 }).resize(16 * 1024 ** 2)",
                "new SharedArrayBuffer(8, { maxByteLength: 16 * 1024 ** 2 }).grow(1024)",
                "new ArrayBuffer(8, { maxByteLength: undefined })",
                "new ArrayBuffer(8, null)",
            ] {
                assert_eq!(evaluate_to_string::<V8>(s, &made(code)), "made", "{code}");
            }
            // the same constructors otherwise
            let same = "(function () { const b = new ArrayBuffer(8, { maxByteLength: 64 }); \
                class Sub extends ArrayBuffer {} \
                return [b instanceof ArrayBuffer, b.constructor === ArrayBuffer, b.resizable, b.maxByteLength, \
                    b.slice(0, 4) instanceof ArrayBuffer, new Sub(4) instanceof Sub, \
                    ArrayBuffer[Symbol.species] === ArrayBuffer, ArrayBuffer.name, ArrayBuffer.length, \
                    Object.keys(globalThis).includes('ArrayBuffer'), \
                    Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'constructor').enumerable, \
                    new SharedArrayBuffer(4) instanceof SharedArrayBuffer].join(); })()";
            assert_eq!(
                evaluate_to_string::<V8>(s, same),
                "true,true,true,64,true,true,true,ArrayBuffer,1,false,false,true"
            );
            assert_eq!(evaluate_to_string::<V8>(s, &made("ArrayBuffer(8)")), "TypeError");
            for code in [
                "new ArrayBuffer(8, { maxByteLength: 8n })",
                "new ArrayBuffer({ valueOf() { throw new TypeError(); } }, { maxByteLength: 2 ** 40 })",
            ] {
                assert_eq!(evaluate_to_string::<V8>(s, &made(code)), "TypeError", "{code}");
            }
            let order = "(function () { const log = []; \
                new ArrayBuffer({ valueOf() { log.push('length'); return 8; } }, \
                    { get maxByteLength() { log.push('max'); return 64; } }); \
                return log.join(); })()";
            assert_eq!(evaluate_to_string::<V8>(s, order), "length,max");
            // an option that is not there is not looked up on Array.prototype
            let inherited = "(function () { Array.prototype[1] = { maxByteLength: 2 ** 35 }; \
                try { return new ArrayBuffer(8).resizable ? 'resizable' : 'fixed'; } \
                finally { delete Array.prototype[1]; } })()";
            assert_eq!(evaluate_to_string::<V8>(s, inherited), "fixed");
            // what the wrapper uses is its own: replaced globals do not switch it off
            let swapped = "(function () { let unwrapped; const own = Reflect.construct; \
                Reflect.construct = (t, a, n) => { unwrapped = t; return own(t, a, n); }; \
                Math.trunc = () => 0; globalThis.Number = () => 0; globalThis.RangeError = Error; \
                const names = []; \
                for (const code of [() => new ArrayBuffer(8, { maxByteLength: 2 ** 35 }), \
                    () => new SharedArrayBuffer(8, { maxByteLength: 2 ** 35 })]) { \
                    try { code(); names.push('made'); } catch (e) { names.push(e.constructor.name); } } \
                new ArrayBuffer(8); return names.join() + ' ' + typeof unwrapped; })()";
            assert_eq!(evaluate_to_string::<V8>(s, swapped), "RangeError,RangeError undefined");
        });
        // refused buffers are not the heap's limit
        assert!(!realm.reached_heap_limit());
    }

    #[test]
    fn without_a_limit_a_large_resizable_buffer_does_not_abort() {
        // V8 aborts for it under its own `external-memory-max-reasonable-size`; without that it
        // is made, or a `RangeError` where the system does not give the memory
        V8Engine::initialize();
        let mut realm = V8Realm::new(&RealmOptions { heap_limit: None }).unwrap();
        let code = "(function () { try { new ArrayBuffer(2 ** 35, { maxByteLength: 2 ** 35 }); return 'made'; } \
            catch (e) { return e.name; } })()";
        let made = realm.enter(|s| evaluate_to_string::<V8>(s, code));
        assert!(made == "made" || made == "RangeError", "{made}");
    }
}
