//! Markup into a document: the fragment parsing that `innerHTML`, `outerHTML` and
//! `insertAdjacentHTML` run (HTML 13.4).
//!
//! The fragment parser builds its tree in the document it is given, under an `html` element it
//! appends to that document's root, so it cannot run on the page's document. It runs on a
//! scratch document, and the nodes it made are copied into the page's.

use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_interface::node::NodeType;
use gosub_shared::attributes::Attributes;
use gosub_shared::byte_stream::{ByteStream, Encoding, Location};
use gosub_shared::node::NodeId;

use crate::document::builder::DocumentBuilderImpl;
use crate::node::HTML_NAMESPACE;
use crate::parser::{Html5Parser, Html5ParserOptions};

/// "HTML fragment parsing algorithm" (HTML 13.4) on `markup`, with `context` as the context
/// element, or a `body` element when it is `None`. Returns the top-level nodes it made, in
/// order: new nodes of `doc`, not in the tree.
///
/// Only the context element itself is seen by the parser, not its ancestors, so a `form`
/// above it does not set the form element pointer, and the parse is in no-quirks mode
/// whatever the page's mode.
pub fn parse_fragment<C: HasDocument>(doc: &mut C::Document, context: Option<NodeId>, markup: &str) -> Vec<NodeId> {
    let mut scratch = DocumentBuilderImpl::new_document::<C>(None);
    let scratch_context = match context {
        Some(context) => scratch.create_element(
            doc.tag_name(context).unwrap_or_default(),
            doc.namespace(context),
            doc.attributes(context).cloned().unwrap_or_default(),
            Location::default(),
        ),
        None => scratch.create_element("body", Some(HTML_NAMESPACE), Attributes::new(), Location::default()),
    };
    let options = Html5ParserOptions {
        scripting_enabled: doc.scripting_enabled(),
        ..Default::default()
    };
    let mut stream = ByteStream::from_str(markup, Encoding::UTF8);
    if let Err(error) = Html5Parser::<C>::parse_fragment(
        &mut stream,
        &mut scratch,
        scratch_context,
        Some(options),
        Location::default(),
    ) {
        log::warn!("fragment parse failed: {error}");
        return Vec::new();
    }

    // the parser appends its `html` element to the scratch root; the fragment is below it
    let Some(&html) = scratch.children(scratch.root()).last() else {
        return Vec::new();
    };
    let top: Vec<NodeId> = scratch.children(html).to_vec();
    top.into_iter()
        .filter_map(|node| copy_tree::<C>(&scratch, node, doc))
        .collect()
}

/// Copies `node` of `from` and its subtree into `to`, as a tree that is not attached. `None`
/// for a node a fragment cannot hold.
fn copy_tree<C: HasDocument>(from: &C::Document, node: NodeId, to: &mut C::Document) -> Option<NodeId> {
    let root = copy_node::<C>(from, node, to)?;
    // a stack, not recursion: the parser builds trees deeper than the call stack
    let mut stack = vec![(node, root)];
    while let Some((original, copy)) = stack.pop() {
        for &child in from.children(original) {
            let Some(child_copy) = copy_node::<C>(from, child, to) else {
                continue;
            };
            // a fresh node under a fresh element: nothing to refuse
            let _ = to.attach(child_copy, copy, None);
            stack.push((child, child_copy));
        }
        // a template's children are in its contents, which the copy was made with
        if let (Some(contents), Some(contents_copy)) =
            (fragment_contents::<C>(from, original), fragment_contents::<C>(to, copy))
        {
            stack.push((contents, contents_copy));
        }
    }
    Some(root)
}

/// The contents of template `id` (HTML 4.12.3), when it is a template.
fn fragment_contents<C: HasDocument>(doc: &C::Document, id: NodeId) -> Option<NodeId> {
    doc.template_contents(id)
        .filter(|&contents| doc.node_type(contents) == NodeType::DocumentFragmentNode)
}

fn copy_node<C: HasDocument>(from: &C::Document, node: NodeId, to: &mut C::Document) -> Option<NodeId> {
    match from.node_type(node) {
        NodeType::ElementNode => {
            let copy = to.create_element(
                from.tag_name(node)?,
                from.namespace(node),
                from.attributes(node).cloned().unwrap_or_default(),
                Location::default(),
            );
            Some(copy)
        }
        NodeType::TextNode => Some(to.create_text(from.text_value(node)?, Location::default())),
        NodeType::CommentNode => Some(to.create_comment(from.comment_value(node)?, Location::default())),
        // the fragment parser makes no doctype, and builds no shadow root in a fragment
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_fragment;
    use crate::document::builder::DocumentBuilderImpl;
    use crate::document::document_impl::DocumentImpl;
    use crate::node::HTML_NAMESPACE;
    use crate::parser::Html5Parser;
    use gosub_css3::system::Css3System;
    use gosub_interface::config::ModuleConfiguration;
    use gosub_interface::document::Document;
    use gosub_shared::attributes::Attributes;
    use gosub_shared::byte_stream::Location;
    use gosub_shared::node::NodeId;

    #[derive(Clone, Debug, PartialEq)]
    struct Config;

    impl ModuleConfiguration for Config {
        type CssSystem = Css3System;
        type Document = DocumentImpl<Self>;
        type HtmlParser = Html5Parser<'static, Self>;
    }

    fn element(doc: &mut DocumentImpl<Config>, name: &str) -> NodeId {
        doc.create_element(name, Some(HTML_NAMESPACE), Attributes::new(), Location::default())
    }

    fn written(doc: &DocumentImpl<Config>, nodes: &[NodeId]) -> String {
        nodes.iter().map(|&node| doc.write_from_node(node)).collect()
    }

    #[test]
    fn the_fragment_is_made_of_new_detached_nodes_of_the_document() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let div = element(&mut doc, "div");
        let nodes = parse_fragment::<Config>(&mut doc, Some(div), "a<b id=x>b<!--c--></b>d");
        assert_eq!(written(&doc, &nodes), "a<b id=\"x\">b<!--c--></b>d");
        assert!(nodes.iter().all(|&node| doc.parent(node).is_none()));
        // the page document gets no second html element
        assert!(doc.children(doc.root()).is_empty());
    }

    #[test]
    fn the_context_element_picks_the_insertion_mode() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let tbody = element(&mut doc, "tbody");
        let nodes = parse_fragment::<Config>(&mut doc, Some(tbody), "<tr><td>x");
        assert_eq!(written(&doc, &nodes), "<tr><td>x</td></tr>");

        // in a body context the same markup has no table to go in
        let nodes = parse_fragment::<Config>(&mut doc, None, "<tr><td>x");
        assert_eq!(written(&doc, &nodes), "x");
    }

    #[test]
    fn a_copied_template_keeps_its_contents() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let div = element(&mut doc, "div");
        let nodes = parse_fragment::<Config>(&mut doc, Some(div), "<template><p>x</p></template>");
        assert_eq!(nodes.len(), 1);
        let contents = doc.template_contents(nodes[0]).unwrap_or(nodes[0]);
        assert_ne!(contents, nodes[0]);
        assert_eq!(doc.children(contents).len(), 1);
        assert_eq!(written(&doc, &nodes), "<template><p>x</p></template>");
    }
}
