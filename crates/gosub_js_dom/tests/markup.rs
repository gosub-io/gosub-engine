//! `innerHTML`, `outerHTML` and `insertAdjacentHTML` on V8, driven from scripts over a parsed
//! document.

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

const PAGE: &str = "<!DOCTYPE html><html><head><title>t</title></head>\
    <body><div id=box class=\"a b\">one<span id=s>two</span><!--c--><br></div></body></html>";

#[test]
fn inner_html_serializes_the_children() {
    check(
        PAGE,
        &[
            "document.getElementById('box').innerHTML === 'one<span id=\"s\">two</span><!--c--><br>'",
            "document.getElementById('s').innerHTML === 'two'",
            "document.body.innerHTML.startsWith('<div id=\"box\" class=\"a b\">')",
        ],
    );
}

#[test]
fn inner_html_escapes_text_and_attributes_but_not_raw_text() {
    check(
        "<body><p title='a\"b&amp;'>x &lt; y &amp; z&nbsp;</p><script>if (a<b) {}</script></body>",
        &[
            "document.querySelector('p').outerHTML === '<p title=\"a&quot;b&amp;\">x &lt; y &amp; z&nbsp;</p>'",
            "document.querySelector('script').innerHTML === 'if (a<b) {}'",
        ],
    );
}

#[test]
fn setting_inner_html_replaces_the_children_with_parsed_nodes() {
    check(
        PAGE,
        &[
            "const box = document.getElementById('box'); \
             box.innerHTML = '<p id=new class=x>hi <b>there</b></p>tail'; \
             box.childNodes.length === 2",
            "document.getElementById('new') === box.firstChild",
            "box.firstChild instanceof HTMLElement && box.firstChild.className === 'x'",
            "box.lastChild.nodeValue === 'tail'",
            "document.getElementById('s') === null",
            "document.querySelector('#box b').textContent === 'there'",
        ],
    );
}

#[test]
fn inner_html_parses_in_the_context_of_the_element() {
    check(
        "<body><table><tbody id=tb></tbody></table><div id=d></div></body>",
        &[
            "const tb = document.getElementById('tb'); tb.innerHTML = '<tr><td>x'; \
             tb.innerHTML === '<tr><td>x</td></tr>'",
            "tb.firstChild.firstChild.localName === 'td'",
            // in a div there is no table for the row to go in
            "const d = document.getElementById('d'); d.innerHTML = '<tr><td>x'; d.innerHTML === 'x'",
        ],
    );
}

#[test]
fn setting_inner_html_to_nothing_clears_the_children() {
    check(
        PAGE,
        &[
            "const box = document.getElementById('box'); box.innerHTML = ''; box.childNodes.length === 0",
            "box.innerHTML = '<i>x</i>'; box.innerHTML = null; box.childNodes.length === 0",
        ],
    );
}

#[test]
fn setting_inner_html_on_a_template_replaces_its_contents() {
    check(
        "<body><template id=t><p>old</p></template></body>",
        &[
            "const t = document.getElementById('t'); t.innerHTML = '<span>new</span>'; \
           t.childNodes.length === 0 && t.content.childNodes.length === 1 && \
           t.content.firstChild.localName === 'span' && \
           t.innerHTML === '<span>new</span>'",
        ],
    );
}

#[test]
fn outer_html_serializes_the_element_itself() {
    check(
        PAGE,
        &["document.getElementById('s').outerHTML === '<span id=\"s\">two</span>'"],
    );
}

#[test]
fn setting_outer_html_replaces_the_element_in_place() {
    check(
        PAGE,
        &[
            "const s = document.getElementById('s'); s.outerHTML = '<em>a</em><em>b</em>'; \
             document.getElementById('box').innerHTML === 'one<em>a</em><em>b</em><!--c--><br>'",
            // the old wrapper stays, out of the tree
            "s.parentNode === null && s.outerHTML === '<span id=\"s\">two</span>'",
        ],
    );
}

#[test]
fn outer_html_of_a_detached_element_does_nothing_and_of_the_root_throws() {
    check(
        PAGE,
        &[
            "const e = document.createElement('div'); e.outerHTML = '<p>x</p>'; \
             e.parentNode === null && e.outerHTML === '<div></div>'",
            &throws(
                "document.documentElement.outerHTML = '<p>x</p>'",
                "NoModificationAllowedError",
            ),
            "document.documentElement.localName === 'html'",
        ],
    );
}

#[test]
fn insert_adjacent_html_puts_the_nodes_at_each_position() {
    check(
        "<body><div id=p><span id=s>x</span></div></body>",
        &["const s = document.getElementById('s'); \
             s.insertAdjacentHTML('beforebegin', '<i>1</i>'); \
             s.insertAdjacentHTML('afterbegin', '<i>2</i>'); \
             s.insertAdjacentHTML('beforeend', '<i>3</i>'); \
             s.insertAdjacentHTML('afterend', '<i>4</i>t'); \
             document.getElementById('p').innerHTML === \
               '<i>1</i><span id=\"s\"><i>2</i>x<i>3</i></span><i>4</i>t'"],
    );
}

#[test]
fn insert_adjacent_html_takes_the_position_in_any_case() {
    check(
        "<body><p>x</p></body>",
        &["document.body.insertAdjacentHTML('afterBegin', '<aside>a</aside>'); \
           document.body.firstChild.localName === 'aside'"],
    );
}

#[test]
fn insert_adjacent_html_refuses_a_bad_position_and_the_outside_of_the_root() {
    check(
        "<body><p>x</p></body>",
        &[
            &throws("document.body.insertAdjacentHTML('middle', '<i></i>')", "SyntaxError"),
            &throws(
                "document.documentElement.insertAdjacentHTML('beforebegin', '<i></i>')",
                "NoModificationAllowedError",
            ),
            &throws(
                "document.createElement('div').insertAdjacentHTML('afterend', '<i></i>')",
                "NoModificationAllowedError",
            ),
            "document.body.innerHTML === '<p>x</p>'",
        ],
    );
}

#[test]
fn insert_adjacent_html_on_the_html_element_parses_as_in_a_body() {
    check(
        "<body><p>x</p></body>",
        &[
            "document.documentElement.insertAdjacentHTML('beforeend', '<div>d</div>'); \
           document.documentElement.lastChild.localName === 'div'",
        ],
    );
}

/// What TodoMVC's `base.js` does with its "learn" sidebar once it has the data
/// (`Learn.prototype.append`).
#[test]
fn todomvc_learn_sidebar_markup_is_inserted() {
    check(
        "<!doctype html><html lang=en data-framework=javascript><head><title>TodoMVC</title></head>\
         <body><section class=todoapp><h1>todos</h1></section></body></html>",
        &["(function () {
            var aside = document.createElement('aside');
            aside.innerHTML = '<header><h3>Vanilla</h3><span class=\"source-links\">' +
                '<h5>Example</h5><a href=\"https://github.com/tastejs/todomvc/x\">Source</a></span></header>' +
                '<hr><blockquote class=\"quote speech-bubble\"><p>Vanilla JS</p></blockquote>';
            aside.className = 'learn';
            var sourceLinks = aside.querySelector('.source-links');
            var heading = sourceLinks.firstElementChild;
            var sourceLink = sourceLinks.lastElementChild;
            var href = sourceLink.getAttribute('href');
            sourceLink.setAttribute('href', href.substr(href.lastIndexOf('http')));
            sourceLinks.innerHTML = heading.outerHTML + sourceLink.outerHTML;
            document.body.className = (document.body.className + ' learn-bar').trim();
            document.body.insertAdjacentHTML('afterBegin', aside.outerHTML);
            var learn = document.body.firstElementChild;
            return learn.className === 'learn'
                && learn.querySelector('.source-links a').getAttribute('href') === 'https://github.com/tastejs/todomvc/x'
                && learn.querySelectorAll('blockquote p').length === 1
                && learn.nextElementSibling.className === 'todoapp'
                && document.body.className === 'learn-bar';
        })()"],
    );
}
