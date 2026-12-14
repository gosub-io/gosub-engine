//! The realm's DOM: its document and one wrapper per node.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use gosub_html5::document::mutation::MutationError;
use gosub_interface::interaction::InteractionState;
use gosub_interface::node::NodeType;
use gosub_js::{ErrorKind, JsResult, Runtime, Scope, Thrown, TracedMap};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::{namespace, Trace};
use gosub_shared::node::NodeId;

use crate::document::{Document, DocumentFragment};
use crate::element::{Element, HTMLElement, HTMLTemplateElement};
use crate::event::EventTargetData;
use crate::html_collection::{HTMLCollection, HTMLCollectionData};
use crate::node::{Comment, DocumentType, Node, NodeData, Text};
use crate::token_list::{DOMTokenList, DOMTokenListData};
use crate::tree::DomTree;

/// The document a realm's scripts see.
pub type DocHandle = Rc<RefCell<dyn DomTree>>;

/// What the user did to that document, as its selectors read it: `:hover`, `:focus` and the
/// user's `:checked`.
pub type InteractionHandle = Rc<RefCell<InteractionState>>;

/// What the realm keeps for its DOM. Namespace data, so the realm keeps it for as long as it
/// lives and every member reaches it from any receiver; the namespace object itself is never
/// put on the global.
#[derive(Trace)]
pub struct DomData<R: Runtime> {
    #[trace(skip)]
    doc: DocHandle,
    /// The state the host lent with [`lend_interaction`]; an empty one until then.
    #[trace(skip)]
    interaction: RefCell<InteractionHandle>,
    /// One wrapper per node, made on first use, so that `a.parentNode === b` holds. Kept
    /// for the realm's life: a wrapper may carry properties a script set on it.
    wrappers: TracedMap<NodeId, R>,
    /// Each element's `classList`, which is `[SameObject]`: made on first use, here rather
    /// than in every wrapper's data.
    class_lists: TracedMap<NodeId, R>,
    /// Each element's, document's and fragment's `children`, `[SameObject]` as well.
    children: TracedMap<NodeId, R>,
    /// The window's listeners: the global is not an `EventTarget` instance yet.
    pub(crate) window: EventTargetData<R>,
    /// What an event's `timeStamp` counts from.
    #[trace(skip)]
    time_origin: Instant,
}

impl<R: Runtime> DomData<R> {
    pub(crate) fn new(doc: DocHandle) -> Self {
        Self {
            doc,
            interaction: RefCell::default(),
            wrappers: TracedMap::new(),
            class_lists: TracedMap::new(),
            children: TracedMap::new(),
            window: EventTargetData::new(),
            time_origin: Instant::now(),
        }
    }

    pub(crate) fn time_origin(&self) -> Instant {
        self.time_origin
    }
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
/// host holds mutably throws an `Error` rather than panic in the callback.
pub(crate) fn read<'s, R: Runtime, T>(s: &mut R::Scope<'s>, f: impl FnOnce(&dyn DomTree) -> T) -> JsResult<T> {
    let dom = dom::<R>(s)?;
    match dom.doc.try_borrow() {
        Ok(doc) => Ok(f(&*doc)),
        Err(_) => Err(in_use::<R>(s)),
    }
}

/// Runs `f` on the realm's document, to change it. No script runs while it is borrowed. A
/// document the host holds throws an `Error` rather than panic in the callback.
pub(crate) fn write<'s, R: Runtime, T>(s: &mut R::Scope<'s>, f: impl FnOnce(&mut dyn DomTree) -> T) -> JsResult<T> {
    let dom = dom::<R>(s)?;
    match dom.doc.try_borrow_mut() {
        Ok(mut doc) => Ok(f(&mut *doc)),
        Err(_) => Err(in_use::<R>(s)),
    }
}

/// Lends the realm `state`: its selectors read it until the host lends another.
pub fn lend_interaction<'s, R: Runtime>(s: &mut R::Scope<'s>, state: InteractionHandle) -> JsResult<()> {
    let dom = dom::<R>(s)?;
    *dom.interaction.borrow_mut() = state;
    Ok(())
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

/// Element `id`'s `classList`: the one made before, or a new one.
pub(crate) fn class_list<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<R::Object<'s>> {
    let dom = dom::<R>(s)?;
    if let Some(object) = dom.class_lists.load(s, &id).and_then(|list| s.as_object(list)) {
        return Ok(object);
    }
    let list = s.new_instance::<DOMTokenList>(DOMTokenListData::new(id, "class"))?;
    dom.class_lists.insert(s, id, list.into());
    Ok(list)
}

/// Node `id`'s `children`: the collection made before, or a new one.
pub(crate) fn children<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<R::Object<'s>> {
    let dom = dom::<R>(s)?;
    if let Some(object) = dom.children.load(s, &id).and_then(|list| s.as_object(list)) {
        return Ok(object);
    }
    let list = s.new_instance::<HTMLCollection>(HTMLCollectionData::children(id))?;
    dom.children.insert(s, id, list.into());
    Ok(list)
}

/// The wrapper of node `id`: the one made before, or a new one of the class its node type
/// says. A node the document does not hold has none.
pub(crate) fn wrap<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<R::Object<'s>> {
    let dom = dom::<R>(s)?;
    if let Some(object) = dom.wrappers.load(s, &id).and_then(|wrapper| s.as_object(wrapper)) {
        return Ok(object);
    }

    // `node_type` only answers for a node the document holds, so `has_node` goes first
    let kind = read::<R, _>(s, |doc| {
        doc.has_node(id).then(|| {
            let html = doc.is_html_element(id);
            (doc.node_type(id), html, html && doc.local_name(id) == Some("template"))
        })
    })?;
    let Some((node_type, html, template)) = kind else {
        return Err(gone::<R>(s));
    };
    let data = NodeData::new(id);
    let wrapper = match node_type {
        NodeType::DocumentNode => s.new_instance::<Document>(data),
        NodeType::DocTypeNode => s.new_instance::<DocumentType>(data),
        NodeType::TextNode => s.new_instance::<Text>(data),
        NodeType::CommentNode => s.new_instance::<Comment>(data),
        NodeType::ElementNode if template => s.new_instance::<HTMLTemplateElement>(data),
        NodeType::ElementNode if html => s.new_instance::<HTMLElement>(data),
        NodeType::ElementNode => s.new_instance::<Element>(data),
        // a ShadowRoot is a DocumentFragment; the ShadowRoot interface is not bound yet
        NodeType::ShadowRootNode | NodeType::DocumentFragmentNode => s.new_instance::<DocumentFragment>(data),
    }?;
    dom.wrappers.insert(s, id, wrapper.into());
    Ok(wrapper)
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
