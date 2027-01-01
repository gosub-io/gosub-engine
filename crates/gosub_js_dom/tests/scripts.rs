//! Script elements a script inserts, and the storage and `crypto` the realm gets for its
//! document's URL.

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
use gosub_shared::node::NodeId;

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
    check_at(html, Some("https://a.test/page"), scripts)
}

/// [`check`] for a document at `url`.
fn check_at(html: &str, url: Option<&str>, scripts: &[&str]) -> Vec<String> {
    let doc = parse(html, url);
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
fn scripts_the_parent_and_child_node_inserts_connect_run() {
    check(
        PAGE,
        &[
            MAKE,
            "globalThis.order = []; document.body.append(make('order.push(1)'), 'x', make('order.push(2)')); \
             order.join() === '1,2'",
            "document.body.prepend(make('order.push(3)')); document.body.firstChild.before(make('order.push(4)')); \
             document.body.lastChild.after(make('order.push(5)')); order.join() === '1,2,3,4,5'",
            "document.body.lastChild.replaceWith(make('order.push(6)')); \
             document.body.lastChild.insertAdjacentElement('afterend', make('order.push(7)')); \
             document.body.replaceChildren(make('order.push(8)')); order.join() === '1,2,3,4,5,6,7,8'",
            "const box = document.createElement('div'); box.append(make('order.push(9)')); order.length === 8",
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

/// `type` reflects its attribute, so a script that sets it is not run as JavaScript; a
/// `nomodule` script is the fallback for a browser without modules and does not run; `async`
/// is true for a script a script made until set.
#[test]
fn type_nomodule_and_async_of_a_script_made_by_script() {
    check(
        PAGE,
        &[
            MAKE,
            "globalThis.ran = 0; const t = make('ran++'); t.type = 'text/template'; \
             document.body.appendChild(t); ran === 0 && t.getAttribute('type') === 'text/template'",
            "const n = make('ran++'); n.setAttribute('nomodule', ''); document.body.appendChild(n); ran === 0",
            "const a = document.createElement('script'); a.async === true && a.type === ''",
            "a.async = false; a.async === false && !a.hasAttribute('async')",
            "a.async = true; a.async && a.getAttribute('async') === ''",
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

/// The scripts the realm asked the loader for: element and URL.
type Asked = Rc<RefCell<Vec<(NodeId, Option<String>)>>>;

/// [`check`] with a loader that keeps what it is asked for; then each of `came` (URL and
/// text) is handed back as the host does, and `after` are true.
fn check_loads(html: &str, scripts: &[&str], came: &[(&str, Option<&str>)], after: &[&str]) -> Asked {
    let doc = parse(html, Some("https://a.test/dir/page"));
    let asked: Asked = Rc::default();
    let seen = Rc::clone(&asked);
    let mut realm = realm();
    realm.enter(|s| {
        let installed = s.try_catch(|s| {
            gosub_js_dom::install::<V8>(s, doc)?;
            gosub_js_dom::set_script_loader::<V8>(s, Rc::new(move |id, url| seen.borrow_mut().push((id, url))))
        });
        if installed.is_err() {
            panic!("install failed");
        }
        let truthy =
            |s: &mut <V8 as Runtime>::Scope<'_>, script: &str| match s.try_catch(|s| s.evaluate(script, &origin())) {
                Ok(value) => assert!(s.to_boolean(value), "{script}"),
                Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
                Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
            };
        for script in scripts {
            truthy(s, script);
        }
        for (url, text) in came {
            let Some(&(id, _)) = asked.borrow().iter().find(|(_, asked)| asked.as_deref() == Some(*url)) else {
                panic!("{url} was not asked for");
            };
            if s.try_catch(|s| gosub_js_dom::run_loaded_script::<V8>(s, id, url, *text, false))
                .is_err()
            {
                panic!("{url} did not run");
            }
        }
        for script in after {
            truthy(s, script);
        }
    });
    asked
}

#[test]
fn an_inserted_script_with_src_is_fetched_and_runs_with_load_after() {
    let asked = check_loads(
        PAGE,
        &[
            MAKE,
            "globalThis.order = []; const s = make('order.push(\"text\")'); s.src = 'x.js'; \
             s.onload = () => order.push('load:' + window.fromX); \
             s.addEventListener('error', () => order.push('error')); \
             document.body.appendChild(s); order.length === 0",
        ],
        &[("https://a.test/dir/x.js", Some("window.fromX = 'ran'; order.push('x')"))],
        &["order.join() === 'x,load:ran'"],
    );
    assert_eq!(asked.borrow().len(), 1, "fetched once");
}

#[test]
fn an_inserted_script_that_cannot_be_had_fires_error() {
    check_loads(
        PAGE,
        &[
            MAKE,
            "globalThis.order = []; const s = make(''); s.src = 'https://b.test/gone.js'; \
             s.onload = () => order.push('load'); s.onerror = e => order.push(e.type); \
             document.head.appendChild(s); true",
        ],
        &[("https://b.test/gone.js", None)],
        &["order.join() === 'error'"],
    );
}

#[test]
fn a_src_that_is_no_url_is_asked_for_as_none() {
    let asked = check_loads(
        PAGE,
        &[
            MAKE,
            "const s = make(''); s.setAttribute('src', ''); document.head.appendChild(s); true",
            "const t = make(''); t.setAttribute('src', 'https://[x'); document.head.appendChild(t); true",
        ],
        &[],
        &[],
    );
    let urls: Vec<_> = asked.borrow().iter().map(|(_, url)| url.clone()).collect();
    assert_eq!(urls, [None, None]);
}

#[test]
fn a_src_script_of_another_type_or_detached_is_not_fetched() {
    let asked = check_loads(
        PAGE,
        &[
            MAKE,
            "const m = make(''); m.src = 'm.js'; m.type = 'module'; m.setAttribute('type', 'module'); \
             document.head.appendChild(m); \
             const d = document.createElement('div'); const s = make(''); s.src = 'd.js'; \
             d.appendChild(s); true",
        ],
        &[],
        &[],
    );
    assert!(asked.borrow().is_empty(), "{:?}", asked.borrow());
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

#[test]
fn crypto_has_subtle_and_random_uuid_only_in_a_secure_context() {
    for url in [Some("https://a.test/page"), Some("http://localhost:8080/"), None] {
        check_at(
            PAGE,
            url,
            &[
                "isSecureContext && crypto.subtle instanceof SubtleCrypto",
                "typeof crypto.randomUUID() === 'string'",
                "crypto.getRandomValues(new Uint8Array(4)).length === 4",
            ],
        );
    }
    check_at(
        PAGE,
        Some("http://a.test/page"),
        &[
            "!isSecureContext && crypto.subtle === undefined && crypto.randomUUID === undefined",
            "typeof SubtleCrypto === 'undefined' && crypto instanceof Crypto",
            "crypto.getRandomValues(new Uint8Array(4)).length === 4",
        ],
    );
}

#[test]
fn current_script_is_the_inserted_script_while_it_runs() {
    check(
        PAGE,
        &[
            MAKE,
            "const s = make('window.seen = document.currentScript; \
                 const inner = make(\"window.inner = document.currentScript\"); \
                 inner.id = \"inner\"; document.body.appendChild(inner); \
                 window.back = document.currentScript'); \
             s.id = 'outer'; document.body.appendChild(s); \
             seen === s && window.inner === inner && back === s && document.currentScript === null",
        ],
    );
}

#[test]
fn current_script_is_the_loaded_script_while_it_runs() {
    check_loads(
        PAGE,
        &[
            MAKE,
            "const s = make(''); s.src = 'x.js'; s.id = 'x'; document.body.appendChild(s); true",
        ],
        &[(
            "https://a.test/dir/x.js",
            Some("window.seen = document.currentScript.id"),
        )],
        &["seen === 'x' && document.currentScript === null"],
    );
}

/// The images the realm asked the loader for: element, generation and URL.
type AskedImages = Rc<RefCell<Vec<(NodeId, u64, Option<String>, String)>>>;

/// [`check`] with an image loader that keeps what it is asked for; then each of `came` (URL and
/// natural size) is handed back for every request of that URL, as the host does, and `after`
/// are true.
fn check_images(scripts: &[&str], came: &[(&str, Option<(u32, u32)>)], after: &[&str]) -> AskedImages {
    let doc = parse(
        "<!DOCTYPE html><html><head></head><body><template id=t><img src=parsed.png></template></body></html>",
        Some("https://a.test/dir/page"),
    );
    let asked: AskedImages = Rc::default();
    let seen = Rc::clone(&asked);
    let mut realm = realm();
    realm.enter(|s| {
        let installed = s.try_catch(|s| {
            gosub_js_dom::install::<V8>(s, doc)?;
            gosub_js_dom::set_image_loader::<V8>(
                s,
                Rc::new(move |id, generation, url, policy| {
                    seen.borrow_mut().push((id, generation, url, policy));
                    true
                }),
            )?;
            gosub_js_dom::request_images::<V8>(s)
        });
        if installed.is_err() {
            panic!("install failed");
        }
    });
    let truthy = |s: &mut <V8 as Runtime>::Scope<'_>, script: &str| match s.try_catch(|s| s.evaluate(script, &origin()))
    {
        Ok(value) => assert!(s.to_boolean(value), "{script}"),
        Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
        Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
    };
    // each in an `enter` of its own, as a task would, so a `gc()` has collected before the next
    for script in scripts {
        realm.enter(|s| truthy(s, script));
    }
    for (url, size) in came {
        let requests: Vec<_> = asked
            .borrow()
            .iter()
            .filter(|(_, _, asked, _)| asked.as_deref() == Some(*url))
            .map(|(id, generation, _, _)| (*id, *generation))
            .collect();
        assert!(!requests.is_empty(), "{url} was not asked for");
        for (id, generation) in requests {
            realm.enter(|s| {
                if s.try_catch(|s| gosub_js_dom::image_loaded::<V8>(s, id, generation, *size))
                    .is_err()
                {
                    panic!("the event of {url} was not fired");
                }
            });
        }
    }
    for script in after {
        realm.enter(|s| truthy(s, script));
    }
    asked
}

const SEEN: &str = "globalThis.seen = []; true";

#[test]
fn an_image_nothing_refers_to_still_fires_load() {
    check_images(
        &[
            SEEN,
            "(function () { const i = new Image(); i.onload = () => seen.push('load ' + i.naturalWidth); \
             i.src = 'pic.png'; })(); true",
            "gc({ type: 'major', execution: 'async' }); true",
            // a change frees what was collected
            "document.body.append(document.createElement('p')); true",
        ],
        &[("https://a.test/dir/pic.png", Some((4, 3)))],
        &["seen.join() === 'load 4'"],
    );
}

#[test]
fn an_image_in_template_contents_is_not_fetched() {
    let asked = check_images(
        &["document.getElementById('t').innerHTML = '<img src=a.png onerror=\"seen.push(1)\">'; true"],
        &[],
        &[],
    );
    assert_eq!(*asked.borrow(), []);
}

#[test]
fn an_image_is_asked_for_by_each_way_markup_or_a_clone_gives_it_a_src() {
    let asked = check_images(
        &["const d = document.createElement('div'); document.body.append(d); \
             d.insertAdjacentHTML('beforeend', '<img src=adjacent.png>'); \
             const o = document.createElement('p'); d.append(o); o.outerHTML = '<img src=outer.png>'; \
             const c = new Image(); c.src = 'cloned.png'; d.append(c.cloneNode()); \
             const deep = document.createElement('div'); deep.innerHTML = '<span><img src=deep.png></span>'; \
             deep.cloneNode(true); true"],
        &[],
        &[],
    );
    let urls: Vec<_> = asked.borrow().iter().filter_map(|(_, _, url, _)| url.clone()).collect();
    assert_eq!(
        urls,
        [
            "https://a.test/dir/adjacent.png",
            "https://a.test/dir/outer.png",
            "https://a.test/dir/cloned.png",
            "https://a.test/dir/cloned.png",
            "https://a.test/dir/deep.png",
            "https://a.test/dir/deep.png",
        ]
    );
}

#[test]
fn an_attribute_change_asks_again_or_drops_the_request() {
    let asked = check_images(
        &[
            SEEN,
            "globalThis.i = new Image(); i.onload = () => seen.push('i'); i.onerror = () => seen.push('i error'); \
             i.src = 'gone.png'; i.removeAttribute('src'); i.complete",
            "globalThis.j = new Image(); j.onload = () => seen.push('j'); \
             j.src = 'j.png'; j.setAttribute('srcset', 'j2.png 2x'); true",
            "globalThis.k = new Image(); k.onerror = () => seen.push('k error'); k.toggleAttribute('src'); true",
        ],
        &[
            ("https://a.test/dir/gone.png", Some((1, 1))),
            ("https://a.test/dir/j.png", Some((2, 2))),
        ],
        &[
            "seen.join() === 'j'",
            "i.complete && i.naturalWidth === 0 && j.naturalWidth === 2",
        ],
    );
    let asked = asked.borrow();
    // j twice, the first request no longer current; k's empty src as no URL
    assert_eq!(asked.len(), 4);
    assert_eq!(asked[3].2, None);
}

#[test]
fn an_image_of_template_contents_is_asked_for_once_inserted_into_the_page() {
    let asked = check_images(
        &[
            SEEN,
            "const t = document.getElementById('t'); \
             document.body.appendChild(t.content.cloneNode(true)); \
             document.body.append(t.content.cloneNode(true)); \
             document.body.insertAdjacentElement('beforeend', t.content.firstElementChild.cloneNode()); \
             const img = document.body.querySelector('img'); \
             img.onload = () => seen.push('load ' + img.naturalWidth); true",
        ],
        &[("https://a.test/dir/parsed.png", Some((5, 6)))],
        &["seen.join() === 'load 5'"],
    );
    let urls: Vec<_> = asked.borrow().iter().filter_map(|(_, _, url, _)| url.clone()).collect();
    assert_eq!(urls, ["https://a.test/dir/parsed.png"; 3]);
}

#[test]
fn an_image_is_asked_for_with_its_referrer_policy() {
    let asked = check_images(
        &[
            "const i = new Image(); i.setAttribute('referrerpolicy', 'no-referrer'); i.src = 'a.png'; \
           const j = new Image(); j.src = 'b.png'; true",
        ],
        &[],
        &[],
    );
    let policies: Vec<_> = asked.borrow().iter().map(|(_, _, _, policy)| policy.clone()).collect();
    assert_eq!(policies, ["no-referrer", ""]);
}
