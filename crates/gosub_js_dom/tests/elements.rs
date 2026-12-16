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
