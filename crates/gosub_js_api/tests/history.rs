//! `history` on V8, driven from scripts: what it asks the host for, and what `location` and
//! `history.state` say after it.

// panics are how a test helper fails
#![allow(clippy::panic)]

use std::cell::RefCell;
use std::rc::Rc;

use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_api::location::{self, Navigation};
use gosub_js_api::url::Url;
use gosub_js_api::{dom_exception, history};
use gosub_js_v8::V8;

fn realm() -> <V8 as Runtime>::Realm {
    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: Vec::new(),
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

/// What a navigation asks for, as text.
fn said(navigation: &Navigation) -> String {
    match navigation {
        Navigation::Fragment { url, push } => format!("fragment {} {push:?}", url.href()),
        Navigation::Navigate { url, replace, .. } => format!("navigate {} {replace}", url.href()),
        Navigation::Submit { form, submitter } => format!("submit {form:?} {submitter:?}"),
        Navigation::Push { url, state } => format!("push {} {state}", url.href()),
        Navigation::Replace { url, state } => format!("replace {} {state}", url.href()),
        Navigation::Traverse(delta) => format!("traverse {delta}"),
    }
}

/// Each script is true on a realm with `location` at `href` and `history`; `then` runs after
/// them, in the realm. Gives what the scripts asked for.
fn check_then(href: &str, scripts: &[&str], then: impl FnOnce(&mut <V8 as Runtime>::Scope<'_>)) -> Vec<String> {
    let asked = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&asked);
    let url = match Url::parse(href, None) {
        Ok(url) => url,
        Err(err) => panic!("{href}: {err}"),
    };
    realm().enter(|s| {
        let installed = s.try_catch(|s| {
            dom_exception::install::<V8>(s)?;
            let navigate: Rc<dyn Fn(Navigation)> = Rc::new(move |nav: Navigation| sink.borrow_mut().push(said(&nav)));
            let asks = Rc::clone(&navigate);
            location::install::<V8>(s, url, move |nav| asks(nav))?;
            history::install::<V8>(s, navigate)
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
        then(s);
    });
    asked.take()
}

fn check(href: &str, scripts: &[&str]) -> Vec<String> {
    check_then(href, scripts, |_| {})
}

const PAGE: &str = "https://example.com/dir/page.html?a=1#top";

#[test]
fn push_state_moves_the_location_and_asks_for_an_entry() {
    let asked = check(
        PAGE,
        &[
            "history instanceof History && history.length === 1 && history.state === null",
            "history.pushState({ step: 1 }, '', '?step=1'); location.href === 'https://example.com/dir/page.html?step=1'",
            "location.search === '?step=1' && history.state.step === 1 && history.length === 2",
            "history.pushState({ step: 2 }, 'title', 'other.html#x'); location.pathname === '/dir/other.html'",
            "location.hash === '#x' && history.state.step === 2 && history.length === 3",
            // no URL: the entry is at the document's URL
            "history.pushState(null, ''); location.href === 'https://example.com/dir/other.html#x'",
            "history.state === null",
        ],
    );
    assert_eq!(
        asked,
        [
            "push https://example.com/dir/page.html?step=1 0",
            "push https://example.com/dir/other.html#x 1",
            "push https://example.com/dir/other.html#x 2",
        ]
    );
}

#[test]
fn replace_state_keeps_the_length() {
    let asked = check(
        PAGE,
        &[
            "history.replaceState({ idx: 0 }, ''); history.length === 1 && history.state.idx === 0",
            "location.href === 'https://example.com/dir/page.html?a=1#top'",
            "history.replaceState({ idx: 1 }, '', '/root'); location.pathname === '/root' && history.length === 1",
            "history.state.idx === 1",
        ],
    );
    assert_eq!(
        asked,
        [
            "replace https://example.com/dir/page.html?a=1#top 0",
            "replace https://example.com/root 1",
        ]
    );
}

#[test]
fn a_url_the_document_cannot_be_rewritten_to_is_a_security_error() {
    let throws = |script: &str| {
        format!(
            "(() => {{ try {{ {script}; return false; }} \
             catch (e) {{ return e instanceof DOMException && e.name === 'SecurityError'; }} }})()"
        )
    };
    let asked = check(
        PAGE,
        &[
            &throws("history.pushState(null, '', 'https://other.example/')"),
            &throws("history.replaceState(null, '', 'http://example.com/dir/page.html')"),
            &throws("history.pushState(null, '', 'https://example.com:8443/')"),
            &throws("history.pushState(null, '', 'https://user@example.com/')"),
            "location.href === 'https://example.com/dir/page.html?a=1#top' && history.length === 1",
        ],
    );
    assert!(asked.is_empty(), "{asked:?}");
    // a file: URL keeps its path; its query and fragment may change
    let asked = check(
        "file:///tmp/page.html",
        &[
            "history.pushState(null, '', '?x=1'); location.search === '?x=1'",
            &throws("history.pushState(null, '', 'other.html')"),
        ],
    );
    assert_eq!(asked, ["push file:///tmp/page.html?x=1 0"]);
}

#[test]
fn back_forward_and_go_ask_for_a_traversal() {
    let asked = check(
        PAGE,
        &[
            "history.back(); history.forward(); history.go(-2); history.go(); true",
            // the page moves only when the host traverses
            "location.href === 'https://example.com/dir/page.html?a=1#top'",
        ],
    );
    assert_eq!(asked, ["traverse -1", "traverse 1", "traverse -2", "traverse 0"]);
}

#[test]
fn a_restored_entry_gives_its_state_back() {
    check_then(
        PAGE,
        &[
            "globalThis.first = { step: 1 }; history.pushState(first, '', '?1'); true",
            "history.pushState({ step: 2 }, '', '?2'); history.state.step === 2",
        ],
        |s| {
            let restored = |s: &mut <V8 as Runtime>::Scope<'_>, key| {
                let value = match s.try_catch(|s| history::restore::<V8>(s, key)) {
                    Ok(value) => value,
                    Err(_) => panic!("restore threw"),
                };
                let global = s.global();
                let _ = s.set(global, "restored", value);
                match s.try_catch(|s| {
                    s.evaluate(
                        "restored === history.state && String(history.state && history.state.step)",
                        &origin(),
                    )
                }) {
                    Ok(value) => s.to_string(value).unwrap_or_default(),
                    Err(_) => panic!("read threw"),
                }
            };
            assert_eq!(restored(s, Some(0)), "1");
            assert_eq!(restored(s, None), "null");
            assert_eq!(restored(s, Some(1)), "2");
        },
    );
}

#[test]
fn a_null_or_missing_url_keeps_the_documents_url() {
    let asked = check(
        "https://example.com/dir/page.html?a=1#top",
        &[
            "history.pushState({ a: 1 }, '', null); location.href === 'https://example.com/dir/page.html?a=1#top'",
            "history.pushState({ a: 2 }, '', undefined); location.pathname === '/dir/page.html'",
            "history.pushState({ a: 3 }, ''); history.state.a === 3",
            "history.replaceState(null, null, null); history.state === null && location.hash === '#top'",
        ],
    );
    let page = "https://example.com/dir/page.html?a=1#top";
    assert_eq!(
        asked,
        [
            format!("push {page} 0"),
            format!("push {page} 1"),
            format!("push {page} 2"),
            format!("replace {page} 3"),
        ]
    );
}

/// HTML 2.7.5: the state is a structured clone, taken when it is pushed.
#[test]
fn a_state_is_a_structured_clone() {
    check(
        PAGE,
        &[
            "globalThis.given = { list: [1, { deep: true }], when: new Date(5), map: new Map([['k', 1]]) }; \
             given.self = given; history.pushState(given, ''); true",
            "history.state !== given && history.state === history.state",
            "given.list.push(2); history.state.list.length === 2 && history.state.list[1].deep",
            "history.state.self === history.state && history.state.when instanceof Date",
            "history.state.when.getTime() === 5 && history.state.map.get('k') === 1",
            "history.replaceState('text', ''); history.state === 'text'",
        ],
    );
}

#[test]
fn a_state_that_cannot_be_cloned_throws_data_clone_error() {
    let throws = |state: &str| {
        format!(
            "(() => {{ try {{ history.pushState({state}, ''); return false; }} \
             catch (e) {{ return e instanceof DOMException && e.name === 'DataCloneError'; }} }})()"
        )
    };
    let asked = check(
        PAGE,
        &[
            &throws("() => 1"),
            &throws("{ f: function () {} }"),
            &throws("Symbol('s')"),
            &throws("[location]"),
            &throws("{ w: globalThis }"),
            "history.length === 1 && history.state === null",
        ],
    );
    assert!(asked.is_empty(), "{asked:?}");
}

/// The realm counts the document's entries as the host keeps them: a push after going back
/// drops the entries after the current one, and past 50 the oldest goes.
#[test]
fn the_length_follows_traversals_and_the_cap() {
    check_then(
        PAGE,
        &["history.pushState({ n: 1 }, '', '?1'); history.pushState({ n: 2 }, '', '?2'); history.length === 3"],
        |s| {
            let run = |s: &mut <V8 as Runtime>::Scope<'_>, script: &str| match s
                .try_catch(|s| s.evaluate(script, &origin()))
            {
                Ok(value) => s.to_string(value).unwrap_or_default(),
                Err(_) => panic!("{script} threw"),
            };
            // back to ?1, as the host does it
            if s.try_catch(|s| history::restore::<V8>(s, Some(0))).is_err() {
                panic!("restore threw");
            }
            assert_eq!(run(s, "history.length + ' ' + history.state.n"), "3 1");
            assert_eq!(run(s, "history.pushState({ n: 3 }, ''); history.length"), "3");
            assert_eq!(
                run(
                    s,
                    "for (let i = 0; i < 80; i++) history.pushState({ i }, ''); history.length + ' ' + history.state.i"
                ),
                "50 79"
            );
            // the oldest kept is the 50th last push
            if s.try_catch(|s| history::restore::<V8>(s, Some(3 + 30))).is_err() {
                panic!("restore threw");
            }
            assert_eq!(run(s, "history.length + ' ' + history.state.i"), "50 30");
        },
    );
}

/// `href`, `assign`, `replace` and `reload` ask the host to navigate; to a fragment of the
/// document the realm moves itself, with a new entry.
#[test]
fn location_navigates_through_the_host() {
    let asked = check(
        PAGE,
        &[
            "location.href = 'other.html'; location.href === 'https://example.com/dir/page.html?a=1#top'",
            "location.assign('/root?x'); location.replace('https://other.example/'); location.reload(); true",
            "(() => { try { location.assign('http://['); return false } \
             catch (e) { return e instanceof DOMException && e.name === 'SyntaxError' } })()",
            "location.href = 'javascript:void 0'; true",
            // the page's own URL replaces
            "location.href = location.href; true",
            "location.href = '#next'; location.hash === '#next' && history.length === 2",
            "location.hash = 'last'; location.replace('#quiet'); history.length === 3 && location.hash === '#quiet'",
            "location.href = '?a=1#top'; true",
        ],
    );
    assert_eq!(
        asked,
        [
            "navigate https://example.com/dir/other.html false",
            "navigate https://example.com/root?x false",
            "navigate https://other.example/ true",
            "traverse 0",
            "fragment https://example.com/dir/page.html?a=1#top None",
            "fragment https://example.com/dir/page.html?a=1#next Some(0)",
            "fragment https://example.com/dir/page.html?a=1#last Some(1)",
            "fragment https://example.com/dir/page.html?a=1#quiet None",
            "fragment https://example.com/dir/page.html?a=1#top Some(2)",
        ]
    );
}

/// An entry the host made after the current one (a fragment the user followed) comes with a
/// key the realm does not know: it counts it, and finds it again on the way back.
#[test]
fn an_entry_the_host_made_is_counted() {
    check_then(PAGE, &["history.length === 1"], |s| {
        let length = |s: &mut <V8 as Runtime>::Scope<'_>, key| {
            if s.try_catch(|s| history::restore::<V8>(s, key)).is_err() {
                panic!("restore threw");
            }
            match s.try_catch(|s| s.evaluate("history.length + ' ' + history.state", &origin())) {
                Ok(value) => s.to_string(value).unwrap_or_default(),
                Err(_) => panic!("read threw"),
            }
        };
        assert_eq!(length(s, Some(1 << 63)), "2 null");
        assert_eq!(length(s, None), "2 null");
        assert_eq!(length(s, Some(1 << 63)), "2 null");
    });
}

#[test]
fn scroll_restoration_keeps_auto_or_manual() {
    let asked = check(
        "https://a.test/page",
        &[
            "history.scrollRestoration === 'auto'",
            "history.scrollRestoration = 'manual'; history.scrollRestoration === 'manual'",
            "history.scrollRestoration = 'smooth'; history.scrollRestoration === 'manual'",
            "history.scrollRestoration = 'auto'; history.scrollRestoration === 'auto'",
        ],
    );
    assert!(asked.is_empty(), "{asked:?}");
}
