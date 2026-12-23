//! Custom elements (HTML 4.13): `customElements`, the `HTMLElement` constructor a subclass
//! calls with `super()`, upgrades, and the lifecycle callbacks.
//!
//! Autonomous custom elements only: a definition with `extends` (a customized built-in) is
//! registered, so `get` and `whenDefined` answer for it, but no element is ever upgraded with
//! it. The spec runs the callbacks from a reactions stack just before a DOM call returns to
//! script ([CEReactions]); here they run at the end of the binding that changed the tree or the
//! attribute, which is the same point for a call that does not nest. An exception a constructor
//! or callback throws is reported, as one in an event listener is, and the call goes on.
//!
//! The parser does not call into the realm, so an element it inserts after its definition is
//! upgraded by [`upgrade_parsed`], which the host calls before each parser script and when the
//! document becomes interactive.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use gosub_interface::node::is_valid_custom_element_name;
use gosub_js::{
    Caught, DomString, ErrorKind, JsResult, PropertyFlags, ResolverRoot, Runtime, Scope, TracedMap, ValueKind,
    WellKnownSymbol,
};
use gosub_js_api::console::report_exception;
use gosub_js_api::dom_exception::{self, DOMException, DomException, ErrorName};
use gosub_js_macros::{interface, Trace};
use gosub_shared::node::NodeId;

use crate::element::HTMLElement;
use crate::realm::{change, dom, read, wrap, write};
use crate::tree::DomTree;

/// The functions a definition keeps, besides its name.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Callback {
    Constructor,
    Connected,
    Disconnected,
    AttributeChanged,
}

/// The lifecycle callbacks read off a definition's prototype (HTML 4.13.4, define step 14).
/// `adoptedCallback` is read and checked, but there is one document, so it never runs.
const LIFECYCLE: [(&str, Option<Callback>); 4] = [
    ("connectedCallback", Some(Callback::Connected)),
    ("disconnectedCallback", Some(Callback::Disconnected)),
    ("adoptedCallback", None),
    ("attributeChangedCallback", Some(Callback::AttributeChanged)),
];

struct Definition {
    name: String,
    /// `extends`: a customized built-in, never upgraded.
    extends: Option<String>,
    observed: Vec<String>,
    /// The elements being upgraded with this definition, innermost last; `None` is the spec's
    /// "already constructed marker".
    construction: Vec<Option<NodeId>>,
}

/// An element's custom element state, for the elements that have one other than "undefined"
/// or "uncustomized".
#[derive(Clone, Copy)]
enum State {
    Custom {
        definition: usize,
        /// Whether its connectedCallback ran last, rather than its disconnectedCallback.
        connected: bool,
    },
    /// Its constructor threw, or returned another object: it is not upgraded again.
    Failed,
}

/// The realm's custom element registry, kept in its [`crate::DomData`].
#[derive(Trace)]
pub struct Registry<R: Runtime> {
    /// Each definition's constructor and callbacks, by its index in `definitions`.
    functions: TracedMap<(usize, Callback), R>,
    /// The promises `whenDefined` gave for names that are not defined yet.
    pending: TracedMap<String, R>,
    #[trace(skip)]
    resolvers: RefCell<HashMap<String, ResolverRoot<R>>>,
    #[trace(skip)]
    definitions: RefCell<Vec<Definition>>,
    #[trace(skip)]
    elements: RefCell<HashMap<NodeId, State>>,
    /// The "element definition is running" flag.
    #[trace(skip)]
    defining: Cell<bool>,
    /// The document's [`DomTree::next_node_id`] at the last [`upgrade_parsed`]: the nodes
    /// made before it were looked at then.
    #[trace(skip)]
    walked: Cell<NodeId>,
}

impl<R: Runtime> Registry<R> {
    pub(crate) fn new() -> Self {
        Self {
            functions: TracedMap::new(),
            pending: TracedMap::new(),
            resolvers: RefCell::default(),
            definitions: RefCell::default(),
            elements: RefCell::default(),
            defining: Cell::new(false),
            walked: Cell::new(NodeId::root()),
        }
    }

    /// Nothing is defined and no element is custom: tree changes have nothing to do.
    fn is_idle(&self) -> bool {
        self.definitions.borrow().is_empty() && self.elements.borrow().is_empty()
    }

    /// The autonomous definition for local name `name`.
    fn by_name(&self, name: &str) -> Option<usize> {
        self.definitions
            .borrow()
            .iter()
            .position(|def| def.name == name && def.extends.is_none())
    }

    fn state(&self, id: NodeId) -> Option<State> {
        self.elements.borrow().get(&id).copied()
    }

    fn function<'s>(&self, s: &mut R::Scope<'s>, definition: usize, callback: Callback) -> Option<R::Function<'s>> {
        let value = self.functions.load(s, &(definition, callback))?;
        s.as_function(value)
    }

    /// The definition whose constructor is `constructor`.
    fn by_constructor<'s>(&self, s: &mut R::Scope<'s>, constructor: R::Object<'s>) -> Option<usize> {
        let count = self.definitions.borrow().len();
        (0..count).find(|&index| {
            self.functions
                .load(s, &(index, Callback::Constructor))
                .is_some_and(|value| s.strict_equals(value, constructor.into()))
        })
    }

    /// Forgets the state of nodes the document freed: their ids may come back for new nodes.
    pub(crate) fn freed(&self, nodes: &[NodeId]) {
        let mut elements = self.elements.borrow_mut();
        if elements.is_empty() {
            return;
        }
        for id in nodes {
            elements.remove(id);
        }
    }
}

/// `CustomElementRegistry` (HTML 4.13.4), the window's `customElements`.
#[derive(Trace)]
pub struct CustomElementRegistry;

// interface CustomElementRegistry, without initialize() and getName()
#[interface]
impl CustomElementRegistry {
    /// Defines `name` as a custom element with `constructor`, and upgrades the elements of
    /// that name in the document.
    #[operation]
    fn define<'s, R: Runtime>(
        &self,
        s: &mut R::Scope<'s>,
        name: DomString,
        constructor: R::Function<'s>,
        #[optional] options: Option<R::Value<'s>>,
    ) -> JsResult<()> {
        let name = name.to_string_lossy().into_owned();
        if !is_valid_custom_element_name(&name) {
            let message = format!("'{name}' is not a valid custom element name");
            return Err(dom_exception::throw::<R>(s, ErrorName::SyntaxError, &message));
        }
        let registry = &dom::<R>(s)?.custom;
        if registry.definitions.borrow().iter().any(|def| def.name == name) {
            let message = format!("'{name}' is already defined");
            return Err(dom_exception::throw::<R>(s, ErrorName::NotSupportedError, &message));
        }
        if registry.by_constructor(s, constructor.into()).is_some() {
            let message = "the constructor is already defined as a custom element";
            return Err(dom_exception::throw::<R>(s, ErrorName::NotSupportedError, message));
        }
        let mut extends = None;
        if let Some(options) = options.and_then(|options| s.as_object(options)) {
            let value = s.get(options, "extends")?;
            if s.kind(value) != ValueKind::Undefined {
                let value = s.to_string(value)?;
                if is_valid_custom_element_name(&value) {
                    let message = format!("'{value}' is a custom element name, which cannot be extended");
                    return Err(dom_exception::throw::<R>(s, ErrorName::NotSupportedError, &message));
                }
                let mut value = value;
                value.make_ascii_lowercase();
                extends = Some(value);
            }
        }
        if registry.defining.get() {
            let message = "another custom element definition is running";
            return Err(dom_exception::throw::<R>(s, ErrorName::NotSupportedError, message));
        }
        registry.defining.set(true);
        let definition = read_definition::<R>(s, constructor);
        registry.defining.set(false);
        let (callbacks, observed) = definition?;
        // what read the options and the prototype ran script, which may have defined the name
        // or the constructor meanwhile
        if registry.definitions.borrow().iter().any(|def| def.name == name) {
            let message = format!("'{name}' is already defined");
            return Err(dom_exception::throw::<R>(s, ErrorName::NotSupportedError, &message));
        }
        if registry.by_constructor(s, constructor.into()).is_some() {
            let message = "the constructor is already defined as a custom element";
            return Err(dom_exception::throw::<R>(s, ErrorName::NotSupportedError, message));
        }

        let index = {
            let mut definitions = registry.definitions.borrow_mut();
            definitions.push(Definition {
                name: name.clone(),
                extends: extends.clone(),
                observed,
                construction: Vec::new(),
            });
            definitions.len() - 1
        };
        registry
            .functions
            .insert(s, (index, Callback::Constructor), constructor.into());
        for (callback, function) in callbacks {
            registry.functions.insert(s, (index, callback), function.into());
        }
        let resolver = registry.resolvers.borrow_mut().remove(&name);
        registry.pending.remove(&name);
        if let Some(resolver) = resolver.and_then(|root| s.rooted_resolver(&root)) {
            s.resolve(resolver, constructor.into())?;
        }
        if extends.is_some() {
            return Ok(());
        }

        // the upgrade candidates: the document's elements of that name, in shadow-including
        // tree order
        let candidates = read::<R, _>(s, |doc| {
            shadow_including(doc, doc.root())
                .into_iter()
                .filter(|&id| doc.is_html_element(id) && doc.local_name(id) == Some(name.as_str()))
                .collect::<Vec<_>>()
        })?;
        for id in candidates {
            upgrade::<R>(s, id, index)?;
        }
        Ok(())
    }

    /// The constructor defined for `name`, or `undefined`.
    #[operation]
    fn get<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, name: DomString) -> JsResult<R::Value<'s>> {
        let name = name.to_string_lossy();
        let registry = &dom::<R>(s)?.custom;
        let index = registry.definitions.borrow().iter().position(|def| def.name == name);
        let constructor = index.and_then(|index| registry.functions.load(s, &(index, Callback::Constructor)));
        Ok(constructor.unwrap_or_else(|| s.undefined()))
    }

    /// A promise for the constructor of `name`, fulfilled once it is defined; the same one
    /// until then. One for an invalid name is rejected with a `SyntaxError`.
    #[operation]
    fn when_defined<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, name: DomString) -> JsResult<R::Value<'s>> {
        let name = name.to_string_lossy().into_owned();
        let registry = &dom::<R>(s)?.custom;
        if !is_valid_custom_element_name(&name) {
            let resolver = s.new_promise()?;
            let promise = s.promise(resolver);
            let message = format!("'{name}' is not a valid custom element name");
            let error = s.new_instance::<DOMException>(DomException::with_name(ErrorName::SyntaxError, &message))?;
            s.reject(resolver, error.into())?;
            return Ok(promise.into());
        }
        let index = registry.definitions.borrow().iter().position(|def| def.name == name);
        if let Some(constructor) = index.and_then(|index| registry.functions.load(s, &(index, Callback::Constructor))) {
            let resolver = s.new_promise()?;
            let promise = s.promise(resolver);
            s.resolve(resolver, constructor)?;
            return Ok(promise.into());
        }
        if let Some(promise) = registry.pending.load(s, &name) {
            return Ok(promise);
        }
        let resolver = s.new_promise()?;
        let promise = s.promise(resolver);
        let root = s.root_resolver(resolver);
        registry.resolvers.borrow_mut().insert(name.clone(), root);
        registry.pending.insert(s, name, promise.into());
        Ok(promise.into())
    }

    /// Upgrades the elements under `root`, `root` included, that have a definition: also the
    /// ones not in the document.
    #[operation]
    fn upgrade<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, root: R::Object<'s>) -> JsResult<()> {
        let root = crate::realm::node_of::<R>(s, root, "CustomElementRegistry.upgrade: the argument")?;
        let registry = &dom::<R>(s)?.custom;
        let elements = read::<R, _>(s, |doc| {
            shadow_including(doc, root)
                .into_iter()
                .filter(|&id| doc.is_html_element(id))
                .filter_map(|id| Some((id, doc.local_name(id)?.to_owned())))
                .collect::<Vec<_>>()
        })?;
        for (id, name) in elements {
            if let Some(index) = registry.by_name(&name) {
                upgrade::<R>(s, id, index)?;
            }
        }
        Ok(())
    }
}

/// Puts `CustomElementRegistry` and `customElements` on `global`.
pub(crate) fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    let registry = s.new_instance::<CustomElementRegistry>(CustomElementRegistry)?;
    // `[Replaceable]`, as `self`
    s.define(global, "customElements", registry.into(), PropertyFlags::DEFAULT)
}

/// The callbacks on `constructor.prototype` and the `observedAttributes`, read and checked as
/// `define` does (HTML 4.13.4 steps 14.1 to 14.10).
#[allow(clippy::type_complexity)] // a list of pairs and a list of names, read once
fn read_definition<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    constructor: R::Function<'s>,
) -> JsResult<(Vec<(Callback, R::Function<'s>)>, Vec<String>)> {
    let prototype = s.get(constructor.into(), "prototype")?;
    let Some(prototype) = s.as_object(prototype) else {
        return Err(s.throw_error(
            ErrorKind::TypeError,
            "CustomElementRegistry.define: the constructor's prototype is not an object",
        ));
    };
    let mut callbacks = Vec::new();
    for (name, callback) in LIFECYCLE {
        let value = s.get(prototype, name)?;
        if s.kind(value) == ValueKind::Undefined {
            continue;
        }
        let Some(function) = s.as_function(value) else {
            let message = format!("CustomElementRegistry.define: {name} is not a function");
            return Err(s.throw_error(ErrorKind::TypeError, &message));
        };
        if let Some(callback) = callback {
            callbacks.push((callback, function));
        }
    }
    let mut observed = Vec::new();
    if callbacks
        .iter()
        .any(|(callback, _)| *callback == Callback::AttributeChanged)
    {
        let value = s.get(constructor.into(), "observedAttributes")?;
        if s.kind(value) != ValueKind::Undefined {
            observed = string_sequence::<R>(s, value)?;
        }
    }
    Ok((callbacks, observed))
}

/// `value` converted to a `sequence<DOMString>` through its iterator (WebIDL 3.2.20).
fn string_sequence<'s, R: Runtime>(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<Vec<String>> {
    const NOT_A_SEQUENCE: &str = "CustomElementRegistry.define: observedAttributes is not a sequence";
    let Some(object) = s.as_object(value) else {
        return Err(s.throw_error(ErrorKind::TypeError, NOT_A_SEQUENCE));
    };
    let key = s.symbol(WellKnownSymbol::Iterator);
    let method = s.get_key(object, key)?;
    let Some(method) = s.as_function(method) else {
        return Err(s.throw_error(ErrorKind::TypeError, NOT_A_SEQUENCE));
    };
    let iterator = s.call(method, object.into(), &[])?;
    let Some(iterator) = s.as_object(iterator) else {
        return Err(s.throw_error(ErrorKind::TypeError, "the iterator is not an object"));
    };
    let next = s.get(iterator, "next")?;
    let Some(next) = s.as_function(next) else {
        return Err(s.throw_error(ErrorKind::TypeError, "the iterator has no next()"));
    };
    let mut strings = Vec::new();
    loop {
        let result = s.call(next, iterator.into(), &[])?;
        let Some(result) = s.as_object(result) else {
            return Err(s.throw_error(ErrorKind::TypeError, "the iterator result is not an object"));
        };
        let done = s.get(result, "done")?;
        if s.to_boolean(done) {
            return Ok(strings);
        }
        let item = s.get(result, "value")?;
        strings.push(s.to_string(item)?);
    }
}

/// The `HTMLElement` constructor (HTML 3.2.3, "HTML element constructors"), for a class
/// `new.target` that is defined as a custom element: a new element for `new X()` and for
/// `createElement`, the element being upgraded when there is one.
pub(crate) fn construct<'s, R: Runtime>(s: &mut R::Scope<'s>, new_target: R::Object<'s>) -> JsResult<R::Object<'s>> {
    let interface = s.constructor::<HTMLElement>()?;
    if s.strict_equals(new_target.into(), interface.into()) {
        return Err(s.throw_error(ErrorKind::TypeError, "Illegal constructor"));
    }
    let registry = &dom::<R>(s)?.custom;
    let Some(index) = registry.by_constructor(s, new_target) else {
        return Err(s.throw_error(
            ErrorKind::TypeError,
            "Illegal constructor: the class is not defined as a custom element",
        ));
    };
    let (name, customized, top) = {
        let definitions = registry.definitions.borrow();
        let def = &definitions[index];
        (
            def.name.clone(),
            def.extends.is_some(),
            def.construction.last().copied(),
        )
    };
    if customized {
        return Err(s.throw_error(
            ErrorKind::TypeError,
            "Illegal constructor: customized built-in elements are not supported",
        ));
    }
    let prototype = s.get(new_target, "prototype")?;
    let prototype = s.as_object(prototype);
    let element = match top {
        None => {
            let element = change::<R, _>(s, |doc| {
                let page = doc.root();
                doc.create_html_element(page, &name)
            })?;
            registry.elements.borrow_mut().insert(
                element,
                State::Custom {
                    definition: index,
                    connected: false,
                },
            );
            write::<R, _>(s, |doc| doc.set_custom_element_defined(element))?;
            element
        }
        Some(None) => {
            return Err(s.throw_error(
                ErrorKind::TypeError,
                "the custom element is already constructed: super() was called twice",
            ))
        }
        Some(Some(element)) => {
            if let Some(last) = registry.definitions.borrow_mut()[index].construction.last_mut() {
                *last = None;
            }
            element
        }
    };
    let wrapper = wrap::<R>(s, element)?;
    if let Some(prototype) = prototype {
        s.set_prototype(wrapper, Some(prototype))?;
    }
    Ok(wrapper)
}

/// The definition `document.createElement(name)` constructs with, for the page's document.
pub(crate) fn definition_for<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    document: NodeId,
    name: &str,
) -> JsResult<Option<usize>> {
    let registry = &dom::<R>(s)?.custom;
    if registry.definitions.borrow().is_empty() || read::<R, _>(s, |doc| doc.root())? != document {
        return Ok(None);
    }
    let mut name = name.to_owned();
    name.make_ascii_lowercase();
    Ok(registry.by_name(&name))
}

/// Creates an element with definition `index` by running its constructor (DOM 4.9,
/// "create an element" with the synchronous custom elements flag). A constructor that throws
/// or gives something else is reported, and the element is a plain one that failed.
pub(crate) fn create<'s, R: Runtime>(s: &mut R::Scope<'s>, index: usize) -> JsResult<R::Object<'s>> {
    let registry = &dom::<R>(s)?.custom;
    let name = registry.definitions.borrow()[index].name.clone();
    let made = match registry.function(s, index, Callback::Constructor) {
        Some(constructor) => s.try_catch(|s| {
            let object = s.construct(constructor, &[])?;
            check_created::<R>(s, object, &name)?;
            Ok(object)
        }),
        None => s.try_catch(|s| Err(s.throw_error(ErrorKind::TypeError, "the definition has no constructor"))),
    };
    match made {
        Ok(object) => return Ok(object),
        Err(Caught::Exception {
            value,
            message,
            position,
        }) => report_exception::<R>(s, value, &message, &position)?,
        Err(Caught::Terminated(ended)) => return Err(ended.into()),
    }
    let element = change::<R, _>(s, |doc| {
        let page = doc.root();
        doc.create_html_element(page, &name)
    })?;
    registry.elements.borrow_mut().insert(element, State::Failed);
    wrap::<R>(s, element)
}

/// What "create an element" asks of the object a constructor gave (DOM 4.9, "create an element" step 6.1).
fn check_created<'s, R: Runtime>(s: &mut R::Scope<'s>, object: R::Object<'s>, name: &str) -> JsResult<()> {
    let Some(id) = s.unwrap::<HTMLElement>(object).map(|data| data.id()) else {
        return Err(s.throw_error(
            ErrorKind::TypeError,
            "the custom element constructor gave no HTMLElement",
        ));
    };
    let fresh = read::<R, _>(s, |doc| {
        doc.local_name(id) == Some(name)
            && !doc.has_attributes(id)
            && doc.children(id).is_empty()
            && doc.parent(id).is_none()
    })?;
    if fresh {
        Ok(())
    } else {
        let message = "the custom element constructor gave an element with a parent, children or attributes";
        Err(dom_exception::throw::<R>(s, ErrorName::NotSupportedError, message))
    }
}

/// Upgrades element `id` with definition `index` (HTML 4.13.5, "upgrade an element"): runs the
/// constructor on it, then attributeChangedCallback for each observed attribute it has and
/// connectedCallback when it is connected. An element that is custom or failed already is
/// left alone.
fn upgrade<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId, index: usize) -> JsResult<()> {
    let registry = &dom::<R>(s)?.custom;
    // the callbacks of an earlier candidate may have removed this one, and the document freed
    // it: there is nothing to upgrade
    if !read::<R, _>(s, |doc| doc.has_node(id))? {
        return Ok(());
    }
    {
        let mut elements = registry.elements.borrow_mut();
        if elements.contains_key(&id) {
            return Ok(());
        }
        elements.insert(id, State::Failed);
    }
    let wrapper = wrap::<R>(s, id)?;
    let Some(constructor) = registry.function(s, index, Callback::Constructor) else {
        return Ok(());
    };
    registry.definitions.borrow_mut()[index].construction.push(Some(id));
    let made = s.try_catch(|s| {
        let object = s.construct(constructor, &[])?;
        if s.strict_equals(object.into(), wrapper.into()) {
            Ok(())
        } else {
            Err(s.throw_error(
                ErrorKind::TypeError,
                "the custom element constructor did not give the element it upgraded",
            ))
        }
    });
    registry.definitions.borrow_mut()[index].construction.pop();
    match made {
        Ok(()) => {}
        Err(Caught::Exception {
            value,
            message,
            position,
        }) => {
            report_exception::<R>(s, value, &message, &position)?;
            return Ok(());
        }
        Err(Caught::Terminated(ended)) => return Err(ended.into()),
    }

    let (connected, attributes) = read::<R, _>(s, |doc| {
        let attributes: Vec<(DomString, DomString)> = doc
            .attribute_names(id)
            .into_iter()
            .filter_map(|name| {
                let value = doc.get_attribute(id, &name)?.clone();
                Some((name, value))
            })
            .collect();
        (doc.is_connected(id), attributes)
    })?;
    registry.elements.borrow_mut().insert(
        id,
        State::Custom {
            definition: index,
            connected,
        },
    );
    write::<R, _>(s, |doc| doc.set_custom_element_defined(id))?;
    for (name, value) in attributes {
        if observes(registry, index, &name) {
            attribute_callback::<R>(s, id, &name, None, Some(&value))?;
        }
    }
    if connected {
        callback::<R>(s, id, Callback::Connected, &[])?;
    }
    Ok(())
}

fn observes<R: Runtime>(registry: &Registry<R>, index: usize, name: &DomString) -> bool {
    let name = name.to_string_lossy();
    registry.definitions.borrow()[index]
        .observed
        .iter()
        .any(|observed| *observed == name)
}

/// Calls `callback` of custom element `id` with `args`, `this` its wrapper. What it throws is
/// reported; only an ending is an error.
fn callback<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    id: NodeId,
    callback: Callback,
    args: &[R::Value<'s>],
) -> JsResult<()> {
    let registry = &dom::<R>(s)?.custom;
    let Some(State::Custom { definition, .. }) = registry.state(id) else {
        return Ok(());
    };
    let Some(function) = registry.function(s, definition, callback) else {
        return Ok(());
    };
    let this = wrap::<R>(s, id)?;
    match s.try_catch(|s| s.call(function, this.into(), args)) {
        Ok(_) => Ok(()),
        Err(Caught::Exception {
            value,
            message,
            position,
        }) => Ok(report_exception::<R>(s, value, &message, &position)?),
        Err(Caught::Terminated(ended)) => Err(ended.into()),
    }
}

fn attribute_callback<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    id: NodeId,
    name: &DomString,
    old: Option<&DomString>,
    new: Option<&DomString>,
) -> JsResult<()> {
    let name = s.dom_string(name)?.into();
    let old = match old {
        Some(old) => s.dom_string(old)?.into(),
        None => s.null(),
    };
    let new = match new {
        Some(new) => s.dom_string(new)?.into(),
        None => s.null(),
    };
    let namespace = s.null();
    callback::<R>(s, id, Callback::AttributeChanged, &[name, old, new, namespace])
}

/// Runs `f`, which changes attribute `name` of element `id`, and then the element's
/// attributeChangedCallback when it is a custom element that observes `name`. `always`: a set,
/// which calls it with the same value too; otherwise only a change in value does.
pub(crate) fn attribute_changing<'s, R: Runtime, T>(
    s: &mut R::Scope<'s>,
    id: NodeId,
    name: &DomString,
    always: bool,
    f: impl FnOnce(&mut R::Scope<'s>) -> JsResult<T>,
) -> JsResult<T> {
    let registry = &dom::<R>(s)?.custom;
    let Some(State::Custom { definition, .. }) = registry.state(id) else {
        return f(s);
    };
    // setAttribute and the others lower-case the name on an HTML element
    let name = match read::<R, _>(s, |doc| doc.is_html_element(id))? {
        true => name.to_ascii_lowercase(),
        false => name.clone(),
    };
    if !observes(registry, definition, &name) {
        return f(s);
    }
    let old = read::<R, _>(s, |doc| doc.get_attribute(id, &name).cloned())?;
    let out = f(s)?;
    let new = read::<R, _>(s, |doc| doc.get_attribute(id, &name).cloned())?;
    if always || old != new {
        attribute_callback::<R>(s, id, &name, old.as_ref(), new.as_ref())?;
    }
    Ok(out)
}

/// After a change to the tree: each custom element under `nodes` whose connectedness changed
/// gets its connectedCallback or disconnectedCallback, and each connected element that has a
/// definition but is not upgraded yet is upgraded (HTML 4.13.5, insertion steps). Nodes the
/// document no longer holds are skipped.
pub(crate) fn tree_changed<'s, R: Runtime>(s: &mut R::Scope<'s>, nodes: &[NodeId]) -> JsResult<()> {
    let registry = &dom::<R>(s)?.custom;
    if registry.is_idle() || nodes.is_empty() {
        return Ok(());
    }
    let elements = read::<R, _>(s, |doc| {
        nodes
            .iter()
            .filter(|&&node| doc.has_node(node))
            .flat_map(|&node| shadow_including(doc, node))
            .filter(|&id| doc.is_html_element(id))
            .collect::<Vec<_>>()
    })?;
    for id in elements {
        element_moved::<R>(s, id)?;
    }
    Ok(())
}

fn element_moved<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    let registry = &dom::<R>(s)?.custom;
    let found = read::<R, _>(s, |doc| {
        doc.has_node(id)
            .then(|| (doc.is_connected(id), doc.local_name(id).unwrap_or_default().to_owned()))
    })?;
    let Some((connected, name)) = found else {
        return Ok(());
    };
    match registry.state(id) {
        Some(State::Custom {
            definition,
            connected: was,
        }) if was != connected => {
            registry
                .elements
                .borrow_mut()
                .insert(id, State::Custom { definition, connected });
            let which = if connected {
                Callback::Connected
            } else {
                Callback::Disconnected
            };
            callback::<R>(s, id, which, &[])
        }
        Some(_) => Ok(()),
        None if connected => match registry.by_name(&name) {
            Some(index) => upgrade::<R>(s, id, index),
            None => Ok(()),
        },
        None => Ok(()),
    }
}

/// Upgrades the elements the parser inserted since the last call that have a definition, in
/// the order it made them. For the host, before it runs a parser script and when the document
/// becomes interactive. Looks only at the nodes made since the last call, not the whole
/// document: an element made earlier was upgraded by `define` or by the binding that inserted
/// it. Only an ending is an error.
pub fn upgrade_parsed<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    let registry = &dom::<R>(s)?.custom;
    if registry.definitions.borrow().is_empty() {
        return Ok(());
    }
    let from = registry.walked.get().as_usize();
    let (to, elements) = read::<R, _>(s, |doc| {
        let root = doc.root();
        let to = doc.next_node_id().as_usize();
        let elements = (from..to)
            .map(NodeId::from)
            .filter(|&id| doc.has_node(id) && doc.is_html_element(id) && doc.owner_document(id) == root)
            .collect::<Vec<_>>();
        (to, elements)
    })?;
    for id in elements {
        element_moved::<R>(s, id)?;
    }
    registry.walked.set(NodeId::from(to));
    Ok(())
}

/// `root` and its shadow-including descendants, in tree order. Not a template's contents: they
/// are in another document.
fn shadow_including(doc: &dyn DomTree, root: NodeId) -> Vec<NodeId> {
    let mut nodes = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        nodes.push(node);
        stack.extend(doc.children(node).iter().rev());
        stack.extend(doc.shadow_root(node));
    }
    nodes
}
