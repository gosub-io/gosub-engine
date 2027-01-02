//! `URL`, `URLSearchParams` and `location` on V8, driven from scripts.

// panics are how a test helper fails
#![allow(clippy::panic)]

use std::cell::RefCell;
use std::rc::Rc;

use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_api::location::{self, Navigation};
use gosub_js_api::url::{self, Url};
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

fn page_url(href: &str) -> Url {
    match Url::parse(href, None) {
        Ok(url) => url,
        Err(err) => panic!("{href}: {err}"),
    }
}

/// Each script is true on a realm with `URL`, `URLSearchParams` and a `location` for `href`.
/// Gives the navigations the scripts asked for.
fn check(href: &str, scripts: &[&str]) -> Vec<Navigation> {
    let asked = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&asked);
    realm().enter(|s| {
        let installed = s.try_catch(|s| {
            url::install::<V8>(s)?;
            location::install::<V8>(s, page_url(href), move |nav| sink.borrow_mut().push(nav))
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
    asked.take()
}

const PAGE: &str = "https://example.com:8080/dir/page.html?a=1&b=2#top";

#[test]
fn url_parts_of_an_absolute_url() {
    check(
        PAGE,
        &[
            "const u = new URL('https://user:pw@example.org:81/p/q?x=1&y=2#frag'); true",
            "u.href === 'https://user:pw@example.org:81/p/q?x=1&y=2#frag'",
            "u.protocol === 'https:' && u.username === 'user' && u.password === 'pw'",
            "u.host === 'example.org:81' && u.hostname === 'example.org' && u.port === '81'",
            "u.pathname === '/p/q' && u.search === '?x=1&y=2' && u.hash === '#frag'",
            "u.origin === 'https://example.org:81'",
            "String(u) === u.href && u.toJSON() === u.href && JSON.stringify({u}) === '{\"u\":\"' + u.href + '\"}'",
            "u instanceof URL",
        ],
    );
}

#[test]
fn url_resolves_against_a_base_string_or_location() {
    check(
        PAGE,
        &[
            "new URL('../x?y=1', 'http://h.test/a/b/c').href === 'http://h.test/a/x?y=1'",
            "new URL('item?id=42', location).href === 'https://example.com:8080/dir/item?id=42'",
            "new URL('#here', location.href).href === 'https://example.com:8080/dir/page.html?a=1&b=2#here'",
            "new URL('//other.test/p', location).href === 'https://other.test/p'",
        ],
    );
}

#[test]
fn url_rejects_what_it_cannot_parse() {
    check(
        PAGE,
        &[
            "(() => { try { new URL('no scheme'); return false } catch (e) { return e instanceof TypeError } })()",
            "(() => { try { new URL('/p', 'not a base'); return false } catch (e) { return e instanceof TypeError } })()",
            "(() => { try { URL('https://a.test/'); return false } catch (e) { return e instanceof TypeError } })()",
            "URL.canParse('https://a.test/') && !URL.canParse('nope') && URL.canParse('/p', 'https://a.test')",
            "URL.parse('nope') === null && URL.parse('/p', 'https://a.test').href === 'https://a.test/p'",
            "(() => { const u = new URL('https://a.test/'); try { u.href = 'nope'; return false } catch (e) { return e instanceof TypeError && u.href === 'https://a.test/' } })()",
        ],
    );
}

#[test]
fn url_setters_change_the_url() {
    check(
        PAGE,
        &[
            "const u = new URL('https://a.test/p'); true",
            "(u.pathname = '/q r', u.href === 'https://a.test/q%20r')",
            "(u.hash = 'x', u.href === 'https://a.test/q%20r#x')",
            "(u.hash = '', u.href === 'https://a.test/q%20r')",
            "(u.port = '8443', u.host === 'a.test:8443')",
            "(u.port = 'bogus', u.port === '8443')",
            "(u.hostname = 'b.test', u.href === 'https://b.test:8443/q%20r')",
            "(u.href = 'http://c.test/?k=v', u.searchParams.get('k') === 'v')",
        ],
    );
}

#[test]
fn search_params_and_the_url_follow_each_other() {
    check(
        PAGE,
        &[
            "const u = new URL('https://a.test/p?a=1'); const sp = u.searchParams; true",
            "u.searchParams === sp && sp instanceof URLSearchParams",
            "(sp.append('b', 'two words'), u.search === '?a=1&b=two+words')",
            "(sp.set('a', '9'), u.href === 'https://a.test/p?a=9&b=two+words')",
            "(u.search = '?c=3', sp.get('c') === '3' && !sp.has('a') && sp.size === 1)",
            "(sp.delete('c'), u.search === '' && u.href === 'https://a.test/p')",
            "(u.search = 'x=1&x=2', sp.getAll('x').join() === '1,2')",
        ],
    );
}

#[test]
fn search_params_from_a_string() {
    check(
        PAGE,
        &[
            "const sp = new URLSearchParams('?a=1&b=%26&a=3&c'); true",
            "sp.get('a') === '1' && sp.get('b') === '&' && sp.get('c') === '' && sp.get('z') === null",
            "Array.isArray(sp.getAll('a')) && sp.getAll('a').join() === '1,3' && sp.getAll('z').length === 0",
            "sp.has('a') && sp.has('a', '3') && !sp.has('a', '2') && sp.size === 4",
            "sp.toString() === 'a=1&b=%26&a=3&c=' && String(sp) === sp.toString()",
            "(sp.sort(), sp.toString() === 'a=1&a=3&b=%26&c=')",
            "new URLSearchParams().toString() === '' && new URLSearchParams(undefined).size === 0",
            "new URLSearchParams('q=a+b%20c').get('q') === 'a b c'",
        ],
    );
}

#[test]
fn search_params_from_pairs_or_a_record_and_iterated() {
    check(
        PAGE,
        &[
            "new URLSearchParams([['a', '1'], ['b', '2'], ['a', '3']]).toString() === 'a=1&b=2&a=3'",
            "new URLSearchParams({x: '1', y: 2}).toString() === 'x=1&y=2'",
            "new URLSearchParams(new URLSearchParams('k=v')).get('k') === 'v'",
            "(() => { try { new URLSearchParams([['a']]); return false } catch (e) { return e instanceof TypeError } })()",
            "const sp = new URLSearchParams('a=1&b=2'); true",
            "[...sp].map(([n, v]) => n + v).join() === 'a1,b2'",
            "[...sp.keys()].join() === 'a,b' && [...sp.values()].join() === '1,2'",
            "[...sp.entries()].length === 2",
            "(() => { const seen = []; sp.forEach(function (v, n, p) { seen.push(n + v, p === sp, this.tag) }, {tag: 't'}); return seen.join() === 'a1,true,t,b2,true,t' })()",
        ],
    );
}

#[test]
fn location_reads_the_url_the_host_gave() {
    check(
        PAGE,
        &[
            "location instanceof Location",
            "location.href === 'https://example.com:8080/dir/page.html?a=1&b=2#top'",
            "location.origin === 'https://example.com:8080' && location.protocol === 'https:'",
            "location.host === 'example.com:8080' && location.hostname === 'example.com' && location.port === '8080'",
            "location.pathname === '/dir/page.html' && location.search === '?a=1&b=2' && location.hash === '#top'",
            "String(location) === location.href && `${location}` === location.href",
            "Object.getOwnPropertyDescriptor(globalThis, 'location').configurable === false",
            "(() => { try { new Location(); return false } catch (e) { return e instanceof TypeError } })()",
            "new URLSearchParams(location.search).get('b') === '2'",
        ],
    );
}

#[test]
fn location_of_a_file_url() {
    check(
        "file:///home/user/todomvc/examples/vanilla/index.html",
        &[
            "location.host === '' && location.hostname === '' && location.port === ''",
            "location.origin === 'null' && location.protocol === 'file:'",
            "location.pathname === '/home/user/todomvc/examples/vanilla/index.html' && location.hash === ''",
        ],
    );
}

#[test]
fn location_hash_asks_the_host_for_a_fragment_navigation() {
    let asked = check(
        "https://todomvc.test/examples/vanilla/#/",
        &[
            "(location.hash = '#/active', location.hash === '#/active')",
            "location.href === 'https://todomvc.test/examples/vanilla/#/active'",
            "(location.hash = 'completed', location.hash === '#completed')",
        ],
    );
    let hrefs: Vec<&str> = asked
        .iter()
        .map(|nav| match nav {
            Navigation::Fragment { url, push: None } => url.href(),
            other => panic!("not a fragment navigation: {other:?}"),
        })
        .collect();
    assert_eq!(
        hrefs,
        [
            "https://todomvc.test/examples/vanilla/#/active",
            "https://todomvc.test/examples/vanilla/#completed",
        ]
    );
}

#[test]
fn location_hash_set_to_the_same_fragment_asks_for_nothing() {
    let asked = check(
        "https://a.test/p#x",
        &[
            "(location.hash = 'x', location.hash === '#x')",
            "(location.hash = '#x', true)",
        ],
    );
    assert!(asked.is_empty(), "{asked:?}");
}

#[test]
fn location_hash_set_empty_on_a_url_without_a_fragment_asks_for_nothing() {
    let asked = check(
        "https://a.test/p",
        &[
            "(location.hash = '', location.href === 'https://a.test/p')",
            "(location.hash = '#', location.href === 'https://a.test/p' && location.hash === '')",
        ],
    );
    assert!(asked.is_empty(), "{asked:?}");
}

#[test]
fn location_hash_set_empty_keeps_an_empty_fragment() {
    let asked = check(
        "https://a.test/p#x",
        &[
            "(location.hash = '', location.hash === '' && location.href === 'https://a.test/p#')",
            "(location.hash = 'two words', location.hash === '#two%20words')",
        ],
    );
    assert_eq!(asked.len(), 2, "{asked:?}");
}

/// What TodoMVC's shared `base.js` does with `location` while it loads: the analytics
/// check on the hostname, `findRoot` on the href, and `getFile`'s check for a server.
#[test]
fn todomvc_base_js_location_reads_run() {
    check(
        "https://todomvc.com/examples/javascript-es6/dist/",
        &[
            "var tracked = false; if (location.hostname === 'todomvc.com') { tracked = true } tracked",
            "function findRoot() { var base = location.href.indexOf('examples/'); return location.href.substr(0, base); } \
             findRoot() === 'https://todomvc.com/'",
            "function getFile(file) { if (!location.host) { return 'no server' } return findRoot() + file } \
             getFile('learn.json') === 'https://todomvc.com/learn.json'",
        ],
    );
}
