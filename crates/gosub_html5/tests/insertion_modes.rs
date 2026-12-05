//! Tree construction cases from the insertion modes, each checked against the spec's steps.
#![allow(clippy::unwrap_used)]

use gosub_css3::system::Css3System;
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::parser::Html5Parser;
use gosub_html5::testing::tree_construction::generator::TreeOutputGenerator;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::document::{Document, DocumentType};
use gosub_interface::node::QuirksMode;
use gosub_shared::byte_stream::{ByteStream, Encoding};

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

/// What one parse produced.
struct Parsed {
    tree: String,
    errors: Vec<String>,
    quirks: QuirksMode,
    stylesheets: usize,
}

fn parse_as(html: &str, doctype: DocumentType) -> Parsed {
    let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
    doc.set_doctype(doctype);
    let mut stream = ByteStream::from_str(html, Encoding::UTF8);
    let errors = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None).unwrap();
    let quirks = doc.quirks_mode();
    let stylesheets = doc.stylesheets().len();
    let root = doc.root();
    Parsed {
        tree: TreeOutputGenerator::<Config>::new(doc).generate_from(root).join("\n"),
        errors: errors.into_iter().map(|error| error.message).collect(),
        quirks,
        stylesheets,
    }
}

fn parse(html: &str) -> Parsed {
    parse_as(html, DocumentType::HTML)
}

/// An iframe srcdoc document without a DOCTYPE is neither an error nor in quirks mode
/// ("initial" insertion mode, anything else).
#[test]
fn a_srcdoc_document_without_a_doctype_stays_in_no_quirks_mode() {
    let parsed = parse_as("<p>x", DocumentType::IframeSrcDoc);
    assert_eq!(parsed.quirks, QuirksMode::NoQuirks);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        parsed.tree,
        ["| <html>", "|   <head>", "|   <body>", "|     <p>", "|       \"x\""].join("\n")
    );

    // An ordinary document still is.
    let parsed = parse("<p>x");
    assert_eq!(parsed.quirks, QuirksMode::Quirks);
}

/// Whitespace in a `thead` stays there, as it does in `tbody` and `tfoot` ("in table": a
/// character token while the current node is one of table, tbody, template, tfoot, thead, tr).
#[test]
fn whitespace_in_a_thead_stays_in_the_thead() {
    let parsed = parse("<!DOCTYPE html><table><thead> \n<tr><th>H</th></tr></thead></table>");
    assert_eq!(
        parsed.tree,
        [
            "| <!DOCTYPE html>",
            "| <html>",
            "|   <head>",
            "|   <body>",
            "|     <table>",
            "|       <thead>",
            "|         \" ",
            "\"",
            "|         <tr>",
            "|           <th>",
            "|             \"H\"",
        ]
        .join("\n")
    );
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
}

/// `</table>` and `<table>` in "in table" act only on a table in table scope, which ends at a
/// `template`: a table outside the template is not closed from inside it.
#[test]
fn a_table_tag_inside_a_template_does_not_reach_the_table_outside() {
    // `</table>`: ignored, so the div goes into the template contents.
    let parsed = parse("<!DOCTYPE html><table><template><tbody></tbody></table><div>x</div>");
    assert_eq!(
        parsed.tree,
        [
            "| <!DOCTYPE html>",
            "| <html>",
            "|   <head>",
            "|   <body>",
            "|     <table>",
            "|       <template>",
            "|         content",
            "|           <tbody>",
            "|           <div>",
            "|             \"x\"",
        ]
        .join("\n")
    );

    // `<table>`: ignored too, so the row still lands in the template.
    let parsed = parse("<!DOCTYPE html><table><template><tbody><table><tr>");
    assert_eq!(
        parsed.tree,
        [
            "| <!DOCTYPE html>",
            "| <html>",
            "|   <head>",
            "|   <body>",
            "|     <table>",
            "|       <template>",
            "|         content",
            "|           <tbody>",
            "|             <tr>",
        ]
        .join("\n")
    );
}

/// `</colgroup>` closes the column group and is done: it is not handed on to "in table",
/// which would report it as a stray end tag.
#[test]
fn a_colgroup_end_tag_is_not_reprocessed() {
    let parsed = parse("<!DOCTYPE html><table><colgroup><col></colgroup></table>");
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        parsed.tree,
        [
            "| <!DOCTYPE html>",
            "| <html>",
            "|   <head>",
            "|   <body>",
            "|     <table>",
            "|       <colgroup>",
            "|         <col>",
        ]
        .join("\n")
    );
}

/// A `<style>` in the contents of an ordinary template belongs to the template's own document
/// and styles nothing here. One in a declarative shadow root still applies to that shadow
/// tree, unless the shadow root is itself inside an ordinary template.
#[test]
fn a_style_in_template_contents_is_not_a_document_stylesheet() {
    let sheets = |html: &str| parse(html).stylesheets;
    assert_eq!(
        sheets("<!DOCTYPE html><template><style>p { display: none }</style></template><p>Visible</p>"),
        0
    );
    assert_eq!(
        sheets("<!DOCTYPE html><template><div><style>p { color: red }</style></div></template>"),
        0
    );
    assert_eq!(sheets("<!DOCTYPE html><style>p { color: red }</style><p>x"), 1);
    assert_eq!(
        sheets(
            "<!DOCTYPE html><div><template shadowrootmode=\"open\"><style>p { color: red }</style></template></div>"
        ),
        1
    );
    assert_eq!(
        sheets(
            "<!DOCTYPE html><template><div><template shadowrootmode=\"open\"><style>p { color: red }</style></template></div></template>"
        ),
        0
    );
}

/// Text other than whitespace in body sets frameset-ok to "not ok", so a later `<frameset>`
/// is ignored; whitespace alone leaves it "ok" and the frameset replaces the body
/// ("in body" insertion mode, character tokens and the "frameset" start tag).
#[test]
fn text_in_body_keeps_a_later_frameset_out() {
    assert_eq!(
        parse("<!DOCTYPE html><p>a<frameset><frame>").tree,
        [
            "| <!DOCTYPE html>",
            "| <html>",
            "|   <head>",
            "|   <body>",
            "|     <p>",
            "|       \"a\"",
        ]
        .join("\n")
    );
    assert_eq!(
        parse("<!DOCTYPE html><p> <frameset><frame>").tree,
        [
            "| <!DOCTYPE html>",
            "| <html>",
            "|   <head>",
            "|   <frameset>",
            "|     <frame>"
        ]
        .join("\n")
    );
}
