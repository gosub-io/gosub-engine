//! The small parts of the window a page reads while it loads: `navigator` (HTML 8.9.1, with
//! `userAgentData` of User-Agent Client Hints), `performance` (High Resolution Time 3, User
//! Timing 3 and Navigation Timing 1's `timing`), `queueMicrotask` (HTML 8.1.7.3),
//! a minimal `MessageChannel` (HTML 9.4.4) and `requestIdleCallback` (W3C requestIdleCallback)
//! over timers.
//!
//! `navigator` and `performance` are namespace objects here, not instances of their
//! interfaces: a page reads their members, and `navigator instanceof Navigator` is false.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use gosub_js::{Args, ErrorKind, JsResult, PropertyFlags, Runtime, Scope, ScriptOrigin};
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

    /// The platform as `navigator.platform` names it in current browsers (HTML 8.9.1.1).
    #[attribute(readonly)]
    fn platform(&self) -> String {
        platform().to_owned()
    }

    /// The empty string (HTML 8.9.1.1, outside Chrome and Safari compatibility).
    #[attribute(readonly)]
    fn vendor(&self) -> String {
        String::new()
    }

    /// No touch input reaches pages.
    #[attribute(readonly)]
    fn max_touch_points(&self) -> i32 {
        0
    }

    /// Cookies are not refused, though `document.cookie` does not reach the cookie jar yet.
    #[attribute(readonly)]
    fn cookie_enabled(&self) -> bool {
        true
    }

    /// Always online: the browser does not watch the network.
    #[attribute(readonly)]
    fn on_line(&self) -> bool {
        true
    }

    /// The number of logical processors, 1 when it cannot be told.
    #[attribute(readonly)]
    fn hardware_concurrency(&self) -> u32 {
        std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX))
    }

    /// No automation drives the browser (WebDriver 4).
    #[attribute(readonly)]
    fn webdriver(&self) -> bool {
        false
    }
}

/// `navigator.platform` for the system the browser runs on.
fn platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "Win32"
    } else if cfg!(target_os = "macos") {
        "MacIntel"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "Linux aarch64"
    } else if cfg!(target_os = "linux") {
        "Linux x86_64"
    } else {
        ""
    }
}

/// The platform as User-Agent Client Hints name it (`Sec-CH-UA-Platform`).
fn hints_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else {
        "Unknown"
    }
}

/// `navigator.languages` and `navigator.userAgentData` (User-Agent Client Hints 3.2), made by
/// a script: the same frozen array and the same object on every read, with no brands, as no
/// brand is claimed.
const NAVIGATOR_DATA: &str = "(function (navigator, language, platform) {
    const languages = Object.freeze([language]);
    const brands = Object.freeze([]);
    function NavigatorUAData() {}
    Object.defineProperties(NavigatorUAData.prototype, {
        brands: { get: function () { return brands; }, enumerable: true, configurable: true },
        mobile: { get: function () { return false; }, enumerable: true, configurable: true },
        platform: { get: function () { return platform; }, enumerable: true, configurable: true }
    });
    NavigatorUAData.prototype.toJSON = function toJSON() {
        return { brands: brands, mobile: false, platform: platform };
    };
    NavigatorUAData.prototype.getHighEntropyValues = function getHighEntropyValues(hints) {
        return Promise.resolve({ brands: brands, mobile: false, platform: platform });
    };
    const data = new NavigatorUAData();
    Object.defineProperty(navigator, 'languages',
        { get: function () { return languages; }, enumerable: true, configurable: true });
    Object.defineProperty(navigator, 'userAgentData',
        { get: function () { return data; }, enumerable: true, configurable: true });
})";

/// The data of `performance`.
#[derive(Trace)]
pub struct Performance {
    /// The time origin: when the realm was set up.
    #[trace(skip)]
    origin: Instant,
    /// The same, in milliseconds since the Unix epoch.
    #[trace(skip)]
    time_origin: f64,
}

#[namespace(name = "performance", empty_prototype)]
impl Performance {
    /// Milliseconds since the time origin.
    #[operation]
    fn now(&self) -> f64 {
        self.origin.elapsed().as_secs_f64() * 1000.0
    }

    /// The time origin in milliseconds since the Unix epoch (High Resolution Time 3).
    #[attribute(readonly)]
    fn time_origin(&self) -> f64 {
        self.time_origin
    }
}

/// The performance timeline of User Timing 3 over `now`, and `timing` (Navigation Timing 1),
/// made by a script: marks and measures are kept and read back, as plain entries, not
/// instances of `PerformanceMark`. No other entry type is recorded, so `getEntriesByType`
/// with any other gives none. `timing` says when the page started; the host stamps the times
/// of its load as they come ([`stamp_timing`]), 0 until then. The network times are the start.
const TIMELINE: &str = "(function (performance) {
    const now = performance.now;
    let entries = [];
    // the PerformanceTiming attributes: the network times are the start, the others 0 until stamped
    const started = ['navigationStart', 'fetchStart', 'domainLookupStart', 'domainLookupEnd', 'connectStart',
        'connectEnd', 'requestStart', 'responseStart', 'responseEnd', 'domLoading'];
    const later = ['unloadEventStart', 'unloadEventEnd', 'redirectStart', 'redirectEnd', 'secureConnectionStart',
        'domInteractive', 'domContentLoadedEventStart', 'domContentLoadedEventEnd', 'domComplete',
        'loadEventStart', 'loadEventEnd'];
    function entry(name, type, start, duration, detail) {
        return {
            name: name, entryType: type, startTime: start, duration: duration, detail: detail,
            toJSON: function () {
                return { name: name, entryType: type, startTime: start, duration: duration, detail: detail };
            }
        };
    }
    function markTime(name, what) {
        // a name of performance.timing is that time (User Timing 4.2, convert a name)
        if (started.indexOf(name) >= 0 || later.indexOf(name) >= 0) {
            if (name === 'navigationStart') { return 0; }
            if (timing[name] === 0) {
                throw new DOMException(what + ': ' + name + ' has not happened yet', 'InvalidAccessError');
            }
            return timing[name] - timing.navigationStart;
        }
        for (let i = entries.length - 1; i >= 0; i--) {
            if (entries[i].entryType === 'mark' && entries[i].name === name) { return entries[i].startTime; }
        }
        throw new DOMException(what + ': there is no mark named ' + name, 'SyntaxError');
    }
    function time(value, what) {
        return typeof value === 'string' ? markTime(value, what) : Number(value);
    }
    function sorted(list) {
        return list.slice().sort(function (a, b) { return a.startTime - b.startTime; });
    }
    const methods = {
        mark: function mark(name, options) {
            if (arguments.length < 1) { throw new TypeError('mark: 1 argument required, but only 0 present'); }
            name = String(name);
            let start = now.call(performance);
            let detail = null;
            if (options !== undefined && options !== null) {
                if (options.startTime !== undefined) {
                    start = Number(options.startTime);
                    if (start < 0) { throw new TypeError('mark: the startTime is negative'); }
                }
                if (options.detail !== undefined) { detail = options.detail; }
            }
            const made = entry(name, 'mark', start, 0, detail);
            entries.push(made);
            return made;
        },
        measure: function measure(name, start, end) {
            if (arguments.length < 1) { throw new TypeError('measure: 1 argument required, but only 0 present'); }
            name = String(name);
            let from = 0;
            let to;
            let detail = null;
            if (start !== null && typeof start === 'object') {
                if (start.detail !== undefined) { detail = start.detail; }
                if (start.end !== undefined) { to = time(start.end, 'measure'); }
                if (start.start !== undefined) { from = time(start.start, 'measure'); }
                if (start.duration !== undefined) {
                    if (start.start !== undefined) { to = from + Number(start.duration); }
                    else if (to !== undefined) { from = to - Number(start.duration); }
                }
            } else if (start !== undefined) {
                from = time(start, 'measure');
            }
            if (end !== undefined) { to = time(end, 'measure'); }
            if (to === undefined) { to = now.call(performance); }
            const made = entry(name, 'measure', from, to - from, detail);
            entries.push(made);
            return made;
        },
        clearMarks: function clearMarks(name) {
            entries = entries.filter(function (e) {
                return e.entryType !== 'mark' || (name !== undefined && e.name !== String(name));
            });
        },
        clearMeasures: function clearMeasures(name) {
            entries = entries.filter(function (e) {
                return e.entryType !== 'measure' || (name !== undefined && e.name !== String(name));
            });
        },
        getEntries: function getEntries() { return sorted(entries); },
        getEntriesByType: function getEntriesByType(type) {
            type = String(type);
            return sorted(entries.filter(function (e) { return e.entryType === type; }));
        },
        getEntriesByName: function getEntriesByName(name, type) {
            name = String(name);
            return sorted(entries.filter(function (e) {
                return e.name === name && (type === undefined || e.entryType === String(type));
            }));
        },
        toJSON: function toJSON() { return { timeOrigin: performance.timeOrigin }; }
    };
    Object.keys(methods).forEach(function (key) {
        Object.defineProperty(performance, key,
            { value: methods[key], writable: true, enumerable: true, configurable: true });
    });
    const start = Math.round(performance.timeOrigin);
    const timing = {};
    started.forEach(function (key) { timing[key] = start; });
    later.forEach(function (key) { timing[key] = 0; });
    timing.toJSON = function toJSON() { return Object.assign({}, timing); };
    Object.defineProperty(performance, 'timing',
        { get: function () { return timing; }, enumerable: true, configurable: true });
})";

/// Puts `navigator` on the global, saying `user_agent` and `language` (a BCP 47 tag, such as
/// `en-US`).
pub fn install_navigator<'s, R: Runtime>(s: &mut R::Scope<'s>, user_agent: &str, language: &str) -> JsResult<()> {
    let navigator = s.new_namespace::<Navigator>(Navigator {
        user_agent: user_agent.to_owned(),
        language: language.to_owned(),
    })?;
    let language = s.string(language)?;
    let platform = s.string(hints_platform())?;
    shim::<R>(
        s,
        NAVIGATOR_DATA,
        "gosub:navigator",
        &[navigator.into(), language.into(), platform.into()],
    )?;
    let global = s.global();
    s.define(global, "navigator", navigator.into(), PropertyFlags::DEFAULT)
}

/// Puts `performance` on the global; its time origin is now.
pub fn install_performance<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64() * 1000.0);
    let performance = s.new_namespace::<Performance>(Performance {
        origin: Instant::now(),
        time_origin: since_epoch,
    })?;
    shim::<R>(s, TIMELINE, "gosub:performance", &[performance.into()])?;
    let global = s.global();
    s.define(global, "performance", performance.into(), PropertyFlags::DEFAULT)
}

/// Says on `performance.timing` that the events of `names` (`domInteractive`, `loadEventEnd`)
/// happen now, in milliseconds since the Unix epoch. Nothing when a page replaced
/// `performance` or its `timing`.
pub fn stamp_timing<'s, R: Runtime>(s: &mut R::Scope<'s>, names: &[&str]) -> JsResult<()> {
    let global = s.global();
    let performance = s.get(global, "performance")?;
    let Some(performance) = s.as_object(performance) else {
        return Ok(());
    };
    let timing = s.get(performance, "timing")?;
    let Some(timing) = s.as_object(timing) else {
        return Ok(());
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64() * 1000.0)
        .round();
    for name in names {
        let now = s.number(now);
        s.set(timing, name, now)?;
    }
    Ok(())
}

/// Evaluates `source`, a function, and calls it with `args`.
fn shim<'s, R: Runtime>(s: &mut R::Scope<'s>, source: &str, url: &str, args: &[R::Value<'s>]) -> JsResult<()> {
    let origin = ScriptOrigin {
        url: url.to_owned(),
        ..Default::default()
    };
    let define = s.evaluate(source, &origin)?;
    let Some(define) = s.as_function(define) else {
        return Err(s.throw_error(ErrorKind::TypeError, "the window could not be set up"));
    };
    let undefined = s.undefined();
    s.call(define, undefined, args)?;
    Ok(())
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
