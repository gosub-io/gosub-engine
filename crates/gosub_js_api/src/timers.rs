//! `setTimeout`, `setInterval`, `requestAnimationFrame` and their cancel functions, as
//! described by HTML 8.6, timers
//! (<https://html.spec.whatwg.org/multipage/timers-and-user-prompts.html>), and HTML 8.11,
//! animation frames (<https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html>),
//! on a virtual clock.
//!
//! On a virtual clock ([`install`]) there is no event loop: the host fires the timers one at
//! a time with [`run_next`], after the page's scripts ran; each one moves the realm's virtual
//! "now" to its due time, so a test never waits on wall-clock time. On the wall clock
//! ([`install_on_clock`]), for a live page, "now" is the time since the timers were installed:
//! the host asks [`next_due`] how long until the next one and runs it with [`run_due`]. Animation
//! frames are every [`FRAME_MS`] of the clock, not the frames the tab paints; the callbacks of
//! one frame run in one pass, before a timer due at the same time.
//!
//! The queue is the data of a namespace that is never put on the global, so the realm keeps
//! it and the callbacks in it as long as it lives.
//!
//! A string handler runs as UTF-8 source, because [`Scope::evaluate`] takes a `&str`: a lone
//! surrogate in it becomes U+FFFD.

use std::cell::RefCell;
use std::collections::HashSet;
use std::time::{Duration, Instant};

use gosub_js::{
    Args, Caught, DomString, Ended, ErrorKind, JsResult, NativeFn, PropertyFlags, Runtime, Scope, ScriptOrigin,
    TracedMap, ValueKind,
};
use gosub_js_macros::{namespace, Trace};

use crate::console;

/// The time between two animation frames, in milliseconds of the realm's clock.
pub const FRAME_MS: f64 = 16.0;

/// HTML 8.6, timer initialization step 5: past this nesting level a timeout is at least
/// [`NESTED_MIN_MS`].
const MAX_NESTING: u32 = 5;
const NESTED_MIN_MS: i32 = 4;

/// What a callback is kept under.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    /// A timeout or interval, by its id in the map of active timers.
    Timer(i32),
    /// An animation frame callback, by its handle.
    Frame(u32),
}

enum Handler {
    /// The callback is in `handlers`, and its arguments (an array of `count` values) in
    /// `arguments`.
    Function { count: u32 },
    /// Source text, run as a classic script.
    Code(DomString),
}

enum Kind {
    Timer {
        /// Its id in the map of active timers.
        id: i32,
        handler: Handler,
        timeout: i32,
        repeat: bool,
        /// The timer nesting level of the task that runs it.
        nesting: u32,
    },
    Frame {
        handle: u32,
    },
}

impl Kind {
    fn key(&self) -> Key {
        match self {
            Self::Timer { id, .. } => Key::Timer(*id),
            Self::Frame { handle } => Key::Frame(*handle),
        }
    }
}

struct Entry {
    due: f64,
    /// The order it was queued in: of two entries due at once, the first queued runs first.
    order: u64,
    kind: Kind,
}

#[derive(Default)]
struct Queue {
    /// The time, in milliseconds since the realm's timers were installed: virtual, or as the
    /// wall clock last read it.
    now: f64,
    /// When the timers were installed, on the wall clock; `None` on a virtual clock.
    clock: Option<Instant>,
    order: u64,
    next_timer: i32,
    next_frame: u32,
    entries: Vec<Entry>,
    /// The ids of the map of active timers: a timeout until it ran, an interval until it is
    /// cleared.
    active: HashSet<i32>,
    /// The timer nesting level of the timer task running now; `None` outside one.
    running: Option<u32>,
}

impl Queue {
    /// The time now: on the wall clock read anew, never going back.
    fn time(&mut self) -> f64 {
        if let Some(clock) = self.clock {
            self.now = self.now.max(clock.elapsed().as_secs_f64() * 1000.0);
        }
        self.now
    }

    /// When the entry that runs next is due.
    fn next_due(&self) -> Option<f64> {
        self.entries.iter().map(|entry| entry.due).min_by(f64::total_cmp)
    }

    fn push(&mut self, due: f64, kind: Kind) {
        self.order += 1;
        self.entries.push(Entry {
            due,
            order: self.order,
            kind,
        });
    }

    /// Takes the entry that runs next: the earliest due; of those, the frame callbacks before
    /// the timers, so a frame runs all its callbacks in one pass (HTML 8.11); then the first
    /// queued.
    fn pop(&mut self) -> Option<Entry> {
        let timer = |entry: &Entry| matches!(entry.kind, Kind::Timer { .. });
        let index = self
            .entries
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                a.due
                    .total_cmp(&b.due)
                    .then(timer(a).cmp(&timer(b)))
                    .then(a.order.cmp(&b.order))
            })
            .map(|(index, _)| index)?;
        Some(self.entries.remove(index))
    }

    fn remove(&mut self, key: Key) {
        self.entries.retain(|entry| entry.kind.key() != key);
    }
}

/// The realm's timers.
#[derive(Trace)]
pub struct TimerData<R: Runtime> {
    /// Borrowed only around queue changes, never across a call into JS.
    #[trace(skip)]
    queue: RefCell<Queue>,
    /// The function of each timer or frame callback.
    handlers: TracedMap<Key, R>,
    /// The extra arguments of each timer, as an array no script can reach.
    arguments: TracedMap<Key, R>,
}

impl<R: Runtime> TimerData<R> {
    fn new(clock: Option<Instant>) -> Self {
        Self {
            queue: RefCell::new(Queue {
                clock,
                ..Queue::default()
            }),
            handlers: TracedMap::new(),
            arguments: TracedMap::new(),
        }
    }

    fn forget(&self, key: Key) {
        self.handlers.remove(&key);
        self.arguments.remove(&key);
    }
}

pub struct TimerRealm;

#[namespace(name = "GosubTimers", data = TimerData<R>)]
impl TimerRealm {}

/// Puts `setTimeout`, `setInterval`, `clearTimeout`, `clearInterval`,
/// `requestAnimationFrame` and `cancelAnimationFrame` on the global, over a new queue on a
/// virtual clock. Once per realm; a second call throws a `TypeError`.
pub fn install<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    install_with::<R>(s, None)
}

/// [`install`], on the wall clock: from now on.
pub fn install_on_clock<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    install_with::<R>(s, Some(Instant::now()))
}

fn install_with<'s, R: Runtime>(s: &mut R::Scope<'s>, clock: Option<Instant>) -> JsResult<()> {
    if s.namespace::<TimerRealm>().is_some() {
        return Err(s.throw_error(ErrorKind::TypeError, "the realm already has timers"));
    }
    s.new_namespace::<TimerRealm>(TimerData::new(clock))?;
    let global = s.global();
    let functions: [(&str, u32, NativeFn<R>); 6] = [
        ("setTimeout", 1, set_timeout::<R>),
        ("setInterval", 1, set_interval::<R>),
        ("clearTimeout", 0, clear_timeout::<R>),
        ("clearInterval", 0, clear_interval::<R>),
        ("requestAnimationFrame", 1, request_animation_frame::<R>),
        ("cancelAnimationFrame", 1, cancel_animation_frame::<R>),
    ];
    for (name, length, call) in functions {
        let function = s.new_function(name, length, call)?;
        s.define(global, name, function.into(), PropertyFlags::DEFAULT)?;
    }
    Ok(())
}

/// Runs the timer or frame callback due next, after moving the virtual clock to its due
/// time, and then `checkpoint`, the host's microtask checkpoint (`|s| s.run_jobs()`), which
/// HTML runs as part of the same task: a timer set from a promise reaction of a timer
/// callback has that timer's nesting level. False when nothing is queued.
///
/// Called by the host only, outside any script, as [`Scope::run_jobs`]: what a callback
/// throws is reported on the console, and a termination ends the call and is returned, the
/// realm no longer terminating; the checkpoint does not run after a terminated callback. The
/// queue is then as after any run.
pub fn run_next<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    checkpoint: impl for<'t> FnOnce(&mut R::Scope<'t>) -> Result<(), Ended>,
) -> Result<bool, Ended> {
    let Some(data) = s.namespace::<TimerRealm>() else {
        return Ok(false);
    };
    let (entry, now) = {
        let mut queue = data.queue.borrow_mut();
        let Some(entry) = queue.pop() else {
            return Ok(false);
        };
        queue.now = queue.now.max(entry.due);
        (entry, queue.now)
    };
    // the callback's handles go with it
    s.nested(|s| fire::<R>(s, data, entry, now, checkpoint))?;
    Ok(true)
}

/// How long until the timer or frame callback that runs next is due on the wall clock: zero
/// when it is; `None` when nothing is queued. On a virtual clock, as if no time passed.
pub fn next_due<'s, R: Runtime>(s: &mut R::Scope<'s>) -> Option<Duration> {
    let data = s.namespace::<TimerRealm>()?;
    let mut queue = data.queue.borrow_mut();
    let due = queue.next_due()?;
    let wait = (due - queue.time()).max(0.0);
    Some(Duration::from_secs_f64(wait / 1000.0))
}

/// [`run_next`], when the callback that runs next is due on the wall clock: false when none is.
pub fn run_due<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    checkpoint: impl for<'t> FnOnce(&mut R::Scope<'t>) -> Result<(), Ended>,
) -> Result<bool, Ended> {
    if next_due::<R>(s).is_none_or(|wait| !wait.is_zero()) {
        return Ok(false);
    }
    run_next::<R>(s, checkpoint)
}

fn fire<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    data: &TimerData<R>,
    entry: Entry,
    now: f64,
    checkpoint: impl FnOnce(&mut R::Scope<'s>) -> Result<(), Ended>,
) -> Result<(), Ended> {
    let key = entry.kind.key();
    let (id, handler, timeout, repeat, nesting) = match entry.kind {
        Kind::Frame { .. } => {
            let Some(callback) = data.handlers.load(s, &key).and_then(|value| s.as_function(value)) else {
                return Ok(());
            };
            data.forget(key);
            let undefined = s.undefined();
            let now = s.number(now);
            report::<R>(s, |s| s.call(callback, undefined, &[now]).map(drop))?;
            return checkpoint(s);
        }
        Kind::Timer {
            id,
            handler,
            timeout,
            repeat,
            nesting,
        } => (id, handler, timeout, repeat, nesting),
    };

    let previous = data.queue.borrow_mut().running.replace(nesting);
    let result = match &handler {
        Handler::Function { count } => {
            let callback = data.handlers.load(s, &key).and_then(|value| s.as_function(value));
            let arguments = data.arguments.load(s, &key).and_then(|value| s.as_object(value));
            match (callback, arguments) {
                (Some(callback), Some(arguments)) => report::<R>(s, |s| {
                    let mut values = Vec::with_capacity(*count as usize);
                    for index in 0..*count {
                        values.push(s.get_index(arguments, index)?);
                    }
                    let global = s.global();
                    s.call(callback, global.into(), &values).map(drop)
                }),
                _ => Ok(()),
            }
        }
        Handler::Code(code) => {
            let origin = ScriptOrigin {
                url: "gosub:timer".to_owned(),
                ..Default::default()
            };
            let code = code.to_string_lossy().into_owned();
            report::<R>(s, |s| s.evaluate(&code, &origin).map(drop))
        }
    };
    // the checkpoint is part of the task, so it has the task's nesting level
    let result = result.and_then(|()| checkpoint(s));

    // steps after the task: an interval that was not cleared goes again, from this task's
    // nesting level; anything else leaves the map of active timers
    let mut queue = data.queue.borrow_mut();
    queue.running = previous;
    if repeat && queue.active.contains(&id) {
        let due = queue.time() + f64::from(clamp(timeout, nesting));
        queue.push(
            due,
            Kind::Timer {
                id,
                handler,
                timeout,
                repeat,
                nesting: nesting.saturating_add(1),
            },
        );
    } else {
        queue.active.remove(&id);
        drop(queue);
        data.forget(key);
    }
    result
}

/// Runs a callback and reports what it threw. Only a termination is passed on.
fn report<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    f: impl FnOnce(&mut R::Scope<'s>) -> JsResult<()>,
) -> Result<(), Ended> {
    match s.try_catch(f) {
        Ok(()) => Ok(()),
        Err(Caught::Exception {
            value,
            message,
            position,
        }) => console::report_exception::<R>(s, value, &message, &position),
        Err(Caught::Terminated(ended)) => Err(ended),
    }
}

/// HTML 8.6, timer initialization steps 4 and 5: a negative timeout is 0, and a timeout set
/// at a nesting level above [`MAX_NESTING`] is at least [`NESTED_MIN_MS`].
fn clamp(timeout: i32, nesting: u32) -> i32 {
    let timeout = timeout.max(0);
    if nesting > MAX_NESTING {
        timeout.max(NESTED_MIN_MS)
    } else {
        timeout
    }
}

/// WebIDL `long`: ToNumber, then NaN and the infinities are 0 and the rest is truncated and
/// wrapped to 32 bits.
fn to_long<'s, R: Runtime>(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<i32> {
    Ok(wrap(s.to_number(value)?) as i32)
}

/// WebIDL `unsigned long`, as [`to_long`].
fn to_unsigned_long<'s, R: Runtime>(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<u32> {
    Ok(wrap(s.to_number(value)?))
}

fn wrap(number: f64) -> u32 {
    if !number.is_finite() {
        return 0;
    }
    // the modulo of a truncated finite double is exact and in 0..2^32
    number.trunc().rem_euclid(4_294_967_296.0) as u32
}

/// The realm's timers, when the call is on the global: `this` is the global, or was
/// `undefined` or `null`, which the engine makes the global.
fn timers<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    args: &Args<'s, R>,
    label: &str,
    required: usize,
) -> JsResult<&'s TimerData<R>> {
    let global = s.global();
    let this = args.this();
    let on_global =
        matches!(s.kind(this), ValueKind::Undefined | ValueKind::Null) || s.strict_equals(this, global.into());
    if !on_global {
        return Err(s.throw_error(ErrorKind::TypeError, "Illegal invocation"));
    }
    if args.len() < required {
        let plural = if required == 1 { "" } else { "s" };
        let message = format!("{label}: at least {required} argument{plural} required");
        return Err(s.throw_error(ErrorKind::TypeError, &message));
    }
    match s.namespace::<TimerRealm>() {
        Some(data) => Ok(data),
        None => Err(s.throw_error(ErrorKind::TypeError, "there are no timers in this realm")),
    }
}

fn set_timeout<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    start::<R>(s, args, "setTimeout", false)
}

fn set_interval<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    start::<R>(s, args, "setInterval", true)
}

/// `setTimeout(handler, timeout, ...arguments)` and `setInterval`: HTML 8.6's timer
/// initialization steps.
fn start<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    args: &Args<'s, R>,
    label: &str,
    repeat: bool,
) -> JsResult<R::Value<'s>> {
    let data = timers::<R>(s, args, label, 1)?;
    // `(Function or DOMString)`: anything that is not callable is source text
    let handler = args.get(0);
    let given = match s.as_function(handler) {
        Some(function) => Given::Function(function),
        None => Given::<R>::Code(s.to_dom_string(handler)?),
    };
    let timeout = if args.len() > 1 {
        to_long::<R>(s, args.get(1))?
    } else {
        0
    };
    let extra: Vec<R::Value<'s>> = (2..args.len()).map(|index| args.get(index)).collect();

    let (id, due, nesting) = {
        let mut queue = data.queue.borrow_mut();
        let id = next_id(&mut queue);
        let nesting = queue.running.unwrap_or(0);
        let due = queue.time() + f64::from(clamp(timeout, nesting));
        (id, due, nesting)
    };
    let key = Key::Timer(id);
    let handler = match given {
        Given::Function(function) => {
            let arguments = s.new_array(&extra)?;
            let function: R::Value<'s> = function.into();
            data.handlers.insert(s, key, function);
            data.arguments.insert(s, key, arguments.into());
            Handler::Function {
                count: extra.len() as u32,
            }
        }
        Given::Code(code) => Handler::Code(code),
    };
    let mut queue = data.queue.borrow_mut();
    queue.active.insert(id);
    queue.push(
        due,
        Kind::Timer {
            id,
            handler,
            timeout,
            repeat,
            nesting: nesting.saturating_add(1),
        },
    );
    Ok(s.number(f64::from(id)))
}

enum Given<'s, R: Runtime> {
    Function(R::Function<'s>),
    Code(DomString),
}

/// A positive id that is not in the map of active timers.
fn next_id(queue: &mut Queue) -> i32 {
    loop {
        queue.next_timer = if queue.next_timer == i32::MAX {
            1
        } else {
            queue.next_timer + 1
        };
        if !queue.active.contains(&queue.next_timer) {
            return queue.next_timer;
        }
    }
}

fn clear_timeout<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    clear::<R>(s, args, "clearTimeout")
}

fn clear_interval<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    clear::<R>(s, args, "clearInterval")
}

/// `clearTimeout(id)` and `clearInterval(id)`: either clears a timer of either kind.
fn clear<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, label: &str) -> JsResult<R::Value<'s>> {
    let data = timers::<R>(s, args, label, 0)?;
    let id = if args.is_empty() {
        0
    } else {
        to_long::<R>(s, args.get(0))?
    };
    let key = Key::Timer(id);
    let removed = {
        let mut queue = data.queue.borrow_mut();
        queue.remove(key);
        queue.active.remove(&id)
    };
    if removed {
        data.forget(key);
    }
    Ok(s.undefined())
}

/// `requestAnimationFrame(callback)`: the callback runs at the next frame, with the frame's
/// time; all callbacks asked for before a frame run in it, in the order asked.
fn request_animation_frame<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let label = "requestAnimationFrame";
    let data = timers::<R>(s, args, label, 1)?;
    let Some(callback) = s.as_function(args.get(0)) else {
        let message = format!("{label}: argument 1 is not a function");
        return Err(s.throw_error(ErrorKind::TypeError, &message));
    };
    let handle = {
        let mut queue = data.queue.borrow_mut();
        queue.next_frame = queue.next_frame.wrapping_add(1).max(1);
        queue.next_frame
    };
    let key = Key::Frame(handle);
    data.handlers.insert(s, key, callback.into());
    let mut queue = data.queue.borrow_mut();
    let frame = ((queue.time() / FRAME_MS).floor() + 1.0) * FRAME_MS;
    queue.push(frame, Kind::Frame { handle });
    Ok(s.number(f64::from(handle)))
}

fn cancel_animation_frame<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = timers::<R>(s, args, "cancelAnimationFrame", 1)?;
    let handle = to_unsigned_long::<R>(s, args.get(0))?;
    let key = Key::Frame(handle);
    data.queue.borrow_mut().remove(key);
    data.forget(key);
    Ok(s.undefined())
}
