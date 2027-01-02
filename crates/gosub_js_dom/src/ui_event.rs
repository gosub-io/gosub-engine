//! The events the engine fires for what the user does: `KeyboardEvent` (UI Events 5.6),
//! `FocusEvent` (5.2), `HashChangeEvent` (HTML 7.4.5) and `PopStateEvent` (7.4.4), and
//! [`fire`], which makes one from the engine's description and dispatches it.
//!
//! They extend `Event` directly: `UIEvent` (`view`, `detail`) is not here yet.

use std::cell::Cell;
use std::pin::Pin;

use gosub_interface::script::{DomEvent, EventDetail, EventTarget as Target, KeyInit};
use gosub_js::{DomString, Embeds, ErrorKind, JsResult, Runtime, Scope, Traced, ValueKind};
use gosub_js_macros::{interface, Trace};

use crate::event::{dispatch, event_init, is_composed, member, now, Event, EventData, Init};
use crate::realm::{read, wrap};
use gosub_shared::node::NodeId;

/// A `DOMString` dictionary member: `None` when it is `undefined`.
pub(crate) fn string_member<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    object: R::Object<'s>,
    key: &str,
) -> JsResult<Option<String>> {
    let value = s.get(object, key)?;
    if matches!(s.kind(value), ValueKind::Undefined) {
        return Ok(None);
    }
    Ok(Some(s.to_dom_string(value)?.to_string_lossy().into_owned()))
}

/// An `unsigned long` dictionary member, 0 when it is `undefined` (WebIDL's ToUint32).
pub(crate) fn number_member<'s, R: Runtime>(s: &mut R::Scope<'s>, object: R::Object<'s>, key: &str) -> JsResult<u32> {
    let value = s.get(object, key)?;
    if matches!(s.kind(value), ValueKind::Undefined) {
        return Ok(0);
    }
    let number = s.to_number(value)?;
    if !number.is_finite() {
        return Ok(0);
    }
    Ok((number.trunc().rem_euclid(4_294_967_296.0)) as u32)
}

/// The dictionary a constructor got, if it is an object; `event_init` has checked it is one
/// when it is not `undefined` or `null`.
pub(crate) fn init_object<'s, R: Runtime>(s: &mut R::Scope<'s>, value: Option<R::Value<'s>>) -> Option<R::Object<'s>> {
    value.and_then(|value| s.as_object(value))
}

#[derive(Trace)]
pub struct KeyboardEventData<R: Runtime> {
    event: EventData<R>,
    #[trace(skip)]
    key: KeyInit,
    #[trace(skip)]
    location: u32,
    #[trace(skip)]
    repeat: bool,
    #[trace(skip)]
    composing: bool,
    /// What the dictionary said `which` is, if it said.
    #[trace(skip)]
    which: Cell<Option<u32>>,
}

impl<R: Runtime> Embeds<EventData<R>> for KeyboardEventData<R> {
    fn parent_data(&self) -> &EventData<R> {
        &self.event
    }
}

impl<R: Runtime> KeyboardEventData<R> {
    fn new(event: EventData<R>, key: KeyInit) -> Self {
        Self {
            event,
            key,
            location: 0,
            repeat: false,
            composing: false,
            which: Cell::new(None),
        }
    }
}

pub struct KeyboardEvent;

#[interface(extends = Event, data = KeyboardEventData<R>)]
impl KeyboardEvent {
    #[constant]
    pub const DOM_KEY_LOCATION_STANDARD: u32 = 0;
    #[constant]
    pub const DOM_KEY_LOCATION_LEFT: u32 = 1;
    #[constant]
    pub const DOM_KEY_LOCATION_RIGHT: u32 = 2;
    #[constant]
    pub const DOM_KEY_LOCATION_NUMPAD: u32 = 3;

    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        kind: DomString,
        #[optional] init: Option<R::Value<'s>>,
    ) -> JsResult<KeyboardEventData<R>> {
        let (event, _) = event_init::<R>(s, init, false, "KeyboardEvent constructor")?;
        let event = EventData::new(kind, &event, now::<R>(s)?);
        let Some(object) = init_object::<R>(s, init) else {
            return Ok(KeyboardEventData::new(event, KeyInit::default()));
        };
        // the members in lexicographic order, as WebIDL reads a dictionary
        let alt = member::<R>(s, object, "altKey")?.unwrap_or(false);
        let char_code = number_member::<R>(s, object, "charCode")?;
        let code = string_member::<R>(s, object, "code")?.unwrap_or_default();
        let ctrl = member::<R>(s, object, "ctrlKey")?.unwrap_or(false);
        let composing = member::<R>(s, object, "isComposing")?.unwrap_or(false);
        let key = string_member::<R>(s, object, "key")?.unwrap_or_default();
        let key_code = number_member::<R>(s, object, "keyCode")?;
        let location = number_member::<R>(s, object, "location")?;
        let meta = member::<R>(s, object, "metaKey")?.unwrap_or(false);
        let repeat = member::<R>(s, object, "repeat")?.unwrap_or(false);
        let shift = member::<R>(s, object, "shiftKey")?.unwrap_or(false);
        let which = s.get(object, "which")?;
        let which = if matches!(s.kind(which), ValueKind::Undefined) {
            None
        } else {
            Some(number_member::<R>(s, object, "which")?)
        };
        let mut data = KeyboardEventData::new(
            event,
            KeyInit {
                key,
                code,
                key_code,
                char_code,
                ctrl,
                shift,
                alt,
                meta,
            },
        );
        data.location = location;
        data.repeat = repeat;
        data.composing = composing;
        data.which.set(which);
        Ok(data)
    }

    #[attribute(readonly)]
    fn key<R: Runtime>(this: &KeyboardEventData<R>) -> String {
        this.key.key.clone()
    }

    #[attribute(readonly)]
    fn code<R: Runtime>(this: &KeyboardEventData<R>) -> String {
        this.key.code.clone()
    }

    #[attribute(readonly)]
    fn location<R: Runtime>(this: &KeyboardEventData<R>) -> u32 {
        this.location
    }

    #[attribute(readonly)]
    fn ctrl_key<R: Runtime>(this: &KeyboardEventData<R>) -> bool {
        this.key.ctrl
    }

    #[attribute(readonly)]
    fn shift_key<R: Runtime>(this: &KeyboardEventData<R>) -> bool {
        this.key.shift
    }

    #[attribute(readonly)]
    fn alt_key<R: Runtime>(this: &KeyboardEventData<R>) -> bool {
        this.key.alt
    }

    #[attribute(readonly)]
    fn meta_key<R: Runtime>(this: &KeyboardEventData<R>) -> bool {
        this.key.meta
    }

    #[attribute(readonly)]
    fn repeat<R: Runtime>(this: &KeyboardEventData<R>) -> bool {
        this.repeat
    }

    #[attribute(readonly)]
    fn is_composing<R: Runtime>(this: &KeyboardEventData<R>) -> bool {
        this.composing
    }

    #[attribute(readonly)]
    fn char_code<R: Runtime>(this: &KeyboardEventData<R>) -> u32 {
        this.key.char_code
    }

    #[attribute(readonly)]
    fn key_code<R: Runtime>(this: &KeyboardEventData<R>) -> u32 {
        this.key.key_code
    }

    /// `keyCode`, or for a character (`keypress`) without one, `charCode` (UI Events 7.3).
    #[attribute(readonly)]
    fn which<R: Runtime>(this: &KeyboardEventData<R>) -> u32 {
        match this.which.get() {
            Some(which) => which,
            None if this.key.key_code != 0 => this.key.key_code,
            None => this.key.char_code,
        }
    }

    /// The four modifiers this event carries; any other key name is false.
    #[operation]
    fn get_modifier_state<R: Runtime>(this: &KeyboardEventData<R>, key: DomString) -> bool {
        match key.as_str() {
            Some("Control") => this.key.ctrl,
            Some("Shift") => this.key.shift,
            Some("Alt") => this.key.alt,
            Some("Meta") => this.key.meta,
            _ => false,
        }
    }
}

/// A `FocusEvent`'s data: an event's, whose relatedTarget is the one it was made with.
#[derive(Trace)]
pub struct FocusEventData<R: Runtime> {
    event: EventData<R>,
}

impl<R: Runtime> Embeds<EventData<R>> for FocusEventData<R> {
    fn parent_data(&self) -> &EventData<R> {
        &self.event
    }
}

pub struct FocusEvent;

#[interface(extends = Event, data = FocusEventData<R>)]
impl FocusEvent {
    /// Makes its instance, to keep `relatedTarget` in its event.
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        kind: DomString,
        #[optional] init: Option<R::Value<'s>>,
    ) -> JsResult<R::Object<'s>> {
        let (event, _) = event_init::<R>(s, init, false, "FocusEvent constructor")?;
        let related = match init_object::<R>(s, init) {
            Some(object) => {
                let value = s.get(object, "relatedTarget")?;
                match s.kind(value) {
                    ValueKind::Undefined | ValueKind::Null => None,
                    _ => match s.as_object(value) {
                        Some(object) => Some(object),
                        None => {
                            let message = "FocusEvent constructor: relatedTarget is not an EventTarget";
                            return Err(s.throw_error(ErrorKind::TypeError, message));
                        }
                    },
                }
            }
            None => None,
        };
        let data = FocusEventData {
            event: EventData::new(kind, &event, now::<R>(s)?),
        };
        let object = s.new_instance::<Self>(data)?;
        if let (Some(related), Some(data)) = (related, s.unwrap::<Self>(object)) {
            s.store(data.event.related_target.as_ref(), Some(related.into()));
        }
        Ok(object)
    }

    /// Retargeted during a dispatch, as `target` is.
    #[attribute(readonly)]
    fn related_target<'s, R: Runtime>(this: &FocusEventData<R>, s: &mut R::Scope<'s>) -> Option<R::Object<'s>> {
        s.load(this.event.related_target.as_ref())
            .and_then(|value| s.as_object(value))
    }
}

#[derive(Trace)]
pub struct HashChangeEventData<R: Runtime> {
    event: EventData<R>,
    #[trace(skip)]
    old_url: String,
    #[trace(skip)]
    new_url: String,
}

impl<R: Runtime> Embeds<EventData<R>> for HashChangeEventData<R> {
    fn parent_data(&self) -> &EventData<R> {
        &self.event
    }
}

pub struct HashChangeEvent;

#[interface(extends = Event, data = HashChangeEventData<R>)]
impl HashChangeEvent {
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        kind: DomString,
        #[optional] init: Option<R::Value<'s>>,
    ) -> JsResult<HashChangeEventData<R>> {
        let (event, _) = event_init::<R>(s, init, false, "HashChangeEvent constructor")?;
        let (new_url, old_url) = match init_object::<R>(s, init) {
            Some(object) => (
                string_member::<R>(s, object, "newURL")?.unwrap_or_default(),
                string_member::<R>(s, object, "oldURL")?.unwrap_or_default(),
            ),
            None => Default::default(),
        };
        Ok(HashChangeEventData {
            event: EventData::new(kind, &event, now::<R>(s)?),
            old_url,
            new_url,
        })
    }

    #[attribute(readonly, name = "oldURL")]
    fn old_url<R: Runtime>(this: &HashChangeEventData<R>) -> String {
        this.old_url.clone()
    }

    #[attribute(readonly, name = "newURL")]
    fn new_url<R: Runtime>(this: &HashChangeEventData<R>) -> String {
        this.new_url.clone()
    }
}

#[derive(Trace)]
pub struct PopStateEventData<R: Runtime> {
    event: EventData<R>,
    state: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> Embeds<EventData<R>> for PopStateEventData<R> {
    fn parent_data(&self) -> &EventData<R> {
        &self.event
    }
}

pub struct PopStateEvent;

#[interface(extends = Event, data = PopStateEventData<R>)]
impl PopStateEvent {
    /// Makes its instance, to keep `state` in it.
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        kind: DomString,
        #[optional] init: Option<R::Value<'s>>,
    ) -> JsResult<R::Object<'s>> {
        let (event, _) = event_init::<R>(s, init, false, "PopStateEvent constructor")?;
        let state = match init_object::<R>(s, init) {
            Some(object) => Some(s.get(object, "state")?),
            None => None,
        };
        let data = PopStateEventData {
            event: EventData::new(kind, &event, now::<R>(s)?),
            state: Traced::boxed(),
        };
        let object = s.new_instance::<Self>(data)?;
        if let (Some(state), Some(data)) = (state, s.unwrap::<Self>(object)) {
            s.store(data.state.as_ref(), Some(state));
        }
        Ok(object)
    }

    /// `null` unless the event was given one.
    #[attribute(readonly)]
    fn state<'s, R: Runtime>(this: &PopStateEventData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        match s.load(this.state.as_ref()) {
            Some(state) if !matches!(s.kind(state), ValueKind::Undefined) => state,
            _ => s.null(),
        }
    }
}

#[derive(Trace)]
pub struct SubmitEventData<R: Runtime> {
    event: EventData<R>,
    submitter: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> Embeds<EventData<R>> for SubmitEventData<R> {
    fn parent_data(&self) -> &EventData<R> {
        &self.event
    }
}

pub struct SubmitEvent;

// interface SubmitEvent : Event (HTML 4.10.21.1)
#[interface(extends = Event, data = SubmitEventData<R>)]
impl SubmitEvent {
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        kind: DomString,
        #[optional] init: Option<R::Value<'s>>,
    ) -> JsResult<R::Object<'s>> {
        let (event, _) = event_init::<R>(s, init, false, "SubmitEvent constructor")?;
        let submitter = match init_object::<R>(s, init) {
            Some(object) => Some(s.get(object, "submitter")?),
            None => None,
        };
        let submitter = submitter.filter(|value| !matches!(s.kind(*value), ValueKind::Undefined | ValueKind::Null));
        if let Some(value) = submitter {
            if s.as_object(value)
                .and_then(|object| s.unwrap::<crate::HTMLElement>(object))
                .is_none()
            {
                let message = "SubmitEvent constructor: submitter is not an HTMLElement";
                return Err(s.throw_error(gosub_js::ErrorKind::TypeError, message));
            }
        }
        let data = SubmitEventData {
            event: EventData::new(kind, &event, now::<R>(s)?),
            submitter: Traced::boxed(),
        };
        let object = s.new_instance::<Self>(data)?;
        if let (Some(submitter), Some(data)) = (submitter, s.unwrap::<Self>(object)) {
            s.store(data.submitter.as_ref(), Some(submitter));
        }
        Ok(object)
    }

    /// The button that submitted the form, `null` for none.
    #[attribute(readonly)]
    fn submitter<'s, R: Runtime>(this: &SubmitEventData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        s.load(this.submitter.as_ref()).unwrap_or_else(|| s.null())
    }
}

/// Fires `submit` at `form` (HTML 4.10.21.3 "submit", step 6.6): trusted, bubbling and
/// cancelable, with `submitter`. False when a listener canceled it.
pub(crate) fn fire_submit<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    form: NodeId,
    submitter: Option<NodeId>,
) -> JsResult<bool> {
    let target = wrap::<R>(s, form)?;
    let init = Init {
        bubbles: true,
        cancelable: true,
        composed: false,
    };
    let data = SubmitEventData {
        event: EventData::new(DomString::from("submit"), &init, now::<R>(s)?),
        submitter: Traced::boxed(),
    };
    data.event.trusted.set(true);
    let event = s.new_instance::<SubmitEvent>(data)?;
    if let (Some(submitter), Some(data)) = (submitter, s.unwrap::<SubmitEvent>(event)) {
        let submitter = wrap::<R>(s, submitter)?;
        s.store(data.submitter.as_ref(), Some(submitter.into()));
    }
    dispatch::<R>(s, target, event, "submit")
}

/// Makes the event the engine describes and dispatches it at its target, as one the user
/// caused (`isTrusted`). False when a listener canceled it. A node that is no longer in the
/// document gets nothing. `hashchange` and `popstate` move `location` to the new URL first;
/// `popstate` also makes the entry's state `history.state`.
pub fn fire_event<'s, R: Runtime>(s: &mut R::Scope<'s>, event: &DomEvent) -> JsResult<bool> {
    let target = match event.target {
        Target::Window => s.global(),
        Target::Node(id) => {
            if !read::<R, _>(s, |doc| doc.has_node(id))? {
                return Ok(true);
            }
            wrap::<R>(s, id)?
        }
    };
    let init = Init {
        bubbles: event.bubbles,
        cancelable: event.cancelable,
        composed: is_composed(&event.kind),
    };
    let kind = DomString::from(event.kind.as_str());
    let data = EventData::new(kind, &init, now::<R>(s)?);
    data.trusted.set(true);
    let object = match &event.detail {
        EventDetail::Plain => s.new_instance::<Event>(data)?,
        EventDetail::Keyboard(key) => s.new_instance::<KeyboardEvent>(KeyboardEventData::new(data, key.clone()))?,
        EventDetail::Focus { related } => {
            let related = match related {
                Some(id) if read::<R, _>(s, |doc| doc.has_node(*id))? => Some(wrap::<R>(s, *id)?),
                _ => None,
            };
            let object = s.new_instance::<FocusEvent>(FocusEventData { event: data })?;
            if let (Some(related), Some(data)) = (related, s.unwrap::<FocusEvent>(object)) {
                s.store(data.event.related_target.as_ref(), Some(related.into()));
            }
            object
        }
        EventDetail::HashChange { old_url, new_url } => {
            gosub_js_api::location::navigated::<R>(s, new_url)?;
            s.new_instance::<HashChangeEvent>(HashChangeEventData {
                event: data,
                old_url: old_url.clone(),
                new_url: new_url.clone(),
            })?
        }
        EventDetail::PopState { url, state } => {
            gosub_js_api::location::navigated::<R>(s, url)?;
            let state = gosub_js_api::history::restore::<R>(s, *state)?;
            let object = s.new_instance::<PopStateEvent>(PopStateEventData {
                event: data,
                state: Traced::boxed(),
            })?;
            if let Some(data) = s.unwrap::<PopStateEvent>(object) {
                s.store(data.state.as_ref(), Some(state));
            }
            object
        }
    };
    dispatch::<R>(s, target, object, "the engine's event")
}
