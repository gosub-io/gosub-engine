//! `attachShadow`, `shadowRoot` and `ShadowRoot` on V8, driven from scripts over a parsed
//! document, and the shadow trees they leave in it.

// panics are how a test helper fails
#![allow(clippy::panic)]

use std::cell::RefCell;
use std::rc::Rc;

use gosub_css3::system::Css3System;
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::css3::CssSystem;
use gosub_interface::document::Document as _;
use gosub_interface::interaction::{InteractionSnapshot, InteractionState};
use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_dom::DocHandle;
use gosub_js_v8::V8;
use gosub_shared::byte_stream::{ByteStream, Encoding};
use gosub_shared::node::NodeId;

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

type Doc = DocumentImpl<Config>;

fn parse(html: &str) -> Rc<RefCell<Doc>> {
    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
    let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
    if let Err(e) = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None) {
        panic!("parse failed: {e}");
    }
    Rc::new(RefCell::new(doc))
}

/// Each script is true on a realm with `html` as its document; the promise jobs run after
/// each. Returns the document as the scripts left it.
fn run(html: &str, scripts: &[&str]) -> Rc<RefCell<Doc>> {
    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: Vec::new(),
    });
    let mut realm = match <V8 as Runtime>::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    };
    let doc = parse(html);
    let handle: DocHandle = Rc::clone(&doc) as DocHandle;
    let origin = ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    };
    realm.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, handle)).is_err() {
            panic!("install failed");
        }
        for script in scripts {
            match s.try_catch(|s| s.evaluate(script, &origin)) {
                Ok(value) => assert!(s.to_boolean(value), "{script}"),
                Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
                Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
            }
            if let Err(ended) = s.run_jobs() {
                panic!("{script}: {ended}");
            }
        }
    });
    doc
}

/// Whether `script` throws a `DOMException` named `name`.
fn throws(script: &str, name: &str) -> String {
    format!("(() => {{ try {{ {script}; return false; }} catch (e) {{ return e instanceof DOMException && e.name === '{name}'; }} }})()")
}

/// Whether `script` throws a `TypeError`.
fn type_error(script: &str) -> String {
    format!("(() => {{ try {{ {script}; return false; }} catch (e) {{ return e instanceof TypeError; }} }})()")
}

/// The element with id `id`, in the document or in any shadow tree.
fn by_id(doc: &Doc, id: &str) -> NodeId {
    let mut stack = vec![doc.root()];
    while let Some(node) = stack.pop() {
        if doc.attribute(node, "id") == Some(id) {
            return node;
        }
        stack.extend(doc.children(node).iter().copied());
        stack.extend(doc.shadow_root(node));
    }
    panic!("no element with id={id}");
}

/// The `color` the document's own sheets give element `id`, as cascaded; `None` when they
/// give it none.
fn color(doc: &Doc, id: &str) -> Option<String> {
    let state = InteractionState::default();
    let ix = InteractionSnapshot::new::<Config>(&state, doc);
    let mut map = Css3System::properties_from_node::<Config>(doc, &ix, by_id(doc, id), doc.stylesheets(), None)?;
    map.get("color")?.cascaded_value().map(|value| value.to_string())
}

/// A Lit-like element: an open root attached in the constructor, filled with innerHTML.
const CARD: &str = "class Card extends HTMLElement { \
        constructor() { \
            super(); \
            const root = this.attachShadow({ mode: 'open' }); \
            root.innerHTML = '<style>b { color: rgb(0, 128, 0) }</style><b id=in>shadow</b><slot></slot>'; \
            window.made = root; \
        } \
    } \
    customElements.define('x-card', Card); true";

/// What [`CARD`] leaves in the document, written as a declarative shadow root.
const DECLARATIVE_CARD: &str = "<body><x-card id=host><template shadowrootmode=open>\
    <style>b { color: rgb(0, 128, 0) }</style><b id=in>shadow</b><slot></slot></template>\
    <p id=light>light</p></x-card><b id=out>out</b></body>";

#[test]
fn a_custom_element_renders_into_the_shadow_root_its_constructor_attached() {
    let doc = run(
        "<body><x-card id=host><p id=light>light</p></x-card><b id=out>out</b></body>",
        &[
            CARD,
            "const host = document.getElementById('host'); \
             host.shadowRoot === made && made.host === host",
            "made instanceof ShadowRoot && made instanceof DocumentFragment && made.mode === 'open' && \
             made.nodeType === Node.DOCUMENT_FRAGMENT_NODE",
            "made.getElementById('in').textContent === 'shadow' && document.getElementById('in') === null",
            "made.querySelector('slot') === made.lastChild && made.querySelectorAll('b').length === 1",
            "made.getElementById('in').getRootNode() === made && \
             made.getElementById('in').getRootNode({ composed: true }) === document",
            "made.innerHTML === '<style>b { color: rgb(0, 128, 0) }</style><b id=\"in\">shadow</b><slot></slot>'",
            // the light child stays the host's
            "host.children.length === 1 && host.firstElementChild.id === 'light'",
        ],
    );
    let doc = doc.borrow();
    let declarative = parse(DECLARATIVE_CARD);
    let declarative = declarative.borrow();
    // the tree the renderer gets, slots included, is the one markup gives
    assert_eq!(
        doc.write_from_node(by_id(&doc, "host")),
        declarative.write_from_node(by_id(&declarative, "host"))
    );
    assert_eq!(color(&declarative, "in").as_deref(), Some("rgb(0, 128, 0)"));
    assert_eq!(color(&doc, "in"), color(&declarative, "in"));
    assert_eq!(color(&doc, "out"), None, "the shadow tree's sheet stays in it");
}

#[test]
fn a_root_attached_before_the_host_is_connected_is_styled_once_it_is() {
    let doc = run(
        "<body><b id=out>out</b></body>",
        &[
            CARD,
            "const host = document.createElement('x-card'); host.id = 'host'; \
             const p = document.createElement('p'); p.id = 'light'; p.textContent = 'light'; \
             host.append(p); host.shadowRoot === made",
            "document.body.prepend(host); host.isConnected && made.getElementById('in').isConnected",
        ],
    );
    let doc = doc.borrow();
    let declarative = parse(DECLARATIVE_CARD);
    let declarative = declarative.borrow();
    assert_eq!(
        doc.write_from_node(by_id(&doc, "host")),
        declarative.write_from_node(by_id(&declarative, "host"))
    );
    assert_eq!(color(&doc, "in").as_deref(), Some("rgb(0, 128, 0)"));
}

#[test]
fn a_closed_root_is_not_reachable_from_its_host() {
    run(
        "<body><div id=d></div></body>",
        &[
            "const d = document.getElementById('d'); \
             const root = d.attachShadow({ mode: 'closed', delegatesFocus: true, serializable: 1 }); \
             root instanceof ShadowRoot && d.shadowRoot === null && root.host === d",
            "root.mode === 'closed' && root.delegatesFocus && root.serializable && !root.clonable && \
             root.slotAssignment === 'named'",
            &throws("d.attachShadow({ mode: 'closed' })", "NotSupportedError"),
            &throws("d.attachShadow({ mode: 'open' })", "NotSupportedError"),
        ],
    );
}

#[test]
fn a_declarative_root_of_the_same_mode_is_taken_over_and_emptied() {
    let doc = run(
        "<body><div id=a><template shadowrootmode=closed><b>old</b></template></div>\
         <div id=b><template shadowrootmode=open><b>old</b></template></div></body>",
        &[
            "const a = document.getElementById('a'); const root = a.attachShadow({ mode: 'closed' }); \
             root.childNodes.length === 0 && root.host === a",
            // taken over: it is no longer declarative
            &throws("a.attachShadow({ mode: 'closed' })", "NotSupportedError"),
            // another mode is refused, and the root keeps its children
            "const b = document.getElementById('b'); window.old = b.shadowRoot; old.childNodes.length === 1",
            &throws("b.attachShadow({ mode: 'closed' })", "NotSupportedError"),
            "b.shadowRoot === old && old.textContent === 'old'",
            "root.innerHTML = '<i>new</i>'; root.textContent === 'new'",
        ],
    );
    let doc = doc.borrow();
    let a = by_id(&doc, "a");
    let root = doc.shadow_root(a).unwrap_or_else(|| panic!("a lost its shadow root"));
    assert!(!doc.is_declarative_shadow_root(root));
    let b = by_id(&doc, "b");
    let kept = doc.shadow_root(b).unwrap_or_else(|| panic!("b lost its shadow root"));
    assert!(doc.is_declarative_shadow_root(kept));
}

#[test]
fn an_element_that_cannot_host_or_a_bad_mode_is_refused() {
    run(
        "<body><table id=t></table><svg id=s></svg><x-y id=x></x-y><span id=sp></span></body>",
        &[
            &throws(
                "document.getElementById('t').attachShadow({ mode: 'open' })",
                "NotSupportedError",
            ),
            &throws(
                "document.getElementById('s').attachShadow({ mode: 'open' })",
                "NotSupportedError",
            ),
            &type_error("document.getElementById('x').attachShadow({})"),
            &type_error("document.getElementById('x').attachShadow()"),
            &type_error("document.getElementById('x').attachShadow({ mode: 'Open' })"),
            &type_error("document.getElementById('x').attachShadow('open')"),
            // nothing was attached by the refusals
            "document.getElementById('x').attachShadow({ mode: 'open' }) instanceof ShadowRoot",
            "document.getElementById('sp').attachShadow({ mode: 'open' }).host.id === 'sp'",
            &type_error("new ShadowRoot()"),
        ],
    );
}

#[test]
fn a_shadow_roots_active_element_is_the_focus_retargeted_to_it() {
    run(
        "<body><div id=host></div><input id=outside></body>",
        &[
            "const host = document.getElementById('host'); const root = host.attachShadow({ mode: 'open' }); \
             root.innerHTML = '<input id=a><div id=inner></div>'; root.activeElement === null",
            "root.getElementById('a').focus(); root.activeElement === root.getElementById('a')",
            // focus in a nested shadow tree shows as its host
            "const inner = root.getElementById('inner'); const nested = inner.attachShadow({ mode: 'open' }); \
             nested.innerHTML = '<input id=deep>'; nested.getElementById('deep').focus(); \
             root.activeElement === inner && nested.activeElement === nested.getElementById('deep')",
            "document.getElementById('outside').focus(); root.activeElement === null",
        ],
    );
}

#[test]
fn custom_elements_in_a_shadow_root_are_upgraded_and_connected() {
    run(
        "<body><div id=host></div></body>",
        &[
            "window.log = []; class Item extends HTMLElement { \
                 connectedCallback() { log.push('connected ' + (this.getRootNode() instanceof ShadowRoot)); } \
                 disconnectedCallback() { log.push('disconnected'); } } \
             customElements.define('x-item', Item); true",
            "const root = document.getElementById('host').attachShadow({ mode: 'open' }); \
             root.innerHTML = '<x-item></x-item>'; root.firstChild instanceof Item && log.join() === 'connected true'",
            "root.innerHTML = ''; log.join() === 'connected true,disconnected'",
        ],
    );
}

/// Lit without `adoptedStyleSheets`: the root is attached in connectedCallback and each style
/// goes in as a `<style>` element of its own.
#[test]
fn a_style_element_appended_to_a_connected_root_styles_its_tree() {
    let doc = run(
        "<body><x-lit id=host><p id=light>light</p></x-lit><b id=out>out</b></body>",
        &[
            "class Lit extends HTMLElement { \
                 connectedCallback() { \
                     const root = this.attachShadow({ mode: 'open', clonable: true }); \
                     const style = document.createElement('style'); \
                     style.textContent = 'b { color: rgb(0, 128, 0) }'; \
                     root.appendChild(style); \
                     const b = document.createElement('b'); b.id = 'in'; b.textContent = 'shadow'; \
                     root.append(b, document.createElement('slot')); \
                 } \
             } \
             customElements.define('x-lit', Lit); true",
            "const root = document.getElementById('host').shadowRoot; \
             root.clonable && root.childNodes.length === 3",
        ],
    );
    let doc = doc.borrow();
    assert_eq!(color(&doc, "in").as_deref(), Some("rgb(0, 128, 0)"));
    assert_eq!(color(&doc, "out"), None, "the shadow tree's sheet stays in it");
}
