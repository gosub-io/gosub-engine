//! The bindings on V8, driven from scripts over a parsed document.

// panics are how a test helper fails
#![allow(clippy::panic)]

use std::cell::RefCell;
use std::rc::Rc;

use gosub_css3::system::Css3System;
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::node::{HTML_NAMESPACE, SVG_NAMESPACE};
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::document::Document as _;
use gosub_interface::node::NodeType;
use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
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

/// Each script is true on a realm with `doc` as its document.
fn check_doc(doc: DocHandle, scripts: &[&str]) {
    realm().enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, doc)).is_err() {
            panic!("install failed");
        }
        for script in scripts {
            match s.try_catch(|s| s.evaluate(script, &origin())) {
                Ok(value) => assert!(s.to_boolean(value), "{script}"),
                Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
                Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
            }
        }
    });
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
            "gc(); true",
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
        assert!(s.try_catch(|s| gosub_js_dom::install::<V8>(s, doc)).is_err());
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

/// Counts the sibling lists asked for, over a parsed document.
struct Counting {
    doc: DocumentImpl<Config>,
    lists: std::cell::Cell<usize>,
}

impl Counting {
    fn inner(&self) -> &dyn gosub_js_dom::DomTree {
        &self.doc
    }
}

impl gosub_js_dom::DomTree for Counting {
    fn root(&self) -> NodeId {
        self.inner().root()
    }
    fn node_type(&self, id: NodeId) -> NodeType {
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
    fn element_by_id(&self, id: &str) -> Option<NodeId> {
        self.inner().element_by_id(id)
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
    };
    let (Some(a), Some(b)) = (tree.element_by_id("a"), tree.element_by_id("b")) else {
        panic!("no a or b");
    };
    assert_eq!(tree.next_element_sibling(a), Some(b));
    assert_eq!(tree.previous_element_sibling(b), Some(a));
    assert_eq!(tree.lists.get(), 0);
}

#[test]
fn a_node_in_the_shadow_tree_of_a_connected_host_is_connected() {
    let doc = parse_impl("<div id=h><template shadowrootmode=open><span>s</span></template>light</div>");
    let doc = doc.borrow();
    let Some(host) = gosub_js_dom::DomTree::element_by_id(&*doc, "h") else {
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
    let Some(host) = gosub_js_dom::DomTree::element_by_id(&*doc, "h") else {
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
