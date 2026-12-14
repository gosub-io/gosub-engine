//! Script elements a script inserts, and the storage the realm gets for its document's URL.

// panics are how a test helper fails
#![allow(clippy::panic)]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;

use gosub_css3::system::Css3System;
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_api::console::{ConsoleObject, LogLevel, Printer};
use gosub_js_api::storage::{Areas, Opener, Storage};
use gosub_js_v8::V8;
use gosub_shared::byte_stream::{ByteStream, Encoding};

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

const PAGE: &str = "<!DOCTYPE html><html><head></head><body><div id=d></div>\
    <script id=p>window.parsed = (window.parsed || 0) + 1</script></body></html>";

fn parse(html: &str, url: Option<&str>) -> Rc<RefCell<DocumentImpl<Config>>> {
    let url = url.map(|url| match url::Url::parse(url) {
        Ok(url) => url,
        Err(e) => panic!("{url}: {e}"),
    });
    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
    let mut doc = DocumentBuilderImpl::new_document::<Config>(url);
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

/// What the console printed, one line each.
struct Lines(Rc<RefCell<Vec<String>>>);

impl Printer for Lines {
    fn print(&mut self, _level: LogLevel, args: &[&dyn std::fmt::Display], _options: &[&str]) {
        let text: Vec<String> = args.iter().map(ToString::to_string).collect();
        self.0.borrow_mut().push(text.join(" "));
    }

    fn clear(&mut self) {
        self.0.borrow_mut().clear();
    }

    fn end_group(&mut self) {}
}

/// Each script is true on a realm with `html` as its document; gives what the console printed.
fn check(html: &str, scripts: &[&str]) -> Vec<String> {
    let doc = parse(html, Some("https://a.test/page"));
    let lines = Rc::new(RefCell::new(Vec::new()));
    let printer = Lines(Rc::clone(&lines));
    realm().enter(|s| {
        let installed = s.try_catch(|s| {
            let console = s.new_namespace::<ConsoleObject>(ConsoleObject::new(Box::new(printer)))?;
            let global = s.global();
            s.set(global, "console", console.into())?;
            gosub_js_dom::install::<V8>(s, doc)
        });
        if installed.is_err() {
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
    lines.take()
}

const MAKE: &str = "function make(text) {
    const s = document.createElement('script');
    s.text = text;
    return s;
}; true";

#[test]
fn an_inserted_inline_script_runs_at_insertion() {
    check(
        PAGE,
        &[
            MAKE,
            "globalThis.order = []; const s = make('order.push(\"ran\")'); \
             document.head.appendChild(s); order.push('after'); order.join() === 'ran,after'",
        ],
    );
}

#[test]
fn an_inserted_script_runs_once() {
    check(
        PAGE,
        &[
            MAKE,
            "globalThis.ran = 0; const s = make('ran++'); document.head.appendChild(s); ran === 1",
            "document.body.appendChild(s); document.head.insertBefore(s, null); ran === 1",
        ],
    );
}

#[test]
fn a_script_inserted_into_a_detached_tree_runs_when_that_tree_is_connected() {
    check(
        PAGE,
        &[
            MAKE,
            "globalThis.ran = 0; globalThis.box = document.createElement('div'); \
             box.appendChild(make('ran++')); ran === 0",
            "document.body.appendChild(box); ran === 1",
        ],
    );
}

#[test]
fn scripts_in_a_fragment_run_in_tree_order() {
    check(
        PAGE,
        &[
            MAKE,
            "globalThis.order = []; const f = document.createDocumentFragment(); \
             const wrap = document.createElement('div'); wrap.appendChild(make('order.push(1)')); \
             f.appendChild(wrap); f.appendChild(make('order.push(2)')); \
             document.body.appendChild(f); order.join() === '1,2'",
        ],
    );
}

#[test]
fn a_script_made_by_the_parser_does_not_run_when_moved() {
    check(
        PAGE,
        &["document.head.appendChild(document.getElementById('p')); window.parsed === undefined"],
    );
}

#[test]
fn a_script_of_another_type_does_not_run() {
    check(
        PAGE,
        &[
            MAKE,
            "globalThis.ran = 0; const m = make('ran++'); m.setAttribute('type', 'module'); \
             const j = make('ran++'); j.setAttribute('type', 'application/json'); \
             document.body.appendChild(m); document.body.appendChild(j); ran === 0",
            "const js = make('ran++'); js.setAttribute('type', 'text/javascript'); \
             document.body.appendChild(js); ran === 1",
        ],
    );
}

#[test]
fn an_empty_script_starts_when_it_is_inserted_with_text() {
    check(
        PAGE,
        &[
            MAKE,
            "globalThis.ran = 0; const e = document.createElement('script'); \
             document.body.appendChild(e); ran === 0",
            "e.text = 'ran++'; document.head.appendChild(e); ran === 1",
        ],
    );
}

#[test]
fn what_an_inserted_script_throws_is_reported_and_the_insertion_goes_on() {
    let printed = check(
        PAGE,
        &[
            MAKE,
            "const t = make('throw new Error(\"boom\")'); \
             document.body.appendChild(t) === t && t.parentNode === document.body",
        ],
    );
    assert!(printed.iter().any(|line| line.contains("boom")), "{printed:?}");
}

#[test]
fn a_script_with_src_does_not_run_its_text() {
    check(
        PAGE,
        &[
            MAKE,
            "globalThis.ran = 0; const s = make('ran++'); s.src = 'x.js'; \
             document.body.appendChild(s); ran === 0",
        ],
    );
}

/// The areas the realm got, and the URL it asked for them with.
fn storage_check(url: Option<&str>, give: bool, scripts: &[&str]) -> Vec<String> {
    let doc = parse(PAGE, url);
    let (seen, asked) = mpsc::channel();
    let open: Opener = Box::new(move |href| {
        let _ = seen.send(href.to_owned());
        give.then(|| Areas {
            local: Box::new(RefCell::new(Storage::new())),
            session: Box::new(RefCell::new(Storage::new())),
        })
    });
    realm().enter(|s| {
        let installed = s.try_catch(|s| {
            gosub_js_dom::install::<V8>(s, doc)?;
            gosub_js_dom::install_storage::<V8>(s, &open)
        });
        if installed.is_err() {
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
    asked.try_iter().collect()
}

#[test]
fn storage_is_asked_for_with_the_url_of_the_document() {
    let asked = storage_check(
        Some("https://a.test/page?q#f"),
        true,
        &["localStorage.setItem('a', 'b'); localStorage.getItem('a') === 'b'"],
    );
    assert_eq!(asked, ["https://a.test/page?q#f"]);
}

#[test]
fn a_document_the_host_gives_no_storage_throws_security_error() {
    storage_check(
        Some("about:blank"),
        false,
        &["try { localStorage; false } catch (e) { e.name === 'SecurityError' }"],
    );
}

#[test]
fn a_document_without_a_url_has_no_storage() {
    let asked = storage_check(
        None,
        true,
        &["try { sessionStorage; false } catch (e) { e.name === 'SecurityError' }"],
    );
    assert!(asked.is_empty());
}
