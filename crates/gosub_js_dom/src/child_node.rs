//! The members of the `ParentNode` and `ChildNode` mixins (DOM 4.2.6, 4.2.8) that insert
//! `(Node or DOMString)...`: `prepend`, `append` and `replaceChildren` of `Document`,
//! `DocumentFragment` and `Element`; `before`, `after` and `replaceWith` of `Element`,
//! `CharacterData` and `DocumentType`.

use gosub_html5::document::mutation::MutationError;
use gosub_interface::node::NodeType;
use gosub_js::{DomString, JsResult, Runtime, Scope};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_shared::node::NodeId;

use crate::node::Node;
use crate::realm::{held, read, settle, throw_dom_error, write};
use crate::tree::DomTree;

/// One argument: a node, or a string that becomes a new `Text`.
enum Item {
    Node(NodeId),
    Text(DomString),
}

/// Makes the node to insert from the arguments, when the steps get to it.
type Convert<'a> = dyn FnMut(&mut dyn DomTree) -> Result<NodeId, MutationError> + 'a;

/// The arguments as the IDL union reads them: a `Node` wrapper is its node, any other value
/// is converted to a string.
fn items<'s, R: Runtime>(s: &mut R::Scope<'s>, values: Vec<R::Value<'s>>) -> JsResult<Vec<Item>> {
    let mut items = Vec::with_capacity(values.len());
    for value in values {
        let node = s
            .as_object(value)
            .and_then(|object| s.unwrap::<Node>(object).map(|data| data.id()));
        items.push(match node {
            Some(id) => Item::Node(id),
            None => Item::Text(s.to_dom_string(value)?),
        });
    }
    Ok(items)
}

/// The nodes the arguments move: each node, or a fragment's children, which go without it.
fn moved(doc: &dyn DomTree, nodes: &[NodeId]) -> Vec<NodeId> {
    let mut moved = Vec::new();
    for &id in nodes {
        match doc.node_type(id) {
            NodeType::DocumentFragmentNode | NodeType::ShadowRootNode => moved.extend_from_slice(doc.children(id)),
            _ => moved.push(id),
        }
    }
    moved
}

/// What "convert nodes into a node" made: text nodes for the strings, and a fragment for more
/// than one argument.
#[derive(Default)]
struct Made {
    texts: Vec<NodeId>,
    fragment: Option<NodeId>,
}

/// "Convert nodes into a node" (DOM 4.2.6), with `document` as the node document of what it
/// makes: one argument is that node, more go into a new fragment, in order. What it makes goes
/// into `made`, so it is settled even when an insertion fails.
fn convert(
    doc: &mut dyn DomTree,
    document: NodeId,
    items: Vec<Item>,
    made: &mut Made,
) -> Result<NodeId, MutationError> {
    let mut nodes = Vec::with_capacity(items.len());
    for item in items {
        nodes.push(match item {
            Item::Node(id) => id,
            Item::Text(data) => {
                let text = doc.create_text(document, data);
                made.texts.push(text);
                text
            }
        });
    }
    if let [node] = nodes[..] {
        return Ok(node);
    }
    let fragment = doc.create_document_fragment(document);
    made.fragment = Some(fragment);
    for node in nodes {
        doc.pre_insert(node, fragment, None)?;
    }
    Ok(fragment)
}

/// Runs the steps `f` of a member that inserts `values` relative to `this`. `f` gets the
/// nodes among the arguments, to find the place, and makes the node to insert through the
/// [`Convert`] it is given; it returns the nodes it took out. Then the wrappers of what moved
/// are regrouped, what was made and left empty is freed, and the scripts the insertion
/// connected start, as with `appendChild`.
fn insert<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    this: NodeId,
    values: Vec<R::Value<'s>>,
    f: impl FnOnce(&mut dyn DomTree, &[NodeId], &mut Convert<'_>) -> Result<Vec<NodeId>, MutationError>,
) -> JsResult<()> {
    held::<R>(s, this)?;
    let items = items::<R>(s, values)?;
    let nodes: Vec<NodeId> = items
        .iter()
        .filter_map(|item| match item {
            Item::Node(id) => Some(*id),
            Item::Text(_) => None,
        })
        .collect();
    let moved = read::<R, _>(s, |doc| moved(doc, &nodes))?;
    let mut made = Made::default();
    let done = write::<R, _>(s, |doc| {
        let document = doc.owner_document(this);
        let mut items = Some(items);
        let mut convert = |doc: &mut dyn DomTree| convert(doc, document, items.take().unwrap_or_default(), &mut made);
        let done = f(doc, &nodes, &mut convert);
        // no script saw the fragment, and `settle` frees no fragment: free it here once empty
        if let Some(fragment) = made.fragment {
            if doc.children(fragment).is_empty() && doc.free_tree(fragment) {
                made.fragment = None;
            }
        }
        done
    })?;
    let mut settled = moved.clone();
    if let Ok(left) = &done {
        settled.extend_from_slice(left);
    }
    settled.extend(made.texts);
    settled.extend(made.fragment);
    settle::<R>(s, &settled)?;
    match done {
        Ok(_) => {
            crate::form::options_inserted::<R>(s, &moved)?;
            crate::script::inserted::<R>(s, &moved)?;
            crate::image::request_in::<R>(s, &moved)
        }
        Err(error) => Err(throw_dom_error::<R>(s, error)),
    }
}

/// `prepend(...nodes)`: before the first child.
pub(crate) fn prepend<'s, R: Runtime>(s: &mut R::Scope<'s>, this: NodeId, values: Vec<R::Value<'s>>) -> JsResult<()> {
    insert::<R>(s, this, values, |doc, _, convert| {
        let node = convert(doc)?;
        let first = doc.children(this).first().copied();
        doc.pre_insert(node, this, first)?;
        Ok(Vec::new())
    })
}

/// `append(...nodes)`: after the last child.
pub(crate) fn append<'s, R: Runtime>(s: &mut R::Scope<'s>, this: NodeId, values: Vec<R::Value<'s>>) -> JsResult<()> {
    insert::<R>(s, this, values, |doc, _, convert| {
        let node = convert(doc)?;
        doc.pre_insert(node, this, None)?;
        Ok(Vec::new())
    })
}

/// `replaceChildren(...nodes)`: in place of all the children.
pub(crate) fn replace_children<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    this: NodeId,
    values: Vec<R::Value<'s>>,
) -> JsResult<()> {
    insert::<R>(s, this, values, |doc, _, convert| {
        let node = convert(doc)?;
        let former = doc.children(this).to_vec();
        doc.replace_children(this, node)?;
        Ok(former)
    })
}

/// `before(...nodes)`: before this node, or before the first of its preceding siblings that
/// is among the arguments. Nothing without a parent.
pub(crate) fn before<'s, R: Runtime>(s: &mut R::Scope<'s>, this: NodeId, values: Vec<R::Value<'s>>) -> JsResult<()> {
    insert::<R>(s, this, values, |doc, nodes, convert| {
        let Some(parent) = doc.parent(this) else {
            return Ok(Vec::new());
        };
        let mut viable = doc.previous_sibling(this);
        while let Some(sibling) = viable.filter(|sibling| nodes.contains(sibling)) {
            viable = doc.previous_sibling(sibling);
        }
        let node = convert(doc)?;
        let reference = match viable {
            Some(sibling) => doc.next_sibling(sibling),
            None => doc.children(parent).first().copied(),
        };
        doc.pre_insert(node, parent, reference)?;
        Ok(Vec::new())
    })
}

/// `after(...nodes)`: before this node's first following sibling that is not among the
/// arguments. Nothing without a parent.
pub(crate) fn after<'s, R: Runtime>(s: &mut R::Scope<'s>, this: NodeId, values: Vec<R::Value<'s>>) -> JsResult<()> {
    insert::<R>(s, this, values, |doc, nodes, convert| {
        let Some(parent) = doc.parent(this) else {
            return Ok(Vec::new());
        };
        let viable = viable_next_sibling(doc, this, nodes);
        let node = convert(doc)?;
        doc.pre_insert(node, parent, viable)?;
        Ok(Vec::new())
    })
}

/// `replaceWith(...nodes)`: in this node's place. When the arguments took this node out of
/// its parent, they go where its first following sibling not among them is. Nothing without
/// a parent.
pub(crate) fn replace_with<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    this: NodeId,
    values: Vec<R::Value<'s>>,
) -> JsResult<()> {
    insert::<R>(s, this, values, |doc, nodes, convert| {
        let Some(parent) = doc.parent(this) else {
            return Ok(Vec::new());
        };
        let viable = viable_next_sibling(doc, this, nodes);
        let node = convert(doc)?;
        if doc.parent(this) == Some(parent) {
            doc.replace_child(this, node, parent)?;
            Ok(vec![this])
        } else {
            doc.pre_insert(node, parent, viable)?;
            Ok(Vec::new())
        }
    })
}

/// The first sibling after `this` that is not among `nodes`.
fn viable_next_sibling(doc: &dyn DomTree, this: NodeId, nodes: &[NodeId]) -> Option<NodeId> {
    let mut viable = doc.next_sibling(this);
    while let Some(sibling) = viable.filter(|sibling| nodes.contains(sibling)) {
        viable = doc.next_sibling(sibling);
    }
    viable
}

/// The position of `insertAdjacentElement` and `insertAdjacentText`, matched ASCII
/// case-insensitively, or a `SyntaxError`.
pub(crate) fn adjacent_position<'s, R: Runtime>(s: &mut R::Scope<'s>, given: &DomString) -> JsResult<&'static str> {
    let given = given.to_string_lossy();
    ["beforebegin", "afterbegin", "beforeend", "afterend"]
        .into_iter()
        .find(|p| p.eq_ignore_ascii_case(&given))
        .ok_or_else(|| {
            dom_exception::throw::<R>(
                s,
                ErrorName::SyntaxError,
                "the position is not one of beforebegin, afterbegin, beforeend and afterend",
            )
        })
}

/// "Insert adjacent" (DOM 4.9): `node` before this element, as its first or last child, or
/// after it. `None` when the place needs a parent and the element has none.
pub(crate) fn insert_adjacent<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    this: NodeId,
    position: &'static str,
    node: NodeId,
) -> JsResult<Option<NodeId>> {
    let done = write::<R, _>(s, |doc| {
        let (parent, before) = match position {
            "beforebegin" => (doc.parent(this), Some(this)),
            "afterbegin" => (Some(this), doc.children(this).first().copied()),
            "beforeend" => (Some(this), None),
            _ => (doc.parent(this), doc.next_sibling(this)),
        };
        parent.map(|parent| doc.pre_insert(node, parent, before)).transpose()
    })?;
    settle::<R>(s, &[node])?;
    match done {
        Ok(inserted) => {
            if inserted.is_some() {
                crate::form::options_inserted::<R>(s, &[node])?;
                crate::script::inserted::<R>(s, &[node])?;
                crate::image::request_in::<R>(s, &[node])?;
            }
            Ok(inserted)
        }
        Err(error) => Err(throw_dom_error::<R>(s, error)),
    }
}
