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
use gosub_interface::script::LentDocument;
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
    lending.lend(Some(LentDocument::Mut(doc)), None, || {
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

    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), None, || {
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
    lending.lend(Some(LentDocument::Mut(&mut doc)), None, || {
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
    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), None, || {
        run(&mut realm, "kept === document.getElementById('a') && kept.textContent")
    });
    assert_eq!(seen, "one");
}

#[test]
fn a_shared_document_is_read_and_a_change_throws() {
    let lending = lending();
    let mut doc = parse(PAGE);
    let mut realm = installed(&lending, &mut doc);
    let shared = Arc::new(doc);

    let seen = lending.lend(Some(LentDocument::Shared(&shared)), None, || {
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

    let focused = lending.lend(Some(LentDocument::Mut(&mut doc)), Some(&mut state), || {
        run(&mut realm, "document.querySelector(':focus').id")
    });
    let without = lending.lend(Some(LentDocument::Mut(&mut doc)), None, || {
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

    let seen = lending.lend(Some(LentDocument::Mut(&mut doc)), None, || {
        let inner = lending.lend(Some(LentDocument::Shared(&other)), None, || {
            run(&mut realm, "document.getElementById('a').textContent")
        });
        let after = run(&mut realm, "document.getElementById('a').textContent");
        (inner, after)
    });

    assert_eq!(seen, ("one".to_owned(), "one".to_owned()));
    assert_eq!(text_of(&doc, "a"), "one");
}
