//! Custom elements on V8: `customElements`, `HTMLElement` subclasses, upgrades and the
//! lifecycle callbacks, driven from scripts over a parsed document.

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
    let url = url::Url::parse("https://example.com/page.html").ok();
    let mut doc = DocumentBuilderImpl::new_document::<Config>(url);
    if let Err(e) = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None) {
        panic!("parse failed: {e}");
    }
    Rc::new(RefCell::new(doc))
}

/// Each script is true on a realm with `html` as its document; the promise jobs run after
/// each.
fn check(html: &str, scripts: &[&str]) {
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
    let origin = ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    };
    realm.enter(|s| {
        if s.try_catch(|s| gosub_js_dom::install::<V8>(s, doc)).is_err() {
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
}

/// Whether `script` throws a `DOMException` named `name`.
fn throws(script: &str, name: &str) -> String {
    format!("(() => {{ try {{ {script}; return false; }} catch (e) {{ return e instanceof DOMException && e.name === '{name}'; }} }})()")
}

/// A class `X` for `x-y` that logs its constructor and callbacks to `log`, observing `a`.
const LOGGING: &str = "window.log = []; \
    class X extends HTMLElement { \
        static get observedAttributes() { return ['a']; } \
        constructor() { super(); log.push('made ' + this.localName); } \
        connectedCallback() { log.push('connected'); } \
        disconnectedCallback() { log.push('disconnected'); } \
        attributeChangedCallback(name, old, value) { log.push(name + ':' + old + '->' + value); } \
    } \
    true";

#[test]
fn a_created_element_runs_its_constructor_and_callbacks() {
    check(
        "<body></body>",
        &[
            LOGGING,
            "customElements.define('x-y', X); customElements.get('x-y') === X",
            "const e = document.createElement('x-y'); e instanceof X && e instanceof HTMLElement",
            "log.join() === 'made x-y'",
            "document.body.appendChild(e); log.join() === 'made x-y,connected'",
            "e.remove(); log.join() === 'made x-y,connected,disconnected'",
            // the name is lower-cased, as for any HTML element
            "log = []; document.createElement('X-Y') instanceof X && log.join() === 'made x-y'",
        ],
    );
}

#[test]
fn an_element_made_with_new_is_one_of_its_name() {
    check(
        "<body></body>",
        &[
            LOGGING,
            "customElements.define('x-y', X); const e = new X(); \
             e.localName === 'x-y' && e.tagName === 'X-Y' && e.parentNode === null",
            "document.body.append(e); log.join() === 'made x-y,connected' && \
             document.querySelector('x-y') === e",
            // not a defined class: the HTML element constructor refuses it
            "class Z extends HTMLElement {}; \
             (() => { try { new Z(); return false } catch (e) { return e instanceof TypeError } })()",
            "(() => { try { new HTMLElement(); return false } catch (e) { return e instanceof TypeError } })()",
        ],
    );
}

#[test]
fn markup_set_on_a_connected_element_makes_custom_elements() {
    check(
        "<body><div id=d></div></body>",
        &[
            LOGGING,
            "customElements.define('x-y', X); true",
            "const d = document.getElementById('d'); d.innerHTML = '<x-y a=1></x-y>'; \
             d.firstChild instanceof X && log.join() === 'made x-y,a:null->1,connected'",
            "log = []; d.innerHTML = ''; log.join() === 'disconnected'",
            "log = []; d.insertAdjacentHTML('beforeend', '<x-y></x-y>'); log.join() === 'made x-y,connected'",
            // a detached element's markup is upgraded once it is connected
            "log = []; const f = document.createElement('div'); f.innerHTML = '<x-y></x-y>'; \
             !(f.firstChild instanceof X) && log.length === 0",
            "document.body.append(f); f.firstChild instanceof X && log.join() === 'made x-y,connected'",
        ],
    );
}

#[test]
fn parsed_elements_are_upgraded_when_their_definition_arrives() {
    check(
        "<body><x-y id=one a=start><x-y id=two></x-y></x-y><template><x-y id=t></x-y></template></body>",
        &[
            LOGGING,
            "window.one = document.getElementById('one'); one.mark = 'kept'; \
             !(one instanceof X) && one instanceof HTMLElement",
            "customElements.define('x-y', X); \
             log.join() === 'made x-y,a:null->start,connected,made x-y,connected'",
            // the same wrapper, now of the class
            "document.getElementById('one') === one && one instanceof X && one.mark === 'kept'",
            // a template's contents are in another document
            "!(document.querySelector('template').content.firstChild instanceof X)",
        ],
    );
}

#[test]
fn only_observed_attributes_call_back() {
    check(
        "<body><x-y id=e b=1></x-y></body>",
        &[
            LOGGING,
            "customElements.define('x-y', X); log = []; const e = document.getElementById('e'); true",
            "e.setAttribute('b', '2'); e.id = 'f'; log.length === 0",
            "e.setAttribute('A', '1'); log.join() === 'a:null->1'",
            "e.setAttribute('a', '1'); log.join() === 'a:null->1,a:1->1'",
            "log = []; e.toggleAttribute('a', true); log.length === 0",
            "e.removeAttribute('a'); e.removeAttribute('a'); log.join() === 'a:1->null'",
            "log = []; e.toggleAttribute('a'); log.join() === 'a:null->'",
        ],
    );
}

#[test]
fn observed_attributes_may_be_any_iterable() {
    check(
        "<body></body>",
        &["window.log = []; class S extends HTMLElement { \
                 static get observedAttributes() { return new Set(['m']); } \
                 attributeChangedCallback(name, old, value) { log.push(name + '=' + value); } \
             } \
             customElements.define('s-s', S); const e = new S(); \
             e.setAttribute('m', '1'); e.setAttribute('n', '2'); log.join() === 'm=1'"],
    );
}

#[test]
fn define_checks_the_name_and_the_constructor() {
    check(
        "<body></body>",
        &[
            "class A extends HTMLElement {}; class B extends HTMLElement {}; true",
            &throws("customElements.define('nodash', A)", "SyntaxError"),
            &throws("customElements.define('Upper-case', A)", "SyntaxError"),
            &throws("customElements.define('font-face', A)", "SyntaxError"),
            "customElements.define('a-a', A); true",
            &throws("customElements.define('a-a', B)", "NotSupportedError"),
            &throws("customElements.define('b-b', A)", "NotSupportedError"),
            "(() => { try { customElements.define('c-c', {}); return false } \
             catch (e) { return e instanceof TypeError } })()",
            "customElements.get('b-b') === undefined && customElements instanceof CustomElementRegistry",
            // an options getter that defines the same class under another name first
            "class C extends HTMLElement {}; true",
            &throws(
                "customElements.define('c-a', C, { get extends() { customElements.define('c-b', C); return undefined } })",
                "NotSupportedError",
            ),
            "customElements.get('c-b') === C && customElements.get('c-a') === undefined",
        ],
    );
}

#[test]
fn when_defined_waits_for_the_definition() {
    check(
        "<body></body>",
        &[
            "window.got = null; const p = customElements.whenDefined('w-w'); \
             p.then(c => { got = c }); p === customElements.whenDefined('w-w')",
            "got === null",
            "class W extends HTMLElement {}; customElements.define('w-w', W); true",
            "got === W",
            "window.late = null; customElements.whenDefined('w-w').then(c => { late = c }); true",
            "late === W",
            "window.bad = null; customElements.whenDefined('nodash').catch(e => { bad = e.name }); true",
            "bad === 'SyntaxError'",
        ],
    );
}

#[test]
fn a_constructor_that_throws_is_reported_and_the_element_left_alone() {
    check(
        "<body><x-y id=e></x-y><z-z id=z></z-z></body>",
        &[
            "window.errors = []; addEventListener('error', e => errors.push(e.message)); \
             window.connected = 0; \
             class X extends HTMLElement { \
                 constructor() { super(); throw new Error('boom'); } \
                 connectedCallback() { connected++; } \
             } \
             customElements.define('x-y', X); \
             errors.length === 1 && errors[0].includes('boom') && connected === 0",
            // a failed element is not upgraded again
            "const e = document.getElementById('e'); e.remove(); document.body.append(e); \
             errors.length === 1 && connected === 0",
            // a later definition still works
            "class Z extends HTMLElement {}; customElements.define('z-z', Z); \
             document.getElementById('z') instanceof Z",
            // created by a script, it is a plain element of that name
            "const c = document.createElement('x-y'); c.localName === 'x-y' && errors.length === 2",
        ],
    );
}

#[test]
fn upgrade_reaches_elements_outside_the_document() {
    check(
        "<body></body>",
        &[
            LOGGING,
            "const d = document.createElement('div'); d.innerHTML = '<x-y></x-y>'; \
             customElements.define('x-y', X); log.length === 0",
            "customElements.upgrade(d); d.firstChild instanceof X && log.join() === 'made x-y'",
        ],
    );
}

#[test]
fn defined_matches_built_ins_and_upgraded_elements() {
    check(
        "<body><p id=p></p><x-y id=e></x-y><z-z id=z></z-z></body>",
        &[
            LOGGING,
            "const e = document.getElementById('e'); \
             document.getElementById('p').matches(':defined') && e.matches(':not(:defined)')",
            "customElements.define('x-y', X); e.matches(':defined')",
            // a name that is never defined stays undefined
            "document.querySelector(':not(:defined)') === document.getElementById('z')",
            "document.createElement('x-y').matches(':defined') && new X().matches(':defined')",
        ],
    );
}

/// An element an earlier one's callback removed and the document freed is skipped: the rest
/// are still upgraded and `define` and `upgrade` do not throw.
#[test]
fn an_upgrade_skips_a_candidate_an_earlier_callback_freed() {
    check(
        "<body><div id=list><x-r id=a></x-r><x-r id=b></x-r></div><x-r id=c></x-r></body>",
        &[
            "window.log = []; \
             class R extends HTMLElement { \
                 constructor() { super(); log.push('made ' + this.id); } \
                 connectedCallback() { if (this.id === 'a') this.parentNode.textContent = ''; } \
             } \
             customElements.define('x-r', R); log.join() === 'made a,made c'",
            "document.getElementById('c') instanceof R",
            // the same through upgrade, on a tree outside the document
            "log = []; const d = document.createElement('div'); \
             d.innerHTML = '<p><x-s id=a></x-s><x-s id=b></x-s></p><x-s id=c></x-s>'; \
             class S extends HTMLElement { \
                 constructor() { super(); log.push('made ' + this.id); if (this.id === 'a') this.parentNode.textContent = ''; } \
             } \
             customElements.define('x-s', S); customElements.upgrade(d); log.join() === 'made a,made c'",
            "d.lastChild instanceof S",
        ],
    );
}
