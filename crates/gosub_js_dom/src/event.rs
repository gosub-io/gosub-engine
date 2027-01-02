//! Events: `Event`, `CustomEvent` and `EventTarget`, DOM 2.2-2.10.
//!
//! The window's listeners are the realm's ([`DomData`](crate::DomData)): `addEventListener`,
//! `removeEventListener` and `dispatchEvent` are functions on the global, which is not an
//! `EventTarget` instance yet. An exception a listener throws is reported (an `error` event
//! at the window, see [`crate::report`]) and the dispatch goes on.
//!
//! Not here yet: `window.event` and the current event of 2.3, an event that is not initialized
//! (`document.createEvent` gives one that is, of type `""`), `AbortSignal` for a listener's
//! `signal`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Instant;

use gosub_js::{
    Args, Caught, DomString, Embeds, ErrorKind, JsResult, NativeFn, PropertyFlags, Runtime, Scope, Traced, TracedList,
    TracedMap, ValueKind,
};
use gosub_js_api::console;
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::{interface, Trace};

use gosub_html5::node::HTML_NAMESPACE;
use gosub_interface::node::{NodeType, ShadowRootMode, SlotAssignmentMode};
use gosub_shared::node::NodeId;

use crate::activation;
use crate::element::disabled_control;
use crate::node::Node;
use crate::realm::{dom, read, wrap};
use crate::tree::DomTree;

/// One entry of an event listener list. Its callback is kept by `id` in the target's
/// `callbacks`, where the GC sees it.
struct Listener {
    id: u64,
    kind: DomString,
    capture: bool,
    once: bool,
    passive: bool,
    /// Set when the listener leaves the list, so that a dispatch that cloned the list before
    /// skips it.
    removed: Cell<bool>,
}

/// An event target's listener list.
#[derive(Trace)]
pub struct EventTargetData<R: Runtime> {
    /// Borrowed only around a `Vec` call, never across a call into JS.
    #[trace(skip)]
    listeners: RefCell<Vec<Rc<Listener>>>,
    /// The callback of each listener, by its id.
    callbacks: TracedMap<u64, R>,
    #[trace(skip)]
    next_id: Cell<u64>,
}

impl<R: Runtime> EventTargetData<R> {
    pub fn new() -> Self {
        Self {
            listeners: RefCell::new(Vec::new()),
            callbacks: TracedMap::new(),
            next_id: Cell::new(0),
        }
    }

    /// The listener of `kind`, `callback` and `capture`, if the list holds it.
    fn find<'s>(
        &self,
        s: &mut R::Scope<'s>,
        kind: &DomString,
        callback: R::Object<'s>,
        capture: bool,
    ) -> Option<Rc<Listener>> {
        let listeners = self.listeners.borrow().clone();
        listeners.into_iter().find(|listener| {
            listener.kind == *kind
                && listener.capture == capture
                && self
                    .callbacks
                    .load(s, &listener.id)
                    .is_some_and(|stored| s.strict_equals(stored, callback.into()))
        })
    }

    /// DOM's "add an event listener", after the options are read: nothing when the list
    /// already has the listener.
    fn add<'s>(&self, s: &mut R::Scope<'s>, kind: DomString, callback: R::Object<'s>, options: &Options) {
        if self.find(s, &kind, callback, options.capture).is_some() {
            return;
        }
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        self.callbacks.insert(s, id, callback.into());
        self.listeners.borrow_mut().push(Rc::new(Listener {
            id,
            kind,
            capture: options.capture,
            once: options.once,
            passive: options.passive.unwrap_or(false),
            removed: Cell::new(false),
        }));
    }

    /// The listener of an event handler (HTML 8.1.8.1), at the end of the list, or at the
    /// front for one the markup set: its content attribute was there before any script could
    /// add a listener.
    fn add_handler<'s>(&self, s: &mut R::Scope<'s>, kind: DomString, callback: R::Object<'s>, first: bool) {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        self.callbacks.insert(s, id, callback.into());
        let listener = Rc::new(Listener {
            id,
            kind,
            capture: false,
            once: false,
            passive: false,
            removed: Cell::new(false),
        });
        let mut listeners = self.listeners.borrow_mut();
        if first {
            listeners.insert(0, listener);
        } else {
            listeners.push(listener);
        }
    }

    /// DOM's "remove an event listener".
    fn remove(&self, listener: &Listener) {
        listener.removed.set(true);
        self.listeners.borrow_mut().retain(|other| other.id != listener.id);
        self.callbacks.remove(&listener.id);
    }
}

impl<R: Runtime> Default for EventTargetData<R> {
    fn default() -> Self {
        Self::new()
    }
}

/// What `addEventListener`'s options say. `passive` is `None` until "flatten more" gives
/// it its default.
#[derive(Default)]
struct Options {
    capture: bool,
    once: bool,
    passive: Option<bool>,
}

/// Reads the `(AddEventListenerOptions or boolean)` of `addEventListener` (`add`), or the
/// `(EventListenerOptions or boolean)` of `removeEventListener`. WebIDL's union conversion:
/// `undefined`, `null` and an object are the dictionary, anything else is ToBoolean of it.
/// Dictionary members are read in lexicographic order, the inherited `capture` first.
fn read_options<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: Option<R::Value<'s>>,
    add: bool,
    label: &str,
) -> JsResult<Options> {
    let mut options = Options::default();
    let Some(value) = value else {
        return Ok(options);
    };
    if matches!(s.kind(value), ValueKind::Undefined | ValueKind::Null) {
        return Ok(options);
    }
    let Some(object) = s.as_object(value) else {
        options.capture = s.to_boolean(value);
        return Ok(options);
    };
    options.capture = member::<R>(s, object, "capture")?.unwrap_or(false);
    if add {
        options.once = member::<R>(s, object, "once")?.unwrap_or(false);
        options.passive = member::<R>(s, object, "passive")?;
        // there is no AbortSignal yet, so any value fails its conversion
        let signal = s.get(object, "signal")?;
        if !matches!(s.kind(signal), ValueKind::Undefined) {
            let message = format!("{label}: 'signal' is not an AbortSignal");
            return Err(s.throw_error(ErrorKind::TypeError, &message));
        }
    }
    Ok(options)
}

/// A `boolean` dictionary member: `None` when it is `undefined`.
pub(crate) fn member<'s, R: Runtime>(s: &mut R::Scope<'s>, object: R::Object<'s>, key: &str) -> JsResult<Option<bool>> {
    let value = s.get(object, key)?;
    if matches!(s.kind(value), ValueKind::Undefined) {
        return Ok(None);
    }
    Ok(Some(s.to_boolean(value)))
}

/// Where a listener is added: a window, or an `EventTarget` instance.
#[derive(Clone, Copy)]
enum On<'s, R: Runtime> {
    Window,
    Object(R::Object<'s>),
}

/// "flatten more": `passive` defaults to true for the touch and wheel events that a page
/// would otherwise slow down, on the window, the document, its root element and its body.
fn default_passive<'s, R: Runtime>(s: &mut R::Scope<'s>, on: On<'s, R>, kind: &DomString) -> JsResult<bool> {
    if !matches!(kind.as_str(), Some("touchstart" | "touchmove" | "wheel" | "mousewheel")) {
        return Ok(false);
    }
    let object = match on {
        On::Window => return Ok(true),
        On::Object(object) => object,
    };
    let Some(id) = s.unwrap::<Node>(object).map(|node| node.id()) else {
        return Ok(false);
    };
    read::<R, _>(s, |doc| {
        let document = doc.owner_document(id);
        id == document || Some(id) == doc.document_element(document) || Some(id) == doc.body(document)
    })
}

/// `addEventListener(type, callback, options)` on `target`.
fn add_listener<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    target: &EventTargetData<R>,
    on: On<'s, R>,
    kind: DomString,
    callback: Option<R::Object<'s>>,
    options: Option<R::Value<'s>>,
    label: &str,
) -> JsResult<()> {
    let mut options = read_options::<R>(s, options, true, label)?;
    // "add an event listener": a null callback returns before the default passive value,
    // which reads the document
    let Some(callback) = callback else {
        return Ok(());
    };
    if options.passive.is_none() {
        options.passive = Some(default_passive::<R>(s, on, &kind)?);
    }
    target.add(s, kind, callback, &options);
    Ok(())
}

/// `removeEventListener(type, callback, options)` on `target`.
fn remove_listener<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    target: &EventTargetData<R>,
    kind: DomString,
    callback: Option<R::Object<'s>>,
    options: Option<R::Value<'s>>,
    label: &str,
) -> JsResult<()> {
    let options = read_options::<R>(s, options, false, label)?;
    if let Some(listener) = callback.and_then(|callback| target.find(s, &kind, callback, options.capture)) {
        target.remove(&listener);
    }
    Ok(())
}

pub struct EventTarget;

#[interface(data = EventTargetData<R>)]
impl EventTarget {
    #[constructor]
    fn constructor<R: Runtime>() -> EventTargetData<R> {
        EventTargetData::new()
    }

    #[operation]
    fn add_event_listener<'s, R: Runtime>(
        this: &EventTargetData<R>,
        s: &mut R::Scope<'s>,
        #[this] object: R::Object<'s>,
        kind: DomString,
        callback: Option<R::Object<'s>>,
        #[optional] options: Option<R::Value<'s>>,
    ) -> JsResult<()> {
        let label = "EventTarget.addEventListener";
        add_listener::<R>(s, this, On::Object(object), kind, callback, options, label)
    }

    #[operation]
    fn remove_event_listener<'s, R: Runtime>(
        this: &EventTargetData<R>,
        s: &mut R::Scope<'s>,
        kind: DomString,
        callback: Option<R::Object<'s>>,
        #[optional] options: Option<R::Value<'s>>,
    ) -> JsResult<()> {
        let label = "EventTarget.removeEventListener";
        remove_listener::<R>(s, this, kind, callback, options, label)
    }

    #[operation]
    fn dispatch_event<'s, R: Runtime>(
        _this: &EventTargetData<R>,
        s: &mut R::Scope<'s>,
        #[this] object: R::Object<'s>,
        event: R::Object<'s>,
    ) -> JsResult<bool> {
        dispatch_from_script::<R>(s, object, event, "EventTarget.dispatchEvent")
    }
}

/// What every event carries: `Event` and `CustomEvent` share it.
#[derive(Trace)]
pub struct EventData<R: Runtime> {
    #[trace(skip)]
    kind: RefCell<DomString>,
    bubbles: Cell<bool>,
    cancelable: Cell<bool>,
    composed: Cell<bool>,
    stop_propagation: Cell<bool>,
    stop_immediate_propagation: Cell<bool>,
    canceled: Cell<bool>,
    in_passive_listener: Cell<bool>,
    dispatching: Cell<bool>,
    /// Fired by the engine for what the user did, not by a script.
    pub(crate) trusted: Cell<bool>,
    /// A disabled control was in the path of this click of the user's, and nothing in the control
    /// has an activation behavior (a link does). Such a click is not
    /// dispatched on the control (HTML 4.10.19.5), nor on what is around it, as browsers agreed
    /// on (whatwg/html#2368); what is in the control still gets it.
    stopped: Cell<bool>,
    phase: Cell<u16>,
    target: Pin<Box<Traced<R>>>,
    /// The event's relatedTarget, which a dispatch retargets as it does `target`. Only a
    /// `FocusEvent` has one yet.
    pub(crate) related_target: Pin<Box<Traced<R>>>,
    current_target: Pin<Box<Traced<R>>>,
    /// The targets of the dispatch going on, from the target out; empty otherwise.
    path: TracedList<R>,
    /// What `composedPath()` hides of each of `path`'s targets.
    #[trace(skip)]
    hidden: RefCell<Vec<Hidden>>,
    time_stamp: f64,
}

/// The flags of an event path's struct (DOM 2.9) that `composedPath()` reads.
#[derive(Clone, Copy, Default)]
struct Hidden {
    /// The target is a closed shadow root.
    root_of_closed_tree: bool,
    /// The target is a slot in a closed shadow tree, reached from a node it was assigned.
    slot_in_closed_tree: bool,
}

/// An `EventInit`, or the `EventInit` part of a `CustomEventInit`.
#[derive(Default)]
pub(crate) struct Init {
    pub(crate) bubbles: bool,
    pub(crate) cancelable: bool,
    pub(crate) composed: bool,
}

/// Reads an `EventInit` dictionary; `detail` reads the `detail` of a `CustomEventInit` too,
/// after the inherited members. A value that is not `undefined`, `null` or an object is a
/// `TypeError`.
pub(crate) fn event_init<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: Option<R::Value<'s>>,
    detail: bool,
    label: &str,
) -> JsResult<(Init, Option<R::Value<'s>>)> {
    let mut init = Init::default();
    let Some(value) = value else {
        return Ok((init, None));
    };
    if matches!(s.kind(value), ValueKind::Undefined | ValueKind::Null) {
        return Ok((init, None));
    }
    let Some(object) = s.as_object(value) else {
        let message = format!("{label}: argument 2 is not an object");
        return Err(s.throw_error(ErrorKind::TypeError, &message));
    };
    init.bubbles = member::<R>(s, object, "bubbles")?.unwrap_or(false);
    init.cancelable = member::<R>(s, object, "cancelable")?.unwrap_or(false);
    init.composed = member::<R>(s, object, "composed")?.unwrap_or(false);
    let detail = if detail {
        let value = s.get(object, "detail")?;
        (!matches!(s.kind(value), ValueKind::Undefined)).then_some(value)
    } else {
        None
    };
    Ok((init, detail))
}

/// Milliseconds since the realm's time origin, coarsened to 0.1 ms: the event's `timeStamp`.
pub(crate) fn now<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<f64> {
    Ok(coarsen(dom::<R>(s)?.time_origin()))
}

fn coarsen(origin: Instant) -> f64 {
    let ms = origin.elapsed().as_secs_f64() * 1000.0;
    (ms * 10.0).floor() / 10.0
}

impl<R: Runtime> EventData<R> {
    pub(crate) fn new(kind: DomString, init: &Init, time_stamp: f64) -> Self {
        Self {
            kind: RefCell::new(kind),
            bubbles: Cell::new(init.bubbles),
            cancelable: Cell::new(init.cancelable),
            composed: Cell::new(init.composed),
            stop_propagation: Cell::new(false),
            stop_immediate_propagation: Cell::new(false),
            canceled: Cell::new(false),
            in_passive_listener: Cell::new(false),
            dispatching: Cell::new(false),
            trusted: Cell::new(false),
            stopped: Cell::new(false),
            phase: Cell::new(Event::NONE),
            target: Traced::boxed(),
            related_target: Traced::boxed(),
            current_target: Traced::boxed(),
            path: TracedList::new(),
            hidden: RefCell::new(Vec::new()),
            time_stamp,
        }
    }

    /// DOM's "set the canceled flag".
    fn cancel(&self) {
        if self.cancelable.get() && !self.in_passive_listener.get() {
            self.canceled.set(true);
        }
    }

    /// DOM's "initialize", for `initEvent` and `initCustomEvent`.
    fn initialize<'s>(&self, s: &mut R::Scope<'s>, kind: DomString, bubbles: bool, cancelable: bool) {
        self.stop_propagation.set(false);
        self.stop_immediate_propagation.set(false);
        self.canceled.set(false);
        s.store(self.target.as_ref(), None);
        *self.kind.borrow_mut() = kind;
        self.bubbles.set(bubbles);
        self.cancelable.set(cancelable);
    }
}

fn load_object<'s, R: Runtime>(s: &mut R::Scope<'s>, slot: &Pin<Box<Traced<R>>>) -> Option<R::Object<'s>> {
    s.load(slot.as_ref()).and_then(|value| s.as_object(value))
}

pub struct Event;

#[interface(data = EventData<R>)]
impl Event {
    #[constant]
    pub const NONE: u16 = 0;
    #[constant]
    pub const CAPTURING_PHASE: u16 = 1;
    #[constant]
    pub const AT_TARGET: u16 = 2;
    #[constant]
    pub const BUBBLING_PHASE: u16 = 3;

    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        kind: DomString,
        #[optional] init: Option<R::Value<'s>>,
    ) -> JsResult<EventData<R>> {
        let (init, _) = event_init::<R>(s, init, false, "Event constructor")?;
        Ok(EventData::new(kind, &init, now::<R>(s)?))
    }

    #[attribute(readonly)]
    fn r#type<R: Runtime>(this: &EventData<R>) -> DomString {
        this.kind.borrow().clone()
    }

    #[attribute(readonly)]
    fn target<'s, R: Runtime>(this: &EventData<R>, s: &mut R::Scope<'s>) -> Option<R::Object<'s>> {
        load_object::<R>(s, &this.target)
    }

    /// The legacy name of `target`.
    #[attribute(readonly)]
    fn src_element<'s, R: Runtime>(this: &EventData<R>, s: &mut R::Scope<'s>) -> Option<R::Object<'s>> {
        load_object::<R>(s, &this.target)
    }

    #[attribute(readonly)]
    fn current_target<'s, R: Runtime>(this: &EventData<R>, s: &mut R::Scope<'s>) -> Option<R::Object<'s>> {
        load_object::<R>(s, &this.current_target)
    }

    /// The targets of the dispatch going on, from the target out, without the ones in a
    /// closed shadow tree the current target is outside of (DOM 2.3). Empty outside a dispatch.
    #[operation]
    fn composed_path<'s, R: Runtime>(this: &EventData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        let path: Vec<R::Value<'s>> = (0..this.path.len())
            .filter_map(|index| this.path.load(s, index))
            .collect();
        let current = s.load(this.current_target.as_ref());
        let Some(current) = current.filter(|_| !path.is_empty()) else {
            return s.new_array(&[]);
        };
        let current = path.iter().position(|&value| s.strict_equals(value, current));
        let kept = composed_path_indices(&this.hidden.borrow(), current.unwrap_or(0));
        let values: Vec<R::Value<'s>> = kept.into_iter().map(|index| path[index]).collect();
        s.new_array(&values)
    }

    #[attribute(readonly)]
    fn event_phase<R: Runtime>(this: &EventData<R>) -> u16 {
        this.phase.get()
    }

    #[operation]
    fn stop_propagation<R: Runtime>(this: &EventData<R>) {
        this.stop_propagation.set(true);
    }

    #[attribute]
    fn cancel_bubble<R: Runtime>(this: &EventData<R>) -> bool {
        this.stop_propagation.get()
    }

    /// Setting it to false does nothing.
    fn set_cancel_bubble<R: Runtime>(this: &EventData<R>, value: bool) {
        if value {
            this.stop_propagation.set(true);
        }
    }

    #[operation]
    fn stop_immediate_propagation<R: Runtime>(this: &EventData<R>) {
        this.stop_propagation.set(true);
        this.stop_immediate_propagation.set(true);
    }

    #[attribute(readonly)]
    fn bubbles<R: Runtime>(this: &EventData<R>) -> bool {
        this.bubbles.get()
    }

    #[attribute(readonly)]
    fn cancelable<R: Runtime>(this: &EventData<R>) -> bool {
        this.cancelable.get()
    }

    #[attribute]
    fn return_value<R: Runtime>(this: &EventData<R>) -> bool {
        !this.canceled.get()
    }

    /// Setting it to false cancels the event, as `preventDefault()`; true does nothing.
    fn set_return_value<R: Runtime>(this: &EventData<R>, value: bool) {
        if !value {
            this.cancel();
        }
    }

    #[operation]
    fn prevent_default<R: Runtime>(this: &EventData<R>) {
        this.cancel();
    }

    #[attribute(readonly)]
    fn default_prevented<R: Runtime>(this: &EventData<R>) -> bool {
        this.canceled.get()
    }

    #[attribute(readonly)]
    fn composed<R: Runtime>(this: &EventData<R>) -> bool {
        this.composed.get()
    }

    /// True for an event the engine fired for what the user did, false for one a script made.
    #[attribute(readonly)]
    #[legacy_unforgeable]
    fn is_trusted<R: Runtime>(this: &EventData<R>) -> bool {
        this.trusted.get()
    }

    #[attribute(readonly)]
    fn time_stamp<R: Runtime>(this: &EventData<R>) -> f64 {
        this.time_stamp
    }

    /// Does nothing during a dispatch.
    #[operation]
    fn init_event<'s, R: Runtime>(
        this: &EventData<R>,
        s: &mut R::Scope<'s>,
        kind: DomString,
        #[optional(default = false)] bubbles: bool,
        #[optional(default = false)] cancelable: bool,
    ) {
        if !this.dispatching.get() {
            this.initialize(s, kind, bubbles, cancelable);
        }
    }
}

/// A `CustomEvent`'s data: an event's, and its `detail`.
#[derive(Trace)]
pub struct CustomEventData<R: Runtime> {
    event: EventData<R>,
    detail: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> Embeds<EventData<R>> for CustomEventData<R> {
    fn parent_data(&self) -> &EventData<R> {
        &self.event
    }
}

pub struct CustomEvent;

#[interface(extends = Event, data = CustomEventData<R>)]
impl CustomEvent {
    /// Makes its instance, to keep `detail` in it.
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        kind: DomString,
        #[optional] init: Option<R::Value<'s>>,
    ) -> JsResult<R::Object<'s>> {
        let (init, detail) = event_init::<R>(s, init, true, "CustomEvent constructor")?;
        let data = CustomEventData {
            event: EventData::new(kind, &init, now::<R>(s)?),
            detail: Traced::boxed(),
        };
        let object = s.new_instance::<Self>(data)?;
        if let (Some(detail), Some(data)) = (detail, s.unwrap::<Self>(object)) {
            s.store(data.detail.as_ref(), Some(detail));
        }
        Ok(object)
    }

    /// `null` unless the event was given one.
    #[attribute(readonly)]
    fn detail<'s, R: Runtime>(this: &CustomEventData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        s.load(this.detail.as_ref()).unwrap_or_else(|| s.null())
    }

    /// Does nothing during a dispatch.
    #[operation]
    fn init_custom_event<'s, R: Runtime>(
        this: &CustomEventData<R>,
        s: &mut R::Scope<'s>,
        kind: DomString,
        #[optional(default = false)] bubbles: bool,
        #[optional(default = false)] cancelable: bool,
        #[optional] detail: Option<R::Value<'s>>,
    ) {
        if this.event.dispatching.get() {
            return;
        }
        this.event.initialize(s, kind, bubbles, cancelable);
        s.store(this.detail.as_ref(), detail);
    }
}

/// What a mouse event says besides the event's own: `MouseEventInit`, with `UIEventInit`'s
/// `detail` and `EventModifierInit`'s keys.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MouseInit {
    pub screen_x: f64,
    pub screen_y: f64,
    pub client_x: f64,
    pub client_y: f64,
    pub button: i16,
    pub buttons: u16,
    /// The click count, for `click`, `dblclick`, `mousedown` and `mouseup`.
    pub detail: i32,
    pub ctrl_key: bool,
    pub shift_key: bool,
    pub alt_key: bool,
    pub meta_key: bool,
}

/// A `MouseEvent`'s data: an event's, and what [`MouseInit`] says.
#[derive(Trace)]
pub struct MouseEventData<R: Runtime> {
    event: EventData<R>,
    #[trace(skip)]
    init: MouseInit,
}

impl<R: Runtime> Embeds<EventData<R>> for MouseEventData<R> {
    fn parent_data(&self) -> &EventData<R> {
        &self.event
    }
}

/// A numeric dictionary member, 0 when it is `undefined`.
fn number<'s, R: Runtime>(s: &mut R::Scope<'s>, object: R::Object<'s>, key: &str) -> JsResult<f64> {
    let value = s.get(object, key)?;
    if matches!(s.kind(value), ValueKind::Undefined) {
        return Ok(0.0);
    }
    let number = s.to_number(value)?;
    Ok(if number.is_finite() { number } else { 0.0 })
}

pub struct MouseEvent;

// interface MouseEvent : UIEvent, with UIEvent's detail and view on it: there is no UIEvent yet
#[interface(extends = Event, data = MouseEventData<R>)]
impl MouseEvent {
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        kind: DomString,
        #[optional] init: Option<R::Value<'s>>,
    ) -> JsResult<MouseEventData<R>> {
        let object = init.and_then(|value| s.as_object(value));
        let (event, _) = event_init::<R>(s, init, false, "MouseEvent constructor")?;
        let mut mouse = MouseInit::default();
        if let Some(object) = object {
            mouse.screen_x = number::<R>(s, object, "screenX")?;
            mouse.screen_y = number::<R>(s, object, "screenY")?;
            mouse.client_x = number::<R>(s, object, "clientX")?;
            mouse.client_y = number::<R>(s, object, "clientY")?;
            // WebIDL short, unsigned short and long: wrapped, as the binding of each would
            mouse.button = number::<R>(s, object, "button")? as i64 as i16;
            mouse.buttons = number::<R>(s, object, "buttons")? as i64 as u16;
            mouse.detail = number::<R>(s, object, "detail")? as i64 as i32;
            mouse.ctrl_key = member::<R>(s, object, "ctrlKey")?.unwrap_or(false);
            mouse.shift_key = member::<R>(s, object, "shiftKey")?.unwrap_or(false);
            mouse.alt_key = member::<R>(s, object, "altKey")?.unwrap_or(false);
            mouse.meta_key = member::<R>(s, object, "metaKey")?.unwrap_or(false);
        }
        Ok(MouseEventData {
            event: EventData::new(kind, &event, now::<R>(s)?),
            init: mouse,
        })
    }

    #[attribute(readonly)]
    fn screen_x<R: Runtime>(this: &MouseEventData<R>) -> f64 {
        this.init.screen_x
    }

    #[attribute(readonly)]
    fn screen_y<R: Runtime>(this: &MouseEventData<R>) -> f64 {
        this.init.screen_y
    }

    #[attribute(readonly)]
    fn client_x<R: Runtime>(this: &MouseEventData<R>) -> f64 {
        this.init.client_x
    }

    #[attribute(readonly)]
    fn client_y<R: Runtime>(this: &MouseEventData<R>) -> f64 {
        this.init.client_y
    }

    /// The legacy alias of `clientX`.
    #[attribute(readonly)]
    fn x<R: Runtime>(this: &MouseEventData<R>) -> f64 {
        this.init.client_x
    }

    #[attribute(readonly)]
    fn y<R: Runtime>(this: &MouseEventData<R>) -> f64 {
        this.init.client_y
    }

    #[attribute(readonly)]
    fn button<R: Runtime>(this: &MouseEventData<R>) -> i16 {
        this.init.button
    }

    #[attribute(readonly)]
    fn buttons<R: Runtime>(this: &MouseEventData<R>) -> u16 {
        this.init.buttons
    }

    #[attribute(readonly)]
    fn detail<R: Runtime>(this: &MouseEventData<R>) -> i32 {
        this.init.detail
    }

    /// The window: the global.
    #[attribute(readonly)]
    fn view<'s, R: Runtime>(_this: &MouseEventData<R>, s: &mut R::Scope<'s>) -> R::Object<'s> {
        s.global()
    }

    /// Always null: no event the engine fires has one yet.
    #[attribute(readonly)]
    fn related_target<'s, R: Runtime>(_this: &MouseEventData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        s.null()
    }

    #[attribute(readonly)]
    fn ctrl_key<R: Runtime>(this: &MouseEventData<R>) -> bool {
        this.init.ctrl_key
    }

    #[attribute(readonly)]
    fn shift_key<R: Runtime>(this: &MouseEventData<R>) -> bool {
        this.init.shift_key
    }

    #[attribute(readonly)]
    fn alt_key<R: Runtime>(this: &MouseEventData<R>) -> bool {
        this.init.alt_key
    }

    #[attribute(readonly)]
    fn meta_key<R: Runtime>(this: &MouseEventData<R>) -> bool {
        this.init.meta_key
    }
}

/// Fires a `MouseEvent` of `kind` at `target`. It bubbles and can be canceled, as the
/// `mousedown`, `mouseup`, `click` and `dblclick` of UI Events 3.5 do. `trusted` when the user
/// did it rather than a script (`click()`). False when what the event would do is not to be
/// done: a listener canceled it, or it was a click that a disabled control stopped (see
/// [`EventData::stopped`]).
pub fn fire_mouse<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    target: NodeId,
    kind: &str,
    init: MouseInit,
    trusted: bool,
) -> JsResult<bool> {
    let target = wrap::<R>(s, target)?;
    let event = Init {
        bubbles: true,
        cancelable: true,
        composed: true,
    };
    let data = MouseEventData {
        event: EventData::new(DomString::from(kind), &event, now::<R>(s)?),
        init,
    };
    data.event.trusted.set(trusted);
    let event = s.new_instance::<MouseEvent>(data)?;
    let not_canceled = dispatch::<R>(s, target, event, "fire")?;
    let stopped = s.unwrap::<Event>(event).is_some_and(|data| data.stopped.get());
    Ok(not_canceled && !stopped)
}

/// The indices of the event path that `composedPath()` gives when the current target is at
/// `current`, in path order: DOM 2.3, which leaves out what is in a closed shadow tree the
/// current target is outside of.
fn composed_path_indices(hidden: &[Hidden], current: usize) -> Vec<usize> {
    let Some(last) = hidden.len().checked_sub(1) else {
        return Vec::new();
    };
    let current = current.min(last);
    let mut level = 0i32;
    for index in (current..hidden.len()).rev() {
        if hidden[index].root_of_closed_tree {
            level += 1;
        }
        if index == current {
            break;
        }
        if hidden[index].slot_in_closed_tree {
            level -= 1;
        }
    }
    let mut kept = Vec::new();
    let (mut at, mut max) = (level, level);
    for index in (0..current).rev() {
        if hidden[index].root_of_closed_tree {
            at += 1;
        }
        if at <= max {
            kept.push(index);
        }
        if hidden[index].slot_in_closed_tree {
            at -= 1;
            max = max.min(at);
        }
    }
    kept.reverse();
    kept.push(current);
    let (mut at, mut max) = (level, level);
    for (index, flags) in hidden.iter().enumerate().skip(current + 1) {
        if flags.slot_in_closed_tree {
            at += 1;
        }
        if at <= max {
            kept.push(index);
        }
        if flags.root_of_closed_tree {
            at -= 1;
            max = max.min(at);
        }
    }
    kept
}

/// Whether an event of `kind` the engine fires crosses shadow roots: the focus, keyboard and
/// input events of UI Events do (their "Composed" row), as the mouse events of
/// [`fire_mouse`] do. HTML's `input` at a control is composed too, its `change` is not.
pub(crate) fn is_composed(kind: &str) -> bool {
    matches!(
        kind,
        "blur" | "focus" | "focusin" | "focusout" | "keydown" | "keypress" | "keyup" | "beforeinput" | "input"
    )
}

/// One stop of a dispatch (DOM 2.9's struct of an event path): a target and its listener list.
struct Stop<'s, R: Runtime> {
    object: R::Object<'s>,
    listeners: &'s EventTargetData<R>,
    /// The shadow-adjusted target: what `target` is at this stop and at the ones after it
    /// that have none, which are in the same tree.
    target: Option<R::Object<'s>>,
    /// What `relatedTarget` is at this stop.
    related: Option<R::Object<'s>>,
    hidden: Hidden,
}

/// A stop of the event path in node ids: `node` is `None` for the window.
struct Step {
    node: Option<NodeId>,
    target: Option<NodeId>,
    related: Option<NodeId>,
    hidden: Hidden,
}

/// What "get the parent" (DOM 2.9) gives.
#[derive(Clone, Copy)]
enum Parent {
    Node(NodeId),
    Window,
}

/// The event path of node `target` in node ids (DOM 2.9 "dispatch", steps 4-5.11), and
/// whether the dispatch nulls `target` and `relatedTarget` at its end (clearTargets).
/// `related` is the event's relatedTarget when it is a node; `composed` and `load` are what
/// the event is.
fn steps(doc: &dyn DomTree, target: NodeId, related: Option<NodeId>, composed: bool, load: bool) -> Vec<Step> {
    let roots = Roots::new(doc);
    let first_root = roots.of(target);
    // "get the parent": a non-composed event does not leave the shadow tree it starts in
    let get_parent = |node: NodeId| -> Option<Parent> {
        if let Some(host) = doc.shadow_host(node) {
            return (composed || node != first_root).then_some(Parent::Node(host));
        }
        if node == doc.root() {
            return (!load).then_some(Parent::Window);
        }
        assigned_slot(doc, node).or_else(|| doc.parent(node)).map(Parent::Node)
    };
    let related_at = |against: Option<NodeId>| related.map(|related| retarget(&roots, related, against));

    let related_here = related_at(Some(target));
    // step 5: an event whose relatedTarget is retargeted to its target goes nowhere
    if related_here == Some(target) && related != Some(target) {
        return Vec::new();
    }
    let mut steps = vec![Step {
        node: Some(target),
        target: Some(target),
        related: related_here,
        hidden: Hidden {
            root_of_closed_tree: is_closed_root(doc, target),
            slot_in_closed_tree: false,
        },
    }];
    let mut target_root = first_root;
    let mut slottable = assigned_slot(doc, target).map(|_| target);
    let mut parent = get_parent(target);
    while let Some(at) = parent {
        let mut slot_in_closed_tree = false;
        if slottable.take().is_some() {
            if let Parent::Node(slot) = at {
                slot_in_closed_tree = is_closed_root(doc, roots.of(slot));
            }
        }
        let node = match at {
            Parent::Node(node) => Some(node),
            Parent::Window => None,
        };
        if let Some(node) = node.filter(|&node| assigned_slot(doc, node).is_some()) {
            slottable = Some(node);
        }
        let related = related_at(node);
        let hidden = Hidden {
            root_of_closed_tree: node.is_some_and(|node| is_closed_root(doc, node)),
            slot_in_closed_tree,
        };
        match node {
            Some(node) if !roots.shadow_including_ancestor(target_root, node) => {
                if related == Some(node) {
                    break;
                }
                target_root = roots.of(node);
                steps.push(Step {
                    node: Some(node),
                    target: Some(node),
                    related,
                    hidden,
                });
            }
            _ => steps.push(Step {
                node,
                target: None,
                related,
                hidden,
            }),
        }
        parent = node.and_then(get_parent);
    }
    steps
}

/// DOM 2.9's clearTargets: whether the last target of the path `steps`, or its relatedTarget, is
/// in a shadow tree.
fn clears_targets(doc: &dyn DomTree, steps: &[Step]) -> bool {
    let roots = Roots::new(doc);
    let in_shadow_tree = |node: Option<NodeId>| node.is_some_and(|node| doc.shadow_host(roots.of(node)).is_some());
    steps
        .iter()
        .rev()
        .find(|step| step.target.is_some())
        .is_some_and(|step| in_shadow_tree(step.target) || in_shadow_tree(step.related))
}

/// Whether `id` is a shadow root in closed mode.
fn is_closed_root(doc: &dyn DomTree, id: NodeId) -> bool {
    doc.shadow_root_init(id)
        .is_some_and(|init| init.mode == ShadowRootMode::Closed)
}

/// The roots of nodes, each walk up the tree kept: the event path asks for the root of every
/// stop, and walking up from each one again makes a deep tree's path quadratic.
struct Roots<'d> {
    doc: &'d dyn DomTree,
    known: RefCell<HashMap<NodeId, NodeId>>,
}

impl<'d> Roots<'d> {
    fn new(doc: &'d dyn DomTree) -> Self {
        Self {
            doc,
            known: RefCell::new(HashMap::new()),
        }
    }

    /// The root of `id`, as `dom_root` gives it.
    fn of(&self, id: NodeId) -> NodeId {
        let mut known = self.known.borrow_mut();
        let mut walked = Vec::new();
        let mut at = id;
        let root = loop {
            if let Some(&root) = known.get(&at) {
                break root;
            }
            walked.push(at);
            match self.doc.parent(at) {
                Some(parent) => at = parent,
                None => break at,
            }
        };
        known.extend(walked.into_iter().map(|node| (node, root)));
        root
    }

    /// Whether `root`, a root, is a shadow-including inclusive ancestor of `node` (DOM 4.2.2):
    /// the root of `node`, or of its tree's host, and so on.
    fn shadow_including_ancestor(&self, root: NodeId, node: NodeId) -> bool {
        let mut at = self.of(node);
        loop {
            if at == root {
                return true;
            }
            match self.doc.shadow_host(at) {
                Some(host) => at = self.of(host),
                None => return false,
            }
        }
    }
}

/// DOM 4.2.2's "retarget" `node` against `against`, a node, or `None` for an object that is
/// not one: the host of its shadow tree, and of that one's, until the tree is one `against`
/// is in.
fn retarget(roots: &Roots<'_>, node: NodeId, against: Option<NodeId>) -> NodeId {
    let mut node = node;
    loop {
        let root = roots.of(node);
        let Some(host) = roots.doc.shadow_host(root) else {
            return node;
        };
        if against.is_some_and(|against| roots.shadow_including_ancestor(root, against)) {
            return node;
        }
        node = host;
    }
}

/// The slot `id` is assigned to: "find a slot" (DOM 4.2.2.3) for named assignment, the first
/// slot in tree order of its parent's shadow tree with its name. Manual assignment assigns
/// nothing yet: only a script could ask for it, and there is no `attachShadow`.
fn assigned_slot(doc: &dyn DomTree, id: NodeId) -> Option<NodeId> {
    let root = doc.parent(id).and_then(|parent| doc.shadow_root(parent))?;
    if doc.shadow_root_init(root)?.slot_assignment != SlotAssignmentMode::Named {
        return None;
    }
    let empty = DomString::default();
    let name = match doc.node_type(id) {
        NodeType::ElementNode => doc.get_attribute(id, &DomString::from("slot")).unwrap_or(&empty),
        NodeType::TextNode => &empty,
        _ => return None,
    };
    let key = DomString::from("name");
    let mut stack: Vec<NodeId> = doc.children(root).iter().rev().copied().collect();
    while let Some(node) = stack.pop() {
        if doc.local_name(node) == Some("slot")
            && doc.namespace(node) == Some(HTML_NAMESPACE)
            && doc.get_attribute(node, &key).unwrap_or(&empty) == name
        {
            return Some(node);
        }
        stack.extend(doc.children(node).iter().rev());
    }
    None
}

/// The event path of `target` (DOM 2.9 "dispatch", steps 4-5.11), and clearTargets.
fn path<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    target: R::Object<'s>,
    data: &EventData<R>,
) -> JsResult<(Vec<Stop<'s, R>>, bool)> {
    let window = &dom::<R>(s)?.window;
    let global = s.global();
    let related = load_object::<R>(s, &data.related_target);
    let related_node = related.and_then(|related| s.unwrap::<Node>(related).map(|node| node.id()));
    let outside = related.is_some() && related_node.is_none();
    let target_node = s.unwrap::<Node>(target).map(|node| node.id());
    let Some(target_node) = target_node else {
        // the window or an EventTarget: a path of its own, with relatedTarget retargeted
        // against an object that is not a node
        let listeners = if s.strict_equals(target.into(), global.into()) {
            window
        } else {
            match s.unwrap::<EventTarget>(target) {
                Some(listeners) => listeners,
                None => return Err(s.throw_error(ErrorKind::TypeError, "Illegal invocation")),
            }
        };
        let related = match related_node {
            Some(node) => {
                let node = read::<R, _>(s, |doc| retarget(&Roots::new(doc), node, None))?;
                Some(wrap::<R>(s, node)?)
            }
            None => related,
        };
        let stop = Stop {
            object: target,
            listeners,
            target: Some(target),
            related,
            hidden: Hidden::default(),
        };
        return Ok((vec![stop], false));
    };
    let composed = data.composed.get();
    let load = data.kind.borrow().as_str() == Some("load");
    let users_click = data.trusted.get() && data.kind.borrow().as_str() == Some("click");
    let (steps, clear) = read::<R, _>(s, |doc| {
        let mut steps = steps(doc, target_node, related_node, composed, load);
        if users_click {
            let disabled = |step: &Step| step.node.is_some_and(|node| disabled_control(doc, node));
            if let Some(at) = steps.iter().position(disabled) {
                steps.truncate(at);
                // a link in a disabled button is still followed
                let activates = |step: &Step| step.node.is_some_and(|node| activation::activates(doc, node));
                data.stopped.set(!steps.iter().any(activates));
            }
        }
        let clear = clears_targets(doc, &steps);
        (steps, clear)
    })?;
    let mut path = Vec::with_capacity(steps.len());
    for step in steps {
        let (object, listeners) = match step.node {
            None => (global, window),
            Some(node) => {
                let object = wrap::<R>(s, node)?;
                match s.unwrap::<EventTarget>(object) {
                    Some(listeners) => (object, listeners),
                    None => return Err(s.throw_error(ErrorKind::TypeError, "a node is not an EventTarget")),
                }
            }
        };
        let target = match step.target {
            Some(node) => Some(wrap::<R>(s, node)?),
            None => None,
        };
        let related = match step.related {
            Some(node) => Some(wrap::<R>(s, node)?),
            None => related.filter(|_| outside),
        };
        path.push(Stop {
            object,
            listeners,
            target,
            related,
            hidden: step.hidden,
        });
    }
    Ok((path, clear))
}

/// [`dispatch`] for a script's `dispatchEvent`, which makes the event untrusted (DOM 2.7), one of
/// the user's that the script kept too.
fn dispatch_from_script<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    target: R::Object<'s>,
    event: R::Object<'s>,
    label: &str,
) -> JsResult<bool> {
    if let Some(data) = s.unwrap::<Event>(event).filter(|data| !data.dispatching.get()) {
        data.trusted.set(false);
    }
    dispatch::<R>(s, target, event, label)
}

/// `dispatchEvent(event)` on `target`: DOM 2.9's "dispatch", after the checks. False when
/// a listener canceled the event.
pub(crate) fn dispatch<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    target: R::Object<'s>,
    event: R::Object<'s>,
    label: &str,
) -> JsResult<bool> {
    let Some(data) = s.unwrap::<Event>(event) else {
        let message = format!("{label}: argument 1 is not an Event");
        return Err(s.throw_error(ErrorKind::TypeError, &message));
    };
    if data.dispatching.get() {
        let message = format!("{label}: the event is already being dispatched");
        return Err(dom_exception::throw::<R>(s, ErrorName::InvalidStateError, &message));
    }

    // a click a script fires activates what it reaches; the engine carries out the user's
    let activation = match s.unwrap::<Node>(target).map(|node| node.id()) {
        Some(id)
            if !data.trusted.get()
                && data.kind.borrow().as_str() == Some("click")
                && s.unwrap::<MouseEvent>(event).is_some() =>
        {
            activation::before::<R>(s, id, data.bubbles.get())?
        }
        _ => None,
    };
    data.dispatching.set(true);
    let result = run::<R>(s, target, event, data);
    data.phase.set(Event::NONE);
    s.store(data.current_target.as_ref(), None);
    while !data.path.is_empty() {
        data.path.remove(data.path.len() - 1);
    }
    data.hidden.borrow_mut().clear();
    data.dispatching.set(false);
    data.stop_propagation.set(false);
    data.stop_immediate_propagation.set(false);
    // step 8: a target in a shadow tree is not left for a script to find later
    if result? {
        s.store(data.target.as_ref(), None);
        s.store(data.related_target.as_ref(), None);
    }
    if let Some(activation) = activation {
        activation::after::<R>(s, activation, data.canceled.get())?;
    }
    Ok(!data.canceled.get())
}

/// The dispatch proper: true when the targets are to be cleared after it.
fn run<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    target: R::Object<'s>,
    event: R::Object<'s>,
    data: &EventData<R>,
) -> JsResult<bool> {
    let kind = data.kind.borrow().clone();
    let (path, clear) = path::<R>(s, target, data)?;
    // an event step 5 sends nowhere keeps the target it had
    if !path.is_empty() {
        s.store(data.target.as_ref(), Some(target.into()));
    }
    for stop in &path {
        data.path.push(s, stop.object.into());
        data.hidden.borrow_mut().push(stop.hidden);
    }
    for stop in &path {
        markup_handler::<R>(s, stop.object, &kind)?;
    }

    // the shadow-adjusted target of each stop: its own, or that of the nearest one before it
    let mut last = None;
    let targets: Vec<Option<R::Object<'s>>> = path
        .iter()
        .map(|stop| {
            last = stop.target.or(last);
            last
        })
        .collect();

    for (stop, &target) in path.iter().zip(&targets).rev() {
        let phase = if stop.target.is_some() {
            Event::AT_TARGET
        } else {
            Event::CAPTURING_PHASE
        };
        data.phase.set(phase);
        invoke::<R>(s, stop, target, event, data, true)?;
    }
    for (stop, &target) in path.iter().zip(&targets) {
        let phase = match stop.target {
            Some(_) => Event::AT_TARGET,
            None if data.bubbles.get() => Event::BUBBLING_PHASE,
            None => continue,
        };
        data.phase.set(phase);
        invoke::<R>(s, stop, target, event, data, false)?;
    }
    Ok(clear)
}

/// DOM's "invoke" and "inner invoke" at `stop`, whose shadow-adjusted target is `target`, for
/// the capturing or the bubbling pass. Only a termination ends it early with an error; what a
/// listener throws is reported.
fn invoke<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    stop: &Stop<'s, R>,
    target: Option<R::Object<'s>>,
    event: R::Object<'s>,
    data: &EventData<R>,
    capturing: bool,
) -> JsResult<()> {
    s.store(data.target.as_ref(), target.map(Into::into));
    s.store(data.related_target.as_ref(), stop.related.map(Into::into));
    if data.stop_propagation.get() {
        return Ok(());
    }
    s.store(data.current_target.as_ref(), Some(stop.object.into()));

    // a clone: a listener added during the dispatch does not run in it. The callbacks are
    // taken now, as a listener removed later loses its callback.
    let listeners = stop.listeners.listeners.borrow().clone();
    let listeners: Vec<(Rc<Listener>, R::Value<'s>)> = listeners
        .into_iter()
        .filter_map(|listener| {
            let callback = stop.listeners.callbacks.load(s, &listener.id)?;
            Some((listener, callback))
        })
        .collect();

    for (listener, callback) in listeners {
        if listener.removed.get() || listener.capture != capturing || *data.kind.borrow() != listener.kind {
            continue;
        }
        if listener.once {
            stop.listeners.remove(&listener);
        }
        if listener.passive {
            data.in_passive_listener.set(true);
        }
        let result = s.try_catch(|s| call::<R>(s, callback, stop.object, event));
        data.in_passive_listener.set(false);
        match result {
            Ok(()) => {}
            Err(Caught::Exception {
                value,
                message,
                position,
            }) => console::report_exception::<R>(s, value, &message, &position)?,
            Err(Caught::Terminated(ended)) => return Err(ended.into()),
        }
        if data.stop_immediate_propagation.get() {
            break;
        }
    }
    Ok(())
}

/// Calls a listener's callback: a function on the current target, or the `handleEvent` of
/// an object on the object.
fn call<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    callback: R::Value<'s>,
    current_target: R::Object<'s>,
    event: R::Object<'s>,
) -> JsResult<()> {
    let (function, this) = match s.as_function(callback) {
        Some(function) => (function, current_target.into()),
        None => {
            let Some(object) = s.as_object(callback) else {
                return Err(s.throw_error(ErrorKind::TypeError, "the listener is not an object"));
            };
            let handle_event = s.get(object, "handleEvent")?;
            let Some(function) = s.as_function(handle_event) else {
                return Err(s.throw_error(ErrorKind::TypeError, "handleEvent is not a function"));
            };
            (function, callback)
        }
    };
    s.call(function, this, &[event.into()])?;
    Ok(())
}

/// Where the engine fires an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FireAt {
    /// The realm's document.
    Document,
    /// The window, the global.
    Window,
    Node(NodeId),
}

/// Fires a trusted `Event` of `kind` that cannot be canceled, at the realm's document or
/// window. What a listener throws is reported; only a termination is an error.
pub fn fire<'s, R: Runtime>(s: &mut R::Scope<'s>, at: FireAt, kind: &str, bubbles: bool) -> JsResult<()> {
    fire_init::<R>(s, at, kind, bubbles, false).map(drop)
}

/// As [`fire`], with an event that can be canceled: false when a listener canceled it.
pub(crate) fn fire_cancelable<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    at: FireAt,
    kind: &str,
    bubbles: bool,
) -> JsResult<bool> {
    fire_init::<R>(s, at, kind, bubbles, true)
}

fn fire_init<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    at: FireAt,
    kind: &str,
    bubbles: bool,
    cancelable: bool,
) -> JsResult<bool> {
    let target = match at {
        FireAt::Window => s.global(),
        FireAt::Document => {
            let root = read::<R, _>(s, |doc| doc.root())?;
            wrap::<R>(s, root)?
        }
        FireAt::Node(id) => wrap::<R>(s, id)?,
    };
    let init = Init {
        bubbles,
        cancelable,
        composed: is_composed(kind),
    };
    let data = EventData::new(DomString::from(kind), &init, now::<R>(s)?);
    data.trusted.set(true);
    let event = s.new_instance::<Event>(data)?;
    dispatch::<R>(s, target, event, "fire")
}

/// Puts the window's `addEventListener`, `removeEventListener` and `dispatchEvent` on the
/// global, over the realm's window listeners.
pub(crate) fn install_window<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    let functions: [(&str, u32, NativeFn<R>); 3] = [
        ("addEventListener", 2, window_add::<R>),
        ("removeEventListener", 2, window_remove::<R>),
        ("dispatchEvent", 1, window_dispatch::<R>),
    ];
    for (name, length, call) in functions {
        let function = s.new_function(name, length, call)?;
        s.define(global, name, function.into(), PropertyFlags::DEFAULT)?;
    }
    Ok(())
}

/// Puts the event handlers (HTML 8.1.8) on `HTMLElement` and `Document` instances and on the
/// window: the IDL attributes (`onclick` and the like) and their content attributes
/// (`<button onclick="...">`). A handler is a listener added the first time it is set, which
/// calls what it holds then; one that returns false cancels the event. A content attribute's
/// handler is compiled when it is first called or read, with the document, the form and the
/// element in its scope; one the markup set is added before every listener, the first time an
/// event for it is dispatched ([`markup_handler`]), and one `setAttribute` sets when it is set.
/// The `body` element's handlers for the window's events are the window's. Defined by a
/// script: an attribute per event and target is a lot of members for what is one accessor pair.
pub(crate) fn install_handlers<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    const HANDLERS: &str = "(function (targets, windowOnly, addHandler) {
        const kept = new WeakMap();
        const compileFunction = Function;
        const getAttribute = Element.prototype.getAttribute;
        const ErrorEventInterface = ErrorEvent;
        const closest = Element.prototype.closest;
        const common = ['abort', 'blur', 'change', 'click', 'contextmenu', 'dblclick', 'error',
            'focus', 'input', 'keydown', 'keypress', 'keyup', 'load', 'mousedown', 'mouseenter',
            'mouseleave', 'mousemove', 'mouseout', 'mouseover', 'mouseup', 'reset', 'resize',
            'scroll', 'select', 'submit', 'wheel'];
        const known = new Set(common.concat(windowOnly));
        const bodyToWindow = new Set(['blur', 'error', 'focus', 'load', 'resize', 'scroll'].concat(windowOnly));
        function isBody(target) {
            return target !== globalThis && target.ownerDocument && target === target.ownerDocument.body;
        }
        // where a handler set on `target` lives: the body's window handlers are the window's
        function owner(target, type) {
            return isBody(target) && bodyToWindow.has(type) ? globalThis : target;
        }
        // the element whose content attribute holds `target`'s handler: the window's are the
        // body's, for the types the body gives the window
        function holder(target, type) {
            if (target !== globalThis) { return target.nodeType === 1 ? target : null; }
            if (!bodyToWindow.has(type)) { return null; }
            return typeof document === 'object' && document.body ? document.body : null;
        }
        function handlers(target) {
            let found = kept.get(target);
            if (!found) { found = Object.create(null); kept.set(target, found); }
            return found;
        }
        // HTML 8.1.8.1, 'getting the current value of the event handler' for a content attribute
        function compiled(target, type, entry) {
            const element = holder(target, type);
            const source = element ? getAttribute.call(element, 'on' + type) : null;
            if (source === null) { return null; }
            if (entry.compiled && entry.compiled.source === source) { return entry.compiled.handler; }
            const form = closest.call(element, 'form');
            const params = target === globalThis && type === 'error' ? 'event, source, lineno, colno, error' : 'event';
            let handler = null;
            try {
                handler = compileFunction('gosubDocument', 'gosubForm', 'gosubElement',
                    'with (gosubDocument) with (gosubForm || {}) with (gosubElement) return function on' + type
                    + '(' + params + ') {\\n'
                    + source + '\\n};')(element.ownerDocument, form, element);
            } finally {
                entry.compiled = { source: source, handler: handler };
            }
            return handler;
        }
        function current(target, type, entry) {
            return entry.fromAttribute ? compiled(target, type, entry) : entry.handler;
        }
        function listener(target, type, entry) {
            return function (event) {
                const call = current(target, type, entry);
                if (typeof call !== 'function') { return; }
                // the window's onerror gets the error's parts, and true from it cancels
                if (target === globalThis && type === 'error' && event instanceof ErrorEventInterface) {
                    const result = call.call(this, event.message, event.filename, event.lineno, event.colno, event.error);
                    if (result === true) { event.preventDefault(); }
                    return;
                }
                if (call.call(this, event) === false) { event.preventDefault(); }
            };
        }
        function add(target, type, entry, first) {
            handlers(target)[type] = entry;
            addHandler(target, type, listener(target, type, entry), first);
        }
        // a content attribute holds the handler: the markup's comes first among the listeners
        function attributeSet(element, type, byScript) {
            if (!known.has(type) || (element === globalThis && !bodyToWindow.has(type))) { return; }
            const target = element === globalThis ? globalThis : owner(element, type);
            const entry = handlers(target)[type];
            if (entry) {
                if (byScript) { entry.fromAttribute = true; }
                return;
            }
            add(target, type, { handler: null, fromAttribute: true, compiled: null }, !byScript);
        }
        function define(target, type) {
            Object.defineProperty(target, 'on' + type, {
                get: function () {
                    const at = owner(this, type);
                    let entry = handlers(at)[type];
                    if (!entry) {
                        const element = holder(at, type);
                        if (!element || getAttribute.call(element, 'on' + type) === null) { return null; }
                        attributeSet(at, type, false);
                        entry = handlers(at)[type];
                    }
                    return current(at, type, entry);
                },
                set: function (value) {
                    const at = owner(this, type);
                    const handler = (typeof value === 'function' || (typeof value === 'object' && value !== null))
                        ? value : null;
                    const entry = handlers(at)[type];
                    if (entry) { entry.handler = handler; entry.fromAttribute = false; return; }
                    const element = holder(at, type);
                    if (handler === null && (!element || getAttribute.call(element, 'on' + type) === null)) { return; }
                    add(at, type, { handler: handler, fromAttribute: false, compiled: null }, false);
                },
                enumerable: true,
                configurable: true
            });
        }
        targets.forEach(function (target) { common.forEach(function (type) { define(target, type); }); });
        windowOnly.forEach(function (type) { define(targets[0], type); define(globalThis, type); });
        common.forEach(function (type) { define(globalThis, type); });
        return attributeSet;
    })";
    let origin = gosub_js::ScriptOrigin {
        url: "gosub:event-handlers".to_owned(),
        ..Default::default()
    };
    let define = s.evaluate(HANDLERS, &origin)?;
    let Some(define) = s.as_function(define) else {
        return Err(s.throw_error(ErrorKind::TypeError, "the event handlers could not be defined"));
    };
    let mut prototypes = Vec::new();
    for interface in ["HTMLElement", "Document"] {
        let global = s.global();
        let constructor = s.get(global, interface)?;
        let Some(constructor) = s.as_object(constructor) else {
            return Err(s.throw_error(ErrorKind::TypeError, "an interface is missing"));
        };
        prototypes.push(s.get(constructor, "prototype")?);
    }
    let targets = s.new_array(&prototypes)?;
    let mut window_only = Vec::new();
    for kind in [
        "hashchange",
        "message",
        "popstate",
        "beforeunload",
        "unload",
        "pagehide",
        "pageshow",
    ] {
        window_only.push(s.string(kind)?.into());
    }
    let window_only = s.new_array(&window_only)?;
    let add = s.new_function("addHandler", 4, add_handler::<R>)?;
    let undefined = s.undefined();
    let attribute_set = s.call(define, undefined, &[targets.into(), window_only.into(), add.into()])?;
    let dom = dom::<R>(s)?;
    s.store(dom.attribute_set.as_ref(), Some(attribute_set));
    Ok(())
}

/// What the handlers' script adds its listeners with: `(target, type, listener, first)`.
fn add_handler<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let (Some(target), Some(callback)) = (s.as_object(args.get(0)), s.as_object(args.get(2))) else {
        return Err(s.throw_error(ErrorKind::TypeError, "addHandler: not an object"));
    };
    let kind = s.to_dom_string(args.get(1))?;
    let first = s.to_boolean(args.get(3));
    let global = s.global();
    let listeners = if s.strict_equals(target.into(), global.into()) {
        &dom::<R>(s)?.window
    } else {
        match s.unwrap::<EventTarget>(target) {
            Some(listeners) => listeners,
            None => return Err(s.throw_error(ErrorKind::TypeError, "addHandler: not an EventTarget")),
        }
    };
    listeners.add_handler(s, kind, callback, first);
    Ok(s.undefined())
}

/// Tells the handlers' script that the content attribute of `type`'s handler is set on
/// `target`, an element or the window: `by_script` for `setAttribute`, which adds its listener
/// after the others, else for the markup's, which goes first.
fn attribute_set<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    target: R::Object<'s>,
    kind: &str,
    by_script: bool,
) -> JsResult<()> {
    let dom = dom::<R>(s)?;
    let Some(set) = s.load(dom.attribute_set.as_ref()).and_then(|f| s.as_function(f)) else {
        return Ok(());
    };
    let kind = s.string(kind)?;
    let by_script = s.boolean(by_script);
    let undefined = s.undefined();
    s.call(set, undefined, &[target.into(), kind.into(), by_script])?;
    Ok(())
}

/// The event handler of `kind` on `target` that a content attribute in the markup holds,
/// added before it hears its first event: on an element, or on the window from the `body`.
fn markup_handler<'s, R: Runtime>(s: &mut R::Scope<'s>, target: R::Object<'s>, kind: &DomString) -> JsResult<()> {
    let Some(kind) = kind.as_str() else {
        return Ok(());
    };
    let name = DomString::from(format!("on{kind}"));
    let global = s.global();
    let element = if s.strict_equals(target.into(), global.into()) {
        read::<R, _>(s, |doc| doc.body(doc.root()))?
    } else {
        s.unwrap::<Node>(target).map(|node| node.id())
    };
    let Some(element) = element else {
        return Ok(());
    };
    if read::<R, _>(s, |doc| doc.get_attribute(element, &name).is_some())? {
        attribute_set::<R>(s, target, kind, false)?;
    }
    Ok(())
}

/// `setAttribute` set `name` on element `id`: an event handler's content attribute adds its
/// handler now, after the listeners there are.
pub(crate) fn handler_attribute_set<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    id: NodeId,
    name: &DomString,
) -> JsResult<()> {
    let Some(kind) = name.as_str().and_then(|name| name.strip_prefix("on")) else {
        return Ok(());
    };
    let target = wrap::<R>(s, id)?;
    attribute_set::<R>(s, target, kind, true)
}

/// The window's listeners, when the call is on the global: `this` is the global, or was
/// `undefined` or `null`, which the engine makes the global.
fn window<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    args: &Args<'s, R>,
    label: &str,
    required: usize,
) -> JsResult<&'s EventTargetData<R>> {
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
    Ok(&dom::<R>(s)?.window)
}

/// A `EventListener?` argument: `null` or `undefined` is none, an object is one.
fn listener_arg<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: R::Value<'s>,
    label: &str,
) -> JsResult<Option<R::Object<'s>>> {
    if matches!(s.kind(value), ValueKind::Undefined | ValueKind::Null) {
        return Ok(None);
    }
    match s.as_object(value) {
        Some(object) => Ok(Some(object)),
        None => {
            let message = format!("{label}: argument 2 is not an object");
            Err(s.throw_error(ErrorKind::TypeError, &message))
        }
    }
}

/// An optional argument: `None` when it is missing.
fn optional<'s, R: Runtime>(args: &Args<'s, R>, index: usize) -> Option<R::Value<'s>> {
    (index < args.len()).then(|| args.get(index))
}

fn window_add<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let label = "Window.addEventListener";
    let target = window::<R>(s, args, label, 2)?;
    let kind = s.to_dom_string(args.get(0))?;
    let callback = listener_arg::<R>(s, args.get(1), label)?;
    add_listener::<R>(s, target, On::Window, kind, callback, optional(args, 2), label)?;
    Ok(s.undefined())
}

fn window_remove<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let label = "Window.removeEventListener";
    let target = window::<R>(s, args, label, 2)?;
    let kind = s.to_dom_string(args.get(0))?;
    let callback = listener_arg::<R>(s, args.get(1), label)?;
    remove_listener::<R>(s, target, kind, callback, optional(args, 2), label)?;
    Ok(s.undefined())
}

fn window_dispatch<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let label = "Window.dispatchEvent";
    window::<R>(s, args, label, 1)?;
    let Some(event) = s.as_object(args.get(0)) else {
        let message = format!("{label}: argument 1 is not an object");
        return Err(s.throw_error(ErrorKind::TypeError, &message));
    };
    let global = s.global();
    let result = dispatch_from_script::<R>(s, global, event, label)?;
    Ok(s.boolean(result))
}
