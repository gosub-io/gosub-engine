//! The DOM's mutation algorithms (DOM 4.2.3): which insertions the DOM allows, and where a node
//! goes. Written over `Document`, so every client of the document gets the same checks; a
//! binding turns a [`MutationError`] into the `DOMException` the spec names.
//!
//! `Document::attach` only keeps the tree a tree. The DOM's rules (what a document may hold,
//! which error comes first) are checked here, before it is called.

use crate::document::selectedness;
use crate::node::HTML_NAMESPACE;
use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_interface::node::NodeType;
use gosub_shared::attributes::Attributes;
use gosub_shared::byte_stream::Location;
use gosub_shared::dom_string::DomString;
use gosub_shared::node::NodeId;

/// Why a mutation was refused: the `DOMException` name, and a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationError {
    HierarchyRequest(&'static str),
    NotFound(&'static str),
    InvalidCharacter(&'static str),
    Syntax(&'static str),
    Namespace(&'static str),
}

/// Whether `node` is `of` or one of its host-including ancestors (DOM 4.2.2): parents, and
/// from a shadow root or template contents on to its host.
fn is_host_including_inclusive_ancestor<C: HasDocument>(doc: &C::Document, node: NodeId, of: NodeId) -> bool {
    // a node with no children, no shadow tree, and no template contents that are `of` or hold
    // anything, is only its own ancestor
    if node != of
        && doc.children(node).is_empty()
        && doc.shadow_root(node).is_none()
        && doc
            .template_contents(node)
            .is_none_or(|contents| contents != of && doc.children(contents).is_empty())
    {
        return false;
    }
    let mut at = Some(of);
    while let Some(current) = at {
        if current == node {
            return true;
        }
        at = doc.parent(current).or_else(|| doc.fragment_host(current));
    }
    false
}

/// Whether `node` is an HTML `select` or has one among its ancestors.
fn in_select<C: HasDocument>(doc: &C::Document, node: NodeId) -> bool {
    let mut at = Some(node);
    while let Some(current) = at {
        if selectedness::is_html::<C>(doc, current, "select") {
            return true;
        }
        at = doc.parent(current);
    }
    false
}

fn index_of<C: HasDocument>(doc: &C::Document, parent: NodeId, child: NodeId) -> Option<usize> {
    doc.children(parent).iter().position(|&c| c == child)
}

/// How many element children fragment `fragment` has, for inserting it into a document (DOM 4.2.3
/// step 6): a text child, or more than one element, is refused there.
fn fragment_elements<C: HasDocument>(doc: &C::Document, fragment: NodeId) -> Result<usize, MutationError> {
    let mut elements = 0;
    for &c in doc.children(fragment) {
        match doc.node_type(c) {
            NodeType::TextNode => {
                return Err(MutationError::HierarchyRequest("a document cannot have a text child"));
            }
            NodeType::ElementNode => elements += 1,
            _ => {}
        }
    }
    if elements > 1 {
        return Err(MutationError::HierarchyRequest(
            "a document has one element, after its doctype",
        ));
    }
    Ok(elements)
}

/// The checks every insertion and replacement shares, steps 1 to 5 of "ensure pre-insert
/// validity": parent and node kinds, cycles, and `child` being a child of `parent`.
fn check_kinds<C: HasDocument>(
    doc: &C::Document,
    node: NodeId,
    parent: NodeId,
    child: Option<NodeId>,
) -> Result<(), MutationError> {
    // not a DOM step: an id the document does not hold reads as a document node, and would
    // be detached before attach refuses it
    if !doc.contains(node) || !doc.contains(parent) {
        return Err(MutationError::NotFound("the node is not in the document"));
    }
    let parent_type = doc.node_type(parent);
    if !matches!(
        parent_type,
        NodeType::DocumentNode | NodeType::ElementNode | NodeType::ShadowRootNode | NodeType::DocumentFragmentNode
    ) {
        return Err(MutationError::HierarchyRequest("the parent cannot have children"));
    }
    if is_host_including_inclusive_ancestor::<C>(doc, node, parent) {
        return Err(MutationError::HierarchyRequest("the node is an ancestor of the parent"));
    }
    if child.is_some_and(|child| doc.parent(child) != Some(parent)) {
        return Err(MutationError::NotFound("the child is not a child of the parent"));
    }
    match doc.node_type(node) {
        // a ShadowRoot is a DocumentFragment, but it is never inserted: script cannot reach one
        NodeType::DocumentNode | NodeType::ShadowRootNode => {
            Err(MutationError::HierarchyRequest("the node cannot be inserted"))
        }
        // the DOM never puts a doctype in a fragment, but the store's own attach can
        NodeType::DocumentFragmentNode
            if doc
                .children(node)
                .iter()
                .any(|&c| doc.node_type(c) == NodeType::DocTypeNode) =>
        {
            Err(MutationError::HierarchyRequest(
                "only a document can have a doctype child",
            ))
        }
        NodeType::TextNode if parent_type == NodeType::DocumentNode => {
            Err(MutationError::HierarchyRequest("a document cannot have a text child"))
        }
        NodeType::DocTypeNode if parent_type != NodeType::DocumentNode => Err(MutationError::HierarchyRequest(
            "only a document can have a doctype child",
        )),
        _ => Ok(()),
    }
}

/// "Ensure pre-insert validity" of `node` into `parent` before `child` (DOM 4.2.3).
pub fn ensure_pre_insert_validity<C: HasDocument>(
    doc: &C::Document,
    node: NodeId,
    parent: NodeId,
    child: Option<NodeId>,
) -> Result<(), MutationError> {
    check_kinds::<C>(doc, node, parent, child)?;
    if doc.node_type(parent) != NodeType::DocumentNode {
        return Ok(());
    }

    let children = doc.children(parent);
    let at = child.and_then(|child| index_of::<C>(doc, parent, child));
    let is = |id: NodeId, kind: NodeType| doc.node_type(id) == kind;
    match doc.node_type(node) {
        NodeType::DocumentFragmentNode => {
            if fragment_elements::<C>(doc, node)? == 1 {
                let has_element = children.iter().any(|&c| is(c, NodeType::ElementNode));
                let doctype_from_child =
                    at.is_some_and(|at| children[at..].iter().any(|&c| is(c, NodeType::DocTypeNode)));
                if has_element || doctype_from_child {
                    return Err(MutationError::HierarchyRequest(
                        "a document has one element, after its doctype",
                    ));
                }
            }
        }
        NodeType::ElementNode => {
            let has_element = children.iter().any(|&c| is(c, NodeType::ElementNode));
            let doctype_from_child = at.is_some_and(|at| children[at..].iter().any(|&c| is(c, NodeType::DocTypeNode)));
            if has_element || doctype_from_child {
                return Err(MutationError::HierarchyRequest(
                    "a document has one element, after its doctype",
                ));
            }
        }
        NodeType::DocTypeNode => {
            let has_doctype = children.iter().any(|&c| is(c, NodeType::DocTypeNode));
            let element_before = match at {
                Some(at) => children[..at].iter().any(|&c| is(c, NodeType::ElementNode)),
                None => children.iter().any(|&c| is(c, NodeType::ElementNode)),
            };
            if has_doctype || element_before {
                return Err(MutationError::HierarchyRequest(
                    "a document has one doctype, before its element",
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

/// Inserts `node` into `parent` before `child` (last when `None`), once the checks passed. A
/// DocumentFragment inserts its children instead, in order, and is left empty (DOM 4.2.3,
/// "insert").
fn insert<C: HasDocument>(
    doc: &mut C::Document,
    node: NodeId,
    parent: NodeId,
    child: Option<NodeId>,
) -> Result<(), MutationError> {
    if doc.node_type(node) == NodeType::DocumentFragmentNode {
        let nodes = doc.children(node).to_vec();
        // all out of the fragment before any goes in; from the last, which a child list gives
        // up without moving the others
        for &n in nodes.iter().rev() {
            doc.detach(n);
        }
        let mut position = child.and_then(|child| index_of::<C>(doc, parent, child));
        for n in nodes {
            doc.attach(n, parent, position)
                .map_err(|_| MutationError::HierarchyRequest("the node cannot be inserted there"))?;
            position = position.map(|at| at + 1);
        }
        return Ok(());
    }
    // out of its old place first, so the position is counted without it
    if doc.parent(node).is_some() {
        doc.detach(node);
    }
    let position = child.and_then(|child| index_of::<C>(doc, parent, child));
    doc.attach(node, parent, position)
        .map_err(|_| MutationError::HierarchyRequest("the node cannot be inserted there"))
}

/// "Pre-insert" `node` into `parent` before `child` (DOM 4.2.3). Returns the node.
pub fn pre_insert<C: HasDocument>(
    doc: &mut C::Document,
    node: NodeId,
    parent: NodeId,
    child: Option<NodeId>,
) -> Result<NodeId, MutationError> {
    ensure_pre_insert_validity::<C>(doc, node, parent, child)?;
    let reference = if child == Some(node) {
        doc.next_sibling(node)
    } else {
        child
    };
    insert::<C>(doc, node, parent, reference)?;
    Ok(node)
}

/// "Replace" `child` with `node` within `parent` (DOM 4.2.3). Returns `child`.
pub fn replace<C: HasDocument>(
    doc: &mut C::Document,
    child: NodeId,
    node: NodeId,
    parent: NodeId,
) -> Result<NodeId, MutationError> {
    check_kinds::<C>(doc, node, parent, Some(child))?;
    if doc.node_type(parent) == NodeType::DocumentNode {
        let children = doc.children(parent);
        let at = index_of::<C>(doc, parent, child).unwrap_or(children.len());
        let is = |id: NodeId, kind: NodeType| doc.node_type(id) == kind;
        let other = |kind: NodeType| children.iter().any(|&c| c != child && is(c, kind));
        match doc.node_type(node) {
            NodeType::DocumentFragmentNode => {
                if fragment_elements::<C>(doc, node)? == 1 {
                    let doctype_after = children[at..].iter().skip(1).any(|&c| is(c, NodeType::DocTypeNode));
                    if other(NodeType::ElementNode) || doctype_after {
                        return Err(MutationError::HierarchyRequest(
                            "a document has one element, after its doctype",
                        ));
                    }
                }
            }
            NodeType::ElementNode => {
                let doctype_after = children[at..].iter().skip(1).any(|&c| is(c, NodeType::DocTypeNode));
                if other(NodeType::ElementNode) || doctype_after {
                    return Err(MutationError::HierarchyRequest(
                        "a document has one element, after its doctype",
                    ));
                }
            }
            NodeType::DocTypeNode => {
                let element_before = children[..at].iter().any(|&c| is(c, NodeType::ElementNode));
                if other(NodeType::DocTypeNode) || element_before {
                    return Err(MutationError::HierarchyRequest(
                        "a document has one doctype, before its element",
                    ));
                }
            }
            _ => {}
        }
    }

    let mut reference = doc.next_sibling(child);
    if reference == Some(node) {
        reference = doc.next_sibling(node);
    }
    // `node` is adopted, out of where it was, before `child` goes: a removed option's
    // selectedness depends on which options are still there when it leaves
    if node != child {
        doc.detach(node);
    }
    doc.detach(child);
    insert::<C>(doc, node, parent, reference)?;
    Ok(child)
}

/// "Pre-remove" `child` from `parent` (DOM 4.2.3). Returns the child. The child stays in the
/// document, detached, with its subtree.
pub fn pre_remove<C: HasDocument>(
    doc: &mut C::Document,
    child: NodeId,
    parent: NodeId,
) -> Result<NodeId, MutationError> {
    if doc.parent(child) != Some(parent) {
        return Err(MutationError::NotFound("the node is not a child of this node"));
    }
    doc.detach(child);
    Ok(child)
}

/// "String replace all" (DOM 4.2.3): `parent`'s children are taken out, and a text node with
/// `data` goes in unless `data` is empty.
pub fn replace_all_with_text<C: HasDocument>(doc: &mut C::Document, parent: NodeId, data: impl Into<DomString>) {
    let data = data.into();
    let text = (!data.is_empty()).then(|| doc.create_text(data, Location::default()));
    replace_all::<C>(doc, parent, text.as_slice());
}

/// "Replace all" (DOM 4.2.3): `parent`'s children are taken out, and `nodes` go in, in order.
/// The nodes are new ones, not in the tree, that an element or fragment may hold: nothing is
/// checked.
pub fn replace_all<C: HasDocument>(doc: &mut C::Document, parent: NodeId, nodes: &[NodeId]) {
    let children = doc.children(parent).to_vec();
    // DOM 4.2.3 removes them in tree order. That order shows only under a select: a removed
    // option runs the selectedness steps on the select it leaves, which read the options still
    // there. Anywhere else the children go from the last, which a child list gives up without
    // moving the others; from the first, clearing a wide element would be quadratic (as clearing
    // a wide select still is).
    if in_select::<C>(doc, parent) {
        for child in children {
            doc.detach(child);
        }
    } else {
        for child in children.into_iter().rev() {
            doc.detach(child);
        }
    }
    for &node in nodes {
        // a new node under an element or fragment: nothing to refuse
        let _ = doc.attach(node, parent, None);
    }
}

/// `replaceChildren` (DOM 4.2.6): "ensure pre-insert validity" of `node` into `parent` with
/// `parent`'s children excluded, then "replace all" with it. A fragment's children go in, and
/// the fragment is left empty.
pub fn replace_children<C: HasDocument>(
    doc: &mut C::Document,
    parent: NodeId,
    node: NodeId,
) -> Result<(), MutationError> {
    check_kinds::<C>(doc, node, parent, None)?;
    // with every child excluded, what is left of the document's checks is the fragment's own
    // text and element count
    if doc.node_type(parent) == NodeType::DocumentNode && doc.node_type(node) == NodeType::DocumentFragmentNode {
        fragment_elements::<C>(doc, node)?;
    }
    let nodes = if doc.node_type(node) == NodeType::DocumentFragmentNode {
        doc.children(node).to_vec()
    } else {
        vec![node]
    };
    // out of where they are first, as replace_all takes new nodes
    for &n in nodes.iter().rev() {
        if doc.parent(n).is_some() {
            doc.detach(n);
        }
    }
    replace_all::<C>(doc, parent, &nodes);
    Ok(())
}

/// "createElement" (DOM 4.5) in an HTML document: an HTML element named `local_name` in ASCII
/// lower case, not in the tree.
pub fn create_html_element<C: HasDocument>(doc: &mut C::Document, local_name: &str) -> Result<NodeId, MutationError> {
    if !is_valid_element_local_name(local_name) {
        return Err(MutationError::InvalidCharacter("not a valid element name"));
    }
    let mut local_name = local_name.to_owned();
    local_name.make_ascii_lowercase();
    Ok(doc.create_element(
        &local_name,
        Some(HTML_NAMESPACE),
        Attributes::new(),
        Location::default(),
    ))
}

/// "createElementNS" (DOM 4.5): an element in `namespace` named `qualified_name`, not in the
/// tree. The document keeps no prefix, so `svg:rect` is a `rect`, and holds no element in no
/// namespace: `None` and `""` give one in the HTML namespace.
pub fn create_element_ns<C: HasDocument>(
    doc: &mut C::Document,
    namespace: Option<&str>,
    qualified_name: &str,
) -> Result<NodeId, MutationError> {
    let namespace = namespace.filter(|namespace| !namespace.is_empty());
    let (prefix, local_name) = match qualified_name.split_once(':') {
        Some((prefix, local_name)) => (Some(prefix), local_name),
        None => (None, qualified_name),
    };
    if prefix.is_some_and(str::is_empty) || !is_valid_element_local_name(local_name) {
        return Err(MutationError::InvalidCharacter("not a valid element name"));
    }
    if prefix.is_some() && namespace.is_none() {
        return Err(MutationError::Namespace("a prefixed name needs a namespace"));
    }
    Ok(doc.create_element(local_name, namespace, Attributes::new(), Location::default()))
}

/// Whether `name` is a "valid element local name" (DOM 4.5, as `createElement` checks it).
pub fn is_valid_element_local_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_ascii_alphabetic() {
        return !name.contains(|c: char| c.is_ascii_whitespace() || matches!(c, '\0' | '/' | '>'));
    }
    if !(first == ':' || first == '_' || first >= '\u{80}') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':' | '_') || c >= '\u{80}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::builder::DocumentBuilderImpl;
    use crate::document::document_impl::DocumentImpl;
    use crate::parser::Html5Parser;
    use gosub_css3::system::Css3System;
    use gosub_interface::config::ModuleConfiguration;
    use gosub_interface::node::{ShadowRootInit, ShadowRootMode};

    #[derive(Clone, Debug, PartialEq)]
    struct Config;

    impl ModuleConfiguration for Config {
        type CssSystem = Css3System;
        type Document = DocumentImpl<Self>;
        type HtmlParser = Html5Parser<'static, Self>;
    }

    type Doc = DocumentImpl<Config>;

    const ELEMENT_RULE: MutationError =
        MutationError::HierarchyRequest("a document has one element, after its doctype");
    const DOCTYPE_RULE: MutationError =
        MutationError::HierarchyRequest("a document has one doctype, before its element");

    fn empty() -> Doc {
        DocumentBuilderImpl::new_document::<Config>(None)
    }

    fn element(doc: &mut Doc, name: &str) -> NodeId {
        doc.create_element(name, Some(HTML_NAMESPACE), Attributes::new(), Location::default())
    }

    fn doctype(doc: &mut Doc) -> NodeId {
        doc.create_doctype("html", None, None, Location::default())
    }

    fn comment(doc: &mut Doc) -> NodeId {
        doc.create_comment("c", Location::default())
    }

    fn append(doc: &mut Doc, node: NodeId, parent: NodeId) -> NodeId {
        doc.attach(node, parent, None).expect("a plain append");
        node
    }

    /// A document with `<html>` that hosts a shadow root holding a `<div>`.
    fn shadow_tree(doc: &mut Doc) -> (NodeId, NodeId, NodeId) {
        let root = doc.root();
        let host = element(doc, "div");
        append(doc, host, root);
        let shadow = doc
            .attach_shadow_root(host, ShadowRootInit::new(ShadowRootMode::Open), Location::default())
            .expect("div can host a shadow root");
        let inner = element(doc, "span");
        append(doc, inner, shadow);
        (host, shadow, inner)
    }

    #[test]
    fn an_element_cannot_go_before_the_doctype_of_a_document_without_an_element() {
        let mut doc = empty();
        let root = doc.root();
        let dt = doctype(&mut doc);
        append(&mut doc, dt, root);
        let html = element(&mut doc, "html");
        assert_eq!(pre_insert::<Config>(&mut doc, html, root, Some(dt)), Err(ELEMENT_RULE));

        // a comment after the doctype: the doctype still follows the child
        let mut doc = empty();
        let root = doc.root();
        let first = comment(&mut doc);
        append(&mut doc, first, root);
        let dt = doctype(&mut doc);
        append(&mut doc, dt, root);
        let html = element(&mut doc, "html");
        assert_eq!(
            pre_insert::<Config>(&mut doc, html, root, Some(first)),
            Err(ELEMENT_RULE)
        );
        assert_eq!(pre_insert::<Config>(&mut doc, html, root, None), Ok(html));
    }

    #[test]
    fn a_doctype_cannot_go_after_the_element_of_a_document_without_a_doctype() {
        let mut doc = empty();
        let root = doc.root();
        let html = element(&mut doc, "html");
        append(&mut doc, html, root);
        let last = comment(&mut doc);
        append(&mut doc, last, root);
        let dt = doctype(&mut doc);
        assert_eq!(pre_insert::<Config>(&mut doc, dt, root, Some(last)), Err(DOCTYPE_RULE));
        assert_eq!(pre_insert::<Config>(&mut doc, dt, root, Some(html)), Ok(dt));
    }

    #[test]
    fn replacing_with_an_element_refuses_a_doctype_after_the_replaced_child() {
        let mut doc = empty();
        let root = doc.root();
        let first = comment(&mut doc);
        append(&mut doc, first, root);
        let dt = doctype(&mut doc);
        append(&mut doc, dt, root);
        let html = element(&mut doc, "html");
        assert_eq!(replace::<Config>(&mut doc, first, html, root), Err(ELEMENT_RULE));
        assert_eq!(doc.children(root), &[first, dt]);

        // the doctype itself is replaced, so nothing follows
        assert_eq!(replace::<Config>(&mut doc, dt, html, root), Ok(dt));
        assert_eq!(doc.children(root), &[first, html]);
    }

    #[test]
    fn replacing_with_a_doctype_refuses_an_element_before_the_replaced_child() {
        let mut doc = empty();
        let root = doc.root();
        let html = element(&mut doc, "html");
        append(&mut doc, html, root);
        let last = comment(&mut doc);
        append(&mut doc, last, root);
        let dt = doctype(&mut doc);
        assert_eq!(replace::<Config>(&mut doc, last, dt, root), Err(DOCTYPE_RULE));
        assert_eq!(doc.children(root), &[html, last]);
    }

    #[test]
    fn a_host_cannot_go_into_its_own_shadow_tree() {
        let mut doc = empty();
        let (host, shadow, inner) = shadow_tree(&mut doc);
        let refused = Err(MutationError::HierarchyRequest("the node is an ancestor of the parent"));
        assert_eq!(pre_insert::<Config>(&mut doc, host, inner, None), refused);
        assert_eq!(pre_insert::<Config>(&mut doc, host, shadow, None), refused);
        assert_eq!(doc.parent(host), Some(doc.root()));
    }

    // Pins a known deviation: DOM 4.2.3 inserts a DocumentFragment's children, and a
    // ShadowRoot is one; here it is refused until the document has a fragment node kind.
    #[test]
    fn a_shadow_root_cannot_be_inserted_but_takes_children() {
        let mut doc = empty();
        let (host, shadow, inner) = shadow_tree(&mut doc);
        let other = element(&mut doc, "p");
        append(&mut doc, other, host);
        assert_eq!(
            pre_insert::<Config>(&mut doc, shadow, other, None),
            Err(MutationError::HierarchyRequest("the node cannot be inserted"))
        );
        assert_eq!(doc.shadow_host(shadow), Some(host));

        assert_eq!(pre_insert::<Config>(&mut doc, other, shadow, Some(inner)), Ok(other));
        assert_eq!(doc.children(shadow), &[other, inner]);
    }

    #[test]
    fn replacing_with_the_next_sibling_keeps_the_rest_in_order() {
        let mut doc = empty();
        let root = doc.root();
        let parent = element(&mut doc, "div");
        append(&mut doc, parent, root);
        let x = element(&mut doc, "i");
        let y = element(&mut doc, "b");
        let z = element(&mut doc, "u");
        for node in [x, y, z] {
            append(&mut doc, node, parent);
        }
        assert_eq!(replace::<Config>(&mut doc, x, y, parent), Ok(x));
        assert_eq!(doc.children(parent), &[y, z]);
        assert_eq!(doc.parent(x), None);
    }

    #[test]
    fn an_ancestor_is_refused_before_a_child_of_another_parent() {
        let mut doc = empty();
        let root = doc.root();
        let a = element(&mut doc, "div");
        append(&mut doc, a, root);
        let b = element(&mut doc, "p");
        append(&mut doc, b, a);
        let elsewhere = element(&mut doc, "span");
        append(&mut doc, elsewhere, a);
        let refused = Err(MutationError::HierarchyRequest("the node is an ancestor of the parent"));
        assert_eq!(pre_insert::<Config>(&mut doc, a, b, Some(elsewhere)), refused);
        assert_eq!(replace::<Config>(&mut doc, elsewhere, a, b), refused);
    }

    #[test]
    fn an_id_the_document_does_not_hold_changes_nothing() {
        let mut doc = empty();
        let root = doc.root();
        let parent = element(&mut doc, "div");
        append(&mut doc, parent, root);
        let kept = comment(&mut doc);
        append(&mut doc, kept, parent);
        let gone = NodeId::from(100_000usize);
        let refused = Err(MutationError::NotFound("the node is not in the document"));
        assert_eq!(pre_insert::<Config>(&mut doc, kept, gone, None), refused);
        assert_eq!(pre_insert::<Config>(&mut doc, gone, parent, None), refused);
        assert_eq!(replace::<Config>(&mut doc, kept, gone, parent), refused);
        assert_eq!(doc.children(parent), &[kept]);
    }

    #[test]
    fn create_html_element_checks_and_lowercases_the_name() {
        let mut doc = empty();
        let Ok(div) = create_html_element::<Config>(&mut doc, "DiV\u{c9}") else {
            panic!("a valid name");
        };
        assert_eq!(doc.tag_name(div), Some("div\u{c9}"));
        assert_eq!(doc.namespace(div), Some(HTML_NAMESPACE));
        assert_eq!(doc.parent(div), None);
        assert_eq!(
            create_html_element::<Config>(&mut doc, "a b"),
            Err(MutationError::InvalidCharacter("not a valid element name"))
        );
    }

    #[test]
    fn element_local_names_follow_the_dom_rules() {
        let valid = ["a", "my-element", "A\u{b}b", "x:y", ":a", "_a", "\u{e9}t\u{e9}"];
        let invalid = ["", "a b", "a\tb", "a/b", "a>b", "a\0b", "1a", "-a", ":a b", "\u{e9} "];
        for name in valid {
            assert!(is_valid_element_local_name(name), "{name:?} is valid");
        }
        for name in invalid {
            assert!(!is_valid_element_local_name(name), "{name:?} is not valid");
        }
    }

    #[test]
    fn a_leaf_cannot_go_into_itself() {
        let mut doc = empty();
        let root = doc.root();
        let leaf = element(&mut doc, "p");
        let leaf = append(&mut doc, leaf, root);
        assert_eq!(
            pre_insert::<Config>(&mut doc, leaf, leaf, None),
            Err(MutationError::HierarchyRequest("the node is an ancestor of the parent"))
        );
        assert_eq!(doc.parent(leaf), Some(root));
    }

    #[test]
    fn clearing_a_select_removes_its_options_in_tree_order() {
        let mut doc = empty();
        let root = doc.root();
        let select = element(&mut doc, "select");
        let select = append(&mut doc, select, root);
        let options: Vec<NodeId> = (0..3)
            .map(|_| {
                let option = element(&mut doc, "option");
                append(&mut doc, option, select)
            })
            .collect();
        let selected = |doc: &Doc| options.iter().map(|&o| doc.is_option_selected(o)).collect::<Vec<_>>();
        assert_eq!(selected(&doc), [true, false, false]);
        // each option is the selected one of the select when it leaves, and keeps that
        replace_all_with_text::<Config>(&mut doc, select, "");
        assert_eq!(selected(&doc), [true, true, true]);
    }

    #[test]
    fn clearing_an_optgroup_in_a_select_removes_its_options_in_tree_order() {
        let mut doc = empty();
        let root = doc.root();
        let select = element(&mut doc, "select");
        let select = append(&mut doc, select, root);
        let group = element(&mut doc, "optgroup");
        let group = append(&mut doc, group, select);
        let options: Vec<NodeId> = (0..3)
            .map(|_| {
                let option = element(&mut doc, "option");
                append(&mut doc, option, group)
            })
            .collect();
        replace_all_with_text::<Config>(&mut doc, group, "");
        let selected: Vec<bool> = options.iter().map(|&o| doc.is_option_selected(o)).collect();
        assert_eq!(selected, [true, true, true]);
    }

    #[test]
    fn replacing_an_option_with_another_adopts_it_first() {
        let mut doc = empty();
        let root = doc.root();
        let select = element(&mut doc, "select");
        let select = append(&mut doc, select, root);
        let [a, b, c] = [0, 1, 2].map(|_| {
            let option = element(&mut doc, "option");
            append(&mut doc, option, select)
        });
        assert!(doc.is_option_selected(a));
        // `a` leaves first, so `b` is the selected one when it is removed, and keeps that
        replace::<Config>(&mut doc, b, a, select).expect("a valid replace");
        assert_eq!(doc.children(select), [a, c]);
        assert!(doc.is_option_selected(b), "the removed option");
        // a selected option that joins the list deselects the others (HTML 4.10.7)
        assert!(doc.is_option_selected(a) && !doc.is_option_selected(c));
    }

    // Both of these took seconds while the work was quadratic; linear, they take milliseconds.
    // The bound leaves room for a slow, loaded machine.
    const QUICK: std::time::Duration = std::time::Duration::from_millis(1500);

    #[test]
    fn replacing_the_children_of_a_wide_element_is_linear() {
        let mut doc = empty();
        let root = doc.root();
        let div = element(&mut doc, "div");
        let parent = append(&mut doc, div, root);
        for _ in 0..100_000 {
            let child = element(&mut doc, "p");
            append(&mut doc, child, parent);
        }
        let started = std::time::Instant::now();
        replace_all_with_text::<Config>(&mut doc, parent, "t");
        let took = started.elapsed();
        assert_eq!(doc.children(parent).len(), 1);
        assert!(took < QUICK, "took {took:?}");
    }

    #[test]
    fn appending_fresh_leaves_down_a_deep_chain_is_linear() {
        let mut doc = empty();
        let mut parent = doc.root();
        let started = std::time::Instant::now();
        for _ in 0..40_000 {
            let child = element(&mut doc, "div");
            pre_insert::<Config>(&mut doc, child, parent, None).expect("a fresh leaf goes in");
            parent = child;
        }
        let took = started.elapsed();
        assert!(took < QUICK, "took {took:?}");
    }

    /// A new `name` element appended to `parent`.
    fn child(doc: &mut Doc, name: &str, parent: NodeId) -> NodeId {
        let node = element(doc, name);
        append(doc, node, parent)
    }

    /// A fragment holding `names`, as elements, and a text node for each `#text`.
    fn fragment(doc: &mut Doc, names: &[&str]) -> (NodeId, Vec<NodeId>) {
        let fragment = doc.create_document_fragment(Location::default());
        let children = names
            .iter()
            .map(|&name| {
                let node = if name == "#text" {
                    doc.create_text("t", Location::default())
                } else {
                    element(doc, name)
                };
                append(doc, node, fragment)
            })
            .collect();
        (fragment, children)
    }

    #[test]
    fn inserting_a_fragment_inserts_its_children_in_order_and_empties_it() {
        let mut doc = empty();
        let root = doc.root();
        let body = child(&mut doc, "body", root);
        let first = child(&mut doc, "p", body);
        let last = child(&mut doc, "p", body);

        let (frag, kids) = fragment(&mut doc, &["a", "#text", "b"]);
        assert_eq!(pre_insert::<Config>(&mut doc, frag, body, Some(last)), Ok(frag));
        let expected: Vec<NodeId> = [first].into_iter().chain(kids.iter().copied()).chain([last]).collect();
        assert_eq!(doc.children(body), expected.as_slice());
        assert!(doc.children(frag).is_empty());
        assert_eq!(doc.parent(frag), None);

        let (empty_frag, _) = fragment(&mut doc, &[]);
        assert_eq!(pre_insert::<Config>(&mut doc, empty_frag, body, None), Ok(empty_frag));
        assert_eq!(doc.children(body).len(), 5);
    }

    #[test]
    fn replacing_with_a_fragment_puts_its_children_where_the_child_was() {
        let mut doc = empty();
        let root = doc.root();
        let body = child(&mut doc, "body", root);
        let a = child(&mut doc, "p", body);
        let old = child(&mut doc, "p", body);
        let c = child(&mut doc, "p", body);
        let (frag, kids) = fragment(&mut doc, &["x", "y"]);

        assert_eq!(replace::<Config>(&mut doc, old, frag, body), Ok(old));
        assert_eq!(doc.children(body), [a, kids[0], kids[1], c].as_slice());
        assert_eq!(doc.parent(old), None);
        assert!(doc.children(frag).is_empty());
    }

    #[test]
    fn a_fragment_into_a_document_follows_the_one_element_rule() {
        let mut doc = empty();
        let root = doc.root();
        let (two, _) = fragment(&mut doc, &["a", "b"]);
        assert_eq!(pre_insert::<Config>(&mut doc, two, root, None), Err(ELEMENT_RULE));
        assert_eq!(doc.children(two).len(), 2, "nothing moved");
        let (text, _) = fragment(&mut doc, &["#text"]);
        assert_eq!(
            pre_insert::<Config>(&mut doc, text, root, None),
            Err(MutationError::HierarchyRequest("a document cannot have a text child"))
        );

        let dt = {
            let n = doctype(&mut doc);
            append(&mut doc, n, root)
        };
        let (one, _) = fragment(&mut doc, &["html"]);
        assert_eq!(
            pre_insert::<Config>(&mut doc, one, root, Some(dt)),
            Err(ELEMENT_RULE),
            "before the doctype"
        );
        assert_eq!(pre_insert::<Config>(&mut doc, one, root, None), Ok(one));
        let html = doc.children(root)[1];

        let (another, _) = fragment(&mut doc, &["html"]);
        assert_eq!(pre_insert::<Config>(&mut doc, another, root, None), Err(ELEMENT_RULE));
        assert_eq!(
            replace::<Config>(&mut doc, html, another, root),
            Ok(html),
            "in the element's place"
        );
        let (after_doctype, _) = fragment(&mut doc, &["html"]);
        assert_eq!(replace::<Config>(&mut doc, dt, after_doctype, root), Err(ELEMENT_RULE));
        let (comments_only, _) = fragment(&mut doc, &[]);
        let c = {
            let n = comment(&mut doc);
            append(&mut doc, n, comments_only)
        };
        assert_eq!(
            pre_insert::<Config>(&mut doc, comments_only, root, None),
            Ok(comments_only)
        );
        assert_eq!(doc.parent(c), Some(root));
    }

    #[test]
    fn a_fragment_holding_an_ancestor_of_the_parent_is_refused() {
        let mut doc = empty();
        let (frag, kids) = fragment(&mut doc, &["div"]);
        let inner = child(&mut doc, "p", kids[0]);
        assert_eq!(
            pre_insert::<Config>(&mut doc, frag, inner, None),
            Err(MutationError::HierarchyRequest("the node is an ancestor of the parent"))
        );
        assert_eq!(doc.parent(kids[0]), Some(frag));
    }

    #[test]
    fn options_from_a_fragment_join_the_select() {
        let mut doc = empty();
        let root = doc.root();
        let select = child(&mut doc, "select", root);
        let (frag, options) = fragment(&mut doc, &["option", "option"]);
        pre_insert::<Config>(&mut doc, frag, select, None).unwrap();
        assert!(doc.is_option_selected(options[0]));
        assert!(!doc.is_option_selected(options[1]));
    }

    #[test]
    fn a_fragment_holding_a_doctype_is_refused_before_anything_moves() {
        let mut doc = empty();
        let root = doc.root();
        let html = child(&mut doc, "html", root);
        let (frag, kids) = fragment(&mut doc, &["p"]);
        let dt = {
            let n = doctype(&mut doc);
            append(&mut doc, n, frag)
        };
        let rule = Err(MutationError::HierarchyRequest(
            "only a document can have a doctype child",
        ));
        assert_eq!(pre_insert::<Config>(&mut doc, frag, html, None), rule);
        assert_eq!(pre_insert::<Config>(&mut doc, frag, root, None), rule);
        let body = child(&mut doc, "body", html);
        assert_eq!(replace::<Config>(&mut doc, body, frag, html), rule);
        assert_eq!(doc.children(frag), [kids[0], dt].as_slice());
        assert_eq!(doc.parent(body), Some(html));
    }
}
