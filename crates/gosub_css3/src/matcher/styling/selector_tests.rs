//! Selector matching against documents the HTML parser built: the case rules of HTML documents
//! and quirks mode, detached subtrees, `:scope`, and what a stylesheet's rules then style.

use super::*;
use crate::system::Css3System;
use crate::Css3;
use gosub_html5::document::document_impl::DocumentImpl;
use gosub_html5::html_compile;
use gosub_html5::parser::Html5Parser;
use gosub_interface::config::ModuleConfiguration;
use gosub_interface::css3::CssSystem as _;
use gosub_interface::interaction::InteractionState;
use gosub_shared::config::ParserConfig;

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

type Doc = DocumentImpl<Config>;

const STANDARDS: &str = "<!DOCTYPE html>";
const LIMITED_QUIRKS: &str = r#"<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.0 Transitional//EN" "http://www.w3.org/TR/xhtml1/DTD/xhtml1-transitional.dtd">"#;

fn sheet(css: &str, origin: CssOrigin) -> Option<crate::stylesheet::CssStylesheet> {
    let config = ParserConfig {
        ignore_errors: true,
        ..Default::default()
    };
    Css3::parse_str(css, config, origin, "test.css").ok()
}

/// `text` as the selector of a style rule, or `None` when the rule is dropped.
fn selector(text: &str) -> Option<CssSelector> {
    let sheet = sheet(&format!("{text} {{}}"), CssOrigin::Author)?;
    sheet.rules.first().map(|rule| rule.selector().clone())
}

/// Every element at or below `root`, in tree order.
fn elements(doc: &Doc, root: NodeId) -> Vec<NodeId> {
    let mut out = vec![];
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if doc.node_type(node) == NodeType::ElementNode {
            out.push(node);
        }
        stack.extend(doc.children(node).iter().rev().copied());
    }
    out
}

fn by_id(doc: &Doc, id: &str) -> NodeId {
    elements(doc, doc.root())
        .into_iter()
        .find(|&node| doc.attribute(node, "id") == Some(id))
        .unwrap_or_else(|| panic!("no element #{id}"))
}

/// The `id`s of the elements at or below `root` that `text` matches, with `:scope` standing for
/// `scoping_root`.
fn matching_from(doc: &Doc, root: NodeId, text: &str, scoping_root: Option<NodeId>) -> Vec<String> {
    let selector = selector(text).unwrap_or_else(|| panic!("{text:?} is a valid selector"));
    let state = InteractionState::default();
    let ix = InteractionSnapshot::new::<Config>(&state, doc);
    elements(doc, root)
        .into_iter()
        .filter(|&node| match_selector_in_scope::<Config>(doc, &ix, node, &selector, scoping_root))
        .filter_map(|node| doc.attribute(node, "id").map(str::to_string))
        .collect()
}

fn matching(doc: &Doc, text: &str) -> Vec<String> {
    matching_from(doc, doc.root(), text, None)
}

/// What a stylesheet's `color` comes to on `#id`, through the cascade (index and ancestor
/// filter included) rather than the matcher alone.
fn color(doc: &Doc, css: &str, id: &str) -> Option<String> {
    let sheets = [sheet(css, CssOrigin::Author).expect("the sheet parses")];
    let state = InteractionState::default();
    let ix = InteractionSnapshot::new::<Config>(&state, doc);
    let props = Css3System::properties_from_node::<Config>(doc, &ix, by_id(doc, id), &sheets, None)?;
    props.get("color")?.cascaded_value().map(|value| value.to_string())
}

/// A type selector matches an HTML element whatever its case, and an SVG one only as written.
#[test]
fn type_selectors_ignore_case_for_html_elements_only() {
    let doc = html_compile::<Config>(&format!(
        "{STANDARDS}<div id=d><p id=p></p><svg id=s><rect id=r></rect><foreignObject id=f></foreignObject></svg></div>"
    ));
    assert_eq!(matching(&doc, "P"), ["p"]);
    assert_eq!(matching(&doc, "DIV P"), ["p"]);
    assert_eq!(matching(&doc, "Div > p"), ["p"]);
    assert_eq!(matching(&doc, "svg"), ["s"]);
    assert_eq!(
        matching(&doc, "SVG"),
        Vec::<String>::new(),
        "svg is in the SVG namespace"
    );
    assert_eq!(matching(&doc, "rect"), ["r"]);
    assert_eq!(
        matching(&doc, "RECT"),
        Vec::<String>::new(),
        "an SVG element is matched as written"
    );
    assert_eq!(matching(&doc, "foreignObject"), ["f"]);
    assert_eq!(matching(&doc, "foreignobject"), Vec::<String>::new());
    assert_eq!(matching(&doc, ":is(P)"), ["p"]);
    assert_eq!(matching(&doc, "div:has(> P)"), ["d"]);
    assert_eq!(matching(&doc, ":not(P)"), ["d", "s", "r", "f"]);
    assert_eq!(matching(&doc, ":nth-child(1 of P)"), ["p"]);
}

/// HTML lowercases the selector before it compares it with an HTML element's local name, so an
/// HTML element whose name has a capital is matched by neither spelling.
#[test]
fn an_html_element_with_a_capital_in_its_name_matches_no_type_selector() {
    let mut doc = html_compile::<Config>(&format!("{STANDARDS}<body id=b></body>"));
    let attributes = std::iter::once(("id".to_string(), "x".to_string())).collect();
    let element = doc.create_element("Foo", Some(HTML_NAMESPACE), attributes, Default::default());
    doc.attach(element, by_id(&doc, "b"), None).expect("attaches");

    assert_eq!(matching(&doc, "Foo"), Vec::<String>::new());
    assert_eq!(matching(&doc, "foo"), Vec::<String>::new());
    assert_eq!(matching(&doc, "FOO"), Vec::<String>::new());
    assert_eq!(matching(&doc, "body > *"), ["x"]);
}

/// The whitespace after `]` is a descendant combinator, like the whitespace after any other
/// simple selector.
#[test]
fn an_attribute_selector_can_be_followed_by_a_combinator() {
    let doc = html_compile::<Config>(&format!(
        "{STANDARDS}<div id=d a=v><p id=p class=b><i id=i></i></p><q id=q></q></div><p id=x a class=b></p>"
    ));
    assert_eq!(matching(&doc, "[a] p"), ["p"]);
    assert_eq!(matching(&doc, "[a] .b"), ["p"]);
    assert_eq!(matching(&doc, "[a].b"), ["x"]);
    assert_eq!(matching(&doc, "div[a] i, q"), ["i", "q"]);
    assert_eq!(matching(&doc, "[a=V i] p"), ["p"]);
    assert_eq!(matching(&doc, "[a] #i"), ["i"]);
    assert_eq!(matching(&doc, "[a] :not(i)"), ["p", "q"]);
    assert_eq!(matching(&doc, "[ a ] p"), ["p"]);
}

/// A prefix an `@namespace` rule declares stands for its namespace, in every kind of argument.
#[test]
fn declared_namespace_prefixes_match_their_namespace() {
    let ns = "@namespace svg url(http://www.w3.org/2000/svg); @namespace h 'http://www.w3.org/1999/xhtml';";
    let doc = html_compile::<Config>(&format!(
        "{STANDARDS}<div id=d><svg id=s><a id=sa></a></svg><a id=ha></a></div>"
    ));
    let with_ns = |text: &str| matching(&doc, &format!("{ns} {text}"));

    assert_eq!(with_ns("svg|a"), ["sa"]);
    assert_eq!(with_ns("h|a"), ["ha"]);
    assert_eq!(with_ns("svg|*"), ["s", "sa"]);
    assert_eq!(
        with_ns("svg|A"),
        Vec::<String>::new(),
        "an SVG element is matched as written"
    );
    assert_eq!(with_ns("h|A"), ["ha"]);
    assert_eq!(with_ns("div svg|a"), ["sa"]);
    assert_eq!(with_ns(":is(svg|a)"), ["sa"]);
    assert_eq!(with_ns("a:not(svg|a)"), ["ha"]);
    assert_eq!(with_ns(":has(> svg|a)"), ["s"]);
    assert_eq!(with_ns("div:has(> h|a)"), ["d"]);
    assert_eq!(with_ns("div:has(> svg|a)"), Vec::<String>::new());
    assert_eq!(with_ns("div:has(> |a)"), Vec::<String>::new());
    assert_eq!(with_ns("h|div:has(svg|a)"), ["d"]);
    assert_eq!(with_ns("svg|div:has(a)"), Vec::<String>::new());

    let red = Some("red".to_string());
    let rule = |text: &str| format!("@namespace svg url(http://www.w3.org/2000/svg); {text} {{ color: red }}");
    assert_eq!(color(&doc, &rule("svg|a, .dot"), "sa"), red);
    assert_eq!(color(&doc, &rule("svg|a, .dot"), "ha"), None);
    assert_eq!(color(&doc, &rule("div svg|a"), "sa"), red);
}

/// Pseudo-class names are ASCII case-insensitive.
#[test]
fn pseudo_class_names_ignore_case() {
    let doc = html_compile::<Config>(&format!(
        "{STANDARDS}<html id=h><body id=b><div id=d><p id=p></p><p id=q></p></div></body></html>"
    ));
    assert_eq!(matching(&doc, "p:First-Child"), ["p"]);
    assert_eq!(matching(&doc, "p:LAST-CHILD"), ["q"]);
    assert_eq!(matching(&doc, ":ROOT"), ["h"]);
    assert_eq!(
        matching_from(&doc, doc.root(), ":SCOPE > p", Some(by_id(&doc, "d"))),
        ["p", "q"]
    );
}

/// An HTML element's attribute is found whatever the case of the name in the selector, with
/// every matcher; an SVG element's only as written.
#[test]
fn attribute_names_ignore_case_for_html_elements_only() {
    let doc = html_compile::<Config>(&format!(
        "{STANDARDS}<p id=p title=a-b data-x=1></p><svg id=s viewBox='0 0 1 1'></svg>"
    ));
    for text in [
        "[TITLE]",
        "[Title=a-b]",
        "[TITLE~=a-b]",
        "[TITLE|=a]",
        "[TITLE^=a]",
        "[TITLE$=b]",
        "[TITLE*='-']",
        "[DATA-X]",
        ":is([TITLE])",
        ":not(svg):not([TITLE=x])[TITLE]",
    ] {
        assert_eq!(matching(&doc, text), ["p"], "{text}");
    }
    assert_eq!(matching(&doc, "[viewBox]"), ["s"]);
    assert_eq!(matching(&doc, "[viewbox]"), Vec::<String>::new());
    assert_eq!(matching(&doc, "[VIEWBOX]"), Vec::<String>::new());
}

/// In quirks mode a class or an id matches whatever its case; in limited-quirks and standards
/// mode it matches exactly.
#[test]
fn quirks_mode_ignores_the_case_of_classes_and_ids() {
    let body = "<div id=d class='One two'><p id=Foo class=bar></p></div>";
    let quirks = html_compile::<Config>(body);
    assert_eq!(quirks.quirks_mode(), QuirksMode::Quirks);
    assert_eq!(matching(&quirks, ".BAR"), ["Foo"]);
    assert_eq!(matching(&quirks, ".one.TWO"), ["d"]);
    assert_eq!(matching(&quirks, "#foo"), ["Foo"]);
    assert_eq!(matching(&quirks, "#FOO"), ["Foo"]);
    assert_eq!(matching(&quirks, ".ONE #foo"), ["Foo"]);
    assert_eq!(matching(&quirks, ":not(.BAR)#foo"), Vec::<String>::new());
    assert_eq!(matching(&quirks, ":is(.BAR)"), ["Foo"]);
    assert_eq!(matching(&quirks, ".one:has(.BAR)"), ["d"]);
    assert_eq!(matching(&quirks, ":nth-child(1 of .BAR)"), ["Foo"]);

    for doctype in [STANDARDS, LIMITED_QUIRKS] {
        let doc = html_compile::<Config>(&format!("{doctype}{body}"));
        assert_ne!(doc.quirks_mode(), QuirksMode::Quirks);
        assert_eq!(matching(&doc, ".BAR"), Vec::<String>::new(), "{doctype}");
        assert_eq!(matching(&doc, "#foo"), Vec::<String>::new(), "{doctype}");
        assert_eq!(matching(&doc, ".bar"), ["Foo"], "{doctype}");
        assert_eq!(matching(&doc, "#Foo"), ["Foo"], "{doctype}");
    }
}

/// The top of a detached subtree is an element like any other, so every combinator reaches it.
#[test]
fn combinators_reach_the_top_of_a_detached_subtree() {
    let mut doc = html_compile::<Config>(&format!(
        "{STANDARDS}<div id=d class=top><p id=p><span id=s></span></p><i id=i></i></div>"
    ));
    let top = by_id(&doc, "d");
    doc.detach(top);
    let under = |text: &str| matching_from(&doc, top, text, None);

    assert_eq!(under("div p"), ["p"]);
    assert_eq!(under("div span"), ["s"]);
    assert_eq!(under(".top *"), ["p", "s", "i"]);
    assert_eq!(under("div > p"), ["p"]);
    assert_eq!(under("p ~ i"), ["i"]);
    assert_eq!(under("p + i"), ["i"]);
    assert_eq!(under("div"), ["d"]);
    assert_eq!(under(":is(div p)"), ["p"]);
    assert_eq!(under("p:not(div p)"), Vec::<String>::new());
    assert_eq!(under("div:has(span)"), ["d"]);
    assert_eq!(under(":has(> p) i"), ["i"]);
    assert_eq!(under(":has(> p) > i"), ["i"]);
    assert_eq!(under(":has(> span) ~ i"), ["i"]);
    // Nothing is above the top, and nothing beside it. It is no root element either.
    assert_eq!(under(":root"), Vec::<String>::new());
    assert_eq!(under(":scope"), Vec::<String>::new());
    assert_eq!(under("* > div"), Vec::<String>::new());
    assert_eq!(under("* div"), Vec::<String>::new());
    assert_eq!(under("* + div"), Vec::<String>::new());
}

/// The Document node is no element, so it is no parent for `*` to match.
#[test]
fn the_document_node_is_not_a_parent_element() {
    let doc = html_compile::<Config>(&format!("{STANDARDS}<html id=h><body id=b></body></html>"));
    assert_eq!(matching(&doc, "* > html"), Vec::<String>::new());
    assert_eq!(matching(&doc, ":not(.x) > html"), Vec::<String>::new());
    assert_eq!(matching(&doc, "* html"), Vec::<String>::new());
    assert_eq!(matching(&doc, "* > body"), ["b"]);
}

/// `:scope` is the scoping root when there is one, in nested lists too, and `:root` otherwise.
#[test]
fn scope_is_the_scoping_root_or_else_the_root() {
    let doc = html_compile::<Config>(&format!(
        "{STANDARDS}<html id=h><body id=b><div id=d><p id=p><span id=s></span></p></div><p id=q></p></body></html>"
    ));
    let div = by_id(&doc, "d");
    let scoped = |text: &str| matching_from(&doc, doc.root(), text, Some(div));

    assert_eq!(scoped(":scope"), ["d"]);
    assert_eq!(scoped(":scope > p"), ["p"]);
    assert_eq!(scoped(":scope p"), ["p"]);
    assert_eq!(scoped(":scope span"), ["s"]);
    assert_eq!(scoped("body > :scope"), ["d"]);
    assert_eq!(scoped("p:not(:scope > p)"), ["q"]);
    assert_eq!(scoped(":is(:scope > p)"), ["p"]);
    assert_eq!(scoped(":where(:scope) span"), ["s"]);
    assert_eq!(scoped("body:has(> :scope)"), ["b"]);
    assert_eq!(scoped("p:nth-child(1 of :scope > *)"), ["p"]);

    assert_eq!(matching(&doc, ":scope"), ["h"]);
    assert_eq!(matching(&doc, ":scope > body"), ["b"]);
}

/// `|p` is a `p` in no namespace, which an element from the HTML parser never is.
#[test]
fn no_namespace_type_selectors_match_no_html_or_svg_element() {
    let doc = html_compile::<Config>(&format!("{STANDARDS}<p id=p></p><svg id=s></svg>"));
    assert_eq!(matching(&doc, "|p"), Vec::<String>::new());
    assert_eq!(matching(&doc, "|svg"), Vec::<String>::new());
    assert_eq!(matching(&doc, "|*"), Vec::<String>::new());
    assert_eq!(matching(&doc, "*|p"), ["p"]);
    assert_eq!(matching(&doc, "p"), ["p"]);
}

/// What these come to in a stylesheet, through the cascade's index and ancestor filter.
#[test]
fn stylesheets_style_by_the_same_rules() {
    let doc = html_compile::<Config>(&format!(
        "{STANDARDS}<div id=d><p id=p title=t class=Foo>x</p></div><svg><rect id=r></rect></svg>"
    ));
    let red = Some("red".to_string());
    assert_eq!(color(&doc, "P { color: red }", "p"), red);
    assert_eq!(color(&doc, "DIV P { color: red }", "p"), red);
    assert_eq!(color(&doc, "[TITLE=t] { color: red }", "p"), red);
    assert_eq!(color(&doc, "RECT { color: red }", "r"), None);
    assert_eq!(color(&doc, ".foo { color: red }", "p"), None);
    assert_eq!(color(&doc, "p , div { color: red }", "p"), red);
    assert_eq!(color(&doc, "x , div { color: red }", "p"), None, "a p in a div is no x");
    assert_eq!(color(&doc, "p:nosuch, p { color: red } x {}", "p"), None);
    assert_eq!(color(&doc, ":scope p { color: red }", "p"), red);

    let quirks = html_compile::<Config>("<div id=d class=Outer><p id=p class=Foo>x</p></div>");
    assert_eq!(color(&quirks, ".foo { color: red }", "p"), red);
    assert_eq!(color(&quirks, ".FOO { color: red }", "p"), red);
    assert_eq!(color(&quirks, "#P { color: red }", "p"), red);
    assert_eq!(color(&quirks, ".outer p { color: red }", "p"), red);
    assert_eq!(color(&quirks, "#D > .foo { color: red }", "p"), red);
}

/// Only an element matches a selector, `*` included.
#[test]
fn a_text_node_matches_no_selector() {
    let doc = html_compile::<Config>(&format!("{STANDARDS}<p id=p>x</p>"));
    let text = doc.children(by_id(&doc, "p"))[0];
    assert_eq!(doc.node_type(text), NodeType::TextNode);
    let state = InteractionState::default();
    let ix = InteractionSnapshot::new::<Config>(&state, &doc);
    for text_selector in ["*", ":not(p)", "p *", "p > *"] {
        let selector = selector(text_selector).unwrap();
        assert!(
            !match_selector_in_scope::<Config>(&doc, &ix, text, &selector, None),
            "{text_selector}"
        );
    }
}

/// An element without a parent is the one element of its sibling list (Selectors 4 §14).
#[test]
fn a_detached_element_is_its_own_only_child() {
    let mut doc = html_compile::<Config>(&format!("{STANDARDS}<div id=d><p id=p></p></div>"));
    let (d, p) = (by_id(&doc, "d"), by_id(&doc, "p"));
    doc.detach_node(d);
    assert_eq!(doc.parent(d), None);
    let state = InteractionState::default();
    let ix = InteractionSnapshot::new::<Config>(&state, &doc);
    let matches =
        |node: NodeId, text: &str| match_selector_in_scope::<Config>(&doc, &ix, node, &selector(text).unwrap(), None);
    for text in [
        ":first-child",
        ":last-child",
        ":only-child",
        ":first-of-type",
        ":last-of-type",
        ":only-of-type",
        ":nth-child(1)",
        ":nth-last-child(1)",
        ":nth-of-type(1)",
        ":nth-child(1 of div)",
    ] {
        assert!(matches(d, text), "{text}");
        assert!(matches(p, &format!("{text} > p")), "{text} > p");
    }
    for text in [":nth-child(2)", ":nth-child(1 of .missing)", ":not(:first-child)"] {
        assert!(!matches(d, text), "{text}");
    }
}

/// The cascade gives a text or a comment node nothing, not even what `*` sets.
#[test]
fn a_text_or_comment_node_gets_no_properties() {
    let doc = html_compile::<Config>(&format!("{STANDARDS}<p id=p>x<!-- c --></p>"));
    let sheets = [sheet("* { color: red }", CssOrigin::Author).expect("the sheet parses")];
    let state = InteractionState::default();
    let ix = InteractionSnapshot::new::<Config>(&state, &doc);
    let children = doc.children(by_id(&doc, "p"));
    let kinds: Vec<NodeType> = children.iter().map(|&child| doc.node_type(child)).collect();
    assert_eq!(kinds, [NodeType::TextNode, NodeType::CommentNode]);
    for &child in children {
        assert!(
            Css3System::properties_from_node::<Config>(&doc, &ix, child, &sheets, None).is_none(),
            "{:?}",
            doc.node_type(child)
        );
    }
    let p = Css3System::properties_from_node::<Config>(&doc, &ix, by_id(&doc, "p"), &sheets, None);
    assert!(
        p.is_some_and(|props| props.get("color").is_some()),
        "the element itself is styled"
    );
}
