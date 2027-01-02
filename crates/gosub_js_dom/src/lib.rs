//! DOM bindings for page scripts, written once against `gosub_js` and generic over its
//! runtime.
//!
//! The bindings hold no DOM logic and no copy of the document: every member reads or writes
//! the realm's document through [`DomTree`], and a script sees what the document holds.
//! [`install`] gives a realm its document: the interface objects, `document`, `window` and
//! `self` on the global.
//!
//! Each node has one wrapper in a realm, made when a script first reaches the node, so
//! `a.parentNode === b` holds and a property a script set on a wrapper stays. A wrapper lives
//! as long as any node of its tree can be reached: in the document, for the realm's life. A
//! detached tree nothing reaches any more is freed from the document.

mod activation;
mod attr;
mod child_node;
mod css;
mod custom;
mod dataset;
mod document;
mod element;
mod event;
mod focus;
mod form;
mod html_collection;
mod html_element;
mod image;
mod inner_text;
mod lend;
mod node;
mod node_list;
mod parent_node;
mod realm;
mod reflect;
mod report;
mod script;
mod selection;
mod shadow;
mod style;
mod token_list;
mod tree;
mod tree_walker;
mod ui_event;
mod viewport;
mod window;

use std::rc::Rc;

use gosub_js::{Class, ErrorKind, JsResult, PropertyFlags, Runtime, Scope, ScriptOrigin};

pub use custom::{upgrade_parsed, CustomElementRegistry};
pub use dataset::{DOMStringMap, DOMStringMapData};
pub use document::{Document, DocumentFragment};
pub use element::{Element, HTMLElement, HTMLIFrameElement, HTMLTemplateElement};
pub use event::{
    fire, fire_mouse, CustomEvent, CustomEventData, Event, EventData, EventTarget, EventTargetData, FireAt, MouseEvent,
    MouseEventData, MouseInit,
};
pub use form::{HTMLFormElement, HTMLOptionElement};
pub use html_collection::{HTMLCollection, HTMLCollectionData};
pub use html_element::{
    HTMLAnchorElement, HTMLInputElement, HTMLScriptElement, HTMLSelectElement, HTMLTextAreaElement,
};
pub use image::{image_loaded, request_images, set_image_loader, HTMLImageElement, ImageLoader};
pub use lend::Lending;
pub use node::{CharacterData, Comment, DocumentType, Node, NodeData, Text};
pub use node_list::{NodeList, NodeListData};
pub use realm::{
    enter_script, leave_script, lend_interaction, set_readiness, DocHandle, DomData, DomRealm, InteractionHandle,
};
pub use reflect::{
    HTMLAreaElement, HTMLBaseElement, HTMLButtonElement, HTMLDetailsElement, HTMLFieldSetElement, HTMLLabelElement,
    HTMLLinkElement, HTMLMetaElement, HTMLOptGroupElement, HTMLStyleElement,
};
pub use report::{report_uncaught, ErrorEvent, ErrorEventData, PromiseRejectionEvent, PromiseRejectionEventData};
pub use script::{run_loaded_script, set_script_loader, Loader};
pub use selection::Selection;
pub use shadow::ShadowRoot;
pub use style::{CSSStyleDeclaration, CSSStyleDeclarationData};
pub use token_list::{DOMTokenList, DOMTokenListData};
pub use tree::DomTree;
pub use tree_walker::{NodeFilter, TreeWalker, TreeWalkerData};
pub use ui_event::{
    fire_event, FocusEvent, FocusEventData, HashChangeEvent, HashChangeEventData, KeyboardEvent, KeyboardEventData,
    PopStateEvent, PopStateEventData, SubmitEvent, SubmitEventData,
};

/// How WebIDL defines an interface object on the global: writable, not enumerable,
/// configurable.
const INTERFACE: PropertyFlags = PropertyFlags {
    writable: true,
    enumerable: false,
    configurable: true,
};

/// `[LegacyUnforgeable]` on `Window`'s `document` and `window`: neither writable nor
/// configurable. A data property stands in for the spec's accessor.
const UNFORGEABLE: PropertyFlags = PropertyFlags {
    writable: false,
    enumerable: true,
    configurable: false,
};

/// Gives the realm `doc`: its interfaces and `DOMException`, `document`, `window` and `self`
/// on the global, the window's `addEventListener`, `removeEventListener` and
/// `dispatchEvent`, and what says where the page is ([`window`]).
/// Once per realm, before any page script; a second call throws a `TypeError`. A document
/// has one realm at a time: one that another live realm has throws an `Error`. After an
/// error the realm is half set up and cannot be installed again: discard it.
pub fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, doc: DocHandle) -> JsResult<()> {
    install_source::<R>(s, Rc::new(lend::Owned(doc)))
}

/// [`install`] for a document its owner lends the realm per call through `lending`, with the
/// interaction state it lends. Only while one is lent to be changed: the realm claims it.
pub fn install_lent<'s, R: Runtime>(s: &mut R::Scope<'s>, lending: &Lending) -> JsResult<()> {
    install_source::<R>(s, lending.source())?;
    lend_interaction::<R>(s, lending.interaction())?;
    realm::lend_layout::<R>(s, lending.layout())
}

fn install_source<'s, R: Runtime>(s: &mut R::Scope<'s>, doc: Rc<dyn lend::DocSource>) -> JsResult<()> {
    if s.namespace::<DomRealm>().is_some() {
        return Err(s.throw_error(ErrorKind::TypeError, "the realm already has a document"));
    }
    let Some(root) = doc.read().map(|doc| doc.root()) else {
        return Err(realm::in_use::<R>(s));
    };
    let data = DomData::new(doc);
    match data.claim() {
        Some(true) => {}
        Some(false) => return Err(s.throw_error(ErrorKind::Error, "the document already has a realm")),
        None => return Err(realm::in_use::<R>(s)),
    }
    gosub_js_api::dom_exception::install::<R>(s)?;
    s.new_namespace::<DomRealm>(data)?;

    let global = s.global();
    interface::<R, EventTarget>(s, global)?;
    interface::<R, Event>(s, global)?;
    interface::<R, CustomEvent>(s, global)?;
    interface::<R, MouseEvent>(s, global)?;
    interface::<R, KeyboardEvent>(s, global)?;
    interface::<R, FocusEvent>(s, global)?;
    interface::<R, HashChangeEvent>(s, global)?;
    interface::<R, PopStateEvent>(s, global)?;
    interface::<R, SubmitEvent>(s, global)?;
    interface::<R, ErrorEvent>(s, global)?;
    interface::<R, PromiseRejectionEvent>(s, global)?;
    interface::<R, Node>(s, global)?;
    interface::<R, CharacterData>(s, global)?;
    interface::<R, Text>(s, global)?;
    interface::<R, Comment>(s, global)?;
    interface::<R, DocumentType>(s, global)?;
    interface::<R, Element>(s, global)?;
    interface::<R, HTMLElement>(s, global)?;
    interface::<R, HTMLTemplateElement>(s, global)?;
    interface::<R, HTMLIFrameElement>(s, global)?;
    interface::<R, HTMLImageElement>(s, global)?;
    interface::<R, HTMLAnchorElement>(s, global)?;
    interface::<R, HTMLFormElement>(s, global)?;
    interface::<R, HTMLOptionElement>(s, global)?;
    interface::<R, HTMLInputElement>(s, global)?;
    interface::<R, HTMLSelectElement>(s, global)?;
    interface::<R, HTMLTextAreaElement>(s, global)?;
    interface::<R, HTMLScriptElement>(s, global)?;
    interface::<R, HTMLAreaElement>(s, global)?;
    interface::<R, HTMLBaseElement>(s, global)?;
    interface::<R, HTMLButtonElement>(s, global)?;
    interface::<R, HTMLDetailsElement>(s, global)?;
    interface::<R, HTMLFieldSetElement>(s, global)?;
    interface::<R, HTMLLabelElement>(s, global)?;
    interface::<R, HTMLLinkElement>(s, global)?;
    interface::<R, HTMLMetaElement>(s, global)?;
    interface::<R, HTMLOptGroupElement>(s, global)?;
    interface::<R, HTMLStyleElement>(s, global)?;
    interface::<R, Document>(s, global)?;
    interface::<R, DocumentFragment>(s, global)?;
    interface::<R, ShadowRoot>(s, global)?;
    interface::<R, NodeList>(s, global)?;
    interface::<R, HTMLCollection>(s, global)?;
    interface::<R, DOMTokenList>(s, global)?;
    interface::<R, CSSStyleDeclaration>(s, global)?;
    interface::<R, DOMStringMap>(s, global)?;
    interface::<R, Selection>(s, global)?;
    interface::<R, TreeWalker>(s, global)?;
    interface::<R, NodeFilter>(s, global)?;
    interface::<R, CustomElementRegistry>(s, global)?;
    let node_list = s.constructor::<NodeList>()?;
    value_iterable::<R>(s, node_list)?;
    let token_list = s.constructor::<DOMTokenList>()?;
    value_iterable::<R>(s, token_list)?;
    let collection = s.constructor::<HTMLCollection>()?;
    array_iterator::<R>(s, collection)?;
    let style = s.constructor::<CSSStyleDeclaration>()?;
    style_properties::<R>(s, style)?;

    let document = realm::wrap::<R>(s, root)?;
    s.define(global, "document", document.into(), UNFORGEABLE)?;
    s.define(global, "window", global.into(), UNFORGEABLE)?;
    image::install::<R>(s, global)?;
    reflect::install::<R>(s, global)?;
    attr::install::<R>(s, global)?;
    inner_text::install::<R>(s, global)?;
    form::install::<R>(s, global)?;
    event::install_window::<R>(s, global)?;
    selection::install_window::<R>(s, global)?;
    event::install_handlers::<R>(s)?;
    report::install::<R>(s, global)?;
    // after `dispatchEvent`, which `postMessage` fires with
    window::install::<R>(s, global)?;
    viewport::install::<R>(s, global)?;
    custom::install::<R>(s, global)?;
    let computed = s.new_function("getComputedStyle", 1, style::get_computed_style::<R>)?;
    s.define(global, "getComputedStyle", computed.into(), PropertyFlags::DEFAULT)?;
    css::install::<R>(s, global)?;
    // `[Replaceable]`: a page may assign over it
    s.define(global, "self", global.into(), PropertyFlags::DEFAULT)
}

/// Gives the realm `location` for the URL of its document, `about:blank` when it has none,
/// `history`, and `open`. `navigate` gets each navigation a script asks for through either, as
/// [`gosub_js_api::location::install`] and [`gosub_js_api::history::install`] say. Once per
/// realm, after [`install`] or [`install_lent`].
pub fn install_location<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    navigate: impl Fn(gosub_js_api::location::Navigation) + 'static,
) -> JsResult<()> {
    let href = realm::read::<R, _>(s, |doc| doc.url())?;
    let url = href
        .and_then(|href| gosub_js_api::url::Url::parse(&href, None).ok())
        .or_else(|| gosub_js_api::url::Url::parse("about:blank", None).ok());
    let Some(url) = url else {
        return Err(s.throw_error(ErrorKind::TypeError, "the document has no URL"));
    };
    let navigate: Rc<dyn Fn(gosub_js_api::location::Navigation)> = Rc::new(navigate);
    let asks = Rc::clone(&navigate);
    gosub_js_api::location::install::<R>(s, url, move |navigation| asks(navigation))?;
    gosub_js_api::history::install::<R>(s, navigate)?;
    let global = s.global();
    window::install_open::<R>(s, global)
}

/// Gives the realm `localStorage` and `sessionStorage`: what `open` gives for the URL of its
/// document, as [`gosub_js_api::storage::install`] says. Once per realm, after [`install`] or
/// [`install_lent`].
pub fn install_storage<'s, R: Runtime>(s: &mut R::Scope<'s>, open: &gosub_js_api::storage::Opener) -> JsResult<()> {
    let href = realm::read::<R, _>(s, |doc| doc.url())?;
    let areas = href.and_then(|href| open(&href));
    gosub_js_api::storage::install::<R>(s, areas)
}

/// Puts the interface object of `C` on `global`, under its name.
fn interface<'s, R: Runtime, C: Class<R>>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    let constructor = s.constructor::<C>()?;
    s.define(global, C::NAME, constructor.into(), INTERFACE)
}

/// Makes an `iterable<V>` interface with an indexed getter and a `length` a value iterator
/// (WebIDL 3.7.9): `@@iterator`, `entries`, `keys`, `values` and `forEach` are
/// `Array.prototype`'s.
/// Before any page script, so the built-ins are the realm's own.
fn value_iterable<'s, R: Runtime>(s: &mut R::Scope<'s>, interface: R::Function<'s>) -> JsResult<()> {
    let global = s.global();
    let array = s.get(global, "Array")?;
    let array = as_object::<R>(s, array)?;
    let array_prototype = s.get(array, "prototype")?;
    let array_prototype = as_object::<R>(s, array_prototype)?;
    let prototype = s.get(interface.into(), "prototype")?;
    let prototype = as_object::<R>(s, prototype)?;
    for name in ["entries", "keys", "values", "forEach"] {
        let operation = s.get(array_prototype, name)?;
        s.define(prototype, name, operation, PropertyFlags::DEFAULT)?;
    }
    array_iterator::<R>(s, interface)
}

/// `@@iterator` as `%Array.prototype.values%`, which WebIDL 3.7.9 gives an interface with an
/// indexed getter and a `length` (`HTMLCollection`), and `iterable<V>` adds to its methods.
fn array_iterator<'s, R: Runtime>(s: &mut R::Scope<'s>, interface: R::Function<'s>) -> JsResult<()> {
    let global = s.global();
    let array = s.get(global, "Array")?;
    let array = as_object::<R>(s, array)?;
    let array_prototype = s.get(array, "prototype")?;
    let array_prototype = as_object::<R>(s, array_prototype)?;
    let prototype = s.get(interface.into(), "prototype")?;
    let prototype = as_object::<R>(s, prototype)?;

    // `gosub_js` has no symbol keys, so `@@iterator` is defined by a script
    const ITERATOR: &str = "(function (proto, values) {
        Object.defineProperty(proto, Symbol.iterator,
            { value: values, writable: true, enumerable: false, configurable: true });
    })";
    let origin = ScriptOrigin {
        url: "gosub:dom".to_owned(),
        ..Default::default()
    };
    let define = s.evaluate(ITERATOR, &origin)?;
    let Some(define) = s.as_function(define) else {
        return Err(s.throw_error(ErrorKind::TypeError, "@@iterator could not be defined"));
    };
    let values = s.get(array_prototype, "values")?;
    let undefined = s.undefined();
    s.call(define, undefined, &[prototype.into(), values])?;
    Ok(())
}

/// The named CSS properties of `CSSStyleDeclaration` (`style.fontSize`), as accessors on its
/// prototype over `getPropertyValue` and `setProperty`.
fn style_properties<'s, R: Runtime>(s: &mut R::Scope<'s>, interface: R::Function<'s>) -> JsResult<()> {
    let prototype = s.get(interface.into(), "prototype")?;
    let prototype = as_object::<R>(s, prototype)?;
    let origin = ScriptOrigin {
        url: "gosub:dom".to_owned(),
        ..Default::default()
    };
    let define = s.evaluate(style::DEFINE_PROPERTIES, &origin)?;
    let Some(define) = s.as_function(define) else {
        return Err(s.throw_error(ErrorKind::TypeError, "the style properties could not be defined"));
    };
    let properties = style::properties();
    let mut names = Vec::with_capacity(properties.len());
    for name in properties {
        names.push(s.string(name)?.into());
    }
    let names = s.new_array(&names)?;
    let undefined = s.undefined();
    s.call(define, undefined, &[prototype.into(), names.into()])?;
    Ok(())
}

fn as_object<'s, R: Runtime>(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<R::Object<'s>> {
    match s.as_object(value) {
        Some(object) => Ok(object),
        None => Err(s.throw_error(ErrorKind::TypeError, "not an object")),
    }
}
