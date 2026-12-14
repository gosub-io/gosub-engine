//! The small parts of the window a page reads while it loads: `navigator` (HTML 8.9.1),
//! `performance` (High Resolution Time 3 and User Timing 3) and `queueMicrotask` (HTML 8.1.7.3).
//!
//! `navigator` and `performance` are namespace objects here, not instances of their
//! interfaces: a page reads their members, and `navigator instanceof Navigator` is false.

use std::time::Instant;

use gosub_js::{Args, DomString, ErrorKind, JsResult, PropertyFlags, Runtime, Scope};
use gosub_js_macros::{namespace, Trace};

/// The data of `navigator`.
#[derive(Trace)]
pub struct Navigator {
    #[trace(skip)]
    user_agent: String,
    #[trace(skip)]
    language: String,
}

#[namespace(name = "navigator", empty_prototype)]
impl Navigator {
    #[attribute(readonly)]
    fn user_agent(&self) -> String {
        self.user_agent.clone()
    }

    #[attribute(readonly)]
    fn language(&self) -> String {
        self.language.clone()
    }
}

/// The data of `performance`.
#[derive(Trace)]
pub struct Performance {
    /// The time origin: when the realm was set up.
    #[trace(skip)]
    origin: Instant,
}

#[namespace(name = "performance", empty_prototype)]
impl Performance {
    /// Milliseconds since the time origin.
    #[operation]
    fn now(&self) -> f64 {
        self.origin.elapsed().as_secs_f64() * 1000.0
    }

    /// Takes the mark and keeps none: there is no performance timeline to read it back from.
    #[operation]
    fn mark(&self, _mark_name: DomString) {}
}

/// Puts `navigator` on the global, saying `user_agent` and `language` (a BCP 47 tag, such as
/// `en-US`).
pub fn install_navigator<'s, R: Runtime>(s: &mut R::Scope<'s>, user_agent: &str, language: &str) -> JsResult<()> {
    let navigator = s.new_namespace::<Navigator>(Navigator {
        user_agent: user_agent.to_owned(),
        language: language.to_owned(),
    })?;
    let global = s.global();
    s.define(global, "navigator", navigator.into(), PropertyFlags::DEFAULT)
}

/// Puts `performance` on the global; its time origin is now.
pub fn install_performance<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    let performance = s.new_namespace::<Performance>(Performance { origin: Instant::now() })?;
    let global = s.global();
    s.define(global, "performance", performance.into(), PropertyFlags::DEFAULT)
}

/// Puts `queueMicrotask` on the global.
pub fn install_queue_microtask<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    let function = s.new_function("queueMicrotask", 1, queue_microtask::<R>)?;
    let global = s.global();
    s.define(global, "queueMicrotask", function.into(), PropertyFlags::DEFAULT)
}

/// `queueMicrotask(callback)`: queues `callback` as a microtask. What it throws is reported
/// as any job's exception is.
fn queue_microtask<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    if args.is_empty() {
        return Err(s.throw_error(
            ErrorKind::TypeError,
            "queueMicrotask: 1 argument required, but only 0 present",
        ));
    }
    let Some(callback) = s.as_function(args.get(0)) else {
        return Err(s.throw_error(ErrorKind::TypeError, "queueMicrotask: the callback is not a function"));
    };
    s.enqueue_job(callback);
    Ok(s.undefined())
}
