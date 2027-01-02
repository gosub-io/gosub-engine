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

#[test]
fn an_input_says_its_type_in_lower_case() {
    check(
        "<body><input id=n><input id=c type=CheckBox><input id=u type=bogus></body>",
        &[
            "document.getElementById('n').type === 'text'",
            "document.getElementById('c').type === 'checkbox'",
            "document.getElementById('u').type === 'text'",
            "const n = document.getElementById('n'); n.type = 'Radio'; n.type === 'radio' && n.getAttribute('type') === 'Radio'",
        ],
    );
}

#[test]
fn a_text_input_has_selection_offsets_and_a_checkbox_has_none() {
    check(
        "<body><input id=t value='h\u{e9}llo'><input id=c type=checkbox></body>",
        &[
            "const t = document.getElementById('t'); t.selectionStart === 5 && t.selectionEnd === 5",
            // code units, not characters
            "t.value = 'a\u{1F600}b'; t.selectionStart === 4 && t.selectionEnd === 4",
            "t.selectionStart = 1; t.selectionStart === 1 && t.selectionEnd === 1",
            "t.selectionEnd = 99; t.selectionStart === 4",
            "const c = document.getElementById('c'); c.selectionStart === null && c.selectionEnd === null",
            // React writes them back in strict mode
            "(() => { 'use strict'; t.selectionStart = 0; t.selectionEnd = 0; return true; })()",
            &throws("c.selectionStart = 0", "InvalidStateError"),
            &throws("c.selectionEnd = 0", "InvalidStateError"),
        ],
    );
}

#[test]
fn get_selection_gives_an_empty_selection() {
    check(
        "<body><p>text</p></body>",
        &[
            "const w = window.getSelection(); w instanceof Selection && w.rangeCount === 0 && w.isCollapsed",
            "w.type === 'None' && w.anchorNode === null && w.focusNode === null && String(w) === ''",
            "w.removeAllRanges(); w.addRange({}); w.rangeCount === 0",
            &throws("w.getRangeAt(0)", "IndexSizeError"),
            "document.getSelection() instanceof Selection",
        ],
    );
}

#[test]
fn an_iframe_is_an_html_iframe_element_and_the_document_has_its_window() {
    check(
        "<body><iframe id=f></iframe><template id=t><p></p></template></body>",
        &[
            "document.getElementById('f') instanceof HTMLIFrameElement",
            "!(document.body instanceof HTMLIFrameElement)",
            "document.createElement('iframe') instanceof HTMLElement",
            "document.defaultView === window",
            "document.getElementById('t').content.ownerDocument.defaultView === null",
        ],
    );
}

#[test]
fn a_pop_state_event_is_made_from_its_dictionary() {
    check(
        "<body></body>",
        &[
            "const p = new PopStateEvent('popstate', { state: { a: 1 } }); p instanceof Event && p.state.a === 1",
            "new PopStateEvent('popstate').state === null",
            "new PopStateEvent('popstate', { state: 0 }).state === 0",
        ],
    );
}

#[test]
fn popstate_moves_the_location_and_gives_the_entry_state() {
    use gosub_interface::script::{DomEvent, EventDetail, EventTarget};

    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: Vec::new(),
    });
    let mut realm = match <V8 as Runtime>::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    };
    let origin = || ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    };
    let doc = parse("<body></body>");
    let asked = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&asked);
    realm.enter(|s| {
        let installed = s.try_catch(|s| {
            gosub_js_dom::install::<V8>(s, doc)?;
            gosub_js_dom::install_location::<V8>(s, move |nav| sink.borrow_mut().push(format!("{nav:?}")))
        });
        if installed.is_err() {
            panic!("install failed");
        }
        let run =
            |s: &mut <V8 as Runtime>::Scope<'_>, script: &str| match s.try_catch(|s| s.evaluate(script, &origin())) {
                Ok(value) => assert!(s.to_boolean(value), "{script}"),
                Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
                Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
            };
        run(
            s,
            "globalThis.log = []; history.pushState({ step: 1 }, '', '?step=1');
             history.pushState({ step: 2 }, '', '?step=2');
             addEventListener('popstate', e => log.push(e.isTrusted + ' ' + (e.state && e.state.step) + ' '
                 + location.search + ' ' + (history.state === e.state))); true",
        );
        let popstate = |url: &str, state| {
            DomEvent::new(
                EventTarget::Window,
                "popstate",
                false,
                false,
                EventDetail::PopState {
                    url: url.to_owned(),
                    state,
                },
            )
        };
        for event in [
            popstate("https://example.com/dir/page.html?step=1", Some(0)),
            popstate("https://example.com/dir/page.html", None),
        ] {
            if s.try_catch(|s| gosub_js_dom::fire_event::<V8>(s, &event)).is_err() {
                panic!("fire failed");
            }
        }
        run(s, "log.join() === 'true 1 ?step=1 true,true null  true'");
    });
    assert_eq!(asked.borrow().len(), 2, "{:?}", asked.borrow());
}

#[test]
fn click_skips_a_disabled_control_and_a_detached_checkbox_fires_no_input_or_change() {
    check(
        "<body><input id=c type=checkbox disabled></body>",
        &[
            "const c = document.getElementById('c'); c.disabled === true",
            "c.click(); c.checked === false",
            "c.disabled = false; !c.hasAttribute('disabled') && (c.click(), c.checked)",
            "const d = document.createElement('input'); d.type = 'checkbox'; globalThis.heard = [];
             d.addEventListener('input', () => heard.push('input'));
             d.addEventListener('change', () => heard.push('change'));
             d.click(); d.checked && heard.length === 0",
            "document.body.appendChild(d); d.click(); !d.checked && heard.join() === 'input,change'",
        ],
    );
}

/// Each script is true on a realm with `html` as its document, `location` and `history`;
/// gives the navigations they asked for.
fn check_asking(html: &str, scripts: &[&str]) -> Vec<String> {
    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: Vec::new(),
    });
    let mut realm = match <V8 as Runtime>::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    };
    let origin = ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    };
    let doc = parse(html);
    let asked = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&asked);
    realm.enter(|s| {
        let installed = s.try_catch(|s| {
            gosub_js_dom::install::<V8>(s, doc)?;
            gosub_js_dom::install_location::<V8>(s, move |nav| sink.borrow_mut().push(format!("{nav:?}")))
        });
        if installed.is_err() {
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
    asked.take()
}

/// DOM 2.9: a click a script dispatches toggles a checkbox before the listeners, and one a
/// listener cancels is set back; `click()` fires such a click, with `detail` 0.
#[test]
fn a_dispatched_click_toggles_a_checkbox() {
    check(
        "<body><label id=l><span id=s>text</span><input id=c type=checkbox></label><input id=t></body>",
        &[
            "const c = document.getElementById('c'); globalThis.seen = []; \
             c.addEventListener('click', (e) => seen.push(c.checked + ' ' + e.detail)); \
             c.addEventListener('change', () => seen.push('change')); true",
            "c.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true })); c.checked",
            "c.click(); !c.checked && seen.join() === 'true 0,change,false 0,change'",
            // a plain Event is no activation event
            "c.dispatchEvent(new Event('click')); !c.checked",
            "c.addEventListener('click', (e) => e.preventDefault(), { once: true }); \
             c.dispatchEvent(new MouseEvent('click', { cancelable: true })); !c.checked",
            // a keydown types nothing
            "const t = document.getElementById('t'); \
             t.dispatchEvent(new KeyboardEvent('keydown', { key: 'a' })); t.value === ''",
            // a click on the label's text clicks the control in it
            "seen.length = 0; document.getElementById('s').click(); c.checked && seen.join() === 'true 0,change'",
        ],
    );
}

#[test]
fn a_label_click_clicks_its_control() {
    check(
        "<body><input id=c type=checkbox><label id=l for=c><span id=s>label</span></label>\
         <label id=n for=nothing>x</label></body>",
        &[
            "globalThis.targets = []; document.addEventListener('click', (e) => targets.push(e.target.id)); true",
            "document.getElementById('l').click(); targets.join() === 'l,c' && document.getElementById('c').checked",
            "targets.length = 0; document.getElementById('n').click(); targets.join() === 'n'",
            // a click that does not bubble activates its target only, not the label around it
            "const c = document.getElementById('c'); c.checked = false; \
             document.getElementById('s').dispatchEvent(new MouseEvent('click')); !c.checked",
        ],
    );
}

/// HTML 4.10.21.3: a submit button's click fires `submit` at its form, with the button as
/// `submitter`, and asks the host to submit unless a listener or `onsubmit` canceled it.
#[test]
fn a_submit_button_click_fires_submit_and_asks_for_the_submission() {
    let asked = check_asking(
        "<body><form id=f><button id=b>go</button><button id=p type=button>no</button>\
         <input id=i type=submit></form><form id=r onsubmit='return false'><button id=q>q</button></form>\
         <button id=o form=f>outside</button></body>",
        &[
            "globalThis.seen = []; document.addEventListener('submit', (e) => seen.push([e.constructor.name, \
             e.isTrusted, e.bubbles, e.cancelable, e.target.id, e.submitter && e.submitter.id].join())); true",
            "document.getElementById('b').click(); seen.join() === 'SubmitEvent,true,true,true,f,b'",
            "document.getElementById('p').click(); seen.length === 1",
            "document.getElementById('q').click(); seen.length === 2",
            "const f = document.getElementById('f'); f.addEventListener('submit', (e) => e.preventDefault(), { once: true }); \
             document.getElementById('i').click(); seen.length === 3",
            "document.getElementById('o').click(); seen[3] === 'SubmitEvent,true,true,true,f,o'",
            "new SubmitEvent('submit', { submitter: document.getElementById('b') }).submitter.id === 'b'",
            "new SubmitEvent('submit').submitter === null",
            // a form that is not connected does not submit
            "const d = document.createElement('form'); d.addEventListener('submit', (e) => seen.push('d')); \
             const di = d.appendChild(document.createElement('input')); di.type = 'submit'; di.click(); \
             d.appendChild(document.createElement('button')).click(); seen.length === 4",
        ],
    );
    // b, then o; the others were canceled or submit nothing
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(
        asked.iter().all(|nav| nav.starts_with("Submit { form: NodeId(")),
        "{asked:?}"
    );
    assert_ne!(asked[0], asked[1]);
}

#[test]
fn a_link_click_follows_the_link_unless_canceled() {
    let asked = check_asking(
        "<body><a id=a href='#there'>a</a><a id=o href='other.html'><span id=s>o</span></a>\
         <a id=b href='x.html' target=_blank>b</a><a id=n>n</a>\
         <a href='button.html'><button id=t type=button>t</button></a></body>",
        &[
            // a button is what a click inside it activates, even one that does nothing
            "document.getElementById('t').click(); true",
            "const a = document.getElementById('a'); \
             a.addEventListener('click', (e) => e.preventDefault(), { once: true }); a.click(); location.hash === ''",
            "a.click(); location.hash === '#there' && history.length === 2",
            "document.getElementById('s').click(); document.getElementById('b').click(); \
             document.getElementById('n').click(); true",
        ],
    );
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[0].starts_with("Fragment"), "{asked:?}");
    assert!(
        asked[1].starts_with("Navigate") && asked[1].contains("/dir/other.html"),
        "{asked:?}"
    );
}

/// A link a script clicks asks for its own referrer policy: `rel="noreferrer"` wins over
/// `referrerpolicy`, which goes to the host as written.
#[test]
fn a_link_click_asks_for_the_links_referrer_policy() {
    let asked = check_asking(
        "<body><a id=r rel='nofollow NoReferrer' referrerpolicy=origin href='r.html'>r</a>\
         <a id=p referrerpolicy=origin href='p.html'>p</a><area id=e referrerpolicy=origin href='e.html'>\
         <a id=d href='d.html'>d</a></body>",
        &["['r', 'p', 'e', 'd'].forEach((id) => document.getElementById(id).click()); true"],
    );
    assert_eq!(asked.len(), 4, "{asked:?}");
    assert!(
        asked[0].contains(r#"referrer_policy: Some("no-referrer")"#),
        "{asked:?}"
    );
    assert!(asked[1].contains(r#"referrer_policy: Some("origin")"#), "{asked:?}");
    assert!(asked[2].contains(r#"referrer_policy: Some("origin")"#), "{asked:?}");
    assert!(asked[3].contains("referrer_policy: None"), "{asked:?}");
}

#[test]
fn a_textarea_value_is_its_text_until_a_script_sets_it() {
    check(
        "<body><textarea id=t>from markup</textarea><div id=d></div></body>",
        &[
            "const t = document.getElementById('t'); t instanceof HTMLTextAreaElement",
            "t.value === 'from markup' && t.defaultValue === 'from markup'",
            "t.value = 'typed'; t.value === 'typed' && t.textContent === 'from markup'",
            "t.defaultValue = 'new default'; t.value === 'typed' && t.textContent === 'new default'",
            "t.cloneNode(true).value === 'typed'",
            "const d = document.getElementById('d'); d.innerHTML = '<textarea>\\nfirst line</textarea>'; \
             d.firstChild.value === 'first line'",
            "t.value = null; t.value === ''",
        ],
    );
}

#[test]
fn a_select_value_is_its_selected_option() {
    check(
        "<body><select id=s><option value=a>A<option selected>  B  text </option><optgroup><option value=c>C</optgroup>\
         </select><select id=e></select><div id=d></div></body>",
        &[
            "const s = document.getElementById('s'); s instanceof HTMLSelectElement && s.value === 'B text'",
            "s.value = 'c'; s.value === 'c'",
            "s.value = 'nope'; s.value === 'c'",
            "s.value = 'a'; s.value === 'a'",
            "document.getElementById('e').value === ''",
            "const d = document.getElementById('d'); \
             d.innerHTML = '<select><option value=a>A<option value=b selected>B</select>'; d.firstChild.value === 'b'",
        ],
    );
}

#[test]
fn base_uri_is_the_document_url() {
    check(
        "<body><p id=p></p></body>",
        &[
            "document.baseURI === 'https://example.com/dir/page.html'",
            "document.getElementById('p').baseURI === document.baseURI && document.createElement('x').baseURI === document.baseURI",
        ],
    );
}

#[test]
fn the_document_says_its_url_mode_encoding_and_visibility() {
    check(
        "<!DOCTYPE html><body><p id=p></p></body>",
        &[
            "document.URL === 'https://example.com/dir/page.html' && document.documentURI === document.URL",
            "document.domain === 'example.com'",
            "document.domain = 'Example.com'; document.domain = 'com'; document.domain === 'example.com'",
            &throws("document.domain = 'other.example'", "SecurityError"),
            &throws("document.domain = 'ample.com'", "SecurityError"),
            &throws("document.domain = ''", "SecurityError"),
            "document.compatMode === 'CSS1Compat'",
            "document.scrollingElement === document.documentElement",
            "document.characterSet === 'UTF-8' && document.charset === 'UTF-8' && document.inputEncoding === 'UTF-8'",
            "document.visibilityState === 'visible' && document.hidden === false",
            "document.referrer === ''",
            "document.hasFocus() === true",
            "document.execCommand('copy') === false && document.execCommand('bold', false, null) === false",
            "document.currentScript === null",
        ],
    );
}

#[test]
fn a_document_in_quirks_mode_says_so_and_scrolls_its_body() {
    check(
        "<body><p id=p></p></body>",
        &[
            "document.compatMode === 'BackCompat'",
            "document.scrollingElement === document.body",
        ],
    );
}

#[test]
fn the_document_lists_its_forms_images_scripts_and_links_live() {
    check(
        "<body><form></form><img><img><script></script><a id=a href=x></a><a id=n></a>\
         <map><area href=y></map><svg><a href=z></a></svg></body>",
        &[
            "document.forms.length === 1 && document.images.length === 2 && document.scripts.length === 1",
            "document.forms instanceof HTMLCollection && document.images[1].localName === 'img'",
            "document.links.length === 2 && document.links[0].id === 'a' && document.links[1].localName === 'area'",
            "const links = document.links; document.getElementById('n').setAttribute('href', 'w'); links.length === 3",
            "document.getElementById('a').removeAttribute('href'); links.length === 2",
            "const forms = document.forms; document.body.append(document.createElement('form')); forms.length === 2",
        ],
    );
}

#[test]
fn get_elements_by_name_is_a_live_node_list() {
    check(
        "<body><input name=q id=one><p name=q></p><input name=other id=two></body>",
        &[
            "const q = document.getElementsByName('q'); q instanceof NodeList && q.length === 2 && q[0].id === 'one'",
            "document.getElementById('two').setAttribute('name', 'q'); q.length === 3 && q.item(2).id === 'two'",
            "let seen = []; q.forEach(e => seen.push(e.localName)); seen.join() === 'input,p,input'",
            "document.getElementById('one').remove(); q.length === 2",
            "document.getElementsByName('').length === 0 && document.getElementsByName('none').length === 0",
        ],
    );
}

#[test]
fn the_window_is_its_own_top_and_an_iframe_shows_no_document() {
    check(
        "<body><iframe id=f></iframe></body>",
        &[
            "window.parent === window && window.top === window && window.opener === null && window.frameElement === null",
            "window.isSecureContext === true",
            "typeof window.postMessage === 'function'",
            "const f = document.getElementById('f'); f.contentWindow === null && f.contentDocument === null",
        ],
    );
}

#[test]
fn window_open_navigates_this_window_and_opens_no_other() {
    let asked = check_asking(
        "<body></body>",
        &[
            "window.open('/new') === null && window.open('/new', 'name') === null",
            "window.open('', '_top') === window",
            "window.open('/here', '_self') === window",
        ],
    );
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].contains("path: \"/here\""), "{asked:?}");
}

#[test]
fn the_document_url_follows_push_state_and_fragment_navigations() {
    check_asking(
        "<body></body>",
        &[
            "history.pushState({}, '', '/pushed'); document.URL === 'https://example.com/pushed'",
            "location.hash = '#h'; document.URL === location.href && document.documentURI === location.href",
            "history.replaceState(null, '', 'replaced?q'); document.URL === 'https://example.com/replaced?q'",
        ],
    );
}

#[test]
fn attributes_is_a_live_map_of_attr_nodes() {
    check(
        "<body><div id=d class=x data-k=v></div></body>",
        &[
            "const d = document.getElementById('d'), a = d.attributes; \
             a instanceof NamedNodeMap && a === d.attributes && a.length === 3",
            "a[0] instanceof Attr && a[0].name === 'id' && a[0].value === 'd' && a.item(1).name === 'class'",
            "a['data-k'].value === 'v' && a.getNamedItem('CLASS').value === 'x' && a.getNamedItem('nope') === null",
            "a[0] === a.item(0) && a.getNamedItem('id') === d.getAttributeNode('id')",
            "a[3] === undefined && a.item(3) === null && !(3 in a) && 2 in a && 'class' in a",
            "[...a].map(attr => attr.name).join() === 'id,class,data-k' && Object.keys(a).join() === '0,1,2'",
            "d.setAttribute('title', 't'); a.length === 4 && a[3].name === 'title'",
            "const attr = d.getAttributeNode('class'); attr.ownerElement === d && attr.nodeType === 2 && \
             attr.specified && attr.namespaceURI === null && attr.localName === 'class' && attr.prefix === null",
            "attr.value = 'y'; d.className === 'y'",
            "d.removeAttribute('title'); a.length === 3 && d.getAttributeNode('title') === null",
        ],
    );
}

#[test]
fn attr_nodes_move_between_elements() {
    check(
        "<body><p id=p class=a></p><span id=s></span></body>",
        &[
            "const p = document.getElementById('p'), s = document.getElementById('s'); \
             const made = document.createAttribute('DATA-New'); \
             made.name === 'data-new' && made.ownerElement === null && made.value === ''",
            "made.value = 'one'; s.setAttributeNode(made) === null && s.getAttribute('data-new') === 'one' && \
             made.ownerElement === s",
            "s.setAttributeNode(made) === made",
            // an Attr of another element is in use
            throws("p.setAttributeNode(made)", "InUseAttributeError").as_str(),
            // replacing gives the old node back, which keeps its value
            "const old = p.getAttributeNode('class'); const other = document.createAttribute('class'); \
             other.value = 'b'; p.setAttributeNode(other) === old && old.ownerElement === null && \
             old.value === 'a' && p.className === 'b'",
            "p.removeAttributeNode(other) === other && !p.hasAttribute('class') && other.value === 'b'",
            // a node whose attribute a script removed by name can be added again
            "const back = p.getAttributeNode('id'); p.removeAttribute('id'); back.value = 'p'; \
             p.setAttributeNode(back) === null && p.id === 'p'",
            "const was = p.getAttributeNode('title') || (p.setAttribute('title', 't'), p.getAttributeNode('title')); \
             p.removeAttribute('title'); was.ownerElement === null && (p.setAttribute('title', 'u'), \
             p.getAttributeNode('title') !== was && was.value === '')",
            throws("p.removeAttributeNode(other)", "NotFoundError").as_str(),
            "s.attributes.removeNamedItem('data-new') === made && !s.hasAttribute('data-new')",
            throws("s.attributes.removeNamedItem('data-new')", "NotFoundError").as_str(),
            throws("document.createAttribute('a b')", "InvalidCharacterError").as_str(),
        ],
    );
}

#[test]
fn the_namespaced_attribute_methods_take_their_namespace() {
    check(
        "<body><div id=d title=t></div><svg><use id=u xlink:href='#a'/></svg></body>",
        &[
            "const d = document.getElementById('d'); \
             d.getAttributeNS(null, 'title') === 't' && d.hasAttributeNS('', 'title') && \
             d.getAttributeNS('urn:x', 'title') === null",
            "d.setAttributeNS('urn:x', 'x:lang', 'nl'); d.getAttributeNS('urn:x', 'lang') === 'nl' && \
             d.getAttributeNS(null, 'lang') === null && d.getAttribute('x:lang') === 'nl'",
            "const n = d.getAttributeNodeNS('urn:x', 'lang'); \
             n.namespaceURI === 'urn:x' && n.prefix === 'x' && n.localName === 'lang' && n.name === 'x:lang'",
            "d.attributes.getNamedItemNS('urn:x', 'lang') === n",
            "d.removeAttributeNS('urn:x', 'lang'); !d.hasAttribute('x:lang') && n.ownerElement === null",
            "d.setAttributeNS(null, 'id', 'i'); d.id === 'i'",
            throws("d.setAttributeNS(null, 'x:y', 'v')", "NamespaceError").as_str(),
            throws("d.setAttributeNS('urn:x', 'a b', 'v')", "InvalidCharacterError").as_str(),
            // the parser's xlink attributes are in their namespace
            "const u = document.getElementById('u'); \
             u.getAttributeNS('http://www.w3.org/1999/xlink', 'href') === '#a' && \
             u.hasAttributeNS('http://www.w3.org/1999/xlink', 'href')",
            "const x = u.getAttributeNodeNS('http://www.w3.org/1999/xlink', 'href'); \
             x.name === 'xlink:href' && x.prefix === 'xlink' && x.localName === 'href' && \
             x.namespaceURI === 'http://www.w3.org/1999/xlink'",
            "const ns = document.createAttributeNS('urn:y', 'y:k'); ns.value = '1'; \
             d.setAttributeNodeNS(ns) === null && d.getAttributeNS('urn:y', 'k') === '1'",
        ],
    );
}

#[test]
fn inner_text_is_the_text_as_rendered() {
    check(
        "<body><div id=d>  one\n  <b>two</b>  <script>x()</script><p>para</p>three<br>four\
         <span hidden>no</span><span style='display: none'>no</span><div>block</div>\
         <pre> a\n  b</pre><table><tr><td>1</td><td>2</td></tr><tr><td>3</td></tr></table></div>\
         <div hidden id=t>in <p>hidden</p></div></body>",
        &[
            "const d = document.getElementById('d'); \
             d.innerText === 'one two\\n\\npara\\n\\nthree\\nfour\\nblock\\n a\\n  b\\n1\\t2\\n3'",
            "d.outerText === d.innerText",
            "const t = document.createElement('div'); document.body.appendChild(t); \
             t.innerHTML = '<table><thead><tr><th>h</th><th>i</th></tr></thead><tbody><tr><td>1</td></tr></tbody></table>'; \
             t.innerText === 'h\\ti\\n1'",
            // an element that is not rendered gives its text content
            "document.getElementById('t').innerText === 'in hidden'",
            "const loose = document.createElement('div'); loose.innerHTML = '<p>a</p>  b'; \
             loose.innerText === 'a  b'",
        ],
    );
}

#[test]
fn setting_inner_text_makes_a_line_break_of_each_newline() {
    check(
        "<body><div id=d><b>old</b></div><p id=p>x</p><span id=s>s</span></body>",
        &[
            "const d = document.getElementById('d'); d.innerText = 'a\\nb\\r\\nc'; \
             d.innerHTML === 'a<br>b<br>c'",
            "d.innerText = ''; d.childNodes.length === 0",
            "d.innerText = null; d.innerHTML === ''",
            "const p = document.getElementById('p'); p.outerText = 'one\\ntwo'; \
             document.body.innerHTML.startsWith('<div id=\"d\"></div>one<br>two<span')",
            "const m = document.createElement('div'); m.innerHTML = 'a<span>x</span>b'; document.body.appendChild(m); \
             m.firstElementChild.outerText = 'Y'; m.childNodes.length === 1 && m.textContent === 'aYb'",
            "m.innerHTML = 'a<span>x</span>b'; m.firstElementChild.outerText = 'one\\ntwo'; \
             m.childNodes.length === 3 && m.innerHTML === 'aone<br>twob'",
            "const s = document.getElementById('s'); s.outerText = ''; \
             !document.body.contains(s) && s.parentNode === null",
            throws(
                "document.createElement('i').outerText = 'x'",
                "NoModificationAllowedError",
            )
            .as_str(),
        ],
    );
}

#[test]
fn html_elements_reflect_title_lang_dir_and_draggable() {
    check(
        "<body><div id=d title=t lang=nl dir=RTL></div><img id=i><a id=a href=x></a><a id=n></a></body>",
        &[
            "const d = document.getElementById('d'); d.title === 't' && d.lang === 'nl' && d.dir === 'rtl'",
            "d.dir = 'sideways'; d.dir === '' && d.getAttribute('dir') === 'sideways'",
            "d.title = 'u'; d.lang = 'en'; d.getAttribute('title') === 'u' && d.getAttribute('lang') === 'en'",
            "document.body.title === '' && document.body.dir === ''",
            "document.getElementById('i').draggable && document.getElementById('a').draggable && \
             !document.getElementById('n').draggable && !d.draggable",
            "d.draggable = true; d.getAttribute('draggable') === 'true' && d.draggable",
            "const i = document.getElementById('i'); i.setAttribute('draggable', 'FALSE'); !i.draggable",
        ],
    );
}

#[test]
fn tab_index_reads_the_attribute_or_the_default_of_the_element() {
    check(
        "<body><div id=d></div><a id=a href=x></a><a id=n></a><input id=i><button id=b></button>\
         <span id=s tabindex=' 7x'></span><span id=bad tabindex=x></span></body>",
        &[
            "const $ = id => document.getElementById(id); \
             $('d').tabIndex === -1 && $('a').tabIndex === 0 && $('n').tabIndex === 0 && \
             $('i').tabIndex === 0 && $('b').tabIndex === 0",
            "$('s').tabIndex === 7 && $('bad').tabIndex === -1",
            "$('d').tabIndex = 3; $('d').getAttribute('tabindex') === '3' && $('d').tabIndex === 3",
            "$('i').tabIndex = -1; $('i').tabIndex === -1",
            "const details = document.createElement('details'); \
             const first = details.appendChild(document.createElement('summary')); \
             const second = details.appendChild(document.createElement('summary')); \
             first.tabIndex === 0 && second.tabIndex === -1 && document.createElement('summary').tabIndex === -1",
            "document.createElement('area').tabIndex === 0 && document.createElement('frame').tabIndex === 0",
        ],
    );
}

#[test]
fn content_editable_is_a_state_that_children_inherit() {
    check(
        "<body><div id=e contenteditable><p id=p>x<span id=s contenteditable=false>y</span></p></div>\
         <div id=w contenteditable=bogus></div></body>",
        &[
            "const $ = id => document.getElementById(id); \
             $('e').contentEditable === 'true' && $('p').contentEditable === 'inherit' && \
             $('s').contentEditable === 'false' && $('w').contentEditable === 'inherit'",
            "$('e').isContentEditable && $('p').isContentEditable && !$('s').isContentEditable && \
             !$('w').isContentEditable && !document.body.isContentEditable",
            "$('w').contentEditable = 'PlainText-Only'; $('w').getAttribute('contenteditable') === 'plaintext-only' && \
             $('w').isContentEditable",
            "$('e').contentEditable = 'inherit'; !$('e').hasAttribute('contenteditable') && !$('p').isContentEditable",
            throws("$('e').contentEditable = 'yes'", "SyntaxError").as_str(),
            // being in the document does not matter
            "const loose = document.createElement('div'); loose.contentEditable = 'true'; loose.isContentEditable",
            "const inner = loose.appendChild(document.createElement('b')); inner.isContentEditable",
        ],
    );
}

#[test]
fn an_anchor_gives_and_sets_the_parts_of_its_url() {
    check(
        "<body><a id=a href='/path/x?q=1#top'>a</a><a id=n>n</a><a id=u href='http://u:p@h.test:81/'>u</a></body>",
        &[
            "const a = document.getElementById('a'); \
             a.protocol === 'https:' && a.host === 'example.com' && a.hostname === 'example.com' && \
             a.port === '' && a.pathname === '/path/x' && a.search === '?q=1' && a.hash === '#top' && \
             a.origin === 'https://example.com'",
            "const u = document.getElementById('u'); \
             u.username === 'u' && u.password === 'p' && u.port === '81' && u.host === 'h.test:81'",
            "a.pathname = '/other'; a.search = 'b=2'; a.hash = 'end'; \
             a.getAttribute('href') === 'https://example.com/other?b=2#end'",
            "a.host = 'other.test:8080'; a.protocol = 'http'; a.href === 'http://other.test:8080/other?b=2#end'",
            "const n = document.getElementById('n'); \
             n.protocol === ':' && n.host === '' && n.pathname === '' && n.origin === ''",
            "n.pathname = '/x'; !n.hasAttribute('href')",
        ],
    );
}

#[test]
fn a_select_has_its_options_and_the_selected_index() {
    check(
        "<body><select id=s><option>a</option><optgroup><option value=bv>b</option></optgroup>\
         <option selected>  c  d </option></select><select id=e></select><option id=loose selected>l</option></body>",
        &[
            "const s = document.getElementById('s'); \
             s.options instanceof HTMLCollection && s.options.length === 3 && s.length === 3",
            "s.options[2] instanceof HTMLOptionElement && s.selectedIndex === 2 && s.options[2].selected",
            "const o = s.options; o[2].text === 'c d' && o[2].value === 'c d' && o[1].value === 'bv' && \
             o[1].index === 1 && o[0].label === 'a' && o[2].defaultSelected && !o[0].defaultSelected",
            "s.selectedIndex = 1; s.value === 'bv' && o[1].selected && !o[2].selected",
            "o[0].selected = true; s.selectedIndex === 0 && s.value === 'a'",
            // unselecting the selected option selects the first one that is not disabled
            "o[1].selected = true; o[1].selected = false; s.selectedIndex === 0",
            "o[2].selected = true; o[0].setAttribute('disabled', ''); \
             o[2].selected = false; s.selectedIndex === 1",
            "document.getElementById('e').selectedIndex === -1 && document.getElementById('e').options.length === 0",
            "const n = document.createElement('option'); n.text = 'new'; s.appendChild(n); \
             o.length === 4 && n.index === 3 && n.textContent === 'new'",
            "document.getElementById('loose').selected && document.getElementById('loose').index === 0",
            "o[1].label = 'L'; o[1].label === 'L' && o[1].text === 'b'",
        ],
    );
}

#[test]
fn the_option_constructor_makes_an_option() {
    check(
        "<body><select id=s></select></body>",
        &[
            "const o = new Option('text', 'v', true, false); \
             o instanceof HTMLOptionElement && o.text === 'text' && o.value === 'v' && o.defaultSelected",
            "Option.prototype === HTMLOptionElement.prototype && new Option().text === '' && \
             !new Option().hasAttribute('value')",
            "const s = document.getElementById('s'); s.appendChild(new Option('a')); \
             s.appendChild(new Option('b', 'b')); s.value === 'a' && s.length === 2",
            "(() => { try { Option('x'); return false; } catch (e) { return e instanceof TypeError; } })()",
        ],
    );
}

#[test]
fn a_form_has_its_controls_and_resets_them() {
    check(
        "<body><form id=f><input id=t name=t value=start><fieldset><input id=c type=checkbox checked></fieldset>\
         <select id=s><option>a</option><option selected>b</option></select><textarea id=a>x</textarea>\
         <p>no</p><button id=b>b</button></form></body>",
        &[
            "const f = document.getElementById('f'); f instanceof HTMLFormElement && \
             f.elements.length === 6 && f.length === 6 && f.elements[0].id === 't' && f.elements.namedItem('t').id === 't'",
            "const $ = id => document.getElementById(id); \
             $('t').value = 'typed'; $('c').checked = false; $('s').selectedIndex = 0; $('a').value = 'y'; true",
            "globalThis.resets = 0; f.addEventListener('reset', (e) => { resets++; e.preventDefault(); }, { once: true }); \
             f.reset(); resets === 1 && $('t').value === 'typed'",
            "f.addEventListener('reset', (e) => { resets += e.bubbles && e.cancelable && e.isTrusted ? 1 : 100; }); \
             f.reset(); resets === 2 && $('t').value === 'start' && $('c').checked && $('s').value === 'b' && $('a').value === 'x'",
        ],
    );
}

#[test]
fn submit_skips_the_event_and_request_submit_fires_it() {
    let asked = check_asking(
        "<body><form id=f><input name=q required id=q><button id=b>b</button><button id=r type=reset>r</button></form>\
         <form id=g><button id=gb>gb</button></form><form id=n novalidate><input required></form></body>",
        &[
            "globalThis.seen = []; document.addEventListener('submit', (e) => seen.push(e.target.id + ':' + \
             (e.submitter && e.submitter.id))); document.addEventListener('invalid', (e) => seen.push('invalid:' + e.target.id), true); \
             const $ = id => document.getElementById(id); true",
            // submit(): no event, no validation
            "$('f').submit(); seen.length === 0",
            // requestSubmit(): an invalid form fires invalid and is not submitted
            "$('f').requestSubmit(); seen.join() === 'invalid:q'",
            "$('q').value = 'v'; $('f').requestSubmit($('b')); seen[1] === 'f:b'",
            "(() => { try { $('f').requestSubmit($('r')); return false; } catch (e) { return e instanceof TypeError; } })()",
            throws("$('f').requestSubmit($('gb'))", "NotFoundError").as_str(),
            // the submitter is checked before the constraints
            "$('q').value = ''; const before = seen.length; \
             (() => { try { $('f').requestSubmit($('gb')); return false; } catch (e) { return e.name === 'NotFoundError'; } })() \
             && seen.length === before && ($('q').value = 'v', true)",
            "HTMLFormElement.prototype.requestSubmit.name === 'requestSubmit' && \
             HTMLFormElement.prototype.requestSubmit.length === 0",
            "$('g').addEventListener('submit', (e) => e.preventDefault()); $('g').requestSubmit(); seen[2] === 'g:null'",
            "$('n').requestSubmit(); seen[3] === 'n:null'",
            // not connected: nothing
            "document.createElement('form').submit(); true",
        ],
    );
    // f.submit(), f.requestSubmit(b), n.requestSubmit()
    assert_eq!(asked.len(), 3, "{asked:?}");
    assert!(
        asked.iter().all(|nav| nav.starts_with("Submit { form: NodeId(")),
        "{asked:?}"
    );
    assert!(asked[1].contains("submitter: Some("), "{asked:?}");
}

#[test]
fn controls_report_their_validity() {
    check(
        "<body><form id=f><input id=r required><input id=e type=email value=bad><input id=p pattern='[a-z]+' value=A1>\
         <input id=n type=number min=2 max=5 step=1 value=7><input id=l maxlength=2 value=long>\
         <input id=d disabled required><input id=c type=checkbox required><select id=s required><option value=''>-</option></select>\
         <textarea id=t required></textarea><input id=ok value=fine></form></body>",
        &[
            "const $ = id => document.getElementById(id); \
             $('r').validity.valueMissing && !$('r').validity.valid && $('r').validity === $('r').validity",
            "$('e').validity.typeMismatch && $('p').validity.patternMismatch && $('n').validity.rangeOverflow",
            "$('n').value = '2.5'; $('n').validity.stepMismatch && !$('n').validity.rangeOverflow",
            // the markup's value is not checked against maxlength, a changed one is
            // tooLong and tooShort are for what the user typed, not a value a script set
            "!$('l').validity.tooLong && ($('l').value = 'longer', !$('l').validity.tooLong)",
            "!$('d').willValidate && $('d').validity.valid && $('c').validity.valueMissing && \
             $('s').validity.valueMissing && $('t').validity.valueMissing",
            "$('ok').validity.valid && $('ok').checkValidity() && $('ok').validationMessage === ''",
            "$('ok').setCustomValidity('nope'); $('ok').validity.customError && $('ok').validationMessage === 'nope' && \
             !$('ok').checkValidity()",
            "globalThis.invalid = []; document.addEventListener('invalid', (e) => invalid.push(e.target.id), true); \
             !$('f').checkValidity() && invalid.join() === 'r,e,p,n,c,s,t,ok'",
            "$('ok').setCustomValidity(''); $('ok').validity.valid && $('r').validationMessage !== ''",
            "ValidityState.prototype.isPrototypeOf($('r').validity) && typeof $('r').reportValidity === 'function'",
        ],
    );
}

#[test]
fn a_file_input_has_an_empty_file_list_and_a_text_input_a_selection_range() {
    check(
        "<body><input id=f type=file><input id=t value='hello world'><input id=c type=checkbox></body>",
        &[
            "const $ = id => document.getElementById(id); const files = $('f').files; \
             files instanceof FileList && files.length === 0 && files.item(0) === null && files === $('f').files",
            "$('t').files === null",
            "$('t').setSelectionRange(2, 5); $('t').selectionStart === 2 && $('t').selectionEnd === 5",
            "$('t').setSelectionRange(4, 1); $('t').selectionStart === 1 && $('t').selectionEnd === 1",
            "$('t').setSelectionRange(0, 99, 'backward'); $('t').selectionStart === 0 && $('t').selectionEnd === 11",
            // the value is still the attribute's
            "$('t').setAttribute('value', 'x'); $('t').defaultValue === 'x'",
            throws("$('c').setSelectionRange(0, 1)", "InvalidStateError").as_str(),
        ],
    );
}

#[test]
fn an_option_keeps_the_selectedness_it_was_made_with() {
    check(
        "<body><select id=s><option>a</option></select></body>",
        &[
            "new Option('x', 'x', false, true).selected && !new Option('x', 'x', true, false).selected && \
             new Option('x', 'x', true).selected && !new Option('x').selected",
            "const o = new Option('y'); o.selected = true; o.selected && (o.selected = false, !o.selected)",
            // appended, it is its select's selected option
            "const s = document.getElementById('s'); s.appendChild(new Option('b', 'b', false, true)); \
             s.appendChild(new Option('c', 'c')); s.value === 'b' && s.selectedIndex === 1",
        ],
    );
}

#[test]
fn a_required_radio_looks_only_at_its_own_group() {
    check(
        "<body><form id=a><input id=ra type=radio name=r required></form>\
         <form id=b><input type=radio name=r checked></form><input id=out type=radio name=r required>\
         <input type=radio name=r form=a></body>",
        &[
            "const $ = id => document.getElementById(id); \
             $('ra').validity.valueMissing && !$('a').checkValidity() && $('out').validity.valueMissing",
            // a radio of form a outside it, by its form attribute
            "document.querySelector('[form=a]').checked = true; $('ra').validity.valid && $('out').validity.valueMissing",
        ],
    );
}

#[test]
fn a_number_steps_from_min_else_its_value_attribute() {
    check(
        "<body><input id=v type=number value=0.5><input id=m type=number min=0.25 value=0.5>\
         <input id=z type=number></body>",
        &[
            "const $ = id => document.getElementById(id); \
             $('v').validity.valid && ($('v').value = '2.5', $('v').validity.valid) && \
             ($('v').value = '2', $('v').validity.stepMismatch)",
            "$('m').validity.stepMismatch && ($('m').value = '1.25', $('m').validity.valid)",
            "$('z').value = '3'; $('z').validity.valid && ($('z').value = '0.5', $('z').validity.stepMismatch)",
        ],
    );
}

#[test]
fn a_pattern_applies_only_to_text_like_inputs() {
    check(
        "<body><input id=n type=number step=any value=1.5 pattern='[0-9]+'>\
         <input id=d type=date value=2026-01-02 pattern=x><input id=t type=tel value=12a pattern='[0-9]+'></body>",
        &["const $ = id => document.getElementById(id); \
             $('n').validity.valid && $('d').validity.valid && $('t').validity.patternMismatch"],
    );
}

#[test]
fn a_required_select_misses_a_value_only_on_its_placeholder() {
    check(
        "<body><select id=p required><option value=''>-</option><option value=a>A</option></select>\
         <select id=e required><option value=a>A</option><option value='' selected>None</option></select>\
         <select id=m required multiple><option value='' selected>-</option></select>\
         <select id=g required><optgroup><option value=''>-</option></optgroup></select></body>",
        &[
            "const $ = id => document.getElementById(id); \
             $('p').validity.valueMissing && ($('p').value = 'a', $('p').validity.valid)",
            "$('e').validity.valid && $('m').validity.valid && $('g').validity.valid",
        ],
    );
}

#[test]
fn a_reset_from_a_reset_listener_does_nothing() {
    check(
        "<body><form id=f><input id=t value=start></form></body>",
        &[
            "const f = document.getElementById('f'); globalThis.resets = 0; \
             f.addEventListener('reset', () => { resets++; f.reset(); }); \
             document.getElementById('t').value = 'typed'; f.reset(); \
             resets === 1 && document.getElementById('t').value === 'start'",
            // unlocked again after
            "f.reset(); resets === 2",
        ],
    );
}

#[test]
fn a_parsed_xlink_href_can_be_set() {
    check(
        "<body><svg><use id=u xlink:href='#old'/><use id=w xlink:href='#w'/></svg></body>",
        &[
            "const XLINK = 'http://www.w3.org/1999/xlink'; const u = document.getElementById('u'); \
             const attr = u.getAttributeNodeNS(XLINK, 'href'); \
             u.setAttributeNS(XLINK, 'xlink:href', '#new'); u.getAttributeNS(XLINK, 'href') === '#new'",
            "attr.value === '#new' && attr.ownerElement === u && attr.name === 'xlink:href'",
            "attr.value = '#third'; u.getAttributeNS(XLINK, 'href') === '#third' && \
             u.getAttributeNames().join() === 'id,xlink:href' && u.outerHTML.includes('xlink:href=\"#third\"')",
            // a value that does not convert leaves the parser's attribute in place
            "const w = document.getElementById('w'); \
             (() => { try { w.setAttributeNS(XLINK, 'xlink:href', Symbol()); return false; } \
             catch (e) { return e instanceof TypeError; } })() && w.getAttributeNS(XLINK, 'href') === '#w'",
        ],
    );
}

/// Each property in the table of `reflect.rs` that is a plain flag or text: reading follows the
/// attribute, setting changes it.
#[test]
fn a_reflected_property_follows_its_attribute_both_ways() {
    check(
        "<body></body>",
        &[
            r#"globalThis.wrong = [];
            const flags = { button: 'disabled', select: 'disabled multiple required', option: 'disabled',
                textarea: 'disabled readOnly required', fieldset: 'disabled', optgroup: 'disabled', link: 'disabled',
                input: 'multiple readOnly required', form: 'noValidate', details: 'open', script: 'defer noModule',
                iframe: 'allowFullscreen', img: 'isMap' };
            for (const tag in flags) for (const name of flags[tag].split(' ')) {
                const e = document.createElement(tag), attr = name.toLowerCase();
                const before = e[name];
                e[name] = true;
                const on = e.getAttribute(attr);
                e[name] = false;
                const off = e.hasAttribute(attr);
                e.setAttribute(attr, '');
                if (before !== false || on !== '' || off || e[name] !== true) wrong.push(`${tag}.${name}`);
            }
            wrong.join() === '' || (() => { throw new Error(wrong.join()) })()"#,
            r#"const texts = { a: 'target download rel hreflang type', area: 'alt coords shape target download rel', base: 'target',
                button: 'name value', details: 'name', fieldset: 'name', form: 'name target rel',
                iframe: 'srcdoc name allow width height', img: 'srcset sizes useMap name',
                input: 'accept alt max min name pattern placeholder step',
                link: 'rel media integrity hreflang type', meta: 'name content media', optgroup: 'label',
                script: 'integrity charset', select: 'name', style: 'media type',
                textarea: 'name placeholder wrap' };
            for (const tag in texts) for (const name of texts[tag].split(' ')) {
                const e = document.createElement(tag), attr = name.toLowerCase();
                const before = e[name];
                e[name] = 'One';
                const set = e.getAttribute(attr);
                e.setAttribute(attr, 'Two');
                if (before !== '' || set !== 'One' || e[name] !== 'Two') wrong.push(`${tag}.${name}`);
            }
            wrong.join() === '' || (() => { throw new Error(wrong.join()) })()"#,
            r#"const label = document.createElement('label'); label.htmlFor = 'x';
               const meta = document.createElement('meta'); meta.httpEquiv = 'refresh';
               const form = document.createElement('form'); form.acceptCharset = 'utf-8'; form.encoding = 'text/plain';
               label.getAttribute('for') + meta.getAttribute('http-equiv') + form.getAttribute('accept-charset') + form.enctype
                   === 'xrefreshutf-8text/plain'"#,
        ],
    );
}

#[test]
fn a_reflected_url_is_resolved() {
    check(
        "<body></body>",
        &[
            r#"const make = (tag) => document.createElement(tag);
               ['link', 'area', 'base'].every((tag) => {
                   const e = make(tag);
                   e.href = 'a.css';
                   return e.getAttribute('href') === 'a.css' && e.href === 'https://example.com/dir/a.css';
               })"#,
            "make('link').href === '' && make('area').href === ''",
            "make('base').href === 'https://example.com/dir/page.html'",
            "const f = make('iframe'); f.src = '/x'; f.src === 'https://example.com/x'",
            "const i = make('input'); i.src = '/x'; i.src === 'https://example.com/x'",
            "const form = make('form'); form.action === document.URL",
            "form.action = ''; form.action === document.URL",
            "form.action = '../go'; form.action === 'https://example.com/go' && form.getAttribute('action') === '../go'",
            "const l = make('link'); l.href = 'http://[bad'; l.href === 'http://[bad'",
        ],
    );
}

#[test]
fn a_reflected_keyword_or_number_has_its_defaults() {
    check(
        "<body></body>",
        &[
            r#"const e = (tag, name, value) => {
                   const made = document.createElement(tag);
                   if (value !== undefined) made.setAttribute(name.toLowerCase(), value);
                   return made[name];
               };
               e('button', 'type') === 'submit' && e('button', 'type', 'x') === 'submit' && e('button', 'type', 'RESET') === 'reset'"#,
            "e('form', 'method') === 'get' && e('form', 'method', 'POST') === 'post' && e('form', 'method', 'put') === 'get'",
            "e('form', 'enctype') === 'application/x-www-form-urlencoded'",
            "e('link', 'as', 'Style') === 'style' && e('link', 'as', 'x') === '' && e('link', 'as', 'wor\u{212a}er') === ''",
            r#"const b = document.createElement('button'); b.setAttribute('commandfor', 'x');
               const before = b.type; b.type = 'submit'; before === 'button' && b.type === 'submit'"#,
            "document.createElement('select').appendChild(document.createElement('button')).type === 'button'",
            "e('img', 'loading') === 'eager' && e('img', 'loading', 'lazy') === 'lazy'",
            "e('script', 'crossOrigin') === null && e('script', 'crossOrigin', '') === 'anonymous' && e('script', 'crossOrigin', 'use-credentials') === 'use-credentials'",
            "const s = document.createElement('script'); s.crossOrigin = 'anonymous'; s.crossOrigin = null; !s.hasAttribute('crossorigin')",
            "e('select', 'type') === 'select-one' && e('select', 'type') !== undefined && e('textarea', 'type') === 'textarea' && e('fieldset', 'type') === 'fieldset'",
            "const many = document.createElement('select'); many.multiple = true; many.type === 'select-multiple'",
            "e('input', 'maxLength') === -1 && e('input', 'maxLength', ' 12px') === 12 && e('input', 'maxLength', '-3') === -1",
            "e('input', 'size') === 20 && e('input', 'size', '0') === 20 && e('select', 'size') === 0",
            "e('textarea', 'rows') === 2 && e('textarea', 'cols') === 20 && e('textarea', 'rows', '5') === 5",
            "const area = document.createElement('textarea'); area.rows = 0; area.getAttribute('rows') === '2'",
            "area.maxLength = 7; area.getAttribute('maxlength') === '7'",
            &throws("area.maxLength = -1", "IndexSizeError"),
            &throws("document.createElement('input').size = 0", "IndexSizeError"),
        ],
    );
}

/// An element is of its own interface, and a property works on that interface's elements only.
#[test]
fn a_reflected_property_is_its_interfaces_own() {
    check(
        "<body></body>",
        &[
            r#"Object.entries({ area: HTMLAreaElement, base: HTMLBaseElement, button: HTMLButtonElement,
                   details: HTMLDetailsElement, fieldset: HTMLFieldSetElement, label: HTMLLabelElement,
                   link: HTMLLinkElement, meta: HTMLMetaElement, optgroup: HTMLOptGroupElement, style: HTMLStyleElement,
               }).every(([tag, made]) => document.createElement(tag) instanceof made && made.prototype instanceof HTMLElement)"#,
            r#"const { get } = Object.getOwnPropertyDescriptor(HTMLButtonElement.prototype, 'disabled');
               (() => { try { get.call(document.createElement('input')); return false; } catch (e) { return e instanceof TypeError; } })()"#,
            "!('disabled' in document.createElement('div')) && !('href' in document.createElement('button'))",
            "const d = document.createElement('fieldset'); d.type = 'x'; d.type === 'fieldset'",
        ],
    );
}

/// A page that replaces the built-ins does not change what the properties do.
#[test]
fn a_reflected_property_calls_nothing_of_the_pages() {
    check(
        "<body></body>",
        &[
            r#"globalThis.ran = 0;
               Function.prototype.call_ = Function.prototype.call;
               for (const [o, names] of [[Element.prototype, ['getAttribute', 'setAttribute', 'hasAttribute', 'removeAttribute']],
                   [String.prototype, ['toLowerCase']], [RegExp.prototype, ['exec']], [Object.prototype, ['isPrototypeOf']],
                   [Function.prototype, ['call']],
                   [window, ['Number', 'TypeError', 'DOMException']]])
                   for (const name of names) o[name] = () => { ran++; };
               const b = document.createElement('button'), i = document.createElement('input');
               b.disabled = true; b.type = 'RESET'; i.maxLength = 3;
               b.disabled && b.type === 'reset' && i.maxLength === 3 && ran === 0"#,
            r#"const own = Object.getOwnPropertyDescriptor(HTMLButtonElement.prototype, 'disabled').get;
               for (const wrong of [() => own.call_(i), () => { i.maxLength = -1; }]) { try { wrong(); } catch (e) {} }
               ran === 0"#,
        ],
    );
}
