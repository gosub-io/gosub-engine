//! `document.createTreeWalker`, `TreeWalker` and `NodeFilter` on V8, driven from scripts over
//! a parsed document.

// panics are how a test helper fails
#![allow(clippy::panic)]

use std::cell::RefCell;
use std::rc::Rc;

use gosub_css3::system::Css3System;
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_dom::DocHandle;
use gosub_js_v8::V8;
use gosub_shared::byte_stream::{ByteStream, Encoding};

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

fn parse(html: &str) -> DocHandle {
    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
    let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
    if let Err(e) = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None) {
        panic!("parse failed: {e}");
    }
    Rc::new(RefCell::new(doc))
}

/// Each script is true on a realm with `html` as its document. Each runs in an `enter` of its
/// own, as a task would, so a `gc()` in one has collected before the next.
fn check(html: &str, scripts: &[&str]) {
    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: vec!["--expose-gc".to_owned()],
    });
    let mut realm = match <V8 as Runtime>::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    };
    let doc = parse(html);
    let origin = ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    };
    realm.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, doc)).is_err() {
            panic!("install failed");
        }
    });
    for script in scripts {
        realm.enter(|s| match s.try_catch(|s| s.evaluate(script, &origin)) {
            Ok(value) => assert!(s.to_boolean(value), "{script}"),
            Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
            Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
        });
    }
}

const PAGE: &str = "<!DOCTYPE html><html><head></head><body>\
    <div id=a><!--c1--><p id=b>t<span id=c></span></p>x<i id=d></i></div></body></html>";

/// Defines `names(walker, step)`: the node names `walker[step]()` gives until null.
const NAMES: &str = "globalThis.names = (walker, step) => {
    const seen = [];
    for (let node = walker[step](); node; node = walker[step]()) seen.push(node.nodeName);
    return seen.join(',');
}; true";

#[test]
fn node_filter_has_the_dom_constants() {
    check(
        PAGE,
        &[
            "typeof NodeFilter !== 'undefined'",
            "NodeFilter.FILTER_ACCEPT === 1 && NodeFilter.FILTER_REJECT === 2 && NodeFilter.FILTER_SKIP === 3",
            "NodeFilter.SHOW_ALL === 0xFFFFFFFF",
            "NodeFilter.SHOW_ELEMENT === 1 && NodeFilter.SHOW_TEXT === 4 && NodeFilter.SHOW_COMMENT === 128",
            "NodeFilter.SHOW_DOCUMENT_FRAGMENT === 0x400 && NodeFilter.SHOW_NOTATION === 0x800",
        ],
    );
}

#[test]
fn a_walker_made_at_load_walks_a_cloned_template_as_lit_html_does() {
    check(
        PAGE,
        &[
            NAMES,
            // lit-html keeps one walker over the document from the moment its module loads
            "globalThis.walker = document.createTreeWalker(document, 129, null, false); true",
            "walker instanceof TreeWalker",
            "walker.root === document && walker.whatToShow === 129 && walker.filter === null",
            "walker.currentNode === document",
            "{ const t = document.createElement('template');
             t.innerHTML = '<div class=x><!--?lit$1$--><p>text<b></b></p></div>text<!--?lit$2$-->';
             globalThis.fragment = t.content.cloneNode(true);
             walker.currentNode = fragment;
             walker.currentNode === fragment }",
            "names(walker, 'nextNode') === 'DIV,#comment,P,B,#comment'",
            "walker.currentNode.nodeType === Node.COMMENT_NODE && walker.currentNode.data === '?lit$2$'",
            "walker.currentNode = document; walker.currentNode === document",
        ],
    );
}

#[test]
fn what_to_show_picks_the_node_types_the_walker_stops_at() {
    check(
        PAGE,
        &[
            NAMES,
            "{ const a = document.getElementById('a');
             names(document.createTreeWalker(a), 'nextNode') === '#comment,P,#text,SPAN,#text,I' }",
            "names(document.createTreeWalker(document.getElementById('a'), NodeFilter.SHOW_ELEMENT), 'nextNode')
                === 'P,SPAN,I'",
            "names(document.createTreeWalker(document.getElementById('a'), NodeFilter.SHOW_TEXT), 'nextNode')
                === '#text,#text'",
            "document.createTreeWalker(document).whatToShow === 0xFFFFFFFF",
        ],
    );
}

#[test]
fn a_function_filter_skips_a_node_or_rejects_its_subtree() {
    check(
        PAGE,
        &[
            NAMES,
            "globalThis.a = document.getElementById('a'); true",
            "{ const skip = n => n.id === 'b' ? NodeFilter.FILTER_SKIP : NodeFilter.FILTER_ACCEPT;
             names(document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, skip), 'nextNode') === 'SPAN,I' }",
            "{ const reject = n => n.id === 'b' ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT;
             names(document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, reject), 'nextNode') === 'I' }",
            // a skipped node's children take its place, a rejected node's do not
            "{ const skip = n => n.id === 'b' ? NodeFilter.FILTER_SKIP : NodeFilter.FILTER_ACCEPT;
             document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, skip).firstChild().id === 'c' }",
            "{ const reject = n => n.id === 'b' ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT;
             document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, reject).firstChild().id === 'd' }",
            // only nodes whatToShow lets through reach the filter, with `this` undefined
            "'use strict'; const seen = []; let self = 1;
             const w = document.createTreeWalker(a, NodeFilter.SHOW_COMMENT, function (n) {
                 self = this; seen.push(n.nodeName); return NodeFilter.FILTER_ACCEPT; });
             w.nextNode(); w.nextNode();
             seen.join() === '#comment' && self === undefined",
            // the result is converted to unsigned short
            "names(document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, () => 65537), 'nextNode') === 'P,SPAN,I'",
            "document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, undefined).filter === null",
            // the sibling and previous-node steps do not go into a rejected node
            "globalThis.only = verdict => n => n.id === 'b' ? verdict : NodeFilter.FILTER_ACCEPT; true",
            "{ const w = document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, only(NodeFilter.FILTER_SKIP));
               w.currentNode = document.getElementById('d'); w.previousSibling().id === 'c' }",
            "{ const w = document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, only(NodeFilter.FILTER_REJECT));
               w.currentNode = document.getElementById('d'); w.previousSibling() === null }",
            "{ const w = document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, only(NodeFilter.FILTER_SKIP));
               w.currentNode = a.firstChild; w.nextSibling().id === 'c' }",
            "{ const w = document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, only(NodeFilter.FILTER_REJECT));
               w.currentNode = a.firstChild; w.nextSibling().id === 'd' }",
            "{ const w = document.createTreeWalker(a, NodeFilter.SHOW_ELEMENT, only(NodeFilter.FILTER_REJECT));
               w.currentNode = document.getElementById('d'); names(w, 'previousNode') === 'DIV' }",
        ],
    );
}

#[test]
fn an_object_filter_has_its_accept_node_called_on_it() {
    check(
        PAGE,
        &[
            NAMES,
            "{ const filter = { skipped: 'p', acceptNode(n) {
                 return this.skipped === n.localName ? NodeFilter.FILTER_SKIP : NodeFilter.FILTER_ACCEPT; } };
             const w = document.createTreeWalker(document.getElementById('a'), NodeFilter.SHOW_ELEMENT, filter);
             w.filter === filter && names(w, 'nextNode') === 'SPAN,I' }",
            "{ const w = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT, { acceptNode: 1 });
             try { w.nextNode(); false } catch (e) { e instanceof TypeError } }",
            "try { document.createTreeWalker(document, 1, 'no'); false } catch (e) { e instanceof TypeError }",
            "try { document.createTreeWalker({}); false } catch (e) { e instanceof TypeError }",
        ],
    );
}

#[test]
fn the_walker_moves_between_parents_children_and_siblings_inside_its_root() {
    check(
        PAGE,
        &[
            NAMES,
            "globalThis.w = document.createTreeWalker(document.getElementById('a'), NodeFilter.SHOW_ELEMENT); true",
            "w.parentNode() === null && w.previousSibling() === null && w.nextSibling() === null",
            "w.firstChild().id === 'b' && w.firstChild().id === 'c' && w.firstChild() === null",
            "w.nextSibling() === null && w.parentNode().id === 'b'",
            "w.nextSibling().id === 'd' && w.previousSibling().id === 'b'",
            "w.parentNode().id === 'a' && w.parentNode() === null",
            "w.lastChild().id === 'd' && w.previousNode().id === 'c'",
            "w.previousNode().id === 'b' && w.previousNode().id === 'a' && w.previousNode() === null",
            "w.currentNode = document.getElementById('d'); names(w, 'previousNode') === 'SPAN,P,DIV'",
            "w.currentNode = document.getElementById('d'); w.nextNode() === null && w.currentNode.id === 'd'",
            // a current node outside the root: nextNode walks on in tree order and ends
            "w.currentNode = document.body; names(w, 'nextNode') === 'DIV,P,SPAN,I'",
            "w.currentNode = document.createElement('em'); w.nextNode() === null && w.currentNode.localName === 'em'",
            // a parent the filter does not accept does not end the search for a sibling
            "{ const t = document.createTreeWalker(document.getElementById('a'), NodeFilter.SHOW_TEXT);
             t.currentNode = document.getElementById('c'); t.nextSibling().data === 'x' && t.nextNode() === null }",
        ],
    );
}

#[test]
fn a_filter_that_throws_or_walks_its_own_walker_leaves_the_walker_usable() {
    check(
        PAGE,
        &[
            "globalThis.fail = true;
             globalThis.w = document.createTreeWalker(document.getElementById('a'), NodeFilter.SHOW_ELEMENT,
                 () => { if (fail) throw new RangeError('no'); return NodeFilter.FILTER_ACCEPT; });
             try { w.nextNode(); false } catch (e) { e instanceof RangeError }",
            "fail = false; w.currentNode.id === 'a' && w.nextNode().id === 'b'",
            "globalThis.inner = null;
             globalThis.r = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT, () => {
                 try { r.nextNode(); } catch (e) { inner = e; }
                 return NodeFilter.FILTER_ACCEPT;
             });
             r.nextNode().id === 'a' && inner instanceof DOMException && inner.name === 'InvalidStateError'",
            "r.nextNode().id === 'b'",
            // converting the result to unsigned short is part of the filter call
            "globalThis.err = null;
             globalThis.v = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT, () => ({
                 valueOf() { try { v.nextNode(); } catch (e) { err = e.name; } return NodeFilter.FILTER_ACCEPT; }
             }));
             v.nextNode().id === 'a' && err === 'InvalidStateError'",
            // a filter that removes the node it is asked about
            "{ const g = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT,
                 n => { n.remove(); return NodeFilter.FILTER_SKIP; });
             g.nextNode() === null && document.body.firstChild === null }",
        ],
    );
}

#[test]
fn a_walker_keeps_the_detached_tree_it_walks_alive() {
    check(
        PAGE,
        &[
            "globalThis.w = document.createTreeWalker(document.createElement('div'));
             w.root.appendChild(document.createElement('span')).appendChild(document.createElement('b'));
             w.currentNode = w.root.firstChild.firstChild; true",
            "gc(); document.body.appendChild(document.createElement('hr')); true",
            "w.root.localName === 'div' && w.currentNode.localName === 'b' && w.parentNode().localName === 'span'",
        ],
    );
}

#[test]
fn traverse_children_stops_at_the_current_node_the_filter_moved_the_walker_to() {
    check(
        "<body><div id=p><span id=q><b id=r></b></span></div><i id=s></i></body>",
        &[
            "globalThis.w = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT, n => {
                 if (n.id === 'p') w.currentNode = n;
                 return n.id === 's' ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_SKIP;
             });
             w.firstChild() === null && w.currentNode.id === 'p'",
        ],
    );
}
