//! The realm's DOM: its document and one wrapper per node.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gosub_html5::document::mutation::MutationError;
use gosub_interface::node::NodeType;
use gosub_js::{ErrorKind, JsResult, Runtime, Scope, Thrown, TracedMap};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::{namespace, Trace};
use gosub_shared::node::NodeId;

use crate::dataset::{DOMStringMap, DOMStringMapData};
use crate::document::{Document, DocumentFragment};
use crate::element::{Element, HTMLElement, HTMLTemplateElement};
use crate::html_collection::{HTMLCollection, HTMLCollectionData};
use crate::html_element::{HTMLAnchorElement, HTMLInputElement, HTMLScriptElement};
use crate::node::{Comment, DocumentType, Node, NodeData, Text};
use crate::style::{CSSStyleDeclaration, CSSStyleDeclarationData};
use crate::token_list::{DOMTokenList, DOMTokenListData};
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
    /// Each element's `classList`, which is `[SameObject]`: made on first use, here rather
    /// than in every wrapper's data.
    class_lists: TracedMap<NodeId, R>,
    /// Each element's, document's and fragment's `children`, `[SameObject]` as well.
    children: TracedMap<NodeId, R>,
    /// Each element's `style` and `dataset`, `[SameObject]` as well.
    styles: TracedMap<NodeId, R>,
    datasets: TracedMap<NodeId, R>,
    /// The value and checkedness a script gave an `input`, which the attributes no longer
    /// say (HTML 4.10.5, the dirty value and dirty checkedness flags).
    #[trace(skip)]
    input_values: RefCell<HashMap<NodeId, String>>,
    #[trace(skip)]
    input_checked: RefCell<HashMap<NodeId, bool>>,
}

impl<R: Runtime> DomData<R> {
    pub(crate) fn new(doc: DocHandle) -> Self {
        Self {
            doc,
            wrappers: TracedMap::new(),
            class_lists: TracedMap::new(),
            children: TracedMap::new(),
            styles: TracedMap::new(),
            datasets: TracedMap::new(),
            input_values: RefCell::default(),
            input_checked: RefCell::default(),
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

/// The value a script set on `input` element `id`, if it set one.
pub(crate) fn input_value<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<Option<String>> {
    Ok(dom::<R>(s)?.input_values.borrow().get(&id).cloned())
}

pub(crate) fn set_input_value<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId, value: String) -> JsResult<()> {
    dom::<R>(s)?.input_values.borrow_mut().insert(id, value);
    Ok(())
}

/// The checkedness a script set on `input` element `id`, if it set one.
pub(crate) fn input_checked<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<Option<bool>> {
    Ok(dom::<R>(s)?.input_checked.borrow().get(&id).copied())
}

pub(crate) fn set_input_checked<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId, checked: bool) -> JsResult<()> {
    dom::<R>(s)?.input_checked.borrow_mut().insert(id, checked);
    Ok(())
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
            let html = doc.is_html_element(id).then(|| match doc.local_name(id) {
                Some("a") => Html::Anchor,
                Some("input") => Html::Input,
                Some("script") => Html::Script,
                Some("template") => Html::Template,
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
            Some(Html::Input) => s.new_instance::<HTMLInputElement>(data),
            Some(Html::Script) => s.new_instance::<HTMLScriptElement>(data),
            Some(Html::Template) => s.new_instance::<HTMLTemplateElement>(data),
            Some(Html::Other) => s.new_instance::<HTMLElement>(data),
            None => s.new_instance::<Element>(data),
        },
        // a ShadowRoot is a DocumentFragment; the ShadowRoot interface is not bound yet
        NodeType::ShadowRootNode | NodeType::DocumentFragmentNode => s.new_instance::<DocumentFragment>(data),
    }?;
    dom.wrappers.insert(s, id, wrapper.into());
    Ok(wrapper)
}

/// The HTML element interfaces a wrapper can have.
enum Html {
    Anchor,
    Input,
    Script,
    Template,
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
