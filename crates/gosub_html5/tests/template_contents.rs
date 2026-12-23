//! A template's contents (HTML 4.12.3): a DocumentFragment of their own, owned by the inert
//! document, never the template's children.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gosub_css3::system::Css3System;
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::parser::Html5Parser;
use gosub_html5::testing::tree_construction::generator::TreeOutputGenerator;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::document::Document;
use gosub_interface::node::NodeType;
use gosub_shared::byte_stream::{ByteStream, Encoding};
use gosub_shared::node::NodeId;

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

fn parse(html: &str) -> DocumentImpl<Config> {
    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
    let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
    let _ = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None);
    doc
}

/// Every element named `tag` in the document tree and in template contents, in tree order.
fn all(doc: &DocumentImpl<Config>, tag: &str) -> Vec<NodeId> {
    let mut found = Vec::new();
    let mut stack = vec![NodeId::root()];
    while let Some(id) = stack.pop() {
        if doc.tag_name(id) == Some(tag) {
            found.push(id);
        }
        if let Some(contents) = doc.template_contents(id) {
            stack.extend(doc.children(contents).iter().rev());
        }
        stack.extend(doc.children(id).iter().rev());
    }
    found
}

#[test]
fn parsed_contents_go_in_the_fragment_not_under_the_template() {
    let mut doc = parse("<body><template><p id=x>a</p><b>b</b></template></body>");
    let template = all(&doc, "template")[0];
    let contents = doc.template_contents(template).unwrap();
    let inert = doc.template_contents_owner(doc.root());

    assert!(doc.children(template).is_empty());
    assert_eq!(doc.node_type(contents), NodeType::DocumentFragmentNode);
    assert_eq!(doc.children(contents).len(), 2);
    assert_eq!(doc.owner_document(contents), inert);
    for &child in doc.children(contents) {
        assert_eq!(doc.parent(child), Some(contents));
        assert_eq!(doc.owner_document(child), inert);
    }
    assert_eq!(doc.node_by_named_id("x"), None);
    assert_eq!(doc.owner_document(template), doc.root());
}

#[test]
fn nested_templates_each_hold_their_own_fragment() {
    let mut doc = parse("<template><div><template><span>s</span></template></div></template>");
    let templates = all(&doc, "template");
    assert_eq!(templates.len(), 2);
    let inert = doc.template_contents_owner(doc.root());
    let inner_contents = doc.template_contents(templates[1]).unwrap();
    assert_ne!(doc.template_contents(templates[0]), Some(inner_contents));
    assert_eq!(doc.owner_document(templates[1]), inert);
    assert_eq!(doc.owner_document(inner_contents), inert);
    assert_eq!(doc.tag_name(doc.children(inner_contents)[0]), Some("span"));
}

#[test]
fn a_template_writes_its_contents() {
    for html in [
        "<html><head></head><body><template><p>x</p></template></body></html>",
        "<html><head><template><template><i>deep</i></template></template></head><body></body></html>",
        "<html><head></head><body><table><template><tr><td>c</td></tr></template></table></body></html>",
    ] {
        let doc = parse(html);
        assert_eq!(doc.write(), html);
    }
}

#[test]
fn the_test_tree_lists_the_contents_under_content() {
    let doc = parse("<template><p>x</p></template>");
    let tree = TreeOutputGenerator::<Config>::new(doc)
        .generate_from(NodeId::root())
        .join("\n");
    assert!(
        tree.contains("|     <template>\n|       content\n|         <p>\n|           \"x\""),
        "{tree}"
    );
}

#[test]
fn a_declarative_shadow_root_keeps_no_fragment() {
    let doc = parse("<div><template shadowrootmode=open><span>s</span></template></div>");
    let host = all(&doc, "div")[0];
    let shadow = doc.shadow_root(host).expect("a shadow root");
    assert_eq!(doc.tag_name(doc.children(shadow)[0]), Some("span"));
    assert_eq!(doc.owner_document(shadow), doc.root());
    // The template was made with contents; they went when the shadow root took their place.
    let fragments = (0..64usize)
        .map(NodeId::from)
        .filter(|&id| doc.contains(id) && doc.node_type(id) == NodeType::DocumentFragmentNode)
        .count();
    assert_eq!(fragments, 0);
}

#[test]
fn a_style_in_template_contents_is_no_document_sheet() {
    let doc = parse("<template><style>p { color: red }</style></template><style>b { color: blue }</style>");
    assert_eq!(doc.stylesheets().len(), 1);
}
