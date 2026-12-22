//! A document lent to the realm per call, as a page's host lends it.

// panics are how a test helper fails
#![allow(clippy::panic)]

use std::sync::Arc;

use gosub_css3::system::Css3System;
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::document::Document as _;
use gosub_interface::interaction::InteractionState;
use gosub_interface::script::{LayoutQuery, LentDocument, ScriptViewport};
use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_dom::Lending;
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

type Doc = DocumentImpl<Config>;

const PAGE: &str = "<!DOCTYPE html><html><body><p id=a>one</p><input id=i></body></html>";

fn parse(html: &str) -> Doc {
    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
    let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
    if let Err(e) = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None) {
        panic!("parse failed: {e}");
    }
    doc
}

fn realm() -> <V8 as Runtime>::Realm {
    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        ..Default::default()
    });
    match <V8 as Runtime>::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    }
}

fn lending() -> Lending {
    Lending::new(DocumentBuilderImpl::new_document::<Config>(None))
}

/// `script`'s value as `String(value)`, or the message of what it threw.
fn run(realm: &mut <V8 as Runtime>::Realm, script: &str) -> String {
    realm.enter(|s| {
        let origin = ScriptOrigin {
            url: "test.js".to_owned(),
            ..Default::default()
        };
        match s.try_catch(|s| {
            let value = s.evaluate(script, &origin)?;
            s.to_string(value)
        }) {
            Ok(text) => text,
            Err(Caught::Exception { message, .. }) => message,
            Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
        }
    })
}

/// A realm with `doc` installed through `lending`, which lends it to be changed for that.
fn installed(lending: &Lending, doc: &mut Doc) -> <V8 as Runtime>::Realm {
    let mut realm = realm();
    lending.lend(Some(LentDocument::Mut(doc)), None, None, || {
        realm.enter(|s| {
            if s.try_catch(|s| gosub_js_dom::install_lent::<V8>(s, lending)).is_err() {
                panic!("install failed");
            }
        });
    });
    realm
}

fn text_of(doc: &Doc, id: &str) -> String {
    let Some(node) = doc.node_by_dom_id_in(NodeId::root(), &id.into()) else {
        panic!("no #{id}");
    };
    doc.children(node).iter().filter_map(|&c| doc.text_value(c)).collect()
}

#[test]
fn a_document_lent_to_change_is_changed_in_its_owners_hands() {
    let lending = lending();
    let mut doc = parse(PAGE);
    let mut realm = installed(&lending, &mut doc);

    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), None, None, || {
        run(
            &mut realm,
            "const a = document.getElementById('a'); a.textContent = 'two'; \
             document.body.appendChild(document.createElement('div')); a.textContent",
        )
    });

    assert_eq!(seen, "two");
    assert_eq!(text_of(&doc, "a"), "two");
    let body = doc
        .parent(doc.node_by_dom_id_in(NodeId::root(), &"a".into()).unwrap())
        .unwrap();
    assert_eq!(doc.children(body).len(), 3, "p, input and the new div");
}

#[test]
fn between_loans_the_realm_has_no_document() {
    let lending = lending();
    let mut doc = parse(PAGE);
    let mut realm = installed(&lending, &mut doc);
    lending.lend(Some(LentDocument::Mut(&mut doc)), None, None, || {
        run(&mut realm, "var kept = document.getElementById('a')")
    });

    assert_eq!(
        run(&mut realm, "try { document.body; 'read' } catch (e) { e.message }"),
        "the document is in use by the host"
    );
    assert_eq!(
        run(&mut realm, "try { kept.textContent; 'read' } catch (e) { e.message }"),
        "the document is in use by the host"
    );
    // lent again, the wrappers made before are the document's
    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), None, None, || {
        run(&mut realm, "kept === document.getElementById('a') && kept.textContent")
    });
    assert_eq!(seen, "one");
}

#[test]
fn a_lent_realm_has_the_css_namespace_between_loans_too() {
    let lending = lending();
    let mut doc = parse(PAGE);
    let mut realm = installed(&lending, &mut doc);
    assert_eq!(
        run(&mut realm, "CSS.supports('display', 'grid') && CSS.escape('1')"),
        "\\31 "
    );
}

#[test]
fn a_shared_document_is_read_and_a_change_throws() {
    let lending = lending();
    let mut doc = parse(PAGE);
    let mut realm = installed(&lending, &mut doc);
    let shared = Arc::new(doc);

    let seen = lending.lend(Some(LentDocument::Shared(&shared)), None, None, || {
        let read = run(&mut realm, "document.getElementById('a').textContent");
        let write = run(
            &mut realm,
            "try { document.getElementById('a').textContent = 'two'; 'written' } catch (e) { e.message }",
        );
        (read, write)
    });

    assert_eq!(
        seen,
        ("one".to_owned(), "the document is in use by the host".to_owned())
    );
    assert_eq!(text_of(&shared, "a"), "one");
    assert_eq!(Arc::strong_count(&shared), 1, "the realm let go of it");
}

#[test]
fn selectors_read_the_interaction_state_lent_with_the_document() {
    let lending = lending();
    let mut doc = parse(PAGE);
    let mut realm = installed(&lending, &mut doc);
    let input = doc.node_by_dom_id_in(NodeId::root(), &"i".into()).unwrap();
    let mut state = InteractionState {
        focus: Some(input),
        ..Default::default()
    };

    let focused = lending.lend(Some(LentDocument::Mut(&mut doc)), Some(&mut state), None, || {
        run(&mut realm, "document.querySelector(':focus').id")
    });
    let without = lending.lend(Some(LentDocument::Mut(&mut doc)), None, None, || {
        run(&mut realm, "document.querySelector(':focus')")
    });

    assert_eq!(focused, "i");
    assert_eq!(state.focus, Some(input), "given back");
    assert_eq!(without, "null");
}

#[test]
fn a_loan_inside_a_loan_lends_nothing_and_the_first_comes_back() {
    let lending = lending();
    let mut doc = parse(PAGE);
    let mut realm = installed(&lending, &mut doc);
    let other = Arc::new(parse("<p id=a>other</p>"));

    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), None, None, || {
        let inner = lending.lend(Some(LentDocument::Shared(&other)), None, None, || {
            run(&mut realm, "document.getElementById('a').textContent")
        });
        let after = run(&mut realm, "document.getElementById('a').textContent");
        (inner, after)
    });

    assert_eq!(seen, ("one".to_owned(), "one".to_owned()));
    assert_eq!(text_of(&doc, "a"), "one");
}

const FORM: &str = "<!DOCTYPE html><html><body><input id=t value=markup><input id=c type=checkbox>\
                    <input id=r1 type=radio name=g checked><input id=r2 type=radio name=g></body></html>";

fn node(doc: &Doc, id: &str) -> NodeId {
    match doc.node_by_dom_id_in(NodeId::root(), &id.into()) {
        Some(node) => node,
        None => panic!("no #{id}"),
    }
}

#[test]
fn a_controls_value_and_checkedness_are_the_lent_interaction_states() {
    let lending = lending();
    let mut doc = parse(FORM);
    let mut realm = installed(&lending, &mut doc);
    let (t, c, r1, r2) = (node(&doc, "t"), node(&doc, "c"), node(&doc, "r1"), node(&doc, "r2"));
    let mut state = InteractionState::default();
    // what the user typed
    state.set_edit(
        t,
        Some(gosub_interface::document::ControlEditState::new("typed".to_owned(), 5)),
    );

    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), Some(&mut state), None, || {
        run(
            &mut realm,
            "const t = document.getElementById('t'); const seen = t.value; t.value = 'set';
             document.getElementById('c').checked = true;
             document.getElementById('r2').checked = true;
             seen + ' ' + document.querySelectorAll(':checked').length",
        )
    });

    assert_eq!(seen, "typed 2", "the typed text; c and r2 match :checked, r1 no more");
    let edit = &state.edits[&t];
    assert_eq!((edit.value.as_str(), edit.caret), ("set", 3), "the caret after it");
    assert_eq!(state.checked.get(&c), Some(&true));
    assert_eq!(state.checked.get(&r2), Some(&true));
    assert_eq!(state.checked.get(&r1), Some(&false), "its group unchecked");
}

#[test]
fn a_clone_takes_its_originals_value_and_checkedness() {
    let lending = lending();
    let mut doc = parse(FORM);
    let mut realm = installed(&lending, &mut doc);
    let mut state = InteractionState::default();

    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), Some(&mut state), None, || {
        run(
            &mut realm,
            "const t = document.getElementById('t'); t.value = 'set';
             const c = document.getElementById('c'); c.checked = true;
             const body = document.body.cloneNode(true);
             t.cloneNode().value + ' ' + c.cloneNode().checked + ' ' +
                 body.querySelector('#t').value + ' ' + body.querySelector('#c').checked",
        )
    });

    assert_eq!(seen, "set true set true");
}

#[test]
fn focus_from_script_is_the_lent_states_and_fires_its_events() {
    let lending = lending();
    let mut doc = parse(FORM);
    let mut realm = installed(&lending, &mut doc);
    let t = node(&doc, "t");
    let mut state = InteractionState::default();

    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), Some(&mut state), None, || {
        run(
            &mut realm,
            "const log = []; const t = document.getElementById('t'); const c = document.getElementById('c');
             for (const el of [t, c]) for (const k of ['focus', 'blur', 'focusin', 'focusout'])
                 el.addEventListener(k, e => log.push(k + ':' + el.id + ':' + (e.relatedTarget && e.relatedTarget.id)
                     + ':' + (e instanceof FocusEvent) + ':' + e.isTrusted));
             const before = document.activeElement === document.body;
             c.focus(); t.focus(); t.focus();
             document.body.focus();
             before + ' ' + (document.activeElement === t) + ' ' + log.join(' ')",
        )
    });

    assert_eq!(
        seen,
        "true true focus:c:null:true:true focusin:c:null:true:true \
         blur:c:t:true:true focusout:c:t:true:true focus:t:c:true:true focusin:t:c:true:true"
    );
    assert_eq!((state.focus, state.focus_visible), (Some(t), true));
    let blurred = lending.lend(Some(LentDocument::Mut(&mut doc)), Some(&mut state), None, || {
        run(
            &mut realm,
            "document.getElementById('c').blur(); const a = document.activeElement.id;
             document.getElementById('t').blur(); a + ' ' + document.activeElement.tagName",
        )
    });
    assert_eq!(blurred, "t BODY", "blur() on what has no focus does nothing");
    assert_eq!(state.focus, None);
}

#[test]
fn what_a_script_set_with_no_state_lent_is_handed_to_the_first_state_lent() {
    let lending = lending();
    let mut doc = parse(FORM);
    let mut realm = installed(&lending, &mut doc);
    let (t, c) = (node(&doc, "t"), node(&doc, "c"));
    // as a script of the parse: the document is lent, the interaction state is not
    lending.lend(Some(LentDocument::Mut(&mut doc)), None, None, || {
        run(
            &mut realm,
            "document.getElementById('t').value = 'early'; document.getElementById('c').checked = true",
        )
    });
    let mut state = InteractionState::default();

    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), Some(&mut state), None, || {
        run(
            &mut realm,
            "document.getElementById('t').value + ' ' + document.getElementById('c').checked",
        )
    });

    assert_eq!(seen, "early true");
    assert_eq!(state.edits.get(&t).map(|e| e.value.as_str()), Some("early"));
    assert_eq!(state.checked.get(&c), Some(&true));
}

#[test]
fn a_focus_a_script_set_with_no_state_lent_is_handed_over_once() {
    let lending = lending();
    let mut doc = parse(FORM);
    let mut realm = installed(&lending, &mut doc);
    let (t, c) = (node(&doc, "t"), node(&doc, "c"));
    lending.lend(Some(LentDocument::Mut(&mut doc)), None, None, || {
        run(&mut realm, "document.getElementById('t').focus(); 'ok'")
    });
    let mut state = InteractionState {
        focus: Some(c),
        ..InteractionState::default()
    };
    lending.lend(Some(LentDocument::Mut(&mut doc)), Some(&mut state), None, || {
        run(&mut realm, "1")
    });
    assert_eq!(state.focus, Some(c));

    state.focus = None;
    lending.lend(Some(LentDocument::Mut(&mut doc)), Some(&mut state), None, || {
        run(&mut realm, "1")
    });

    assert_eq!(state.focus, None, "the focus of the parse came back after {t:?}");
}

/// A layout that answers every property with its name and the element, and counts the reads.
struct Layout {
    reads: usize,
}

impl LayoutQuery for Layout {
    fn viewport(&self) -> ScriptViewport {
        ScriptViewport {
            width: 800.0,
            height: 600.0,
            scroll_x: 0.0,
            scroll_y: 40.0,
            device_pixel_ratio: 2.0,
            screen_width: 1024.0,
            screen_height: 768.0,
        }
    }

    fn computed_value(
        &mut self,
        document: &dyn std::any::Any,
        node: NodeId,
        pseudo: Option<&str>,
        name: &str,
    ) -> String {
        self.reads += 1;
        let Some(doc) = document.downcast_ref::<Doc>() else {
            panic!("not the lent document");
        };
        let id = doc.attribute(node, "id").map(str::to_owned);
        format!("{name} of {} {}", id.unwrap_or_default(), pseudo.unwrap_or("-"))
    }

    fn property_names(&mut self, _document: &dyn std::any::Any, _node: NodeId, _pseudo: Option<&str>) -> Vec<String> {
        vec!["color".to_owned(), "width".to_owned()]
    }
}

#[test]
fn the_layout_lent_with_the_document_answers_the_viewport_and_computed_styles() {
    let lending = lending();
    let mut doc = parse(PAGE);
    let mut realm = installed(&lending, &mut doc);
    let mut layout: Box<dyn LayoutQuery> = Box::new(Layout { reads: 0 });

    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), None, Some(&mut layout), || {
        [
            "[innerWidth, innerHeight, scrollY, pageYOffset, devicePixelRatio, screen.width, screen.availHeight].join()",
            "getComputedStyle(document.getElementById('a')).color",
            "getComputedStyle(document.getElementById('a'), '::before').getPropertyValue('WIDTH')",
            "getComputedStyle(document.getElementById('a'), ':after').width",
            "getComputedStyle(document.getElementById('a'), 'after').width",
            "const n = getComputedStyle(document.getElementById('a'), ':::before'); [n.width, n.length].join()",
            "getComputedStyle(document.getElementById('a'), null).marginTop",
            "getComputedStyle(document.body).getPropertyPriority('color')",
            "[outerWidth, outerHeight, scrollX, pageXOffset, screenX, screenY, screenLeft, screenTop].join()",
            "[screen.availWidth, screen.availLeft, screen.availTop, screen.colorDepth, screen.pixelDepth, String(screen)].join()",
            "const v = visualViewport; [v.width, v.height, v.offsetLeft, v.offsetTop, v.pageLeft, v.pageTop, v.scale, v instanceof EventTarget].join()",
            "const cs = getComputedStyle(document.getElementById('a')); [cs.length, cs.item(1), cs.cssText === ''].join()",
            "try { getComputedStyle(document.body).setProperty('color', 'red') } catch (e) { e.name }",
            "try { getComputedStyle(document.body).removeProperty('color') } catch (e) { e.name }",
            "try { getComputedStyle(document.body).cssText = '' } catch (e) { e.name }",
            "try { getComputedStyle({}) } catch (e) { e.name }",
            "innerWidth = 5; innerWidth",
        ]
        .map(|script| run(&mut realm, script))
    });
    // given back: the realm reads a viewport of nothing again
    let after = run(&mut realm, "[innerHeight, devicePixelRatio].join()");

    assert_eq!(
        seen,
        [
            "800,600,40,40,2,1024,768",
            "color of a -",
            "width of a before",
            "width of a after",
            "width of a -",
            ",0",
            "margin-top of a -",
            "",
            "800,600,0,0,0,0,0,0",
            "1024,0,0,24,24,[object Screen]",
            "800,600,0,0,0,40,1,true",
            "2,width,true",
            "NoModificationAllowedError",
            "NoModificationAllowedError",
            "NoModificationAllowedError",
            "TypeError",
            "5",
        ]
    );
    assert_eq!(after, "0,1");
}

#[test]
fn without_a_layout_a_computed_style_reads_empty() {
    let lending = lending();
    let mut doc = parse(PAGE);
    let mut realm = installed(&lending, &mut doc);

    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), None, None, || {
        run(
            &mut realm,
            "const cs = getComputedStyle(document.body); [cs.color === '', cs.length, innerHeight].join()",
        )
    });

    assert_eq!(seen, "true,0,0");
}

#[test]
fn a_loan_refused_inside_a_loan_keeps_the_outer_layout() {
    let lending = lending();
    let mut doc = parse(PAGE);
    let mut other = parse(PAGE);
    let mut realm = installed(&lending, &mut doc);
    let mut outer: Box<dyn LayoutQuery> = Box::new(Layout { reads: 0 });
    let mut inner: Box<dyn LayoutQuery> = Box::new(gosub_interface::script::NoLayout);

    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), None, Some(&mut outer), || {
        lending.lend(Some(LentDocument::Mut(&mut other)), None, Some(&mut inner), || {
            run(&mut realm, "innerWidth")
        })
    });

    assert_eq!(seen, "800");
}
