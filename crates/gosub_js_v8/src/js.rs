//! `gosub_js` on V8: the runtime that engine-neutral bindings are monomorphised over.
//!
//! A realm is an isolate with one context, and with a cppgc heap of its own that marks and
//! sweeps atomically. The collector then only runs on the realm's thread, inside an engine
//! call, so `Trace` and `Drop` of native data may use `Rc` and `RefCell`.

use gosub_js::{ProcessOptions, Runtime, Terminator};

use crate::{V8Engine, V8Options, V8Terminator};

mod class;
mod gc;
mod native;
mod props;
mod realm;
mod scope;

pub use gc::{V8RootSlot, V8TracedSlot, V8Tracer, V8WeakSlot};
pub use native::V8NativeArgs;
pub use realm::V8Realm;
pub use scope::V8Scope;

/// The V8 runtime: `R` in code generic over [`gosub_js::Runtime`].
pub struct V8;

impl Runtime for V8 {
    type Value<'s> = v8::Local<'s, v8::Value>;
    type Object<'s> = v8::Local<'s, v8::Object>;
    type Function<'s> = v8::Local<'s, v8::Function>;
    type String<'s> = v8::Local<'s, v8::String>;
    type Promise<'s> = v8::Local<'s, v8::Promise>;
    type Resolver<'s> = v8::Local<'s, v8::PromiseResolver>;
    type Args<'s> = V8NativeArgs<'s>;

    type Scope<'s> = V8Scope<'s>;
    type Realm = V8Realm;
    type Terminator = V8Terminator;

    type Slot = V8TracedSlot;
    type RootSlot = V8RootSlot;
    type WeakSlot = V8WeakSlot;
    type Tracer<'t> = V8Tracer<'t>;

    /// Starts V8 as [`V8Engine::initialize_with`] does: the entropy source is always the
    /// operating system's (`getrandom`), so no realm opens `/dev/urandom`.
    fn init(options: &ProcessOptions) -> bool {
        V8Engine::initialize_with(&V8Options {
            jitless: options.jitless,
            single_threaded: options.single_threaded,
            flags: options.flags.clone(),
        })
    }

    fn process_options() -> Option<ProcessOptions> {
        V8Engine::options().map(|options| ProcessOptions {
            jitless: options.jitless,
            single_threaded: options.single_threaded,
            flags: options.flags,
        })
    }
}

impl Terminator for V8Terminator {
    fn terminate(&self) -> bool {
        V8Terminator::terminate(self)
    }
}
