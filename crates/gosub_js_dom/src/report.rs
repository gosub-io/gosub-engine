//! Errors that reach the page: `ErrorEvent` and `PromiseRejectionEvent` (HTML 8.1.4.6 and
//! 8.1.7.3), `reportError`, and what makes them: an exception no script caught fires a
//! cancelable `error` at the window, which `window.onerror` hears with its five arguments, and
//! a promise rejected without a handler fires `unhandledrejection`. What no listener canceled
//! is printed on the console, as before.

use std::pin::Pin;

use gosub_js::{
    Args, DomString, Embeds, ErrorKind, JsResult, NativeFn, Position, PropertyFlags, Runtime, Scope, Traced, Uncaught,
    ValueKind,
};
use gosub_js_api::console;
use gosub_js_macros::{interface, Trace};

use crate::event::{dispatch, event_init, now, Event, EventData, Init};
use crate::realm::{dom, read};
use crate::ui_event::{init_object, number_member, string_member};

#[derive(Trace)]
pub struct ErrorEventData<R: Runtime> {
    event: EventData<R>,
    #[trace(skip)]
    message: String,
    #[trace(skip)]
    filename: String,
    #[trace(skip)]
    lineno: u32,
    #[trace(skip)]
    colno: u32,
    error: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> Embeds<EventData<R>> for ErrorEventData<R> {
    fn parent_data(&self) -> &EventData<R> {
        &self.event
    }
}

pub struct ErrorEvent;

#[interface(extends = Event, data = ErrorEventData<R>)]
impl ErrorEvent {
    /// Makes its instance, to keep `error` in it.
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        kind: DomString,
        #[optional] init: Option<R::Value<'s>>,
    ) -> JsResult<R::Object<'s>> {
        let (event, _) = event_init::<R>(s, init, false, "ErrorEvent constructor")?;
        let mut data = ErrorEventData {
            event: EventData::new(kind, &event, now::<R>(s)?),
            message: String::new(),
            filename: String::new(),
            lineno: 0,
            colno: 0,
            error: Traced::boxed(),
        };
        let mut error = None;
        if let Some(object) = init_object::<R>(s, init) {
            data.colno = number_member::<R>(s, object, "colno")?;
            let value = s.get(object, "error")?;
            error = (!matches!(s.kind(value), ValueKind::Undefined)).then_some(value);
            data.filename = string_member::<R>(s, object, "filename")?.unwrap_or_default();
            data.lineno = number_member::<R>(s, object, "lineno")?;
            data.message = string_member::<R>(s, object, "message")?.unwrap_or_default();
        }
        let object = s.new_instance::<Self>(data)?;
        if let (Some(error), Some(data)) = (error, s.unwrap::<Self>(object)) {
            s.store(data.error.as_ref(), Some(error));
        }
        Ok(object)
    }

    #[attribute(readonly)]
    fn message<R: Runtime>(this: &ErrorEventData<R>) -> String {
        this.message.clone()
    }

    #[attribute(readonly)]
    fn filename<R: Runtime>(this: &ErrorEventData<R>) -> String {
        this.filename.clone()
    }

    #[attribute(readonly)]
    fn lineno<R: Runtime>(this: &ErrorEventData<R>) -> u32 {
        this.lineno
    }

    #[attribute(readonly)]
    fn colno<R: Runtime>(this: &ErrorEventData<R>) -> u32 {
        this.colno
    }

    /// `undefined` unless the event was given one.
    #[attribute(readonly)]
    fn error<'s, R: Runtime>(this: &ErrorEventData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        s.load(this.error.as_ref()).unwrap_or_else(|| s.undefined())
    }
}

#[derive(Trace)]
pub struct PromiseRejectionEventData<R: Runtime> {
    event: EventData<R>,
    promise: Pin<Box<Traced<R>>>,
    reason: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> Embeds<EventData<R>> for PromiseRejectionEventData<R> {
    fn parent_data(&self) -> &EventData<R> {
        &self.event
    }
}

pub struct PromiseRejectionEvent;

#[interface(extends = Event, data = PromiseRejectionEventData<R>)]
impl PromiseRejectionEvent {
    /// Makes its instance, to keep `promise` and `reason` in it. `promise` is required.
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        kind: DomString,
        init: R::Value<'s>,
    ) -> JsResult<R::Object<'s>> {
        let (event, _) = event_init::<R>(s, Some(init), false, "PromiseRejectionEvent constructor")?;
        let Some(object) = s.as_object(init) else {
            let message = "PromiseRejectionEvent constructor: argument 2 is not an object";
            return Err(s.throw_error(ErrorKind::TypeError, message));
        };
        let promise = s.get(object, "promise")?;
        if s.as_object(promise).is_none() {
            let message = "PromiseRejectionEvent constructor: 'promise' is required";
            return Err(s.throw_error(ErrorKind::TypeError, message));
        }
        let reason = s.get(object, "reason")?;
        new_rejection::<R>(s, kind, &event, promise, reason)
    }

    #[attribute(readonly)]
    fn promise<'s, R: Runtime>(this: &PromiseRejectionEventData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        s.load(this.promise.as_ref()).unwrap_or_else(|| s.undefined())
    }

    #[attribute(readonly)]
    fn reason<'s, R: Runtime>(this: &PromiseRejectionEventData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        s.load(this.reason.as_ref()).unwrap_or_else(|| s.undefined())
    }
}

fn new_rejection<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    kind: DomString,
    init: &Init,
    promise: R::Value<'s>,
    reason: R::Value<'s>,
) -> JsResult<R::Object<'s>> {
    let data = PromiseRejectionEventData {
        event: EventData::new(kind, init, now::<R>(s)?),
        promise: Traced::boxed(),
        reason: Traced::boxed(),
    };
    let object = s.new_instance::<PromiseRejectionEvent>(data)?;
    if let Some(data) = s.unwrap::<PromiseRejectionEvent>(object) {
        s.store(data.promise.as_ref(), Some(promise));
        s.store(data.reason.as_ref(), Some(reason));
    }
    Ok(object)
}

/// The [`console::ReportHook`] of a realm with a document: fires a trusted, cancelable `error`
/// at the window. While one is being fired, another error is only printed (HTML's "in error
/// reporting mode"), so a throwing `onerror` cannot loop. Without a document lent there are
/// no listeners to run: the error is only printed.
///
/// An exception of a script with muted errors says nothing of itself ("report an exception",
/// step 4).
fn report<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: R::Value<'s>,
    message: &str,
    position: &Position,
) -> JsResult<bool> {
    let dom = dom::<R>(s)?;
    if dom.reporting.get() || s.try_catch(|s| read::<R, _>(s, |_| ())).is_err() {
        return Ok(false);
    }
    dom.reporting.set(true);
    let fired = if position.muted {
        let null = s.null();
        fire_error::<R>(s, null, "Script error.", &Position::default())
    } else {
        fire_error::<R>(s, value, message, position)
    };
    dom.reporting.set(false);
    fired.map(|not_canceled| !not_canceled)
}

fn fire_error<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: R::Value<'s>,
    message: &str,
    position: &Position,
) -> JsResult<bool> {
    let init = Init {
        cancelable: true,
        ..Init::default()
    };
    let data = ErrorEventData {
        event: EventData::new(DomString::from("error"), &init, now::<R>(s)?),
        message: message.to_owned(),
        filename: position.url.clone().unwrap_or_default(),
        lineno: position.line.unwrap_or(0),
        colno: position.column.unwrap_or(0),
        error: Traced::boxed(),
    };
    data.event.trusted.set(true);
    let event = s.new_instance::<ErrorEvent>(data)?;
    if let Some(data) = s.unwrap::<ErrorEvent>(event) {
        s.store(data.error.as_ref(), Some(value));
    }
    let global = s.global();
    dispatch::<R>(s, global, event, "report")
}

/// `reportError(e)`: reports `e` as an exception nobody caught, from the caller's script.
fn report_error<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    if args.is_empty() {
        return Err(s.throw_error(ErrorKind::TypeError, "reportError: 1 argument required"));
    }
    let value = args.get(0);
    let text = match s.try_catch(|s| s.to_string(value)) {
        Ok(text) => text,
        Err(gosub_js::Caught::Terminated(ended)) => return Err(ended.into()),
        Err(gosub_js::Caught::Exception { .. }) => String::new(),
    };
    let message = format!("Uncaught {text}");
    if let Err(ended) = console::report_exception::<R>(s, value, &message, &Position::default()) {
        return Err(ended.into());
    }
    Ok(s.undefined())
}

/// Puts `ErrorEvent`, `PromiseRejectionEvent` and `reportError` on the global, and sends the
/// realm's exceptions to the window's `error` event.
pub(crate) fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    let function = s.new_function("reportError", 1, report_error::<R> as NativeFn<R>)?;
    s.define(global, "reportError", function.into(), PropertyFlags::DEFAULT)?;
    console::set_report_hook::<R>(s, report::<R>)
}

/// Reports what no script caught since the last call ([`Scope::take_uncaught`]): an exception
/// as [`console::report_exception`] does, and each rejected promise still without a handler
/// with an `unhandledrejection` at the window, printed when no listener canceled it (HTML
/// 8.1.7.3). For the host, after a microtask checkpoint; the jobs the listeners queue run at
/// the next one. False when there was nothing. Only a termination is an error.
pub fn report_uncaught<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<bool> {
    let uncaught = s.take_uncaught();
    let any = !uncaught.is_empty();
    for uncaught in uncaught {
        match uncaught {
            Uncaught::Exception {
                value,
                message,
                position,
            } => console::report_exception::<R>(s, value, &message, &position)?,
            // the page is not told of one in a script with muted errors (HTML 8.1.6.4,
            // HostPromiseRejectionTracker), nor by printing it: a `toString` of the page's would
            // get the reason as `this`
            Uncaught::Rejection {
                reason, muted: true, ..
            } => {
                let message = s.thrown_text(reason);
                let text = message.strip_prefix("Uncaught ").unwrap_or(&message);
                console::report::<R>(s, &format!("Uncaught (in promise) {text}"));
            }
            Uncaught::Rejection { promise, reason, .. } => {
                let init = Init {
                    cancelable: true,
                    ..Init::default()
                };
                let fired = s.try_catch(|s| {
                    let event =
                        new_rejection::<R>(s, DomString::from("unhandledrejection"), &init, promise.into(), reason)?;
                    if let Some(data) = s.unwrap::<Event>(event) {
                        data.trusted.set(true);
                    }
                    let global = s.global();
                    dispatch::<R>(s, global, event, "unhandledrejection")
                });
                let not_canceled = match fired {
                    Ok(not_canceled) => not_canceled,
                    Err(gosub_js::Caught::Terminated(ended)) => return Err(ended.into()),
                    Err(gosub_js::Caught::Exception { .. }) => true,
                };
                if not_canceled {
                    print_rejection::<R>(s, reason)?;
                }
            }
        }
    }
    Ok(any)
}

fn print_rejection<'s, R: Runtime>(s: &mut R::Scope<'s>, reason: R::Value<'s>) -> JsResult<()> {
    let text = match s.try_catch(|s| s.to_string(reason)) {
        Ok(text) => text,
        Err(gosub_js::Caught::Terminated(ended)) => return Err(ended.into()),
        Err(gosub_js::Caught::Exception { .. }) => String::new(),
    };
    console::report::<R>(s, &format!("Uncaught (in promise) {text}"));
    Ok(())
}
