//! The small parts of the window a page reads while it loads: `navigator` (HTML 8.9.1),
//! `performance` (High Resolution Time 3 and User Timing 3), `queueMicrotask` (HTML 8.1.7.3),
//! a minimal `MessageChannel` (HTML 9.4.4) and `requestIdleCallback` (W3C requestIdleCallback)
//! over timers.
//!
//! `navigator` and `performance` are namespace objects here, not instances of their
//! interfaces: a page reads their members, and `navigator instanceof Navigator` is false.

use std::time::Instant;

use gosub_js::{Args, DomString, ErrorKind, JsResult, PropertyFlags, Runtime, Scope, ScriptOrigin};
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

/// Puts a minimal `MessageChannel` on the global: two ports, each of which delivers what the
/// other posts as a task, through `setTimeout`, to its `onmessage` and its `message` listeners.
/// What a page's scheduler (React's) asks of it; no transfer, no structured clone (the data is
/// passed as is), and the event is a plain object with `data`, not a `MessageEvent`.
pub fn install_message_channel<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    const CHANNEL: &str = "(function () {
        function MessagePort() { this.onmessage = null; this._other = null; this._listeners = []; }
        MessagePort.prototype.postMessage = function postMessage(data) {
            const port = this._other;
            if (port === null) { return; }
            setTimeout(function () {
                const event = { type: 'message', data: data, target: port, currentTarget: port };
                if (typeof port.onmessage === 'function') { port.onmessage(event); }
                port._listeners.slice().forEach(function (listener) { listener.call(port, event); });
            }, 0);
        };
        MessagePort.prototype.addEventListener = function addEventListener(type, listener) {
            if (type === 'message' && typeof listener === 'function'
                && this._listeners.indexOf(listener) < 0) { this._listeners.push(listener); }
        };
        MessagePort.prototype.removeEventListener = function removeEventListener(type, listener) {
            const at = this._listeners.indexOf(listener);
            if (type === 'message' && at >= 0) { this._listeners.splice(at, 1); }
        };
        MessagePort.prototype.start = function start() {};
        MessagePort.prototype.close = function close() {
            if (this._other !== null) { this._other._other = null; }
            this._other = null;
        };
        function MessageChannel() {
            if (!new.target) { throw new TypeError(\"Constructor MessageChannel requires 'new'\"); }
            this.port1 = new MessagePort();
            this.port2 = new MessagePort();
            this.port1._other = this.port2;
            this.port2._other = this.port1;
        }
        return [MessageChannel, MessagePort];
    })()";
    let origin = ScriptOrigin {
        url: "gosub:message-channel".to_owned(),
        ..Default::default()
    };
    let made = s.evaluate(CHANNEL, &origin)?;
    let Some(made) = s.as_object(made) else {
        return Err(s.throw_error(ErrorKind::TypeError, "MessageChannel could not be made"));
    };
    let global = s.global();
    for (index, name) in [(0, "MessageChannel"), (1, "MessagePort")] {
        let interface = s.get_index(made, index)?;
        s.define(
            global,
            name,
            interface,
            PropertyFlags {
                writable: true,
                enumerable: false,
                configurable: true,
            },
        )?;
    }
    Ok(())
}

/// Puts `requestIdleCallback` and `cancelIdleCallback` on the global, over `setTimeout`: the
/// callback runs as a task soon after, with a deadline of 50 ms from then (the longest idle
/// period of W3C requestIdleCallback). After the timers.
pub fn install_idle_callbacks<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    const IDLE: &str = "(function (setTimeout, clearTimeout) {
        function requestIdleCallback(callback) {
            if (typeof callback !== 'function') {
                throw new TypeError('requestIdleCallback: the callback is not a function');
            }
            return setTimeout(function () {
                const end = performance.now() + 50;
                callback({
                    didTimeout: false,
                    timeRemaining: function () { return Math.max(0, end - performance.now()); }
                });
            }, 1);
        }
        function cancelIdleCallback(handle) { clearTimeout(handle); }
        globalThis.requestIdleCallback = requestIdleCallback;
        globalThis.cancelIdleCallback = cancelIdleCallback;
    })";
    let origin = ScriptOrigin {
        url: "gosub:idle-callbacks".to_owned(),
        ..Default::default()
    };
    let define = s.evaluate(IDLE, &origin)?;
    let Some(define) = s.as_function(define) else {
        return Err(s.throw_error(ErrorKind::TypeError, "requestIdleCallback could not be defined"));
    };
    let global = s.global();
    let set_timeout = s.get(global, "setTimeout")?;
    let clear_timeout = s.get(global, "clearTimeout")?;
    let undefined = s.undefined();
    s.call(define, undefined, &[set_timeout, clear_timeout])?;
    Ok(())
}
