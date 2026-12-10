//! The realm's DOM: its document and one wrapper per node.

use std::cell::RefCell;
use std::rc::Rc;

use gosub_interface::node::NodeType;
use gosub_js::{ErrorKind, JsResult, Runtime, Scope, TracedMap};
use gosub_js_macros::{namespace, Trace};
use gosub_shared::node::NodeId;

use crate::document::{Document, DocumentFragment};
use crate::element::{Element, HTMLElement};
use crate::node::{Comment, DocumentType, Node, NodeData, Text};
use crate::tree::DomTree;

/// The document a realm's scripts see.
pub type DocHandle = Rc<RefCell<dyn DomTree>>;

/// What the realm keeps for its DOM. Namespace data, so the realm keeps it for as long as it
/// lives and every member reaches it from any receiver; the namespace object itself is never
/// put on the global.
#[derive(Trace)]
pub struct DomData<R: Runtime> {
    #[trace(skip)]
    doc: DocHandle,
    /// One wrapper per node, made on first use, so that `a.parentNode === b` holds. Kept
    /// for the realm's life: a wrapper may carry properties a script set on it.
    wrappers: TracedMap<NodeId, R>,
}

impl<R: Runtime> DomData<R> {
    pub(crate) fn new(doc: DocHandle) -> Self {
        Self {
            doc,
            wrappers: TracedMap::new(),
        }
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

/// Runs `f` on the realm's document. No script runs while it is borrowed.
pub(crate) fn read<'s, R: Runtime, T>(s: &mut R::Scope<'s>, f: impl FnOnce(&dyn DomTree) -> T) -> JsResult<T> {
    let dom = dom::<R>(s)?;
    let doc = dom.doc.borrow();
    Ok(f(&*doc))
}

/// The wrapper of node `id`: the one made before, or a new one of the class its node type
/// says.
pub(crate) fn wrap<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<R::Object<'s>> {
    let dom = dom::<R>(s)?;
    if let Some(object) = dom.wrappers.load(s, &id).and_then(|wrapper| s.as_object(wrapper)) {
        return Ok(object);
    }

    let (node_type, html) = {
        let doc = dom.doc.borrow();
        (doc.node_type(id), doc.is_html_element(id))
    };
    let data = NodeData::new(id);
    let wrapper = match node_type {
        NodeType::DocumentNode => s.new_instance::<Document>(data),
        NodeType::DocTypeNode => s.new_instance::<DocumentType>(data),
        NodeType::TextNode => s.new_instance::<Text>(data),
        NodeType::CommentNode => s.new_instance::<Comment>(data),
        NodeType::ElementNode if html => s.new_instance::<HTMLElement>(data),
        NodeType::ElementNode => s.new_instance::<Element>(data),
        // a ShadowRoot is a DocumentFragment; the ShadowRoot interface is not bound yet
        NodeType::ShadowRootNode => s.new_instance::<DocumentFragment>(data),
    }?;
    dom.wrappers.insert(s, id, wrapper.into());
    Ok(wrapper)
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
