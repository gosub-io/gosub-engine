//! The realm's DOM: its document and one wrapper per node.
//!
//! What keeps a wrapper alive is its tree, as in a browser: every wrapper of a tree (the nodes
//! under one root) is in the tree's [`WrapperGroup`], and each of them holds that group. So a
//! script that holds any node of a tree keeps every wrapper in it, with the properties set on
//! them, and a tree nothing holds is collected whole. The document's tree is held by the
//! global's `document`. A detached tree whose group is collected, or that never had a wrapper,
//! is freed from the document.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::mem;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gosub_html5::document::mutation::MutationError;
use gosub_interface::interaction::InteractionState;
use gosub_interface::node::NodeType;
use gosub_interface::script::DocumentReadiness;
use gosub_js::{Class, ErrorKind, JsResult, Runtime, Scope, Thrown, Traced, TracedMap, Weak};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::{namespace, Trace};
use gosub_shared::node::NodeId;

use crate::dataset::{DOMStringMap, DOMStringMapData};
use crate::document::{Document, DocumentFragment};
use crate::element::{Element, HTMLElement, HTMLIFrameElement, HTMLTemplateElement};
use crate::event::EventTargetData;
use crate::form::{HTMLFormElement, HTMLOptionElement};
use crate::html_collection::{HTMLCollection, HTMLCollectionData};
use crate::html_element::{
    HTMLAnchorElement, HTMLInputElement, HTMLScriptElement, HTMLSelectElement, HTMLTextAreaElement,
};
use crate::image::HTMLImageElement;
use crate::lend::DocSource;
use crate::node::{Comment, DocumentType, Node, NodeData, Text};
use crate::reflect::{
    HTMLAreaElement, HTMLBaseElement, HTMLButtonElement, HTMLDetailsElement, HTMLFieldSetElement, HTMLLabelElement,
    HTMLLinkElement, HTMLMetaElement, HTMLOptGroupElement, HTMLStyleElement,
};
use crate::shadow::ShadowRoot;
use crate::style::{CSSStyleDeclaration, CSSStyleDeclarationData};
use crate::token_list::{DOMTokenList, DOMTokenListData};
use crate::tree::DomTree;

/// The document a realm's scripts see.
pub type DocHandle = Rc<RefCell<dyn DomTree>>;

/// What the user did to that document, as its selectors read it: `:hover`, `:focus` and the
/// user's `:checked`.
pub type InteractionHandle = Rc<RefCell<InteractionState>>;

/// What the realm reads of its page's layout: the host's for the call it lends it for.
pub type LayoutHandle = Rc<RefCell<Box<dyn gosub_interface::script::LayoutQuery>>>;

/// A handle to the layout of no page.
pub(crate) fn no_layout() -> LayoutHandle {
    Rc::new(RefCell::new(Box::new(gosub_interface::script::NoLayout)))
}

/// What the realm keeps for its DOM. Namespace data, so the realm keeps it for as long as it
/// lives and every member reaches it from any receiver; the namespace object itself is never
/// put on the global.
#[derive(Trace)]
pub struct DomData<R: Runtime> {
    #[trace(skip)]
    doc: Rc<dyn DocSource>,
    /// The state the host lent with [`lend_interaction`]; an empty one until then.
    #[trace(skip)]
    interaction: RefCell<InteractionHandle>,
    /// The layout the host lent with [`lend_layout`]; the layout of no page until then.
    #[trace(skip)]
    layout: RefCell<LayoutHandle>,
    /// Borrowed only around map calls; no collection reads it.
    #[trace(skip)]
    wrappers: RefCell<Wrappers<R>>,
    /// Roots of trees whose group was collected, pushed by the group's `collected` hook and
    /// freed at the next change. Borrowed only to push or to take the list.
    #[trace(skip)]
    collected: Rc<RefCell<Vec<NodeId>>>,
    /// Roots of trees nothing reaches but the host, which pinned a node in them: tried again
    /// at the first change after the host let go of a pin.
    #[trace(skip)]
    pinned: RefCell<Vec<NodeId>>,
    /// The document's [`DomTree::pins_released`] when `pinned` was last tried.
    #[trace(skip)]
    pins_released: Cell<u64>,
    /// The realm's claim on its document ([`DomTree::claim_scripting`]), given up when the
    /// realm drops this.
    #[trace(skip)]
    claim: Arc<()>,
    /// Each element's `style` and `dataset`, which are `[SameObject]`.
    styles: TracedMap<NodeId, R>,
    datasets: TracedMap<NodeId, R>,
    /// The elements whose `click()` is running (HTML's "click in progress flag").
    #[trace(skip)]
    pub(crate) clicking: RefCell<Vec<NodeId>>,
    /// The forms whose `submit` is being fired (HTML's "firing submission events" flag).
    #[trace(skip)]
    pub(crate) submitting: RefCell<Vec<NodeId>>,
    /// The window's listeners: the global is not an `EventTarget` instance yet.
    pub(crate) window: EventTargetData<R>,
    /// What tells the event handlers that a content attribute holds one; see
    /// [`crate::event::install_handlers`].
    pub(crate) attribute_set: Pin<Box<Traced<R>>>,
    /// An `error` event is being fired for an exception (HTML's "in error reporting mode").
    #[trace(skip)]
    pub(crate) reporting: Cell<bool>,
    /// What an event's `timeStamp` counts from.
    #[trace(skip)]
    time_origin: Instant,
    /// `document.readyState`, as the host last said.
    #[trace(skip)]
    readiness: Cell<DocumentReadiness>,
    /// The script elements the bindings made that have not started yet; see
    /// [`crate::script`].
    #[trace(skip)]
    pub(crate) unstarted_scripts: RefCell<HashSet<NodeId>>,
    /// The script elements the bindings made whose `async` was not set: HTML's
    /// "force async" flag.
    #[trace(skip)]
    pub(crate) forced_async: RefCell<HashSet<NodeId>>,
    /// The forms whose `reset` event is being fired: a `reset()` from one of its listeners
    /// does nothing (HTML 4.10.21.4, "locked for reset").
    #[trace(skip)]
    pub(crate) resetting: RefCell<HashSet<NodeId>>,
    /// Starts the fetch of an inserted script element's `src`; see [`crate::script`].
    #[trace(skip)]
    pub(crate) script_loader: RefCell<Option<Rc<crate::script::Loader>>>,
    /// What fetches the images of `img` elements ([`crate::image::set_image_loader`]).
    #[trace(skip)]
    pub(crate) image_loader: RefCell<Option<Rc<crate::image::ImageLoader>>>,
    /// The current request of each `img` that has one.
    #[trace(skip)]
    pub(crate) images: RefCell<HashMap<NodeId, crate::image::ImageRequest>>,
    /// What each request on its way holds.
    #[trace(skip)]
    pub(crate) image_holds: RefCell<HashMap<NodeId, crate::image::Held<R>>>,
    /// The generation of the last image request.
    #[trace(skip)]
    pub(crate) image_generation: std::cell::Cell<u64>,
    /// The scripts that run now, the innermost last: `None` for one that is not an element's.
    /// The last is `document.currentScript`; the elements are not freed while they run.
    #[trace(skip)]
    running_scripts: RefCell<Vec<Option<NodeId>>>,
    /// The custom element registry, and the state of the custom elements.
    pub(crate) custom: crate::custom::Registry<R>,
}

impl<R: Runtime> DomData<R> {
    pub(crate) fn new(doc: Rc<dyn DocSource>) -> Self {
        Self {
            doc,
            interaction: RefCell::default(),
            layout: RefCell::new(no_layout()),
            wrappers: RefCell::new(Wrappers {
                by_node: HashMap::new(),
                trees: HashMap::new(),
                root_of: HashMap::new(),
            }),
            collected: Rc::new(RefCell::new(Vec::new())),
            pinned: RefCell::new(Vec::new()),
            pins_released: Cell::new(0),
            claim: Arc::new(()),
            styles: TracedMap::new(),
            datasets: TracedMap::new(),
            clicking: RefCell::default(),
            submitting: RefCell::default(),
            window: EventTargetData::new(),
            attribute_set: Traced::boxed(),
            reporting: Cell::new(false),
            time_origin: Instant::now(),
            readiness: Cell::new(DocumentReadiness::Loading),
            unstarted_scripts: RefCell::default(),
            forced_async: RefCell::default(),
            resetting: RefCell::default(),
            script_loader: RefCell::default(),
            image_loader: RefCell::default(),
            images: RefCell::default(),
            image_holds: RefCell::default(),
            image_generation: std::cell::Cell::new(0),
            running_scripts: RefCell::new(Vec::new()),
            custom: crate::custom::Registry::new(),
        }
    }

    pub(crate) fn time_origin(&self) -> Instant {
        self.time_origin
    }

    /// Takes the document for this realm: false when another realm has it, `None` when the
    /// host holds the document, or lends it to be read only.
    pub(crate) fn claim(&self) -> Option<bool> {
        let mut doc = self.doc.write()?;
        Some(doc.claim_scripting(&self.claim))
    }
}

/// The wrappers the realm made, and the trees they are in.
struct Wrappers<R: Runtime> {
    /// One wrapper per node, made on first use, so that `a.parentNode === b` holds. Weak:
    /// what keeps a wrapper alive is its tree's group.
    by_node: HashMap<NodeId, Weak<R>>,
    /// The trees that hold a wrapped node, by root.
    trees: HashMap<NodeId, Tree<R>>,
    /// The tree root of each wrapped node, as of the last change the bindings made.
    root_of: HashMap<NodeId, NodeId>,
}

struct Tree<R: Runtime> {
    group: Weak<R>,
    members: HashSet<NodeId>,
}

/// The wrappers of one tree. Never handed to a script.
#[derive(Trace)]
pub struct WrapperGroupData<R: Runtime> {
    wrappers: TracedMap<NodeId, R>,
}

pub struct WrapperGroup;

impl<R: Runtime> Class<R> for WrapperGroup {
    type Data = WrapperGroupData<R>;
    const NAME: &'static str = "WrapperGroup";
}

pub struct DomRealm;

#[namespace(name = "GosubDom", data = DomData<R>)]
impl DomRealm {}

/// The realm's DOM, or a `TypeError` in a realm without one.
pub(crate) fn dom<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<&'s DomData<R>> {
    match s.namespace::<DomRealm>() {
        Some(dom) => Ok(dom),
        None => Err(s.throw_error(ErrorKind::TypeError, "there is no document in this realm")),
    }
}

/// Runs `f` on the realm's document. No script runs while it is borrowed. A document the
/// host holds mutably, or does not lend, throws an `Error` rather than panic in the callback.
pub(crate) fn read<'s, R: Runtime, T>(s: &mut R::Scope<'s>, f: impl FnOnce(&dyn DomTree) -> T) -> JsResult<T> {
    let dom = dom::<R>(s)?;
    match dom.doc.read() {
        Some(doc) => Ok(f(&*doc)),
        None => Err(in_use::<R>(s)),
    }
}

/// Runs `f` on the realm's document, to change it. No script runs while it is borrowed. A
/// document the host holds, or lends to be read only, throws an `Error` rather than panic in
/// the callback. Frees the trees whose wrappers were collected first.
pub(crate) fn write<'s, R: Runtime, T>(s: &mut R::Scope<'s>, f: impl FnOnce(&mut dyn DomTree) -> T) -> JsResult<T> {
    free_collected::<R>(s)?;
    write_now::<R, _>(s, f)
}

fn write_now<'s, R: Runtime, T>(s: &mut R::Scope<'s>, f: impl FnOnce(&mut dyn DomTree) -> T) -> JsResult<T> {
    let dom = dom::<R>(s)?;
    match dom.doc.write() {
        Some(mut doc) => Ok(f(&mut *doc)),
        None => Err(in_use::<R>(s)),
    }
}

/// Tells the realm how far the host is with its document, for `document.readyState`.
pub fn set_readiness<'s, R: Runtime>(s: &mut R::Scope<'s>, readiness: DocumentReadiness) -> JsResult<()> {
    dom::<R>(s)?.readiness.set(readiness);
    Ok(())
}

/// Says that the script of `element` starts (`None` for one that is not an element's): it is
/// `document.currentScript` until the matching [`leave_script`].
pub fn enter_script<'s, R: Runtime>(s: &mut R::Scope<'s>, element: Option<NodeId>) -> JsResult<()> {
    dom::<R>(s)?.running_scripts.borrow_mut().push(element);
    Ok(())
}

/// Says that the script of the last [`enter_script`] ended.
pub fn leave_script<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    dom::<R>(s)?.running_scripts.borrow_mut().pop();
    Ok(())
}

impl<R: Runtime> DomData<R> {
    /// The element whose script runs now: `document.currentScript`.
    pub(crate) fn current_script(&self) -> Option<NodeId> {
        self.running_scripts.borrow().last().copied().flatten()
    }
}

pub(crate) fn readiness<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<DocumentReadiness> {
    Ok(dom::<R>(s)?.readiness.get())
}

/// Lends the realm `state`: its selectors read it until the host lends another.
pub fn lend_interaction<'s, R: Runtime>(s: &mut R::Scope<'s>, state: InteractionHandle) -> JsResult<()> {
    let dom = dom::<R>(s)?;
    *dom.interaction.borrow_mut() = state;
    Ok(())
}

/// Lends the realm `layout`: what it reads of the page's layout, until the host lends another.
pub fn lend_layout<'s, R: Runtime>(s: &mut R::Scope<'s>, layout: LayoutHandle) -> JsResult<()> {
    *dom::<R>(s)?.layout.borrow_mut() = layout;
    Ok(())
}

/// Runs `f` with the layout the host lent, and the document lent with it as its owner's type
/// (`None` for a document the realm owns). Layout the host holds mutably throws an `Error`.
pub(crate) fn query_layout<'s, R: Runtime, T>(
    s: &mut R::Scope<'s>,
    f: impl FnOnce(&mut dyn gosub_interface::script::LayoutQuery, Option<&dyn std::any::Any>) -> T,
) -> JsResult<T> {
    let dom = dom::<R>(s)?;
    let layout = Rc::clone(&dom.layout.borrow());
    let Ok(mut layout) = layout.try_borrow_mut() else {
        return Err(s.throw_error(ErrorKind::Error, "the layout is in use by the host"));
    };
    let document = dom.doc.any();
    Ok(f(&mut **layout, document.as_deref()))
}

/// [`read`], with the interaction state the host lent. State the host holds mutably throws an
/// `Error` too.
pub(crate) fn read_matching<'s, R: Runtime, T>(
    s: &mut R::Scope<'s>,
    f: impl FnOnce(&dyn DomTree, &InteractionState) -> T,
) -> JsResult<T> {
    let state = Rc::clone(&dom::<R>(s)?.interaction.borrow());
    let Ok(state) = state.try_borrow() else {
        return Err(s.throw_error(ErrorKind::Error, "the interaction state is in use by the host"));
    };
    read::<R, _>(s, |doc| f(doc, &state))
}

pub(crate) fn in_use<'s, R: Runtime>(s: &mut R::Scope<'s>) -> Thrown {
    s.throw_error(ErrorKind::Error, "the document is in use by the host")
}

/// Throws the `DOMException` a refused mutation calls for.
pub(crate) fn throw_dom_error<'s, R: Runtime>(s: &mut R::Scope<'s>, error: MutationError) -> Thrown {
    match error {
        MutationError::HierarchyRequest(message) => {
            dom_exception::throw::<R>(s, ErrorName::HierarchyRequestError, message)
        }
        MutationError::NotFound(message) => dom_exception::throw::<R>(s, ErrorName::NotFoundError, message),
        MutationError::InvalidCharacter(message) => {
            dom_exception::throw::<R>(s, ErrorName::InvalidCharacterError, message)
        }
        MutationError::Syntax(message) => dom_exception::throw::<R>(s, ErrorName::SyntaxError, message),
        MutationError::Namespace(message) => dom_exception::throw::<R>(s, ErrorName::NamespaceError, message),
    }
}

/// [`write`] for a change the document may refuse: a refusal throws its `DOMException`.
pub(crate) fn change<'s, R: Runtime, T>(
    s: &mut R::Scope<'s>,
    f: impl FnOnce(&mut dyn DomTree) -> Result<T, MutationError>,
) -> JsResult<T> {
    match write::<R, _>(s, f)? {
        Ok(value) => Ok(value),
        Err(error) => Err(throw_dom_error::<R>(s, error)),
    }
}

/// The element's `classList`: the one made before, or a new one. The list holds the element's
/// wrapper, so a script that keeps only the list keeps the element.
pub(crate) fn class_list<'s, R: Runtime>(s: &mut R::Scope<'s>, element: &NodeData<R>) -> JsResult<R::Object<'s>> {
    if let Some(object) = s.load(element.class_list()).and_then(|list| s.as_object(list)) {
        return Ok(object);
    }
    let owner = wrap::<R>(s, element.id())?;
    let list = s.new_instance::<DOMTokenList>(DOMTokenListData::new(element.id(), "class"))?;
    if let Some(data) = s.unwrap::<DOMTokenList>(list) {
        s.store(data.owner(), Some(owner.into()));
    }
    s.store(element.class_list(), Some(list.into()));
    Ok(list)
}

/// The node's `children`: the collection made before, or a new one. Kept in the node's
/// wrapper, so it lives as long as the node's tree does.
pub(crate) fn children<'s, R: Runtime>(s: &mut R::Scope<'s>, node: &NodeData<R>) -> JsResult<R::Object<'s>> {
    if let Some(object) = s.load(node.children()).and_then(|list| s.as_object(list)) {
        return Ok(object);
    }
    let list = collection::<R>(s, HTMLCollectionData::children(node.id()))?;
    s.store(node.children(), Some(list.into()));
    Ok(list)
}

/// A new `HTMLCollection`. It holds its root's wrapper, so a script that keeps only the
/// collection keeps the root, and the tree the collection reads.
pub(crate) fn collection<'s, R: Runtime>(s: &mut R::Scope<'s>, data: HTMLCollectionData<R>) -> JsResult<R::Object<'s>> {
    let owner = wrap::<R>(s, data.root())?;
    let list = s.new_instance::<HTMLCollection>(data)?;
    if let Some(data) = s.unwrap::<HTMLCollection>(list) {
        s.store(data.owner(), Some(owner.into()));
    }
    Ok(list)
}

/// Element `id`'s `style`: the declaration made before, or a new one.
pub(crate) fn style<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<R::Object<'s>> {
    let dom = dom::<R>(s)?;
    if let Some(object) = dom.styles.load(s, &id).and_then(|style| s.as_object(style)) {
        return Ok(object);
    }
    let style = s.new_instance::<CSSStyleDeclaration>(CSSStyleDeclarationData::new(id))?;
    dom.styles.insert(s, id, style.into());
    Ok(style)
}

/// Element `id`'s `dataset`: the map made before, or a new one.
pub(crate) fn dataset<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<R::Object<'s>> {
    let dom = dom::<R>(s)?;
    if let Some(object) = dom.datasets.load(s, &id).and_then(|map| s.as_object(map)) {
        return Ok(object);
    }
    let map = s.new_instance::<DOMStringMap>(DOMStringMapData::new(id))?;
    dom.datasets.insert(s, id, map.into());
    Ok(map)
}

/// Runs `f` on the interaction state the host lent, to change it: a control's value and
/// checkedness live there (HTML 4.10.5, the dirty value and dirty checkedness flags), where
/// the engine types into and paints from, and so does the focus. State the host holds
/// throws an `Error`.
pub(crate) fn change_interaction<'s, R: Runtime, T>(
    s: &mut R::Scope<'s>,
    f: impl FnOnce(&mut InteractionState) -> T,
) -> JsResult<T> {
    let state = Rc::clone(&dom::<R>(s)?.interaction.borrow());
    let Ok(mut state) = state.try_borrow_mut() else {
        return Err(s.throw_error(ErrorKind::Error, "the interaction state is in use by the host"));
    };
    Ok(f(&mut state))
}

/// The wrapper of node `id`: the one made before, or a new one of the class its node type
/// says, in its tree's group. A node the document does not hold has none.
pub(crate) fn wrap<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<R::Object<'s>> {
    let dom = dom::<R>(s)?;
    if let Some(object) = wrapper::<R>(s, dom, id) {
        return Ok(object);
    }

    // `node_type` only answers for a node the document holds, so `has_node` goes first
    let kind = read::<R, _>(s, |doc| {
        doc.has_node(id).then(|| {
            let html = doc.is_html_element(id).then(|| match doc.local_name(id) {
                Some("a") => Html::Anchor,
                Some("area") => Html::Area,
                Some("base") => Html::Base,
                Some("button") => Html::Button,
                Some("details") => Html::Details,
                Some("fieldset") => Html::FieldSet,
                Some("form") => Html::Form,
                Some("iframe") => Html::IFrame,
                Some("img") => Html::Image,
                Some("input") => Html::Input,
                Some("label") => Html::Label,
                Some("link") => Html::Link,
                Some("meta") => Html::Meta,
                Some("optgroup") => Html::OptGroup,
                Some("option") => Html::Option,
                Some("script") => Html::Script,
                Some("select") => Html::Select,
                Some("style") => Html::Style,
                Some("template") => Html::Template,
                Some("textarea") => Html::TextArea,
                _ => Html::Other,
            });
            (doc.node_type(id), html)
        })
    })?;
    let Some((node_type, html)) = kind else {
        return Err(gone::<R>(s));
    };
    let data = NodeData::new(id);
    let wrapper = match node_type {
        NodeType::DocumentNode => s.new_instance::<Document>(data),
        NodeType::DocTypeNode => s.new_instance::<DocumentType>(data),
        NodeType::TextNode => s.new_instance::<Text>(data),
        NodeType::CommentNode => s.new_instance::<Comment>(data),
        NodeType::ElementNode => match html {
            Some(Html::Anchor) => s.new_instance::<HTMLAnchorElement>(data),
            Some(Html::Area) => s.new_instance::<HTMLAreaElement>(data),
            Some(Html::Base) => s.new_instance::<HTMLBaseElement>(data),
            Some(Html::Button) => s.new_instance::<HTMLButtonElement>(data),
            Some(Html::Details) => s.new_instance::<HTMLDetailsElement>(data),
            Some(Html::FieldSet) => s.new_instance::<HTMLFieldSetElement>(data),
            Some(Html::Form) => s.new_instance::<HTMLFormElement>(data),
            Some(Html::IFrame) => s.new_instance::<HTMLIFrameElement>(data),
            Some(Html::Image) => s.new_instance::<HTMLImageElement>(data),
            Some(Html::Input) => s.new_instance::<HTMLInputElement>(data),
            Some(Html::Label) => s.new_instance::<HTMLLabelElement>(data),
            Some(Html::Link) => s.new_instance::<HTMLLinkElement>(data),
            Some(Html::Meta) => s.new_instance::<HTMLMetaElement>(data),
            Some(Html::OptGroup) => s.new_instance::<HTMLOptGroupElement>(data),
            Some(Html::Option) => s.new_instance::<HTMLOptionElement>(data),
            Some(Html::Script) => s.new_instance::<HTMLScriptElement>(data),
            Some(Html::Select) => s.new_instance::<HTMLSelectElement>(data),
            Some(Html::Style) => s.new_instance::<HTMLStyleElement>(data),
            Some(Html::Template) => s.new_instance::<HTMLTemplateElement>(data),
            Some(Html::TextArea) => s.new_instance::<HTMLTextAreaElement>(data),
            Some(Html::Other) => s.new_instance::<HTMLElement>(data),
            None => s.new_instance::<Element>(data),
        },
        NodeType::ShadowRootNode => s.new_instance::<ShadowRoot>(data),
        NodeType::DocumentFragmentNode => s.new_instance::<DocumentFragment>(data),
    }?;
    // the nearest wrapped ancestor knows the root, so a first wrap does not walk to it
    let root = {
        let wrappers = dom.wrappers.borrow();
        read::<R, _>(s, |doc| root_from(doc, id, |node| wrappers.root_of.get(&node).copied()))?
    };
    join::<R>(s, dom, root, id, wrapper)?;
    // after the join: a wrapper in the cache is always in its tree's group
    let weak = s.weak(wrapper.into(), Box::new(|| {}));
    dom.wrappers.borrow_mut().by_node.insert(id, weak);
    Ok(wrapper)
}

/// The HTML element interfaces a wrapper can have.
enum Html {
    Anchor,
    Area,
    Base,
    Button,
    Details,
    FieldSet,
    Form,
    IFrame,
    Image,
    Input,
    Label,
    Link,
    Meta,
    OptGroup,
    Option,
    Script,
    Select,
    Style,
    Template,
    TextArea,
    Other,
}

/// The `TypeError` for a node the document no longer holds, such as one the host deleted.
pub(crate) fn gone<'s, R: Runtime>(s: &mut R::Scope<'s>) -> Thrown {
    s.throw_error(ErrorKind::TypeError, "the node is no longer in the document")
}

/// Throws [`gone`] when the document no longer holds node `id`. A store that is asked about such
/// an id answers for some other node, or hands the id back.
pub(crate) fn held<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    if read::<R, _>(s, |doc| doc.has_node(id))? {
        Ok(())
    } else {
        Err(gone::<R>(s))
    }
}

/// The live wrapper of `id`, if it has one.
fn wrapper<'s, R: Runtime>(s: &mut R::Scope<'s>, dom: &DomData<R>, id: NodeId) -> Option<R::Object<'s>> {
    let wrappers = dom.wrappers.borrow();
    let value = s.weak_value(wrappers.by_node.get(&id)?)?;
    s.as_object(value)
}

/// The root of `id`'s tree. A shadow tree is part of its host's, and a template's contents of
/// the template's.
fn tree_root(doc: &dyn DomTree, id: NodeId) -> NodeId {
    root_from(doc, id, |_| None)
}

/// [`tree_root`], which stops at the first node, `id` included, that `known` has a root for.
fn root_from(doc: &dyn DomTree, id: NodeId, known: impl Fn(NodeId) -> Option<NodeId>) -> NodeId {
    let mut node = id;
    loop {
        if let Some(root) = known(node) {
            return root;
        }
        match doc.parent(node).or_else(|| doc.fragment_host(node)) {
            Some(up) => node = up,
            None => return node,
        }
    }
}

/// `id` and every node below it, the parent before its children.
pub(crate) fn subtree(doc: &dyn DomTree, id: NodeId) -> Vec<NodeId> {
    let mut nodes = Vec::new();
    let mut stack = vec![id];
    while let Some(node) = stack.pop() {
        nodes.push(node);
        stack.extend(doc.children(node).iter().rev());
        stack.extend(doc.shadow_root(node));
        stack.extend(doc.template_contents(node));
    }
    nodes
}

/// The group of the tree under `root`: the live one, or a new one. A group is held by its
/// wrappers only, and when it is collected the tree goes on the list [`free_collected`]
/// frees. The document's never is: the global's `document` holds the document's wrapper.
fn group<'s, R: Runtime>(s: &mut R::Scope<'s>, dom: &DomData<R>, root: NodeId) -> JsResult<R::Object<'s>> {
    let live = {
        let wrappers = dom.wrappers.borrow();
        match wrappers.trees.get(&root) {
            Some(tree) => s.weak_value(&tree.group).and_then(|group| s.as_object(group)),
            None => None,
        }
    };
    if let Some(group) = live {
        return Ok(group);
    }
    let group = s.new_instance::<WrapperGroup>(WrapperGroupData {
        wrappers: TracedMap::new(),
    })?;
    let collected = Rc::clone(&dom.collected);
    // a list another borrow holds loses the root, which leaves the tree in the document,
    // never frees one still in use
    let weak = s.weak(
        group.into(),
        Box::new(move || {
            if let Ok(mut roots) = collected.try_borrow_mut() {
                roots.push(root);
            }
        }),
    );
    // a tree whose group went before its root was freed: its old members' wrappers are gone
    let old = dom.wrappers.borrow_mut().trees.insert(
        root,
        Tree {
            group: weak,
            members: HashSet::new(),
        },
    );
    if let Some(old) = old {
        let mut wrappers = dom.wrappers.borrow_mut();
        for member in old.members {
            wrappers.root_of.remove(&member);
        }
    }
    Ok(group)
}

/// Puts `wrapper`, of node `id`, in the group of the tree under `root`.
fn join<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    dom: &DomData<R>,
    root: NodeId,
    id: NodeId,
    wrapper: R::Object<'s>,
) -> JsResult<()> {
    let group = group::<R>(s, dom, root)?;
    if let Some(data) = s.unwrap::<WrapperGroup>(group) {
        data.wrappers.insert(s, id, wrapper.into());
    }
    if let Some(node) = s.unwrap::<Node>(wrapper) {
        s.store(node.group(), Some(group.into()));
    }
    let mut wrappers = dom.wrappers.borrow_mut();
    if let Some(tree) = wrappers.trees.get_mut(&root) {
        tree.members.insert(id);
    }
    wrappers.root_of.insert(id, root);
    Ok(())
}

/// Takes `id` out of the group of the tree under `root`. Returns whether that tree has no
/// wrapped node left.
fn leave<'s, R: Runtime>(s: &mut R::Scope<'s>, dom: &DomData<R>, root: NodeId, id: NodeId) -> bool {
    let group = {
        let wrappers = dom.wrappers.borrow();
        wrappers.trees.get(&root).and_then(|tree| s.weak_value(&tree.group))
    };
    if let Some(data) = group
        .and_then(|group| s.as_object(group))
        .and_then(|group| s.unwrap::<WrapperGroup>(group))
    {
        data.wrappers.remove(&id);
    }
    let mut wrappers = dom.wrappers.borrow_mut();
    wrappers.root_of.remove(&id);
    let empty = match wrappers.trees.get_mut(&root) {
        Some(tree) => {
            tree.members.remove(&id);
            tree.members.is_empty()
        }
        None => true,
    };
    if empty {
        wrappers.trees.remove(&root);
    }
    empty
}

/// After a change, puts every wrapped node under each of `moved` (the nodes the change took
/// out of one tree or put into another) in its new tree's group, and frees a detached tree
/// the change left without a wrapped node: nothing can reach it any more.
pub(crate) fn settle<'s, R: Runtime>(s: &mut R::Scope<'s>, moved: &[NodeId]) -> JsResult<()> {
    let dom = dom::<R>(s)?;
    let mut left = Vec::new();
    for &node in moved {
        let (root, below) = read::<R, _>(s, |doc| (tree_root(doc, node), subtree(doc, node)))?;
        let wrapped: Vec<(NodeId, NodeId)> = {
            let wrappers = dom.wrappers.borrow();
            below
                .iter()
                .filter_map(|id| wrappers.root_of.get(id).map(|&old| (*id, old)))
                .filter(|&(_, old)| old != root)
                .collect()
        };
        // the handles first: out of its old group, a wrapper may have no other holder
        let wrapped: Vec<_> = wrapped
            .into_iter()
            .map(|(id, old)| (id, old, wrapper::<R>(s, dom, id)))
            .collect();
        // and the group they go to, made before any leaves its old one: making it can fail
        // (a termination), and then every wrapper is still in a group with its tree
        if wrapped.iter().any(|(_, _, object)| object.is_some()) {
            group::<R>(s, dom, root)?;
        }
        for (id, old, object) in wrapped {
            if leave::<R>(s, dom, old, id) {
                left.push(old);
            }
            match object {
                Some(object) => join::<R>(s, dom, root, id, object)?,
                None => {
                    dom.wrappers.borrow_mut().by_node.remove(&id);
                }
            }
        }
        if !dom.wrappers.borrow().trees.contains_key(&root) {
            left.push(root);
        }
    }
    for root in left {
        if !dom.wrappers.borrow().trees.contains_key(&root) {
            free::<R>(s, dom, root)?;
        }
    }
    // every change the bindings make ends here, so the custom element callbacks run once
    // the tree is in place
    crate::custom::tree_changed::<R>(s, moved)
}

/// Frees the trees whose group was collected since the last change.
fn free_collected<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    let dom = dom::<R>(s)?;
    // a document the host holds: keep the lists for the next write, which this one is not
    if dom.doc.write().is_none() {
        return Ok(());
    }
    let roots = match dom.collected.try_borrow_mut() {
        Ok(mut roots) => mem::take(&mut *roots),
        Err(_) => return Ok(()),
    };
    if !dom.pinned.borrow().is_empty() {
        let released = read::<R, _>(s, |doc| doc.pins_released())?;
        if released != dom.pins_released.replace(released) {
            let pinned = mem::take(&mut *dom.pinned.borrow_mut());
            for root in pinned {
                free::<R>(s, dom, root)?;
            }
        }
    }
    for root in roots {
        let gone = {
            let wrappers = dom.wrappers.borrow();
            match wrappers.trees.get(&root) {
                Some(tree) => s.weak_value(&tree.group).is_none(),
                None => true,
            }
        };
        if !gone {
            continue;
        }
        {
            let mut wrappers = dom.wrappers.borrow_mut();
            if let Some(tree) = wrappers.trees.remove(&root) {
                for member in tree.members {
                    wrappers.root_of.remove(&member);
                    wrappers.by_node.remove(&member);
                }
            }
        }
        free::<R>(s, dom, root)?;
    }
    Ok(())
}

/// Frees the tree under `root` when nothing can reach it: `root` is no node's child, not the
/// document, not a shadow root, and no node in the tree has a live wrapper. Checked against
/// the document, not the groups, so a tree the host changed outside the bindings is kept.
fn free<'s, R: Runtime>(s: &mut R::Scope<'s>, dom: &DomData<R>, root: NodeId) -> JsResult<()> {
    let nodes = read::<R, _>(s, |doc| {
        let detached = doc.has_node(root)
            && doc.parent(root).is_none()
            && doc.shadow_host(root).is_none()
            && root != doc.root()
            && matches!(
                doc.node_type(root),
                NodeType::ElementNode | NodeType::TextNode | NodeType::CommentNode | NodeType::DocTypeNode
            );
        detached.then(|| subtree(doc, root))
    })?;
    let Some(nodes) = nodes else {
        return Ok(());
    };
    for &id in &nodes {
        if wrapper::<R>(s, dom, id).is_some() {
            return Ok(());
        }
    }
    // a script that removed its own element still reads it as `document.currentScript`: tried
    // again at the next change
    if dom
        .running_scripts
        .borrow()
        .iter()
        .flatten()
        .any(|id| nodes.contains(id))
    {
        dom.collected.borrow_mut().push(root);
        return Ok(());
    }
    if !write_now::<R, _>(s, |doc| doc.free_tree(root))? {
        let mut pinned = dom.pinned.borrow_mut();
        if !pinned.contains(&root) {
            pinned.push(root);
        }
        return Ok(());
    }
    crate::image::freed(dom, &nodes);
    dom.custom.freed(&nodes);
    // the entries of dead wrappers and groups: a tree's members are all below its root, so
    // the freed nodes cover them
    let mut wrappers = dom.wrappers.borrow_mut();
    for id in &nodes {
        wrappers.by_node.remove(id);
        wrappers.root_of.remove(id);
        wrappers.trees.remove(id);
    }
    Ok(())
}

/// [`wrap`], with `None` as `null`.
pub(crate) fn wrap_opt<'s, R: Runtime>(s: &mut R::Scope<'s>, id: Option<NodeId>) -> JsResult<Option<R::Object<'s>>> {
    id.map(|id| wrap::<R>(s, id)).transpose()
}

/// The node `object` wraps, or a `TypeError` naming `what` when it wraps none.
pub(crate) fn node_of<'s, R: Runtime>(s: &mut R::Scope<'s>, object: R::Object<'s>, what: &str) -> JsResult<NodeId> {
    match s.unwrap::<Node>(object) {
        Some(data) => Ok(data.id()),
        None => Err(s.throw_error(ErrorKind::TypeError, &format!("{what} is not a Node"))),
    }
}
