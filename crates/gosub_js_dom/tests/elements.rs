//! The HTML element interfaces with members of their own, `createElementNS` and the
//! `document.body` setter on V8, driven from scripts over a parsed document.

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
    let url = url::Url::parse("https://example.com/dir/page.html").ok();
    let mut doc = DocumentBuilderImpl::new_document::<Config>(url);
    if let Err(e) = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None) {
        panic!("parse failed: {e}");
    }
    Rc::new(RefCell::new(doc))
}

/// Each script is true on a realm with `html` as its document.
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
        }
    });
}

/// Whether `script` throws a `DOMException` named `name`.
fn throws(script: &str, name: &str) -> String {
    format!("(() => {{ try {{ {script}; return false; }} catch (e) {{ return e instanceof DOMException && e.name === '{name}'; }} }})()")
}

#[test]
fn an_input_reads_its_value_from_the_attribute_until_a_script_sets_it() {
    check(
        "<body><input id=t value=start><input id=e><input id=c type=checkbox></body>",
        &[
            "const t = document.getElementById('t'); t instanceof HTMLInputElement",
            "t.value === 'start' && t.defaultValue === 'start'",
            "t.value = 'typed'; t.value === 'typed' && t.getAttribute('value') === 'start'",
            // the attribute no longer moves a dirty value
            "t.defaultValue = 'other'; t.value === 'typed' && t.getAttribute('value') === 'other'",
            "document.getElementById('e').value === ''",
            "t.value = null; t.value === ''",
            "document.getElementById('c').value === 'on'",
            // a checkbox has no value of its own: setting it sets the attribute
            "const c = document.getElementById('c'); c.value = 'A'; c.defaultValue = 'B'; \
             c.value === 'B' && c.getAttribute('value') === 'B'",
        ],
    );
}

#[test]
fn an_input_is_checked_from_the_attribute_until_a_script_sets_it() {
    check(
        "<body><input id=a type=checkbox checked><input id=b type=checkbox></body>",
        &[
            "const a = document.getElementById('a'), b = document.getElementById('b'); \
             a.checked === true && b.checked === false && a.defaultChecked === true",
            "a.checked = false; a.checked === false && a.hasAttribute('checked')",
            "b.defaultChecked = true; b.checked === true && b.getAttribute('checked') === ''",
            "b.checked = false; b.defaultChecked = true; b.checked === false",
        ],
    );
}

#[test]
fn an_anchor_href_resolves_against_the_document_url() {
    check(
        "<body><a id=r href='../x?q=1#top'>r</a><a id=f href='#/active'>f</a><a id=n>n</a></body>",
        &[
            "const r = document.getElementById('r'); r instanceof HTMLAnchorElement",
            "r.href === 'https://example.com/x?q=1#top'",
            "document.getElementById('f').href === 'https://example.com/dir/page.html#/active'",
            "document.getElementById('n').href === ''",
            "r.href = 'other.html'; r.getAttribute('href') === 'other.html' && \
             r.href === 'https://example.com/dir/other.html'",
            // HN reads it to build a URL from
            "document.getElementById('r').href.startsWith('https://')",
        ],
    );
}

#[test]
fn a_script_element_has_src_and_text() {
    check(
        "<head><script id=s src=app.js></script><script id=i>var a = 1;</script></head>",
        &[
            "const s = document.getElementById('s'); s instanceof HTMLScriptElement",
            "s.src === 'https://example.com/dir/app.js'",
            "document.getElementById('i').text === 'var a = 1;'",
            "const d = document.createElement('script'); d.src = 'https://cdn.example/x.js'; \
             d.text = 'go()'; d.getAttribute('src') === 'https://cdn.example/x.js' && d.textContent === 'go()'",
            "d instanceof HTMLScriptElement && !(document.createElement('div') instanceof HTMLScriptElement)",
        ],
    );
}

#[test]
fn create_element_ns_makes_an_element_in_the_namespace() {
    check(
        "<body></body>",
        &[
            "const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg'); \
             svg.namespaceURI === 'http://www.w3.org/2000/svg' && svg.localName === 'svg'",
            "!(svg instanceof HTMLElement) && svg instanceof Element",
            "const p = document.createElementNS('http://www.w3.org/1999/xhtml', 'P'); \
             p instanceof HTMLElement && p.localName === 'P'",
            "document.createElementNS('urn:x', 'x').namespaceURI === 'urn:x'",
            &throws("document.createElementNS(null, 'a:b')", "NamespaceError"),
            &throws("document.createElementNS('urn:x', '1a')", "InvalidCharacterError"),
            "document.body.appendChild(svg); document.querySelector('svg') === svg",
        ],
    );
}

#[test]
fn setting_document_body_replaces_or_adds_the_body() {
    check(
        "<html><head></head><body><p>old</p></body></html>",
        &[
            "const b = document.createElement('body'); b.innerHTML = '<p>new</p>'; \
             document.body = b; document.body === b",
            "document.querySelectorAll('body').length === 1 && document.body.textContent === 'new'",
            "document.body = b; document.body === b",
            "(() => { try { document.body = 'string'; return false; } catch (e) { return e instanceof TypeError; } })()",
            &throws("document.body = document.createElement('div')", "HierarchyRequestError"),
            &throws("document.body = null", "HierarchyRequestError"),
            "document.documentElement.removeChild(b); document.body === null",
            "const c = document.createElement('frameset'); document.body = c; \
             document.body === c && document.documentElement.lastChild === c",
        ],
    );
}

#[test]
fn keyboard_focus_and_hashchange_events_are_made_from_their_dictionaries() {
    check(
        "<body></body>",
        &[
            "const k = new KeyboardEvent('keydown', { key: 'a', code: 'KeyA', keyCode: 65, shiftKey: true, bubbles: true });
             k instanceof Event && k.key === 'a' && k.code === 'KeyA' && k.keyCode === 65 && k.which === 65
                 && k.charCode === 0 && k.shiftKey && !k.ctrlKey && k.bubbles && k.getModifierState('Shift')
                 && !k.isTrusted",
            "const p = new KeyboardEvent('keypress', { charCode: 97 }); p.which === 97 && p.key === ''",
            "new KeyboardEvent('keyup', { keyCode: 13, which: 0 }).which === 0",
            "KeyboardEvent.DOM_KEY_LOCATION_NUMPAD === 3",
            "const f = new FocusEvent('focus', { relatedTarget: document.body }); f.relatedTarget === document.body",
            "new FocusEvent('blur').relatedTarget === null",
            "const h = new HashChangeEvent('hashchange', { oldURL: 'a', newURL: 'b' }); h.oldURL === 'a' && h.newURL === 'b'",
            "try { new FocusEvent('focus', { relatedTarget: 1 }); false } catch (e) { e instanceof TypeError }",
        ],
    );
}

#[test]
fn focus_takes_only_an_element_that_can_have_it() {
    check(
        "<body><div id=d></div><div id=t tabindex=0></div><input id=h type=hidden><input id=x disabled>\
         <a id=a href=#>a</a><a id=n>n</a></body>",
        &[
            "for (const id of ['d', 'h', 'x', 'n']) { document.getElementById(id).focus(); \
                 if (document.activeElement !== document.body) throw id; } true",
            "document.getElementById('t').focus(); document.activeElement.id === 't'",
            "document.getElementById('a').focus(); document.activeElement.id === 'a'",
            "const lone = document.createElement('input'); lone.focus(); document.activeElement.id === 'a'",
        ],
    );
}
