//! `element.style` and `element.dataset` on V8, driven from scripts over a parsed document.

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
fn style_reads_the_declarations_of_the_style_attribute() {
    check(
        "<body><p id=p style='color: red;WIDTH:10px'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style instanceof CSSStyleDeclaration",
            "p.style === p.style",
            "p.style.color === 'red' && p.style.getPropertyValue('width') === '10px'",
            "p.style.length === 2 && p.style.item(1) === 'width' && p.style.item(2) === ''",
            "p.style.cssText === 'color: red; width: 10px;'",
            "p.style.display === '' && document.body.style.length === 0",
        ],
    );
}

#[test]
fn setting_a_property_writes_the_style_attribute() {
    check(
        "<body><p id=p style='color: red'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.display = 'none'; \
             p.getAttribute('style') === 'color: red; display: none;'",
            "p.style.color = 'blue'; p.getAttribute('style') === 'color: blue; display: none;'",
            "p.style.setProperty('font-size', '12px'); p.style.fontSize === '12px' && p.style['font-size'] === '12px'",
            "p.style.backgroundColor = 'green'; p.style.getPropertyValue('background-color') === 'green'",
            "p.style.cssFloat = 'left'; p.style.getPropertyValue('float') === 'left'",
            "p.style.setProperty('--My-Var', '1'); p.style.getPropertyValue('--My-Var') === '1'",
        ],
    );
}

#[test]
fn removing_a_property_or_setting_it_empty_takes_it_out() {
    check(
        "<body><p id=p style='color: red; display: none'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.removeProperty('color') === 'red'",
            "p.style.removeProperty('color') === '' && p.getAttribute('style') === 'display: none;'",
            "p.style.display = ''; p.style.length === 0 && p.getAttribute('style') === ''",
            "p.style.width = 'auto'; p.style.width = null; p.style.width === ''",
        ],
    );
}

#[test]
fn css_text_and_assigning_style_replace_the_block() {
    check(
        "<body><p id=p style='color: red'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.cssText = 'width: 1px; bad; height:2px'; \
             p.style.cssText === 'width: 1px; height: 2px;' && p.style.color === ''",
            "const before = p.style; p.style = 'color: blue'; \
             p.style === before && p.getAttribute('style') === 'color: blue;'",
        ],
    );
}

#[test]
fn a_priority_is_kept_and_a_bad_one_or_a_second_declaration_is_refused() {
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.setProperty('color', 'red', 'important'); \
             p.style.getPropertyPriority('color') === 'important' && p.style.cssText === 'color: red !important;'",
            "p.style.setProperty('width', '1px', 'urgent'); p.style.width === ''",
            "p.style.setProperty('width', '1px; height: 2px'); p.style.width === '' && p.style.height === ''",
            "p.style.width = '1px !important'; p.style.width === ''",
        ],
    );
}

#[test]
fn dataset_reads_the_data_attributes_under_camel_case_names() {
    check(
        "<html data-framework=javascript><body><p id=p data-foo-bar=1 data-id=7 title=t>x</p></body></html>",
        &[
            "document.querySelector('[data-framework]').dataset.framework === 'javascript'",
            "const d = document.getElementById('p').dataset; d instanceof DOMStringMap && d === document.getElementById('p').dataset",
            "d.fooBar === '1' && d.id === '7' && d.title === undefined",
            "JSON.stringify(Object.keys(d)) === '[\"fooBar\",\"id\"]'",
            "'fooBar' in d && !('foo' in d)",
        ],
    );
}

#[test]
fn dataset_writes_and_deletes_data_attributes() {
    check(
        "<body><p id=p data-gone=1>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.dataset.newValue = 5; p.getAttribute('data-new-value') === '5'",
            "delete p.dataset.gone; !p.hasAttribute('data-gone')",
            &throws("p.dataset['foo-bar'] = 'x'", "SyntaxError"),
        ],
    );
}

#[test]
fn setting_a_property_written_twice_takes_effect() {
    check(
        "<body><div id=d style='display: -webkit-box; display: flex; color: red'>x</div></body>",
        &[
            "const d = document.getElementById('d'); d.style.display === 'flex' && d.style.length === 2",
            "d.style.display = 'none'; d.style.display === 'none' && d.getAttribute('style') === 'display: none; color: red;'",
        ],
    );
}

#[test]
fn longhands_and_prefixed_names_reach_the_attribute() {
    check(
        "<body><p id=p>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.borderBottomColor = 'red'; \
             p.style.transitionDuration = '1s'; p.style.webkitTransform = 'none'; \
             p.getAttribute('style') === 'border-bottom-color: red; transition-duration: 1s; transform: none;'",
            "!Object.prototype.hasOwnProperty.call(p.style, 'borderBottomColor')",
        ],
    );
}

#[test]
fn a_value_that_leaves_a_string_or_bracket_open_is_refused() {
    check(
        "<body><p id=p style='width: 1px'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.color = '\"abc'; p.style.color = 'rgb(1, 2'; \
             p.style.color = 'red\\\\'; p.getAttribute('style') === 'width: 1px'",
        ],
    );
}

#[test]
fn an_important_declaration_wins_over_a_later_plain_one() {
    check(
        "<body><p id=p style='color: red !important; color: blue; --x: a/**/b'>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.style.color === 'red' && p.style.getPropertyPriority('color') === 'important'",
            "p.style.width = '1px'; p.getAttribute('style') === 'color: red !important; --x: a b; width: 1px;'",
        ],
    );
}

/// The rule count of each of the document's sheets, in cascade order, after each script.
fn sheets_after(html: &str, scripts: &[&str]) -> Vec<Vec<usize>> {
    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: Vec::new(),
    });
    let mut realm = match <V8 as Runtime>::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    };
    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
    let mut parsed = DocumentBuilderImpl::new_document::<Config>(None);
    if let Err(e) = Html5Parser::<Config>::parse_document(&mut stream, &mut parsed, None) {
        panic!("parse failed: {e}");
    }
    let doc = Rc::new(RefCell::new(parsed));
    let origin = ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    };
    let counts = |doc: &Rc<RefCell<DocumentImpl<Config>>>| -> Vec<usize> {
        doc.borrow().stylesheets.iter().map(|sheet| sheet.rules.len()).collect()
    };
    let mut seen = vec![counts(&doc)];
    let handle: DocHandle = Rc::clone(&doc) as DocHandle;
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
            seen.push(counts(&doc));
        }
    });
    seen
}

/// HTML 4.2.6: a `<style>` a script adds, changes or removes changes the document's sheets,
/// in the tree order of their elements.
#[test]
fn a_style_element_a_script_changes_changes_the_sheets() {
    let seen = sheets_after(
        "<head><style id=a>a{}</style><style id=c>a{} b{} c{}</style></head><body></body>",
        &[
            // between the two: its sheet goes between theirs
            "const b = document.createElement('style'); b.textContent = 'a{} b{}'; \
             document.head.insertBefore(b, document.getElementById('c')); true",
            "b.textContent = 'a{} b{} c{} d{}'; true",
            "b.firstChild.data = 'x{}'; true",
            "b.appendChild(document.createTextNode('y{}')); true",
            "document.getElementById('a').remove(); true",
            "document.body.innerHTML = '<p>x</p><style>q{} r{} s{} t{} u{}</style>'; true",
            "document.body.textContent = ''; true",
            // a style made but not inserted styles nothing
            "const d = document.createElement('style'); d.textContent = 'z{}'; true",
        ],
    );
    assert_eq!(
        seen,
        [
            vec![1, 3],
            vec![1, 2, 3],
            vec![1, 4, 3],
            vec![1, 1, 3],
            vec![1, 2, 3],
            vec![2, 3],
            vec![2, 3, 5],
            vec![2, 3],
            vec![2, 3],
        ]
    );
}

#[test]
fn the_hidden_attribute_reflects() {
    check(
        "<body><p id=p hidden>x</p></body>",
        &[
            "const p = document.getElementById('p'); p.hidden === true",
            "p.hidden = false; !p.hasAttribute('hidden') && p.hidden === false",
            "p.hidden = true; p.getAttribute('hidden') === ''",
        ],
    );
}
