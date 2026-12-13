//! The bindings on V8, driven from scripts over a parsed document.

// panics are how a test helper fails
#![allow(clippy::panic)]

use std::cell::RefCell;
use std::rc::Rc;

use gosub_css3::system::Css3System;
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::document::mutation::{MutationError, Probe};
use gosub_html5::document::query::Collection;
use gosub_html5::node::{HTML_NAMESPACE, SVG_NAMESPACE};
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::document::Document as _;
use gosub_interface::node::NodeType;
use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_api::dom_exception::{DOMException, DomException, ErrorName};
use gosub_js_dom::DocHandle;
use gosub_js_v8::V8;
use gosub_shared::attributes::Attributes;
use gosub_shared::byte_stream::{ByteStream, Encoding, Location};
use gosub_shared::node::NodeId;

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

fn parse(html: &str) -> DocHandle {
    parse_impl(html)
}

fn parse_impl(html: &str) -> Rc<RefCell<DocumentImpl<Config>>> {
    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
    let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
    if let Err(e) = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None) {
        panic!("parse failed: {e}");
    }
    Rc::new(RefCell::new(doc))
}

fn realm() -> <V8 as Runtime>::Realm {
    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: vec!["--expose-gc".to_owned()],
    });
    match <V8 as Runtime>::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    }
}

fn origin() -> ScriptOrigin {
    ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    }
}

/// What `script` gives, as `String(value)`, on a realm with `html` as its document.
fn eval(html: &str, script: &str) -> String {
    let doc = parse(html);
    realm().enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, doc)).is_err() {
            panic!("install failed");
        }
        match s.try_catch(|s| {
            let value = s.evaluate(script, &origin())?;
            s.to_string(value)
        }) {
            Ok(text) => text,
            Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
            Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
        }
    })
}

/// Each script is true on a realm with `html` as its document.
fn check(html: &str, scripts: &[&str]) {
    check_doc(parse(html), scripts);
}

/// Each script is true on a realm with `doc` as its document. Each runs in an `enter` of its
/// own, as a task would, so a [`GC`] step has collected before the next script.
fn check_doc(doc: DocHandle, scripts: &[&str]) {
    let mut realm = realm();
    realm.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, doc)).is_err() {
            panic!("install failed");
        }
    });
    for &script in scripts {
        realm.enter(|s| run(s, script));
    }
}

const PAGE: &str = "<!DOCTYPE html><html><head><title>t</title></head>\
    <body><div id=parent>one<span id=child>two</span><!--note--><p id=last>three</p></div></body></html>";

#[test]
fn document_window_and_self_are_on_the_global() {
    check(
        PAGE,
        &[
            "document instanceof Document && document instanceof Node",
            "window === globalThis && self === window",
            "Object.getOwnPropertyDescriptor(globalThis, 'document').writable === false",
            "Object.getOwnPropertyDescriptor(globalThis, 'document').configurable === false",
            "Object.getOwnPropertyDescriptor(globalThis, 'window').configurable === false",
            "(self = 1, self === 1)",
            "!Object.getOwnPropertyDescriptor(globalThis, 'Node').enumerable",
        ],
    );
}

#[test]
fn each_node_has_the_prototype_chain_of_its_interface() {
    check(
        PAGE,
        &[
            "Object.getPrototypeOf(HTMLElement.prototype) === Element.prototype",
            "Object.getPrototypeOf(Element.prototype) === Node.prototype",
            "Object.getPrototypeOf(Text.prototype) === CharacterData.prototype",
            "Object.getPrototypeOf(Comment.prototype) === CharacterData.prototype",
            "Object.getPrototypeOf(CharacterData.prototype) === Node.prototype",
            "Object.getPrototypeOf(Document.prototype) === Node.prototype",
            "Object.getPrototypeOf(DocumentType.prototype) === Node.prototype",
            "Object.getPrototypeOf(DocumentFragment.prototype) === Node.prototype",
            "document.body instanceof HTMLElement",
            "document.getElementById('parent').firstChild instanceof Text",
            "document.getElementById('child').nextSibling instanceof Comment",
            "document.doctype instanceof DocumentType",
            "Object.prototype.toString.call(document.body) === '[object HTMLElement]'",
        ],
    );
}

#[test]
fn an_element_outside_the_html_namespace_is_an_element() {
    check(
        "<body><svg id=s><foreignObject id=f></foreignObject></svg></body>",
        &[
            "const svg = document.getElementById('s'); svg instanceof Element && !(svg instanceof HTMLElement)",
            "svg.tagName === 'svg' && svg.namespaceURI === 'http://www.w3.org/2000/svg'",
            "document.getElementById('f').tagName === 'foreignObject'",
            "document.body.tagName === 'BODY' && document.body.localName === 'body'",
            "document.body.namespaceURI === 'http://www.w3.org/1999/xhtml'",
        ],
    );
}

#[test]
fn node_wrappers_have_stable_identity() {
    check(
        PAGE,
        &[
            "document.getElementById('child').parentNode === document.getElementById('parent')",
            "document.getElementById('parent').childNodes[1] === document.getElementById('child')",
            "document.body.ownerDocument === document && document.ownerDocument === null",
            "document.documentElement.parentNode === document",
            // a property set on a wrapper stays with the node
            "(document.body.mark = 7, document.getElementById('parent').parentNode.mark === 7)",
        ],
    );
}

#[test]
fn a_wrapper_outlives_a_collection_while_its_node_lives() {
    check(
        PAGE,
        &[
            "document.getElementById('child').mark = 'kept'; true",
            GC,
            "document.getElementById('child').mark === 'kept'",
            "document.getElementById('parent').childNodes[1].mark === 'kept'",
        ],
    );
}

#[test]
fn node_type_and_node_name_follow_the_kind_of_node() {
    check(
        PAGE,
        &[
            "document.nodeType === Node.DOCUMENT_NODE && document.nodeName === '#document'",
            "document.doctype.nodeType === 10 && document.doctype.nodeName === 'html'",
            "const p = document.getElementById('parent'); p.nodeType === 1 && p.nodeName === 'DIV'",
            "p.firstChild.nodeType === 3 && p.firstChild.nodeName === '#text'",
            "p.childNodes[2].nodeType === 8 && p.childNodes[2].nodeName === '#comment'",
            "Node.ELEMENT_NODE === 1 && document.TEXT_NODE === 3 && Node.DOCUMENT_FRAGMENT_NODE === 11",
        ],
    );
}

#[test]
fn siblings_end_in_null_and_element_siblings_skip_other_nodes() {
    check(
        PAGE,
        &[
            "const p = document.getElementById('parent'); p.firstChild.previousSibling === null",
            "p.lastChild.nextSibling === null",
            "p.lastChild === document.getElementById('last')",
            "document.getElementById('child').nextElementSibling === document.getElementById('last')",
            "document.getElementById('last').previousElementSibling === document.getElementById('child')",
            "document.getElementById('child').previousElementSibling === null",
            "p.firstChild.nextElementSibling === document.getElementById('child')",
            "p.childNodes[2].previousElementSibling === document.getElementById('child')",
            "p.firstElementChild === document.getElementById('child')",
            "p.lastElementChild === document.getElementById('last') && p.childElementCount === 2",
            "document.firstElementChild === document.documentElement && document.childElementCount === 1",
            "document.body.parentElement === document.documentElement",
            "document.documentElement.parentElement === null",
            "p.hasChildNodes() && !p.firstChild.hasChildNodes()",
        ],
    );
}

/// A sibling walk takes the links between siblings, not a search of the parent's children.
#[test]
fn a_sibling_walk_is_linear() {
    let html = format!("<body>{}</body>", "<i></i>x".repeat(25000));
    let started = std::time::Instant::now();
    check(
        &html,
        &[
            "const walk = (from, step) => { let n = 0; for (let k = from; k; k = k[step]) n++; return n; }; true",
            "walk(document.body.lastChild, 'previousSibling') === 50000",
            "walk(document.body.firstChild, 'nextSibling') === 50000",
            "walk(document.body.lastElementChild, 'previousElementSibling') === 25000",
            "walk(document.body.firstElementChild, 'nextElementSibling') === 25000",
        ],
    );
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(3), "took {took:?}");
}

#[test]
fn child_nodes_is_live_and_the_same_object() {
    check(
        PAGE,
        &[
            "const list = document.getElementById('parent').childNodes; list === document.getElementById('parent').childNodes",
            "list instanceof NodeList && list.length === 4",
            "list.item(0) === list[0] && list.item(4) === null && list[4] === undefined",
            "list.item(-4294967295) === list[1]",
            "Object.keys(list).join() === '0,1,2,3'",
            "[...list].length === 4 && list[Symbol.iterator] === Array.prototype.values",
            "Array.from(list.keys()).join() === '0,1,2,3'",
            "let n = 0; list.forEach(() => n++); n === 4",
        ],
    );
}

#[test]
fn text_content_and_data_read_the_document() {
    check(
        PAGE,
        &[
            "document.getElementById('parent').textContent === 'onetwothree'",
            "document.getElementById('parent').firstChild.textContent === 'one'",
            "document.getElementById('parent').childNodes[2].textContent === 'note'",
            "document.textContent === null && document.doctype.textContent === null",
            "document.getElementById('parent').nodeValue === null",
            "document.getElementById('parent').firstChild.nodeValue === 'one'",
            "const c = document.getElementById('parent').childNodes[2]; c.data === 'note' && c.length === 4",
        ],
    );
}

#[test]
fn character_data_length_counts_utf16_code_units() {
    assert_eq!(
        eval("<p>a\u{1F600}</p>", "document.body.firstChild.firstChild.length"),
        "3"
    );
}

#[test]
fn contains_and_is_connected() {
    check(
        PAGE,
        &[
            "const p = document.getElementById('parent'), c = document.getElementById('child'); p.contains(p)",
            "p.contains(c) && !c.contains(p) && !p.contains(null) && document.contains(c.firstChild)",
            "p.isConnected && c.firstChild.isConnected && document.isConnected",
        ],
    );
}

#[test]
fn contains_refuses_what_is_not_a_node() {
    check(
        PAGE,
        &["try { document.contains({}); false } catch (e) { e instanceof TypeError }"],
    );
}

#[test]
fn document_head_body_and_doctype() {
    check(
        PAGE,
        &[
            "document.head.localName === 'head' && document.body.localName === 'body'",
            "document.documentElement.localName === 'html'",
            "document.doctype.name === 'html' && document.doctype.publicId === '' && document.doctype.systemId === ''",
        ],
    );
    check(
        "<html><frameset></frameset></html>",
        &["document.doctype === null", "document.body.localName === 'frameset'"],
    );
    check(
        "<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 4.01//EN\" \"http://www.w3.org/TR/html4/strict.dtd\">",
        &[
            "document.doctype.publicId === '-//W3C//DTD HTML 4.01//EN'",
            "document.doctype.systemId === 'http://www.w3.org/TR/html4/strict.dtd'",
        ],
    );
}

#[test]
fn get_element_by_id_finds_the_first_in_tree_order() {
    check(
        "<div id=a class=first></div><p id=a></p>",
        &[
            "document.getElementById('a').localName === 'div'",
            "document.getElementById('b') === null",
            "document.getElementById('\\uD800') === null",
        ],
    );
}

#[test]
fn a_member_on_the_wrong_receiver_throws() {
    check(
        PAGE,
        &[
            "try { Node.prototype.nodeType; false } catch (e) { e instanceof TypeError }",
            "try { Object.getOwnPropertyDescriptor(Element.prototype, 'tagName').get.call(document); false } \
             catch (e) { e instanceof TypeError }",
            "try { NodeList.prototype.item.call(document, 0); false } catch (e) { e instanceof TypeError }",
            "try { new Node(); false } catch (e) { e instanceof TypeError }",
            "try { document.childNodes.item(); false } catch (e) { e instanceof TypeError }",
        ],
    );
}

#[test]
fn a_second_install_throws() {
    let doc = parse(PAGE);
    realm().enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, Rc::clone(&doc)))
            .is_err()
        {
            panic!("first install failed");
        }
        assert!(s
            .try_catch(|s| gosub_js_dom::install::<V8>(s, Rc::clone(&doc)))
            .is_err());
        // the duplicate is found before the document is borrowed, so a host holding it does
        // not change the error
        let held = doc.borrow_mut();
        match s.try_catch(|s| gosub_js_dom::install::<V8>(s, Rc::clone(&doc))) {
            Err(Caught::Exception { message, .. }) => assert!(message.contains("TypeError"), "{message}"),
            _ => panic!("a second install with the document held went through"),
        }
        drop(held);
    });
}

#[test]
fn a_script_reads_the_document_as_it_is_now() {
    let doc = parse_impl("<body><p id=p>old</p></body>");
    let handle: DocHandle = Rc::clone(&doc) as DocHandle;
    realm().enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
        let script = "document.getElementById('p').textContent";
        let read = |s: &mut <V8 as Runtime>::Scope<'_>| match s.try_catch(|s| {
            let value = s.evaluate(script, &origin())?;
            s.to_string(value)
        }) {
            Ok(text) => text,
            Err(_) => panic!("{script} failed"),
        };
        assert_eq!(read(s), "old");
        {
            let mut doc = doc.borrow_mut();
            let Some(p) = doc.node_by_named_id("p") else {
                panic!("no p");
            };
            let text = doc.children(p)[0];
            doc.set_text_value(text, "new");
        }
        assert_eq!(read(s), "new");
    });
}

/// A document with nothing in it, to be built by hand.
fn empty() -> Rc<RefCell<DocumentImpl<Config>>> {
    Rc::new(RefCell::new(DocumentBuilderImpl::new_document::<Config>(None)))
}

#[test]
fn an_empty_document_has_no_element_head_body_or_doctype() {
    check_doc(
        empty(),
        &[
            "document.documentElement === null && document.head === null && document.body === null",
            "document.doctype === null && document.firstChild === null && document.childNodes.length === 0",
            "document.childElementCount === 0 && document.firstElementChild === null",
        ],
    );
}

#[test]
fn head_and_body_need_an_html_document_element() {
    let doc = empty();
    {
        let mut d = doc.borrow_mut();
        let root = d.root();
        let svg = d.create_element("svg", Some(SVG_NAMESPACE), Attributes::new(), Location::default());
        let body = d.create_element("body", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        if d.attach(svg, root, None).is_err() || d.attach(body, svg, None).is_err() {
            panic!("attach failed");
        }
    }
    check_doc(
        doc,
        &[
            "document.documentElement.tagName === 'svg'",
            "document.head === null && document.body === null",
        ],
    );
}

#[test]
fn body_is_the_first_body_or_frameset_child_of_html() {
    let doc = empty();
    {
        let mut d = doc.borrow_mut();
        let root = d.root();
        let html = d.create_element("html", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        let frameset = d.create_element("frameset", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        let body = d.create_element("body", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        let head = d.create_element("head", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        let second = d.create_element("head", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        for (node, parent) in [
            (html, root),
            (frameset, html),
            (body, html),
            (head, html),
            (second, html),
        ] {
            if d.attach(node, parent, None).is_err() {
                panic!("attach failed");
            }
        }
    }
    check_doc(
        doc,
        &[
            "document.body.localName === 'frameset'",
            "document.head === document.documentElement.childNodes[2]",
        ],
    );
}

#[test]
fn a_detached_wrapper_is_not_connected_and_keeps_its_document() {
    let doc = parse_impl("<body><p id=p>text</p></body>");
    let handle: DocHandle = Rc::clone(&doc) as DocHandle;
    realm().enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
        let yes =
            |s: &mut <V8 as Runtime>::Scope<'_>, script: &str| match s.try_catch(|s| s.evaluate(script, &origin())) {
                Ok(value) => assert!(s.to_boolean(value), "{script}"),
                Err(_) => panic!("{script} threw"),
            };
        yes(s, "globalThis.p = document.getElementById('p'); p.isConnected");
        {
            let mut d = doc.borrow_mut();
            let Some(p) = d.node_by_named_id("p") else {
                panic!("no p");
            };
            d.detach(p);
        }
        yes(
            s,
            "!p.isConnected && !p.firstChild.isConnected && p.parentNode === null",
        );
        yes(
            s,
            "p.ownerDocument === document && !document.contains(p) && p.textContent === 'text'",
        );
    });
}

#[test]
fn arguments_and_writes_are_checked_as_webidl_says() {
    check(
        "<body><div id=''>e</div></body>",
        &[
            "try { document.contains(); false } catch (e) { e instanceof TypeError }",
            "try { document.contains(1); false } catch (e) { e instanceof TypeError }",
            "document.contains(undefined) === false",
            "document.getElementById('') === null",
            "(function () { 'use strict'; try { document.body.tagName = 'x'; return false; } \
             catch (e) { return e instanceof TypeError; } })()",
        ],
    );
}

/// Counts the sibling lists and the collection walks asked for, over a parsed document.
struct Counting {
    doc: DocumentImpl<Config>,
    lists: std::cell::Cell<usize>,
    walks: std::cell::Cell<usize>,
    /// A node the document is made to not hold: `has_node` denies it and `node_type` refuses
    /// it, as a document that answers only for its own nodes would.
    gone: Option<NodeId>,
}

impl Counting {
    fn inner(&self) -> &dyn gosub_js_dom::DomTree {
        &self.doc
    }

    fn inner_mut(&mut self) -> &mut dyn gosub_js_dom::DomTree {
        &mut self.doc
    }
}

impl gosub_js_dom::DomTree for Counting {
    fn root(&self) -> NodeId {
        self.inner().root()
    }
    fn owner_document(&self, id: NodeId) -> NodeId {
        self.inner().owner_document(id)
    }
    fn template_contents(&self, id: NodeId) -> Option<NodeId> {
        self.inner().template_contents(id)
    }
    fn node_type(&self, id: NodeId) -> NodeType {
        assert_ne!(
            Some(id),
            self.gone,
            "node_type asked for a node the document does not hold"
        );
        self.inner().node_type(id)
    }
    fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.inner().parent(id)
    }
    fn children(&self, id: NodeId) -> &[NodeId] {
        self.lists.set(self.lists.get() + 1);
        self.inner().children(id)
    }
    fn local_name(&self, id: NodeId) -> Option<&str> {
        self.inner().local_name(id)
    }
    fn namespace(&self, id: NodeId) -> Option<&str> {
        self.inner().namespace(id)
    }
    fn text(&self, id: NodeId) -> Option<&str> {
        self.inner().text(id)
    }
    fn comment(&self, id: NodeId) -> Option<&str> {
        self.inner().comment(id)
    }
    fn doctype(&self, id: NodeId) -> Option<(&str, &str, &str)> {
        self.inner().doctype(id)
    }
    fn element_by_id(&self, document: NodeId, id: &str) -> Option<NodeId> {
        self.inner().element_by_id(document, id)
    }
    fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        self.inner().next_sibling(id)
    }
    fn previous_sibling(&self, id: NodeId) -> Option<NodeId> {
        self.inner().previous_sibling(id)
    }
    fn is_connected(&self, id: NodeId) -> bool {
        self.inner().is_connected(id)
    }
    fn has_node(&self, id: NodeId) -> bool {
        Some(id) != self.gone && self.inner().has_node(id)
    }
    fn shadow_host(&self, id: NodeId) -> Option<NodeId> {
        self.inner().shadow_host(id)
    }
    fn shadow_root(&self, id: NodeId) -> Option<NodeId> {
        self.inner().shadow_root(id)
    }
    fn fragment_host(&self, id: NodeId) -> Option<NodeId> {
        self.inner().fragment_host(id)
    }
    fn free_tree(&mut self, root: NodeId) -> bool {
        self.inner_mut().free_tree(root)
    }
    fn claim_scripting(&mut self, token: &std::sync::Arc<()>) -> bool {
        self.inner_mut().claim_scripting(token)
    }
    fn pins_released(&self) -> u64 {
        self.inner().pins_released()
    }
    fn pre_insert(&mut self, node: NodeId, parent: NodeId, child: Option<NodeId>) -> Result<NodeId, MutationError> {
        self.inner_mut().pre_insert(node, parent, child)
    }
    fn replace_child(&mut self, child: NodeId, node: NodeId, parent: NodeId) -> Result<NodeId, MutationError> {
        self.inner_mut().replace_child(child, node, parent)
    }
    fn pre_remove(&mut self, child: NodeId, parent: NodeId) -> Result<NodeId, MutationError> {
        self.inner_mut().pre_remove(child, parent)
    }
    fn replace_all_with_text(&mut self, parent: NodeId, data: &str) {
        self.inner_mut().replace_all_with_text(parent, data);
    }
    fn get_attribute(&self, id: NodeId, name: &str) -> Option<&str> {
        self.inner().get_attribute(id, name)
    }
    fn attribute_names(&self, id: NodeId) -> Vec<String> {
        self.inner().attribute_names(id)
    }
    fn has_attributes(&self, id: NodeId) -> bool {
        self.inner().has_attributes(id)
    }
    fn set_attribute(&mut self, id: NodeId, name: &str, value: &str) -> Result<(), MutationError> {
        self.inner_mut().set_attribute(id, name, value)
    }
    fn remove_attribute(&mut self, id: NodeId, name: &str) {
        self.inner_mut().remove_attribute(id, name);
    }
    fn toggle_attribute(&mut self, id: NodeId, name: Probe<'_>, force: Option<bool>) -> Result<bool, MutationError> {
        self.inner_mut().toggle_attribute(id, name, force)
    }
    fn query_selector_all(&self, root: NodeId, selectors: &str) -> Result<Vec<NodeId>, MutationError> {
        self.inner().query_selector_all(root, selectors)
    }
    fn query_selector(&self, root: NodeId, selectors: &str) -> Result<Option<NodeId>, MutationError> {
        self.inner().query_selector(root, selectors)
    }
    fn collection(&self, root: NodeId, collection: &Collection) -> Vec<NodeId> {
        self.walks.set(self.walks.get() + 1);
        self.inner().collection(root, collection)
    }
    fn named_item(&self, elements: &[NodeId], key: &str) -> Option<NodeId> {
        self.inner().named_item(elements, key)
    }
    fn tokens(&self, id: NodeId, attribute: &str) -> Vec<String> {
        self.inner().tokens(id, attribute)
    }
    fn changes(&self) -> u64 {
        self.inner().changes()
    }
    fn add_tokens(&mut self, id: NodeId, attribute: &str, tokens: &[&str]) -> Result<(), MutationError> {
        self.inner_mut().add_tokens(id, attribute, tokens)
    }
    fn remove_tokens(&mut self, id: NodeId, attribute: &str, tokens: &[Probe<'_>]) -> Result<(), MutationError> {
        self.inner_mut().remove_tokens(id, attribute, tokens)
    }
    fn toggle_token(
        &mut self,
        id: NodeId,
        attribute: &str,
        token: Probe<'_>,
        force: Option<bool>,
    ) -> Result<bool, MutationError> {
        self.inner_mut().toggle_token(id, attribute, token, force)
    }
    fn replace_token(&mut self, id: NodeId, attribute: &str, old: Probe<'_>, new: &str) -> Result<bool, MutationError> {
        self.inner_mut().replace_token(id, attribute, old, new)
    }
    fn create_html_element(&mut self, document: NodeId, local_name: &str) -> Result<NodeId, MutationError> {
        self.inner_mut().create_html_element(document, local_name)
    }
    fn create_text(&mut self, document: NodeId, data: &str) -> NodeId {
        self.inner_mut().create_text(document, data)
    }
    fn create_comment(&mut self, document: NodeId, data: &str) -> NodeId {
        self.inner_mut().create_comment(document, data)
    }
    fn create_document_fragment(&mut self, document: NodeId) -> NodeId {
        self.inner_mut().create_document_fragment(document)
    }
    fn clone_node(&mut self, id: NodeId, subtree: bool) -> NodeId {
        self.inner_mut().clone_node(id, subtree)
    }
    fn set_character_data(&mut self, id: NodeId, data: &str) {
        self.inner_mut().set_character_data(id, data);
    }
}

#[test]
fn an_element_sibling_is_found_without_listing_the_siblings() {
    use gosub_js_dom::DomTree as _;

    let html = format!("<body><p id=a></p>{}<p id=b></p></body>", "<!--c-->".repeat(50));
    let Ok(doc) = Rc::try_unwrap(parse_impl(&html)) else {
        panic!("document still shared");
    };
    let tree = Counting {
        doc: doc.into_inner(),
        lists: std::cell::Cell::new(0),
        walks: std::cell::Cell::new(0),
        gone: None,
    };
    let root = tree.root();
    let (Some(a), Some(b)) = (tree.element_by_id(root, "a"), tree.element_by_id(root, "b")) else {
        panic!("no a or b");
    };
    assert_eq!(tree.next_element_sibling(a), Some(b));
    assert_eq!(tree.previous_element_sibling(b), Some(a));
    assert_eq!(tree.lists.get(), 0);
}

#[test]
fn a_node_the_document_does_not_hold_is_not_asked_its_type() {
    let Ok(doc) = Rc::try_unwrap(parse_impl("<body><p id=p></p></body>")) else {
        panic!("document still shared");
    };
    let doc = doc.into_inner();
    let Some(p) = doc.node_by_named_id("p") else {
        panic!("no p");
    };
    let tree = Counting {
        doc,
        lists: std::cell::Cell::new(0),
        walks: std::cell::Cell::new(0),
        gone: Some(p),
    };
    check_doc(
        Rc::new(RefCell::new(tree)),
        &[&format!(
            "({THROWN})(() => document.body.firstChild) === 'not a DOMException: TypeError: the node is no longer in the document'"
        )],
    );
}

#[test]
fn a_node_in_the_shadow_tree_of_a_connected_host_is_connected() {
    let doc = parse_impl("<div id=h><template shadowrootmode=open><span>s</span></template>light</div>");
    let doc = doc.borrow();
    let Some(host) = gosub_js_dom::DomTree::element_by_id(&*doc, NodeId::root(), "h") else {
        panic!("no host");
    };
    let Some(shadow) = doc.shadow_root(host) else {
        panic!("no shadow root");
    };
    let span = gosub_js_dom::DomTree::children(&*doc, shadow)[0];
    assert!(gosub_js_dom::DomTree::is_connected(&*doc, shadow));
    assert!(gosub_js_dom::DomTree::is_connected(&*doc, span));
    assert!(gosub_js_dom::DomTree::is_connected(
        &*doc,
        gosub_js_dom::DomTree::children(&*doc, span)[0]
    ));
}

#[test]
fn a_shadow_tree_of_a_detached_host_is_not_connected() {
    let doc = parse_impl("<div id=h><template shadowrootmode=open><span>s</span></template></div>");
    let mut doc = doc.borrow_mut();
    let Some(host) = gosub_js_dom::DomTree::element_by_id(&*doc, NodeId::root(), "h") else {
        panic!("no host");
    };
    doc.detach(host);
    let Some(shadow) = doc.shadow_root(host) else {
        panic!("no shadow root");
    };
    let span = gosub_js_dom::DomTree::children(&*doc, shadow)[0];
    assert!(!gosub_js_dom::DomTree::is_connected(&*doc, shadow));
    assert!(!gosub_js_dom::DomTree::is_connected(&*doc, span));
}

/// The DOMException `script` throws, as `name code`, or `none`.
const THROWN: &str = "(f) => { try { f(); return 'none'; } catch (e) { \
    return e instanceof DOMException ? e.name + ' ' + e.code : 'not a DOMException: ' + e; } }";

#[test]
fn mutations_land_in_the_document() {
    let doc = parse_impl("<body><p id=target></p></body>");
    check_doc(
        Rc::clone(&doc) as DocHandle,
        &[
            "const p = document.getElementById('target'); \
           p.appendChild(document.createTextNode('hi')) instanceof Text && p.textContent === 'hi'",
            "p.setAttribute('data-x', '1') === undefined",
        ],
    );
    let doc = doc.borrow();
    let Some(p) = doc.node_by_named_id("target") else {
        panic!("no p");
    };
    assert_eq!(doc.text_value(doc.children(p)[0]), Some("hi"));
    assert_eq!(doc.attribute(p, "data-x"), Some("1"));
}

#[test]
fn append_child_moves_the_node_and_keeps_its_wrapper() {
    check(
        "<body><div id=a><i id=x></i><b id=y></b></div><div id=b></div></body>",
        &[
            "const a = document.getElementById('a'), b = document.getElementById('b'); \
             const x = document.getElementById('x'), y = document.getElementById('y'); \
             const list = a.childNodes; a.appendChild(x) === x",
            "a.firstChild === y && a.lastChild === x && list.length === 2",
            "b.appendChild(x) === x && x.parentNode === b && list.length === 1 && a.lastChild === y",
            "a.insertBefore(x, null) === x && a.lastChild === x",
            "a.insertBefore(x, x) === x && a.lastChild === x && a.childNodes.length === 2",
            "a.insertBefore(y, x.nextSibling) === y && a.firstChild === x",
            "a.insertBefore(x, y) === x && a.firstChild === x && a.lastChild === y",
            "a.insertBefore(y, a.firstChild) === y && a.firstChild === y",
            // before itself: it stays where it is
            "a.insertBefore(y, y) === y && a.firstChild === y && a.lastChild === x",
        ],
    );
}

#[test]
fn an_insertion_that_would_make_a_cycle_throws_and_leaves_the_tree() {
    check(
        "<body><div id=outer><p id=inner></p></div></body>",
        &[
            &format!(
                "const t = {THROWN}; const outer = document.getElementById('outer'); \
                      const inner = document.getElementById('inner'); \
                      t(() => inner.appendChild(outer)) === 'HierarchyRequestError 3'"
            ),
            "t(() => outer.appendChild(outer)) === 'HierarchyRequestError 3'",
            "t(() => outer.insertBefore(document.body, inner)) === 'HierarchyRequestError 3'",
            "outer.parentNode === document.body && inner.parentNode === outer",
            "t(() => outer.appendChild(inner)) === 'none'",
        ],
    );
}

#[test]
fn a_child_of_another_parent_is_not_found() {
    check(
        "<body><div id=a><i id=x></i></div><div id=b></div></body>",
        &[
            &format!(
                "const t = {THROWN}; const a = document.getElementById('a'), b = document.getElementById('b'); \
                      const x = document.getElementById('x'); \
                      t(() => b.insertBefore(document.createElement('p'), x)) === 'NotFoundError 8'"
            ),
            "t(() => b.removeChild(x)) === 'NotFoundError 8'",
            "t(() => b.replaceChild(document.createElement('p'), x)) === 'NotFoundError 8'",
            "x.parentNode === a && b.childNodes.length === 0",
        ],
    );
}

#[test]
fn a_document_keeps_one_element_after_one_doctype() {
    check(
        "<!DOCTYPE html><html></html>",
        &[
            &format!("const t = {THROWN}; const html = document.documentElement, dt = document.doctype; \
                      t(() => document.appendChild(document.createElement('p'))) === 'HierarchyRequestError 3'"),
            "t(() => document.appendChild(document.createTextNode('x'))) === 'HierarchyRequestError 3'",
            "t(() => html.appendChild(dt)) === 'HierarchyRequestError 3'",
            "t(() => document.body.appendChild(document)) === 'HierarchyRequestError 3'",
            "t(() => dt.appendChild(document.createElement('p'))) === 'HierarchyRequestError 3'",
            "t(() => document.createTextNode('a').appendChild(document.createElement('p'))) === 'HierarchyRequestError 3'",
            // the doctype goes before the element, not after it
            "document.removeChild(dt) === dt && document.doctype === null",
            "t(() => document.appendChild(dt)) === 'HierarchyRequestError 3'",
            "document.insertBefore(dt, html) === dt && document.firstChild === dt",
            "t(() => document.insertBefore(document.createElement('p'), dt)) === 'HierarchyRequestError 3'",
            // a comment may go anywhere
            "document.appendChild(document.createComment('c')) instanceof Comment",
            // the element can be replaced by an element, the doctype by a doctype
            "const other = document.createElement('html'); document.replaceChild(other, html) === html \
             && document.documentElement === other && html.parentNode === null",
            "document.replaceChild(dt, dt) === dt && document.firstChild === dt",
            "t(() => document.replaceChild(document.createElement('p'), dt)) === 'HierarchyRequestError 3'",
            "t(() => document.replaceChild(dt, document.lastChild)) === 'HierarchyRequestError 3'",
            "(dt.remove(), document.doctype === null && dt.parentNode === null)",
        ],
    );
}

#[test]
fn replace_child_puts_the_node_where_the_child_was() {
    check(
        "<body><div id=a><i id=x></i><b id=y></b><u id=z></u></div></body>",
        &[
            "const a = document.getElementById('a'); const [x, y, z] = ['x', 'y', 'z'].map(id => document.getElementById(id)); \
             a.replaceChild(z, x) === x && x.parentNode === null",
            "a.firstChild === z && a.lastChild === y && a.childNodes.length === 2",
            "a.replaceChild(y, y) === y && a.lastChild === y",
            // the node is the child's next sibling
            "a.replaceChild(y, z) === z && a.firstChild === y && a.childNodes.length === 1",
        ],
    );
}

#[test]
fn remove_takes_a_node_out_and_keeps_it_alive() {
    check(
        "<body><div id=a>text<!--c--><i id=x>kept</i></div></body>",
        &[
            "const a = document.getElementById('a'), x = document.getElementById('x'); x.remove(); \
             x.parentNode === null && a.childNodes.length === 2 && x.textContent === 'kept'",
            "x.remove(); x.parentNode === null",
            "a.lastChild.remove(); a.firstChild.remove(); a.childNodes.length === 0",
            "a.appendChild(x) === x && a.textContent === 'kept'",
        ],
    );
}

#[test]
fn removing_the_first_of_two_duplicate_ids_finds_the_second() {
    assert_eq!(
        eval(
            "<div id=a></div><p id=a></p>",
            "document.getElementById('a').remove(); document.getElementById('a').nodeName",
        ),
        "P"
    );
}

#[test]
fn clone_node_copies_with_or_without_the_subtree() {
    check(
        "<body><div id=a class=k>one<i>two</i></div></body>",
        &[
            "const a = document.getElementById('a'); const shallow = a.cloneNode(); \
             shallow !== a && shallow.nodeName === 'DIV' && shallow.childNodes.length === 0 && shallow.parentNode === null",
            "const deep = a.cloneNode(true); deep.childNodes.length === 2 && deep.textContent === 'onetwo'",
            "deep.firstChild !== a.firstChild && deep.lastChild.parentNode === deep",
            "a.firstChild.cloneNode().data === 'one'",
            "document.body.appendChild(deep) === deep && document.body.textContent === 'onetwoonetwo'",
        ],
    );
}

#[test]
fn a_document_clones_into_a_new_document() {
    check(
        "<!DOCTYPE html><html><head><title>t</title></head><body><div id=a>one<i id=b>two</i></div></body></html>",
        &[
            // shallow: an empty document of its own
            "const empty = document.cloneNode(); empty !== document && empty instanceof Document \
             && empty.nodeType === 9 && empty.childNodes.length === 0 && empty.ownerDocument === null",
            "empty.documentElement === null && empty.body === null && empty.doctype === null && empty.isConnected",
            // deep: a copy of the tree, which the copy owns
            "const copy = document.cloneNode(true); copy !== document && copy instanceof Document \
             && copy.ownerDocument === null && copy.childNodes.length === document.childNodes.length",
            "copy.doctype !== document.doctype && copy.doctype.name === 'html' && copy.doctype.ownerDocument === copy",
            "copy.documentElement !== document.documentElement && copy.documentElement.ownerDocument === copy",
            "copy.head.firstChild.textContent === 't' && copy.body.parentNode === copy.documentElement",
            "copy.body.firstChild.firstChild.ownerDocument === copy && document.body.ownerDocument === document",
            // its ids are its own
            "const a = copy.getElementById('a'); a !== document.getElementById('a') && a.ownerDocument === copy",
            "copy.getElementById('b').parentNode === a && document.getElementById('b').ownerDocument === document",
            // a node whose root is a document is connected, whichever document that is (DOM 4.2.2)
            "copy.isConnected && a.isConnected && document.getElementById('a').isConnected",
            "!copy.createElement('p').isConnected",
            // changing the copy leaves the page alone
            "a.textContent = 'changed'; copy.body.textContent === 'changed' && document.body.textContent === 'onetwo'",
            // nodes it makes or clones are its own; a page node moved in is adopted, and back
            "copy.createElement('p').ownerDocument === copy && copy.createTextNode('x').ownerDocument === copy \
             && copy.createComment('c').ownerDocument === copy && document.createElement('p').ownerDocument === document",
            "a.cloneNode().ownerDocument === copy && a.cloneNode(true).firstChild.ownerDocument === copy",
            "const b = document.getElementById('b'); copy.body.appendChild(b) === b && b.ownerDocument === copy \
             && copy.getElementById('b') === b && document.getElementById('b') === null && b.isConnected",
            "document.body.appendChild(b) && b.ownerDocument === document && b.isConnected",
            // a copy of the copy is a third document
            "const again = copy.cloneNode(true); again !== copy && again.ownerDocument === null \
             && again.documentElement.ownerDocument === again && again.getElementById('a').ownerDocument === again \
             && again.getElementById('a') !== a && again.body.textContent === 'changed'",
            // the rules of what a document may hold apply to a copy too
            &format!("({THROWN})(() => copy.appendChild(copy.createElement('html'))) === 'HierarchyRequestError 3'"),
            &format!("({THROWN})(() => copy.appendChild(copy.createTextNode('x'))) === 'HierarchyRequestError 3'"),
            // an element put into the empty copy becomes its document element
            "const root = empty.createElement('html'); empty.appendChild(root) === root && empty.documentElement === root \
             && root.ownerDocument === empty",
            // the first of two elements with one id is found, then the second once it goes
            "const one = copy.createElement('p'); const two = copy.createElement('p'); one.id = 'd'; two.id = 'd'; \
             copy.body.appendChild(one); copy.body.appendChild(two); copy.getElementById('d') === one",
            "one.remove(); copy.getElementById('d') === two && document.getElementById('d') === null",
        ],
    );
}

#[test]
fn a_node_the_host_deleted_is_not_connected() {
    let doc = parse_impl("<body><p id=p>x</p></body>");
    let handle = Rc::clone(&doc) as DocHandle;
    realm().enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
        let run = |s: &mut <V8 as Runtime>::Scope<'_>, script: &str| match s.try_catch(|s| {
            let value = s.evaluate(script, &origin())?;
            s.to_string(value)
        }) {
            Ok(text) => text,
            Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
            Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
        };

        assert_eq!(run(s, "var p = document.getElementById('p'); p.isConnected"), "true");
        let id = doc.borrow().node_by_named_id("p").expect("p is in the page");
        doc.borrow_mut().delete_node_by_id(id);
        assert_eq!(run(s, "p.isConnected"), "false");
    });
}

/// Runs `script` and gives `String(value)`, or `threw <message>`.
fn run_or_throw(s: &mut <V8 as Runtime>::Scope<'_>, script: &str) -> String {
    match s.try_catch(|s| {
        let value = s.evaluate(script, &origin())?;
        s.to_string(value)
    }) {
        Ok(text) => text,
        Err(Caught::Exception { message, .. }) => format!("threw {message}"),
        Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
    }
}

#[test]
fn a_node_the_host_deleted_cannot_be_cloned() {
    let doc = parse_impl("<body><p id=p>x</p></body>");
    let handle = Rc::clone(&doc) as DocHandle;
    realm().enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
        assert_eq!(run_or_throw(s, "var p = document.getElementById('p'); p.nodeName"), "P");
        let id = doc.borrow().node_by_named_id("p").expect("p is in the page");
        doc.borrow_mut().delete_node_by_id(id);
        for script in ["p.cloneNode() === p", "p.cloneNode(true) === p"] {
            let result = run_or_throw(s, script);
            assert!(
                result.contains("TypeError") && result.contains("no longer in the document"),
                "{script}: {result}"
            );
        }
    });
}

#[test]
fn a_document_the_host_deleted_makes_no_nodes() {
    let doc = parse_impl("<body><p>x</p></body>");
    let handle = Rc::clone(&doc) as DocHandle;
    realm().enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
        assert_eq!(run_or_throw(s, "var copy = document.cloneNode(); copy.nodeType"), "9");
        let copy = {
            let doc = doc.borrow();
            let root = doc.root();
            (0..10_000_usize)
                .map(NodeId::from)
                .find(|&id| id != root && doc.contains(id) && doc.node_type(id) == NodeType::DocumentNode)
                .expect("the copy is in the store")
        };
        doc.borrow_mut().delete_node_by_id(copy);
        for script in [
            "copy.createElement('p').ownerDocument === document",
            "copy.createTextNode('t').ownerDocument === document",
            "copy.createComment('c').ownerDocument === document",
        ] {
            let result = run_or_throw(s, script);
            assert!(
                result.contains("TypeError") && result.contains("no longer in the document"),
                "{script}: {result}"
            );
        }
    });
}

#[test]
fn a_document_the_host_holds_throws_instead_of_panicking() {
    let doc = parse_impl("<body><p id=p>x</p></body>");
    let handle = Rc::clone(&doc) as DocHandle;
    realm().enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
        let run = |s: &mut <V8 as Runtime>::Scope<'_>, script: &str| match s.try_catch(|s| {
            let value = s.evaluate(script, &origin())?;
            s.to_string(value)
        }) {
            Ok(text) => text,
            Err(Caught::Exception { message, .. }) => format!("threw {message}"),
            Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
        };

        let shared = doc.borrow();
        assert_eq!(run(s, "document.getElementById('p').textContent"), "x");
        assert!(run(s, "document.body.textContent = 'y'").contains("in use"));
        drop(shared);

        let held = doc.borrow_mut();
        assert!(run(s, "document.body.firstChild").contains("in use"));
        drop(held);
        run(s, "document.body.textContent = 'y'");
        assert_eq!(run(s, "document.body.textContent"), "y");
    });
}

#[test]
fn a_write_the_host_blocks_frees_nothing_and_the_next_one_frees_all() {
    let doc = parse_impl("<body></body>");
    let handle: DocHandle = Rc::clone(&doc) as DocHandle;
    let mut realm = realm();
    realm.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
    });
    let start = doc.borrow().node_count();
    realm.enter(|s| run(s, "for (let i = 0; i < 100; i++) document.createElement('div'); true"));
    realm.enter(|s| run(s, GC));
    let shared = doc.borrow();
    realm.enter(|s| {
        run(
            s,
            "try { document.body.appendChild(document.createElement('i')); false } \
             catch (e) { e.message.includes('in use') }",
        )
    });
    drop(shared);
    realm.enter(|s| run(s, CHANGE));
    // the divs, which the blocked write could not free, are freed by the next one
    assert_eq!(doc.borrow().node_count(), start + 1);
}

#[test]
fn a_clone_copies_the_attributes() {
    let doc = parse_impl("<body><div id=a class=k title=t>one</div></body>");
    check_doc(
        Rc::clone(&doc) as DocHandle,
        &["const a = document.getElementById('a'); \
           document.body.appendChild(a.cloneNode()).parentNode === document.body && \
           document.body.appendChild(a.cloneNode(true)).parentNode === document.body"],
    );
    let doc = doc.borrow();
    let Some(body) = doc.children(doc.children(doc.root())[0]).get(1).copied() else {
        panic!("no body");
    };
    let children = doc.children(body);
    assert_eq!(children.len(), 3);
    for &copy in &children[1..] {
        assert_eq!(doc.attribute(copy, "id"), Some("a"));
        assert_eq!(doc.attribute(copy, "class"), Some("k"));
        assert_eq!(doc.attribute(copy, "title"), Some("t"));
    }
}

#[test]
fn setting_text_content_detaches_children_rather_than_freeing_them() {
    assert_eq!(
        eval(
            "<div id=host><span id=kid>keep</span></div>",
            "const kid = document.getElementById('kid'); \
             document.getElementById('host').textContent = 'replaced'; \
             kid.textContent + '|' + document.getElementById('host').textContent",
        ),
        "keep|replaced"
    );
}

#[test]
fn text_content_node_value_and_data_set_what_they_read() {
    check(
        "<!DOCTYPE html><body><div id=a>one<!--c--><i>two</i></div></body>",
        &[
            "const a = document.getElementById('a'); const text = a.firstChild, comment = a.childNodes[1]; \
             (a.textContent = 'x', a.childNodes.length === 1 && a.firstChild instanceof Text && a.textContent === 'x')",
            "(a.textContent = '', a.childNodes.length === 0)",
            "const b = a.appendChild(document.createElement('b')); \
             (a.textContent = null, b.parentNode === null && a.childNodes.length === 0 && a.textContent === '')",
            "(text.textContent = 't', text.data === 't')",
            "(comment.textContent = 'cc', comment.data === 'cc')",
            "(text.nodeValue = 'nv', text.data === 'nv') && (text.nodeValue = null, text.data === '')",
            "(comment.data = 'd', comment.nodeValue === 'd') && (comment.data = null, comment.data === '')",
            "(text.data = undefined, text.data === 'undefined')",
            "(a.nodeValue = 'ignored', a.nodeValue === null && a.childNodes.length === 0)",
            "(document.textContent = 'ignored', document.documentElement !== null)",
            "document.doctype !== null && (document.doctype.textContent = 'x', document.doctype.textContent === null)",
        ],
    );
}

#[test]
fn create_element_lowercases_and_checks_the_name() {
    check(
        "",
        &[
            "const e = document.createElement('DiV'); e instanceof HTMLElement && e.localName === 'div' && e.tagName === 'DIV'",
            "e.namespaceURI === 'http://www.w3.org/1999/xhtml' && e.parentNode === null && e.ownerDocument === document",
            &format!("const t = {THROWN}; ['', '1a', 'a b', 'a>', '-x', 'a/b'].every(n => \
                      t(() => document.createElement(n)) === 'InvalidCharacterError 5')"),
            "[':a', '_x', 'a-b', '\\u00e9t\\u00e9', 'a:b.c'].every(n => t(() => document.createElement(n)) === 'none')",
            "document.createElement('\\u00c9X').localName === '\\u00c9x'",
            "document.createTextNode('t').data === 't' && document.createComment('c').data === 'c'",
            "document.createTextNode(null).data === 'null'",
        ],
    );
}

#[test]
fn dom_exception_is_an_error_with_a_name_and_code() {
    check(
        "",
        &[
            "const e = new DOMException(); e.name === 'Error' && e.message === '' && e.code === 0",
            "const n = new DOMException('gone', 'NotFoundError'); n.code === 8 && n.message === 'gone'",
            "n instanceof Error && Object.getPrototypeOf(DOMException.prototype) === Error.prototype",
            "String(n) === 'NotFoundError: gone' && DOMException.NOT_FOUND_ERR === 8 && n.HIERARCHY_REQUEST_ERR === 3",
            "new DOMException('m', 'Custom').code === 0",
            "try { DOMException(); false } catch (e) { e instanceof TypeError }",
            "!Object.getOwnPropertyDescriptor(globalThis, 'DOMException').enumerable",
        ],
    );
}

/// The class itself inherits from the realm's own Error.prototype: an exception made before
/// `install`, or after a page replaced the global `Error`, is still an `Error`.
#[test]
fn dom_exception_is_an_error_without_install() {
    realm().enter(|s| {
        let made = s.try_catch(|s| {
            s.evaluate("globalThis.Error = function () {}", &origin())?;
            let exception =
                s.new_instance::<DOMException>(DomException::with_name(ErrorName::NotFoundError, "gone"))?;
            let global = s.global();
            s.set(global, "e", exception.into())?;
            let value = s.evaluate(
                "e instanceof Object.getPrototypeOf(RangeError) && String(e) === 'NotFoundError: gone'",
                &origin(),
            )?;
            Ok(s.to_boolean(value))
        });
        match made {
            Ok(ok) => assert!(ok, "the exception is an Error"),
            Err(Caught::Exception { message, .. }) => panic!("{message}"),
            Err(Caught::Terminated(ended)) => panic!("{ended}"),
        }
    });
}

#[test]
fn a_doctype_alone_can_be_replaced_by_the_element() {
    check(
        "<!DOCTYPE html>",
        &[
            "const dt = document.doctype; document.removeChild(document.documentElement); \
             document.childNodes.length === 1",
            "const html = document.createElement('html'); document.replaceChild(html, dt) === dt",
            "document.documentElement === html && document.doctype === null",
        ],
    );
}

#[test]
fn get_attribute_lower_cases_the_name_of_an_html_element_only() {
    check(
        "<body><div id=d data-X=1></div><svg id=s viewBox='0 0 1 1'></svg></body>",
        &[
            "const d = document.getElementById('d'), svg = document.getElementById('s'); \
             d.getAttribute('DATA-x') === '1' && d.getAttribute('missing') === null",
            "svg.getAttribute('viewBox') === '0 0 1 1' && svg.getAttribute('viewbox') === null",
            "d.hasAttribute('Data-X') && !d.hasAttribute('nope') && d.hasAttributes()",
            "(d.setAttribute('Title', 't'), d.getAttribute('title') === 't')",
            "(svg.setAttribute('fooBar', 'b'), svg.getAttribute('fooBar') === 'b' && svg.getAttribute('foobar') === null)",
            "!document.createElement('p').hasAttributes()",
        ],
    );
}

#[test]
fn set_attribute_appends_a_new_name_and_keeps_the_place_of_an_old_one() {
    check(
        "<body><div id=d a=1 b=2></div></body>",
        &[
            "const d = document.getElementById('d'); \
             (d.setAttribute('c', '3'), d.setAttribute('a', '4'), d.getAttributeNames().join() === 'id,a,b,c')",
            "d.getAttribute('a') === '4'",
            "(d.removeAttribute('a'), d.removeAttribute('missing'), d.getAttributeNames().join() === 'id,b,c')",
            "Array.isArray(d.getAttributeNames()) && d.getAttributeNames() !== d.getAttributeNames()",
            "(d.setAttribute('e', ''), d.getAttribute('e') === '' && d.hasAttribute('e'))",
            "(d.setAttribute('n', null), d.getAttribute('n') === 'null')",
        ],
    );
}

#[test]
fn an_invalid_attribute_name_throws_and_changes_nothing() {
    check(
        "<body><div id=d></div></body>",
        &[
            "const d = document.getElementById('d'); true",
            &format!("({THROWN})(() => d.setAttribute('', 'v')) === 'InvalidCharacterError 5'"),
            &format!("({THROWN})(() => d.setAttribute('a b', 'v')) === 'InvalidCharacterError 5'"),
            &format!("({THROWN})(() => d.setAttribute('a=b', 'v')) === 'InvalidCharacterError 5'"),
            &format!("({THROWN})(() => d.toggleAttribute('a>b')) === 'InvalidCharacterError 5'"),
            "d.getAttributeNames().join() === 'id'",
            "(d.setAttribute('1-x', 'v'), d.getAttribute('1-x') === 'v')",
            &format!("({THROWN})(() => d.setAttribute('x')).startsWith('not a DOMException: TypeError')"),
        ],
    );
}

#[test]
fn toggle_attribute_adds_or_removes_unless_forced() {
    check(
        "<body><div id=d></div></body>",
        &[
            "const d = document.getElementById('d'); d.toggleAttribute('hidden') === true && d.getAttribute('hidden') === ''",
            "d.toggleAttribute('hidden', true) === true && d.hasAttribute('hidden')",
            "d.toggleAttribute('HIDDEN') === false && !d.hasAttribute('hidden')",
            "d.toggleAttribute('hidden', false) === false && !d.hasAttribute('hidden')",
            "d.toggleAttribute('hidden', undefined) === true && d.toggleAttribute('hidden', 0) === false",
        ],
    );
}

#[test]
fn id_and_class_name_reflect_their_attributes() {
    check(
        "<body><div id=d class='a b'></div><p></p></body>",
        &[
            "const d = document.getElementById('d'), p = document.body.lastChild; \
             d.id === 'd' && d.className === 'a b' && p.id === '' && p.className === ''",
            "(d.id = 'e', document.getElementById('d') === null && document.getElementById('e') === d)",
            "d.getAttribute('id') === 'e'",
            "(p.id = 'e', document.getElementById('e') === d)",
            "(d.removeAttribute('id'), document.getElementById('e') === p && d.id === '')",
            "(d.className = 'x', d.getAttribute('class') === 'x' && d.classList.contains('x'))",
            "(p.className = '', p.getAttribute('class') === '')",
        ],
    );
}

#[test]
fn class_list_is_one_live_list_per_element() {
    check(
        "<body><div id=d class=' a  b a '></div><p id=p></p></body>",
        &[
            "const d = document.getElementById('d'), list = d.classList; \
             list === d.classList && list instanceof DOMTokenList && list !== document.getElementById('p').classList",
            "list.length === 2 && list[0] === 'a' && list[1] === 'b' && list[2] === undefined",
            "list.item(1) === 'b' && list.item(2) === null && list.value === ' a  b a ' && String(list) === ' a  b a '",
            "[...list].join() === 'a,b' && list.contains('a') && !list.contains('c')",
            "(d.setAttribute('class', 'z'), list.length === 1 && list[0] === 'z')",
            "Object.keys(list).join() === '0'",
            "typeof list.forEach === 'function' && list.entries().next().value.join() === '0,z'",
        ],
    );
}

#[test]
fn class_list_changes_write_the_attribute_back() {
    check(
        "<body><div id=d class='a  b'></div><p id=p></p></body>",
        &[
            "const d = document.getElementById('d'), list = d.classList; \
             (list.add('c', 'a', 'c'), d.className === 'a b c')",
            "(list.remove('a', 'x'), d.className === 'b c')",
            "list.toggle('b') === false && list.toggle('d') === true && d.className === 'c d'",
            "list.toggle('c', true) === true && list.toggle('e', false) === false && d.className === 'c d'",
            "list.replace('x', 'y') === false && list.replace('c', 'y') === true && d.className === 'y d'",
            "list.replace('y', 'd') === true && d.className === 'd'",
            "list.toggle('u', undefined) === true && list.toggle('u', undefined) === false && d.className === 'd'",
            "(list.value = ' q  r ', d.getAttribute('class') === ' q  r ' && list.length === 2)",
            "(d.classList = 's t', d.className === 's t' && d.classList === list)",
            "const p = document.getElementById('p'); (p.classList.remove('a'), p.classList.toggle('a', false), !p.hasAttribute('class'))",
            "(p.classList.add(), !p.hasAttribute('class'))",
        ],
    );
}

#[test]
fn the_value_setter_called_without_a_value_sets_undefined() {
    check(
        "<body><div id=d class=a></div></body>",
        &[
            "const d = document.getElementById('d'), list = d.classList; \
             (Object.getOwnPropertyDescriptor(DOMTokenList.prototype, 'value').set.call(list), d.className === 'undefined')",
            "(Object.getOwnPropertyDescriptor(Element.prototype, 'classList').set.call(d), d.className === 'undefined')",
        ],
    );
}

/// `[PutForwards=value]`: assigning to `classList` reads `classList` and sets its `value`,
/// both through what a script put there, and passes the value on unconverted.
#[test]
fn class_list_assignment_goes_through_the_lists_value() {
    check(
        "<body><div id=d class=a></div><p id=p class=b></p></body>",
        &[
            "const d = document.getElementById('d'), p = document.getElementById('p'); let seen; \
             Object.defineProperty(d.classList, 'value', { set(v) { seen = v; } }); \
             (d.classList = 5, seen === 5 && d.className === 'a')",
            "Object.defineProperty(p.classList, 'value', { get() { return 'b'; }, configurable: true }); \
             (p.classList = 'v', p.className === 'b')",
            &format!("({THROWN})(() => {{ 'use strict'; p.classList = 'v'; }}) === 'none'"),
            "(delete p.classList.value, true)",
            "(p.classList = { toString() { return 'w'; } }, p.className === 'w')",
            "const pl = p.classList; Object.defineProperty(Element.prototype, 'classList', { get() { return pl; } }); \
             (d.classList = 'z', p.className === 'z' && d.className === 'a')",
            "Object.defineProperty(Element.prototype, 'classList', { get() { return 1; } }); true",
            &format!("({THROWN})(() => {{ d.classList = 'y'; }}).startsWith('not a DOMException: TypeError')"),
        ],
    );
}

#[test]
fn a_bad_token_throws_before_anything_changes() {
    check(
        "<body><div id=d class=a></div></body>",
        &[
            "const list = document.getElementById('d').classList; true",
            &format!("({THROWN})(() => list.add('b', '')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => list.add('b', 'c d')) === 'InvalidCharacterError 5'"),
            &format!("({THROWN})(() => list.remove('a', '')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => list.toggle('a b')) === 'InvalidCharacterError 5'"),
            &format!("({THROWN})(() => list.replace('a b', '')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => list.replace('a', 'b\\tc')) === 'InvalidCharacterError 5'"),
            "list.value === 'a'",
            &format!("({THROWN})(() => list.supports('a')).startsWith('not a DOMException: TypeError')"),
            &format!("({THROWN})(() => list.toggle()).startsWith('not a DOMException: TypeError')"),
            &format!("({THROWN})(() => DOMTokenList.prototype.add.call({{}}, 'a')).startsWith('not a DOMException: TypeError')"),
        ],
    );
}

#[test]
fn a_name_or_token_that_is_not_text_matches_nothing_stored() {
    check(
        "<body><div id=d data-\u{fffd}=v class='\u{fffd} k'></div></body>",
        &[
            "const d = document.getElementById('d'), list = d.classList; \
             d.getAttribute('data-\\ud800') === null && !d.hasAttribute('data-\\udc00') && d.getAttribute('data-\\ufffd') === 'v'",
            "!list.contains('\\ud800') && list.contains('\\ufffd')",
            "(list.remove('\\ud800'), d.className === '\\ufffd k')",
            "list.replace('\\ud800', 'x') === false && d.className === '\\ufffd k'",
            "(d.removeAttribute('data-\\ud800'), d.getAttributeNames().join() === 'id,data-\\ufffd,class')",
            "list.toggle('\\ud800', false) === false && d.className === '\\ufffd k'",
            "list.toggle('\\ud800') === true && d.className === '\\ufffd k'",
            "d.toggleAttribute('data-\\ud800', false) === false && d.getAttribute('data-\\ufffd') === 'v'",
            "d.toggleAttribute('data-\\ud800') === true && d.getAttributeNames().join() === 'id,data-\\ufffd,class' && d.getAttribute('data-\\ufffd') === 'v'",
        ],
    );
}

#[test]
fn an_id_set_on_a_detached_element_is_found_once_it_is_inserted() {
    check(
        "<body><p id=x></p></body>",
        &[
            "const e = document.createElement('div'); (e.id = 'y', document.getElementById('y') === null)",
            "(document.body.appendChild(e), document.getElementById('y') === e)",
            "(e.id = 'x', document.getElementById('x') === document.body.firstChild)",
            "(document.body.insertBefore(e, document.body.firstChild), document.getElementById('x') === e)",
        ],
    );
}

#[test]
fn class_list_works_on_svg_and_on_a_removed_element() {
    check(
        "<body><svg id=s class=a></svg><div id=d class=b></div></body>",
        &[
            "const svg = document.getElementById('s'), d = document.getElementById('d'), list = d.classList; \
             (svg.classList.add('c'), svg.getAttribute('class') === 'a c' && svg.classList[1] === 'c')",
            "(d.remove(), list.add('z'), d.className === 'b z' && d.classList === list)",
        ],
    );
}

const QUERY_PAGE: &str = "<!DOCTYPE html><body><div id=a class='x y'><p id=p1 class=x>one</p>\
    <span id=s1><p id=p2 class='y x'></p></span>text</div><p id=p3 name=n3></p>\
    <svg id=svg><foreignObject id=fo></foreignObject></svg><x\u{FFFD}></x\u{FFFD}></body>";

/// The ids of a list's items, joined.
const IDS: &str = "(list) => Array.from(list, (e) => e.id).join(' ')";

#[test]
fn query_selector_finds_descendants_in_tree_order() {
    check(
        QUERY_PAGE,
        &[
            &format!("({IDS})(document.querySelectorAll('p, div')) === 'a p1 p2 p3'"),
            &format!("({IDS})(document.getElementById('a').querySelectorAll('div, .x')) === 'p1 p2'"),
            "document.getElementById('a').querySelectorAll('div p').length === 2",
            "document.querySelector('span > p.x').id === 'p2'",
            "document.querySelector('.x:not(div)').id === 'p1'",
            "document.querySelector('#nosuch') === null",
            "document.querySelector('p:nth-child(2)').id === 'p3'",
            "document.querySelector('[name=n3]').id === 'p3'",
            "document.getElementById('a').querySelector('#a') === null",
            "document.querySelectorAll('p') instanceof NodeList",
        ],
    );
}

#[test]
fn a_selector_that_does_not_parse_is_a_syntax_error() {
    check(
        QUERY_PAGE,
        &[
            &format!("({THROWN})(() => document.querySelector('')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => document.querySelectorAll('p,')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => document.body.querySelector('p >')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => document.body.querySelectorAll('[a')) === 'SyntaxError 12'"),
        ],
    );
}

#[test]
fn query_selector_all_is_static() {
    check(
        QUERY_PAGE,
        &[
            "const found = document.querySelectorAll('p'); \
             document.body.appendChild(document.createElement('p')); \
             document.getElementById('p1').remove(); \
             found.length === 3 && found[0].id === 'p1' && found.item(2).id === 'p3' && found.item(3) === null",
            "document.querySelectorAll('p') !== document.querySelectorAll('p')",
        ],
    );
}

#[test]
fn children_is_live_the_same_object_and_only_elements() {
    check(
        QUERY_PAGE,
        &[
            "const a = document.getElementById('a'), kids = a.children; true",
            "kids === a.children && kids instanceof HTMLCollection",
            &format!("({IDS})(kids) === 'p1 s1' && kids.length === 2 && a.childNodes.length === 3"),
            "kids[1].id === 's1' && kids.item(0).id === 'p1' && kids[2] === undefined && kids.item(2) === null",
            "kids.namedItem('s1').id === 's1' && kids.namedItem('') === null && kids.namedItem('nosuch') === null",
            &format!("(a.appendChild(document.createElement('i')), a.firstChild.remove(), ({IDS})(kids) === 's1 ')"),
            "document.children.length === 1 && document.children[0] === document.documentElement",
        ],
    );
}

#[test]
fn named_item_takes_the_id_then_the_name_of_an_html_element() {
    check(
        "<body><p name=k id=first></p><svg name=k2></svg><b id=k></b><em id='' name=''></em></body>",
        &[
            "document.body.children.namedItem('') === null",
            "document.body.children.namedItem('k').id === 'first'",
            "document.body.children.namedItem('first').id === 'first'",
            "document.body.children.namedItem('k2') === null",
        ],
    );
}

#[test]
fn get_elements_by_tag_name_is_live_and_lower_cases_for_html() {
    check(
        QUERY_PAGE,
        &[
            "const ps = document.getElementsByTagName('P'); true",
            &format!("({IDS})(ps) === 'p1 p2 p3' && ps instanceof HTMLCollection"),
            "(document.getElementById('p2').remove(), ps.length === 2)",
            "(document.body.appendChild(document.createElement('p')), ps.length === 3)",
            "document.getElementsByTagName('foreignObject')[0].id === 'fo'",
            "document.getElementsByTagName('FOREIGNOBJECT').length === 0",
            &format!("({IDS})(document.getElementById('a').getElementsByTagName('*')) === 'p1 s1'"),
            "document.getElementsByTagName('x\\uFFFD').length === 1 && document.getElementsByTagName('x\\uD800').length === 0",
        ],
    );
}

#[test]
fn get_elements_by_class_name_needs_every_class_and_is_live() {
    check(
        QUERY_PAGE,
        &[
            "const xy = document.getElementsByClassName(' y x  y'); true",
            &format!("({IDS})(xy) === 'a p2'"),
            &format!("({IDS})(document.getElementById('a').getElementsByClassName('x')) === 'p1 p2'"),
            "document.getElementsByClassName('').length === 0 && document.getElementsByClassName(' \\t').length === 0",
            &format!("(document.getElementById('p1').className = 'y x', ({IDS})(xy) === 'a p1 p2')"),
            "document.getElementsByClassName('X').length === 0",
            "document.getElementsByClassName('x \\uD800').length === 0",
            "(document.getElementById('p3').className = '\\uD800', document.getElementsByClassName('\\uFFFD').length === 1)",
            "document.getElementsByClassName('\\uD800').length === 0",
        ],
    );
}

/// Ported from the rquickjs bindings.
#[test]
fn a_removed_class_attribute_stops_class_selectors_matching() {
    let value = eval(
        "<div id=d class='x y'></div>",
        "var d = document.getElementById('d'); \
         d.removeAttribute('class'); \
         String(document.querySelector('.x')) + ' ' + String(document.querySelector('.y'))",
    );
    assert_eq!(value, "null null");
}

#[test]
fn a_query_does_not_look_into_a_shadow_tree() {
    check(
        "<body><div id=h><template shadowrootmode=open><p class=x id=in></p></template></div>\
         <p class=x id=out></p></body>",
        &[
            &format!("({IDS})(document.querySelectorAll('p')) === 'out'"),
            &format!("({IDS})(document.getElementsByClassName('x')) === 'out'"),
            &format!("({IDS})(document.getElementsByTagName('p')) === 'out'"),
            "document.getElementById('h').children.length === 0",
        ],
    );
}

/// No script can reach a fragment yet (there is no createDocumentFragment), so its members are
/// only checked to be there.
#[test]
fn a_fragment_has_the_parent_node_members() {
    check(
        PAGE,
        &[
            "['children', 'querySelector', 'querySelectorAll'].every((m) => m in DocumentFragment.prototype)",
            "!('getElementsByTagName' in DocumentFragment.prototype)",
            "['getElementsByTagName', 'getElementsByClassName'].every((m) => m in Element.prototype && m in Document.prototype)",
        ],
    );
}

#[test]
fn an_html_collection_iterates_like_an_array() {
    check(
        QUERY_PAGE,
        &[
            "const kids = document.getElementById('a').children; true",
            "typeof kids[Symbol.iterator] === 'function' && kids[Symbol.iterator] === Array.prototype.values",
            "[...kids].map((e) => e.id).join(' ') === 'p1 s1'",
            "(() => { const seen = []; for (const e of document.getElementsByTagName('p')) seen.push(e.id); \
             return seen.join(' ') === 'p1 p2 p3'; })()",
            "!('forEach' in kids) && !('entries' in kids)",
        ],
    );
}

#[test]
fn whitespace_round_a_comma_and_scope_in_a_selector() {
    check(
        QUERY_PAGE,
        &[
            &format!("({IDS})(document.querySelectorAll('p , div')) === 'a p1 p2 p3'"),
            &format!("({IDS})(document.querySelectorAll('p\\n,div')) === 'a p1 p2 p3'"),
            "const a = document.getElementById('a'); true",
            &format!("({IDS})(a.querySelectorAll(':scope > p')) === 'p1'"),
            &format!("({IDS})(a.querySelectorAll(':scope p')) === 'p1 p2'"),
            "a.querySelector(':scope') === null",
            // on the document `:scope` is the root element
            "document.querySelector(':scope') === document.documentElement",
            "document.querySelectorAll(':scope').length === 1",
            "document.querySelector(':scope > body') === document.body",
            "document.querySelectorAll(':scope > body, :scope > head').length === 2",
            &format!("({IDS})(document.body.querySelectorAll(':scope > p')) === 'p3'"),
        ],
    );
}

#[test]
fn query_selector_follows_the_html_case_rules_and_refuses_invalid_selectors() {
    check(
        QUERY_PAGE,
        &[
            &format!("({IDS})(document.querySelectorAll('P.x, DIV')) === 'a p1 p2'"),
            "document.querySelector('[NAME=n3]').id === 'p3'",
            &format!("({IDS})(document.querySelectorAll('[class] p')) === 'p1 p2'"),
            &format!("({IDS})(document.getElementById('a').querySelectorAll(':SCOPE > P')) === 'p1'"),
            "document.querySelector('FOREIGNOBJECT') === null && document.querySelector('foreignObject').id === 'fo'",
            &format!("({THROWN})(() => document.querySelector(':nosuch')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => document.querySelector('p > > span')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => document.querySelector('..x')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => document.querySelector('#1a')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => document.querySelector('svg|p')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => document.querySelector(':not()')) === 'SyntaxError 12'"),
        ],
    );
}

/// `*|p` is `p` in any namespace, but an escaped `\*` is a prefix like any other, and a selector
/// string declares none. `\*` alone is an element named `*`, not every element.
#[test]
fn query_selector_reads_an_escaped_asterisk_as_an_identifier() {
    check(
        QUERY_PAGE,
        &[
            "document.querySelector('*|p').id === 'p1'",
            "document.querySelector('*|*').tagName === 'HTML'",
            &format!("({THROWN})(() => document.querySelector('\\\\*|p')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => document.querySelectorAll('\\\\*|*')) === 'SyntaxError 12'"),
            &format!("({THROWN})(() => document.body.querySelector('*|p, \\\\*|p')) === 'SyntaxError 12'"),
            "document.querySelector('\\\\*') === null && document.querySelector('*|\\\\*') === null",
            "document.querySelector('*').tagName === 'HTML'",
        ],
    );
}

#[test]
fn query_selector_in_quirks_mode_and_in_a_detached_subtree() {
    check(
        "<body><div id=a class='x Y'><p id=B class=x></p></div></body>",
        &[
            &format!("({IDS})(document.querySelectorAll('.X')) === 'a B'"),
            "document.querySelector('#b').id === 'B' && document.querySelector('.y').id === 'a'",
            "document.querySelector('\\uFEFFp') === null && document.querySelector('p').id === 'B'",
            "const d = document.createElement('div'), s = document.createElement('span'), p = document.createElement('p'); \
             d.appendChild(s); s.appendChild(p); true",
            // the root's own ancestors and the root itself count for matching
            "d.querySelector('div p') === p && d.querySelector('div span p') === p && d.querySelector('div > span > p') === p",
            "const top = document.createElement('section'); top.appendChild(d); true",
            "top.querySelector('div p') === p && top.querySelector('div span p') === p && top.querySelector('div > span > p') === p",
            "(document.getElementById('a').remove(), document.querySelector('.x') === null)",
        ],
    );
}

#[test]
fn class_names_compare_without_case_in_quirks_mode() {
    check(
        "<body><div id=a class='x Y'><p id=b class=x></p></div></body>",
        &[
            "document.compatMode === undefined || document.compatMode === 'BackCompat'",
            &format!("({IDS})(document.getElementsByClassName('X y')) === 'a'"),
            &format!("({IDS})(document.getElementsByClassName('X')) === 'a b'"),
        ],
    );
}

/// An index loop that only reads a live collection walks the tree once, not once per `length`
/// and `[i]`; a change to the document makes it walk the tree once more.
#[test]
fn an_index_loop_over_a_live_collection_is_linear() {
    let html = format!("<body>{}</body>", "<div class=c><span></span></div>".repeat(500));
    let Ok(doc) = Rc::try_unwrap(parse_impl(&html)) else {
        panic!("document still shared");
    };
    let tree = Rc::new(RefCell::new(Counting {
        doc: doc.into_inner(),
        lists: std::cell::Cell::new(0),
        walks: std::cell::Cell::new(0),
        gone: None,
    }));
    check_doc(
        tree.clone(),
        &[
            "const walk = (c) => { let n = 0; for (let i = 0; i < c.length; i++) if (c[i]) n++; return n; }; true",
            "const all = document.getElementsByTagName('*'), cs = document.getElementsByClassName('c'), \
             kids = document.body.children; true",
            "walk(all) === 1003 && walk(all) === 1003",
            "walk(cs) === 500 && walk(cs) === 500",
            "walk(kids) === 500 && walk(kids) === 500",
            "(cs[0].className = 'd', walk(cs) === 499 && walk(cs) === 499)",
        ],
    );
    assert_eq!(tree.borrow().walks.get(), 4);
}

/// An index loop that only reads a token list splits the attribute once, not once per
/// `length` and `[i]`.
#[test]
fn an_index_loop_over_a_token_list_is_linear() {
    let classes: Vec<String> = (0..5000).map(|n| format!("c{n}")).collect();
    let html = format!("<body><p id=p class='{}'></p></body>", classes.join(" "));
    let started = std::time::Instant::now();
    check(
        &html,
        &[
            "const list = document.getElementById('p').classList; true",
            "(() => { let n = 0; for (let i = 0; i < list.length; i++) if (list[i] && list.item(i)) n++; return n; })() === 5000",
            "(list.add('x'), list.length === 5001 && list[5000] === 'x')",
            "(document.getElementById('p').className = 'a b', list.length === 2 && list[1] === 'b')",
        ],
    );
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(3), "took {took:?}");
}

/// Runs each script (each must be true) on a realm with `html` as its document, each in an
/// `enter` of its own, and gives the document's node count after each.
fn node_counts(html: &str, scripts: &[&str]) -> Vec<usize> {
    let doc = parse_impl(html);
    let handle: DocHandle = Rc::clone(&doc) as DocHandle;
    let mut realm = realm();
    realm.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
    });
    let mut counts = Vec::new();
    for &script in scripts {
        realm.enter(|s| run(s, script));
        counts.push(doc.borrow().node_count());
    }
    counts
}

/// A full collection, run as a task when the `enter` ends (see [`node_counts`]), so that it
/// takes all a script can no longer reach. A `gc()` that runs at once also scans the native
/// stack for pointers into the cppgc heap, and a stale word there (one a test thread before
/// left on a reused stack, say) can keep a tree alive now and then.
const GC: &str = "gc({ type: 'major', execution: 'async' }); true";

/// A change after a collection: frees what the collection left unreachable, and adds one node.
const CHANGE: &str = "document.body.appendChild(document.createElement('i')); true";

#[test]
fn elements_a_script_makes_and_drops_are_freed() {
    let counts = node_counts(
        "<body><p id=p>x</p></body>",
        &[
            "true",
            "for (let i = 0; i < 2000; i++) document.createElement('div'); true",
            "for (let i = 0; i < 100; i++) { document.createTextNode('t'); document.createComment('c'); } true",
            "document.body.removeChild(document.getElementById('p')); true",
            GC,
            CHANGE,
        ],
    );
    assert_eq!(counts[1], counts[0] + 2000);
    assert_eq!(counts[2], counts[1] + 200);
    // the removed p and its text are kept while the script may still hold the p
    assert_eq!(counts[3], counts[2], "{counts:?}");
    assert_eq!(counts[5], counts[0] - 2 + 1, "{counts:?}");
}

#[test]
fn text_content_in_a_loop_frees_the_children_it_replaces() {
    // the old text nodes never had a wrapper: freed at once, no collection needed
    let counts = node_counts(
        "<body><p id=p>x</p></body>",
        &[
            "true",
            "const p = document.getElementById('p'); for (let i = 0; i < 1000; i++) p.textContent = 'x' + i; true",
        ],
    );
    assert_eq!(counts[1], counts[0], "{counts:?}");

    // the old text nodes had a wrapper: freed once it is collected
    let counts = node_counts(
        "<body><p id=p>x</p></body>",
        &[
            "true",
            "const p = document.getElementById('p'); \
             for (let i = 0; i < 500; i++) { p.firstChild.mark = i; p.textContent = 'x' + i } true",
            GC,
            CHANGE,
            "p.textContent === 'x499'",
        ],
    );
    // the first text node and the 499 made by the loop, each marked before it was replaced
    assert_eq!(counts[1], counts[0] + 500);
    assert_eq!(counts[3], counts[0] + 1, "{counts:?}");
}

#[test]
fn copies_a_script_drops_are_freed() {
    let counts = node_counts(
        "<body><div id=d><p>a<b>b</b></p><!--c--></div></body>",
        &[
            "true",
            "const d = document.getElementById('d'); for (let i = 0; i < 100; i++) d.cloneNode(true); true",
            GC,
            CHANGE,
        ],
    );
    assert_eq!(counts[1], counts[0] + 600);
    assert_eq!(counts[3], counts[0] + 1, "{counts:?}");
}

#[test]
fn a_removed_tree_is_freed_with_its_template_and_shadow_contents() {
    let counts = node_counts(
        "<body><div id=h><template shadowrootmode=open><span>s</span></template>light</div>\
         <section id=t><template><b>x</b></template></section></body>",
        &[
            "true",
            "document.getElementById('h').remove(); document.getElementById('t').remove(); true",
            GC,
            CHANGE,
        ],
    );
    // freed: the div, its shadow root, the span, its text and "light"; the section, the
    // template, its contents and their b and text. The change adds one
    assert_eq!(counts[3], counts[0] - 10 + 1, "{counts:?}");
}

#[test]
fn a_node_a_script_holds_is_not_freed() {
    check(
        "<body><p id=p>old</p></body>",
        &[
            "globalThis.kept = document.getElementById('p').removeChild(document.getElementById('p').firstChild); true",
            GC,
            CHANGE,
            "kept.data === 'old' && kept.parentNode === null",
            "document.getElementById('p').appendChild(kept) === kept && document.getElementById('p').textContent === 'old'",
        ],
    );
}

#[test]
fn a_held_node_keeps_every_wrapper_of_its_tree() {
    check(
        "<body></body>",
        &[
            "{ const r = document.createElement('div'); \
             r.appendChild(document.createElement('p')).appendChild(document.createElement('span')); \
             r.firstChild.firstChild.mark = 'm'; \
             globalThis.ref = new WeakRef(r.firstChild.firstChild); \
             globalThis.seen = new WeakMap([[r.firstChild.firstChild, 1]]); \
             globalThis.root = r } true",
            GC,
            CHANGE,
            // the span is reached through the p, which never had a wrapper of its own kept
            "root.firstChild.firstChild.mark === 'm'",
            "ref.deref() === root.firstChild.firstChild",
            "seen.get(root.firstChild.firstChild) === 1",
            // holding the deepest node keeps the root too
            "globalThis.leaf = root.firstChild.firstChild; root.mark = 'r'; delete globalThis.root; true",
            GC,
            CHANGE,
            "leaf.parentNode.parentNode.mark === 'r'",
        ],
    );
}

#[test]
fn a_tree_put_back_in_the_document_keeps_its_wrappers() {
    check(
        "<body></body>",
        &[
            "{ const r = document.createElement('div'); r.appendChild(document.createElement('span')).mark = 's'; \
             globalThis.root = r } true",
            GC,
            CHANGE,
            "document.body.appendChild(root); delete globalThis.root; true",
            GC,
            CHANGE,
            // after the `i` the first change added
            "document.body.childNodes[1].firstChild.mark === 's'",
        ],
    );
}

#[test]
fn a_node_moved_to_another_tree_lives_with_that_tree() {
    let counts = node_counts(
        "<body></body>",
        &[
            "true",
            "{ const a = document.createElement('div'); const c = a.appendChild(document.createElement('span')); \
             c.mark = 'c'; a.appendChild(document.createElement('em')); \
             globalThis.b = document.createElement('section'); b.appendChild(c) } true",
            GC,
            CHANGE,
            "b.firstChild.mark === 'c' && b.firstChild.parentNode === b",
        ],
    );
    // a and its em are freed; b and the span stay
    assert_eq!(counts[1], counts[0] + 4);
    assert_eq!(counts[3], counts[0] + 2 + 1, "{counts:?}");
}

#[test]
fn a_list_keeps_its_node() {
    check(
        "<body></body>",
        &[
            "globalThis.kids = (() => { const d = document.createElement('div'); \
             d.appendChild(document.createElement('i')); return d.childNodes })(); \
             globalThis.classes = (() => { const d = document.createElement('div'); \
             d.className = 'a'; return d.classList })(); true",
            GC,
            CHANGE,
            "kids.length === 1 && kids[0].nodeName === 'I'",
            "classes.contains('a') && (classes.add('b'), classes.value === 'a b')",
        ],
    );
}

#[test]
fn a_static_list_keeps_the_trees_its_nodes_went_to() {
    let counts = node_counts(
        "<body></body>",
        &[
            "true",
            // the spans never had a wrapper; emptying the div makes each a tree of its own
            "{ const d = document.createElement('div'); \
             d.appendChild(document.createElement('span')).appendChild(document.createElement('b')); \
             d.appendChild(document.createElement('span')); \
             globalThis.found = d.querySelectorAll('span'); d.textContent = '' } true",
            GC,
            CHANGE,
            "found.length === 2 && found[0].firstChild.nodeName === 'B' && found[1].parentNode === null",
            "found[0].firstChild.mark = 'm'; true",
            GC,
            CHANGE,
            "found[0].firstChild.mark === 'm'",
            "delete globalThis.found; true",
            GC,
            CHANGE,
        ],
    );
    assert_eq!(counts[1], counts[0] + 4);
    // the div is freed, the spans and the b stay with the list
    assert_eq!(counts[3], counts[0] + 3 + 1, "{counts:?}");
    assert_eq!(counts[11], counts[0] + 3, "{counts:?}");
}

#[test]
fn a_live_collection_keeps_its_root() {
    let counts = node_counts(
        "<body></body>",
        &[
            "true",
            "{ const d = document.createElement('div'); d.mark = 'd'; \
             d.appendChild(document.createElement('span')).appendChild(document.createElement('b')); \
             globalThis.bs = d.getElementsByTagName('b'); \
             const e = document.createElement('div'); e.className = 'x'; \
             e.appendChild(document.createElement('p')).className = 'x'; \
             globalThis.xs = e.getElementsByClassName('x'); \
             const f = document.createElement('div'); f.appendChild(document.createElement('em')); \
             globalThis.kids = f.children } true",
            GC,
            CHANGE,
            "bs.length === 1 && bs[0].parentNode.parentNode.mark === 'd'",
            "xs.length === 1 && xs[0].nodeName === 'P'",
            "kids.length === 1 && kids[0].nodeName === 'EM'",
            "delete globalThis.bs; delete globalThis.xs; delete globalThis.kids; true",
            GC,
            CHANGE,
        ],
    );
    assert_eq!(counts[1], counts[0] + 7);
    assert_eq!(counts[3], counts[0] + 7 + 1, "{counts:?}");
    assert_eq!(counts[9], counts[0] + 2, "{counts:?}");
}

#[test]
fn children_lives_as_long_as_its_node() {
    let counts = node_counts(
        "<body></body>",
        &[
            "true",
            "{ const d = document.createElement('div'); d.appendChild(document.createElement('p')); \
             d.children.mark = 'k'; globalThis.root = d; document.body.children.mark = 'b' } true",
            GC,
            CHANGE,
            "root.children.mark === 'k' && root.children === root.children && document.body.children.mark === 'b'",
            "delete globalThis.root; true",
            GC,
            CHANGE,
        ],
    );
    assert_eq!(counts[1], counts[0] + 2);
    // the div and its p are freed once nothing holds the div, though its children was read
    assert_eq!(counts[7], counts[0] + 2, "{counts:?}");
}

#[test]
fn wrappers_of_the_document_outlive_every_collection() {
    let counts = node_counts(
        "<body><p id=p>x</p></body>",
        &[
            "true",
            "document.getElementById('p').firstChild.mark = 1; true",
            GC,
            CHANGE,
            "document.getElementById('p').firstChild.mark === 1",
        ],
    );
    assert_eq!(counts[3], counts[0] + 1);
}

#[test]
fn freeing_a_wide_tree_is_linear() {
    let html = format!("<body><div id=w>{}</div></body>", "<i></i>".repeat(80000));
    let started = std::time::Instant::now();
    let counts = node_counts(
        &html,
        &["true", "document.getElementById('w').remove(); true", GC, CHANGE],
    );
    let took = started.elapsed();
    assert_eq!(counts[3], counts[0] - 80001 + 1, "{counts:?}");
    assert!(took < std::time::Duration::from_secs(3), "took {took:?}");
}

#[test]
fn freeing_a_select_with_many_options_is_linear() {
    // a select left without an enabled option walks its list on every option it loses
    let html = format!(
        "<body><select id=s>{}</select></body>",
        "<option disabled>o</option>".repeat(20000)
    );
    let started = std::time::Instant::now();
    let counts = node_counts(
        &html,
        &["true", "document.getElementById('s').remove(); true", GC, CHANGE],
    );
    let took = started.elapsed();
    assert_eq!(counts[3], counts[0] - 40001 + 1, "{counts:?}");
    assert!(took < std::time::Duration::from_secs(3), "took {took:?}");
}

#[test]
fn insert_before_moves_a_node_out_of_the_tree_it_leaves() {
    let counts = node_counts(
        "<body></body>",
        &[
            "true",
            "{ const a = document.createElement('div'); const c = a.appendChild(document.createElement('span')); \
             c.mark = 'c'; a.appendChild(document.createElement('em')); \
             globalThis.b = document.createElement('section'); const first = b.appendChild(document.createElement('p')); \
             b.insertBefore(c, first) } true",
            GC,
            CHANGE,
            "b.firstChild.mark === 'c' && b.firstChild.parentNode === b && b.lastChild.nodeName === 'P'",
        ],
    );
    // a and its em are freed; b, its p and the span stay
    assert_eq!(counts[1], counts[0] + 5);
    assert_eq!(counts[3], counts[0] + 3 + 1, "{counts:?}");
}

#[test]
fn replace_child_frees_the_node_it_takes_out() {
    let counts = node_counts(
        "<body><p id=p>x</p></body>",
        &[
            "true",
            "{ const p = document.getElementById('p'); const n = document.createElement('b'); n.mark = 'n'; \
             p.firstChild.mark = 'o'; p.replaceChild(n, p.firstChild) } true",
            GC,
            CHANGE,
            "document.getElementById('p').firstChild.mark === 'n'",
        ],
    );
    // the b is added and the old text freed
    assert_eq!(counts[1], counts[0] + 1);
    assert_eq!(counts[3], counts[0] + 1, "{counts:?}");
}

/// Runs `script`, which must be true.
fn run(s: &mut <V8 as Runtime>::Scope<'_>, script: &str) {
    match s.try_catch(|s| s.evaluate(script, &origin())) {
        Ok(value) => assert!(s.to_boolean(value), "{script}"),
        Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
        Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
    }
}

#[test]
fn a_node_the_host_pinned_is_not_freed_until_it_lets_go() {
    let doc = parse_impl("<body><p id=p>x</p><p id=q>y</p></body>");
    let (pinned, other) = {
        let doc = doc.borrow();
        let (Some(p), Some(q)) = (doc.node_by_named_id("p"), doc.node_by_named_id("q")) else {
            panic!("no p or q");
        };
        (doc.children(p)[0], doc.children(q)[0])
    };
    // as the host would for a hovered node
    doc.borrow_mut().pin(pinned);
    let handle: DocHandle = Rc::clone(&doc) as DocHandle;
    realm().enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
        run(
            s,
            "document.getElementById('p').textContent = 'x2'; document.getElementById('q').textContent = 'y2'; true",
        );
        assert!(doc.borrow().contains(pinned), "a pinned node was freed");
        assert!(!doc.borrow().contains(other), "an unpinned node was kept");
        assert_eq!(doc.borrow().parent(pinned), None);

        doc.borrow_mut().unpin(pinned);
        run(s, CHANGE);
        assert!(
            !doc.borrow().contains(pinned),
            "the node was kept after the host let go"
        );
    });
}

#[test]
fn an_element_the_parser_has_open_is_not_freed() {
    // the parser pins the elements it still has open; a parser-blocking script can remove one
    let doc = parse_impl("<body><div id=open><i>a</i></div></body>");
    let open = {
        let doc = doc.borrow();
        let Some(open) = doc.node_by_named_id("open") else {
            panic!("no div");
        };
        open
    };
    doc.borrow_mut().pin(open);
    let handle: DocHandle = Rc::clone(&doc) as DocHandle;
    let mut realm = realm();
    realm.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
        run(s, "document.getElementById('open').remove(); true");
    });
    realm.enter(|s| run(s, GC));
    realm.enter(|s| run(s, CHANGE));
    {
        let doc = doc.borrow();
        assert!(doc.contains(open), "an open element was freed");
        assert_eq!(doc.node_type(open), NodeType::ElementNode);
        assert_eq!(doc.children(open).len(), 1);
    }
    // the parser can still insert into it
    let text = doc.borrow_mut().create_text("b", Location::default());
    if doc.borrow_mut().attach(text, open, None).is_err() {
        panic!("no insert into the open element");
    }
    assert_eq!(doc.borrow().children(open).len(), 2);

    doc.borrow_mut().unpin(open);
    realm.enter(|s| run(s, CHANGE));
    assert!(
        !doc.borrow().contains(open),
        "the element was kept after the parser let go"
    );
    assert!(!doc.borrow().contains(text));
}

#[test]
fn a_document_has_one_realm_at_a_time() {
    let doc = parse_impl("<body></body>");
    let mut first = realm();
    first.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, Rc::clone(&doc) as DocHandle))
            .is_err()
        {
            panic!("install failed");
        }
    });
    realm().enter(
        |s| match s.try_catch(|s| gosub_js_dom::install::<V8>(s, Rc::clone(&doc) as DocHandle)) {
            Err(Caught::Exception { message, .. }) => {
                assert!(message.contains("the document already has a realm"), "{message}");
            }
            _ => panic!("a second realm took the document"),
        },
    );
    drop(first);
    realm().enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, Rc::clone(&doc) as DocHandle))
            .is_err()
        {
            panic!("the document stayed taken after its realm went");
        }
        run(s, "document.body.nodeName === 'BODY'");
    });
}

#[test]
fn a_pinned_tree_costs_nothing_until_its_pin_goes() {
    // a removed tree the host still holds a node of is tried again only once a pin goes
    let html = format!(
        "<body><div id=w><b id=held></b>{}</div></body>",
        "<i></i>".repeat(50000)
    );
    let doc = parse_impl(&html);
    let (w, held) = {
        let doc = doc.borrow();
        let (Some(w), Some(held)) = (doc.node_by_named_id("w"), doc.node_by_named_id("held")) else {
            panic!("no w or held");
        };
        (w, held)
    };
    doc.borrow_mut().pin(held);
    let handle: DocHandle = Rc::clone(&doc) as DocHandle;
    let mut realm = realm();
    realm.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
        run(s, "document.getElementById('w').remove(); true");
    });
    realm.enter(|s| run(s, GC));
    let started = std::time::Instant::now();
    realm.enter(|s| {
        run(
            s,
            "for (let i = 0; i < 5000; i++) document.body.setAttribute('n', i); true",
        )
    });
    let took = started.elapsed();
    assert!(doc.borrow().contains(w), "a tree with a pinned node was freed");
    assert!(took < std::time::Duration::from_secs(3), "took {took:?}");

    doc.borrow_mut().unpin(held);
    realm.enter(|s| run(s, CHANGE));
    assert!(!doc.borrow().contains(w), "the tree was kept after its pin went");
}

const TEMPLATE: &str = "<body><template id=t><p id=in>inside</p></template><div id=d></div></body>";

#[test]
fn a_templates_content_is_a_fragment_of_the_inert_document() {
    check(
        TEMPLATE,
        &[
            "globalThis.t = document.getElementById('t'); t instanceof HTMLTemplateElement",
            "Object.getPrototypeOf(HTMLTemplateElement.prototype) === HTMLElement.prototype",
            "t.content instanceof DocumentFragment && t.content === t.content",
            "t.content.nodeType === 11 && t.content.nodeName === '#document-fragment'",
            "t.childNodes.length === 0 && t.firstChild === null",
            "t.content.firstChild.id === 'in' && t.content.textContent === 'inside'",
            "t.content.firstChild.parentNode === t.content && t.content.parentNode === null",
            "document.getElementById('in') === null",
            "!t.content.isConnected && !t.content.firstChild.isConnected && t.isConnected",
            "globalThis.inert = t.content.ownerDocument; inert instanceof Document && inert !== document",
            "inert.nodeType === 9 && inert.ownerDocument === null && inert.isConnected",
            "t.content.firstChild.ownerDocument === inert && t.ownerDocument === document",
            "inert.documentElement === null && inert.body === null && inert.head === null",
            "inert.doctype === null && inert.getElementById('in') === null",
            "document.createElement('template').content.ownerDocument === inert",
        ],
    );
}

#[test]
fn a_node_moved_in_and_out_of_contents_changes_document() {
    check(
        TEMPLATE,
        &[
            "globalThis.t = document.getElementById('t'); globalThis.inert = t.content.ownerDocument; true",
            "globalThis.b = document.createElement('b'); b.ownerDocument === document",
            "t.content.appendChild(b) === b && b.ownerDocument === inert && !b.isConnected",
            "document.getElementById('d').appendChild(b); b.ownerDocument === document && b.isConnected",
            "globalThis.p = t.content.firstChild; document.body.appendChild(p); p.ownerDocument === document",
            "document.getElementById('in') === p",
        ],
    );
}

#[test]
fn nodes_made_by_another_document_belong_to_it() {
    check(
        TEMPLATE,
        &[
            "globalThis.inert = document.getElementById('t').content.ownerDocument; true",
            "inert.createElement('i').ownerDocument === inert",
            "inert.createTextNode('x').ownerDocument === inert",
            "inert.createComment('x').ownerDocument === inert",
            "document.createElement('i').ownerDocument === document",
            "globalThis.n = inert.createElement('template'); n.content.ownerDocument === inert",
            "document.body.appendChild(n); n.ownerDocument === document && n.content.ownerDocument === inert",
        ],
    );
}

#[test]
fn a_cloned_template_has_contents_of_its_own() {
    check(
        TEMPLATE,
        &[
            "globalThis.t = document.getElementById('t'); globalThis.deep = t.cloneNode(true); true",
            "deep.content !== t.content && deep.content.firstChild.id === 'in'",
            "deep.content.firstChild !== t.content.firstChild",
            "deep.content.ownerDocument === t.content.ownerDocument",
            "globalThis.shallow = t.cloneNode(false); shallow.content.firstChild === null",
        ],
    );
}

#[test]
fn a_template_cannot_go_into_its_own_contents() {
    check(
        TEMPLATE,
        &[
            &format!(
                "const t = {THROWN}; globalThis.tpl = document.getElementById('t'); \
                 t(() => tpl.content.appendChild(tpl)) === 'HierarchyRequestError 3'"
            ),
            "const e = document.createElement('template'); \
             t(() => e.content.appendChild(e)) === 'HierarchyRequestError 3' && e.parentNode === null",
            "globalThis.d = document.createElement('div'); tpl.content.appendChild(d) === d",
            "t(() => d.appendChild(tpl)) === 'HierarchyRequestError 3'",
            "tpl.parentNode === document.body && d.parentNode === tpl.content",
        ],
    );
}

#[test]
fn text_content_leaves_template_contents_out() {
    check(
        "<body>a<template id=t>inside</template>b</body>",
        &[
            "document.getElementById('t').textContent === ''",
            "document.body.textContent === 'ab'",
            "document.getElementById('t').content.textContent === 'inside'",
        ],
    );
}

#[test]
fn a_fragment_is_made_by_its_document_or_by_new() {
    check(
        TEMPLATE,
        &[
            "globalThis.f = document.createDocumentFragment(); f instanceof DocumentFragment",
            "f.nodeType === 11 && f.ownerDocument === document && f.firstChild === null && f.parentNode === null",
            "globalThis.g = new DocumentFragment(); g instanceof DocumentFragment && g.ownerDocument === document",
            "Object.getPrototypeOf(g) === DocumentFragment.prototype && DocumentFragment.length === 0",
            "(() => { try { DocumentFragment(); return false; } catch (e) { return e instanceof TypeError; } })()",
            "globalThis.b = document.createElement('b'); g.appendChild(b); b.parentNode === g",
            "class F extends DocumentFragment {}; globalThis.sub = new F(); sub instanceof F && sub instanceof DocumentFragment && \
             sub.appendChild(document.createElement('i')).parentNode === sub",
            "g.firstChild === b && b.parentNode === g && g.childNodes[0] === b",
            "globalThis.inert = document.getElementById('t').content.ownerDocument; \
             inert.createDocumentFragment().ownerDocument === inert",
        ],
    );
}

#[test]
fn inserting_a_fragment_moves_its_children() {
    check(
        "<body><div id=d><p id=last></p></div></body>",
        &[
            &format!("const t = {THROWN}; globalThis.d = document.getElementById('d'); true"),
            "globalThis.f = document.createDocumentFragment(); \
             f.appendChild(document.createElement('a')); f.appendChild(document.createTextNode('x')); \
             d.appendChild(f) === f && f.childNodes.length === 0",
            "d.childNodes.length === 3 && d.childNodes[1].tagName === 'A' && d.lastChild.data === 'x'",
            "f.appendChild(document.createElement('i')); d.insertBefore(f, d.firstChild) === f",
            "d.firstChild.tagName === 'I' && f.firstChild === null",
            "f.appendChild(document.createElement('u')); f.appendChild(document.createElement('s')); \
             globalThis.old = document.getElementById('last'); d.replaceChild(f, old) === old",
            "old.parentNode === null && d.childNodes[1].tagName === 'U' && d.childNodes[2].tagName === 'S'",
            "d.appendChild(document.createDocumentFragment()) !== null && d.childNodes.length === 5",
            "f.appendChild(document.createElement('a')); f.appendChild(document.createElement('b')); \
             t(() => document.appendChild(f)) === 'HierarchyRequestError 3' && f.childNodes.length === 2",
            "globalThis.outer = f.firstChild; t(() => outer.appendChild(f)) === 'HierarchyRequestError 3'",
            "globalThis.into = document.createDocumentFragment(); into.appendChild(f) === f && \
             into.childNodes.length === 2 && into.firstChild === outer && f.firstChild === null",
        ],
    );
}

#[test]
fn template_contents_go_in_as_their_children() {
    check(
        TEMPLATE,
        &[
            "globalThis.t = document.getElementById('t'); globalThis.d = document.getElementById('d'); true",
            "d.appendChild(t.content.cloneNode(true)); d.firstChild.id === 'in' && t.content.firstChild.id === 'in'",
            "d.firstChild !== t.content.firstChild && d.firstChild.ownerDocument === document",
            "globalThis.p = t.content.firstChild; d.appendChild(t.content); t.content.firstChild === null",
            "p.parentNode === d && p.ownerDocument === document && t.content.ownerDocument !== document",
            "globalThis.f = document.createDocumentFragment(); globalThis.q = f.appendChild(document.createElement('q')); \
             t.content.appendChild(f); q.parentNode === t.content && q.ownerDocument === t.content.ownerDocument",
        ],
    );
}
