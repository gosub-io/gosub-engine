//! Finding elements under a node (DOM 4.2.6, 4.4, 4.5): by selector, by qualified name and by
//! class names. Each walks the descendants of a root in tree order; the root itself is not
//! one of them, and neither are shadow trees. `matches` and `closest` (DOM 4.9) test an
//! element itself and its ancestors against a selector instead.

use std::collections::HashSet;

use cow_utils::CowUtils;
use gosub_css3::matcher::styling::match_selector_in_scope;
use gosub_css3::parse_selector_list;
use gosub_css3::stylesheet::CssSelector;
use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_interface::interaction::{InteractionSnapshot, InteractionState};
use gosub_interface::node::{NodeType, QuirksMode};
use gosub_shared::node::NodeId;

use crate::document::mutation::MutationError;
use crate::node::HTML_NAMESPACE;

/// The elements below `root`, in tree order.
fn descendants<C: HasDocument>(doc: &C::Document, root: NodeId) -> impl Iterator<Item = NodeId> + '_ {
    let mut stack: Vec<NodeId> = doc.children(root).iter().rev().copied().collect();
    std::iter::from_fn(move || {
        while let Some(id) = stack.pop() {
            stack.extend(doc.children(id).iter().rev());
            if doc.node_type(id) == NodeType::ElementNode {
                return Some(id);
            }
        }
        None
    })
}

/// "Scope-match a selectors string" (DOM 4.2.6): the elements below `root` that match
/// `selectors`, in tree order. A string that is not a selector list is a `SyntaxError`.
/// `:hover`, `:focus` and the user's `:checked` are read from `state`.
pub fn query_selector_all<C: HasDocument>(
    doc: &C::Document,
    state: &InteractionState,
    root: NodeId,
    selectors: &str,
) -> Result<Vec<NodeId>, MutationError> {
    scope_match::<C, _>(doc, state, root, selectors, |found| found.collect())
}

/// The first element `query_selector_all` would give, found without looking further.
pub fn query_selector<C: HasDocument>(
    doc: &C::Document,
    state: &InteractionState,
    root: NodeId,
    selectors: &str,
) -> Result<Option<NodeId>, MutationError> {
    scope_match::<C, _>(doc, state, root, selectors, |found| found.next())
}

/// "matches(selectors)" (DOM 4.9): whether `element` matches `selectors`, with itself as the
/// scoping root.
pub fn matches<C: HasDocument>(
    doc: &C::Document,
    state: &InteractionState,
    element: NodeId,
    selectors: &str,
) -> Result<bool, MutationError> {
    let selector = parse(selectors)?;
    let ix = InteractionSnapshot::new::<C>(state, doc);
    Ok(match_selector_in_scope::<C>(
        doc,
        &ix,
        element,
        &selector,
        Some(element),
    ))
}

/// "closest(selectors)" (DOM 4.9): the first of `element` and its ancestor elements that
/// matches `selectors`, with `element` as the scoping root.
pub fn closest<C: HasDocument>(
    doc: &C::Document,
    state: &InteractionState,
    element: NodeId,
    selectors: &str,
) -> Result<Option<NodeId>, MutationError> {
    let selector = parse(selectors)?;
    let ix = InteractionSnapshot::new::<C>(state, doc);
    let mut inclusive_ancestors = std::iter::successors(Some(element), |&id| doc.parent(id))
        .take_while(|&id| doc.node_type(id) == NodeType::ElementNode);
    Ok(inclusive_ancestors.find(|&id| match_selector_in_scope::<C>(doc, &ix, id, &selector, Some(element))))
}

fn parse(selectors: &str) -> Result<CssSelector, MutationError> {
    parse_selector_list(selectors).ok_or(MutationError::Syntax("not a valid selector"))
}

/// Hands the matching elements below `root` to `take`. `:scope` is `root`, unless that is the
/// document: then there is no scoping root and `:scope` is `:root` (Selectors 4 :scope).
fn scope_match<C: HasDocument, T>(
    doc: &C::Document,
    state: &InteractionState,
    root: NodeId,
    selectors: &str,
    take: impl FnOnce(&mut dyn Iterator<Item = NodeId>) -> T,
) -> Result<T, MutationError> {
    let selector = parse(selectors)?;
    let scoping_root = (doc.node_type(root) != NodeType::DocumentNode).then_some(root);
    let ix = InteractionSnapshot::new::<C>(state, doc);
    let mut found =
        descendants::<C>(doc, root).filter(|&id| match_selector_in_scope::<C>(doc, &ix, id, &selector, scoping_root));
    Ok(take(&mut found))
}

/// Which elements under a root an `HTMLCollection` holds (DOM 4.2.10.2). It keeps no nodes:
/// a collection is live, and whoever keeps its elements checks them against the document's
/// tree changes, and its class changes when [`Collection::reads_classes`].
#[derive(Clone, Debug, PartialEq)]
pub enum Collection {
    /// The root's element children (`children`).
    Children,
    /// "The list of elements with qualified name" (DOM 4.4): every element.
    All,
    /// The same, for a name other than `*`: `lower` is what an HTML element is compared with.
    /// The document has no prefixes, so a qualified name is a local name.
    TagName { name: String, lower: String },
    /// "The list of elements with class names" (DOM 4.4): each of these must be a class.
    ClassNames(Vec<String>),
    /// The HTML elements with one of these local names (`document.forms`, `images`,
    /// `scripts`).
    HtmlNamed(&'static [&'static str]),
    /// The HTML `a` and `area` elements with an `href` attribute (`document.links`).
    Links,
    /// The HTML elements whose `name` attribute is this (`document.getElementsByName`).
    Name(String),
    /// A name that is not valid text, or no class names: no element.
    Nothing,
}

impl Collection {
    pub fn tag_name(name: &str) -> Self {
        if name == "*" {
            return Self::All;
        }
        Self::TagName {
            name: name.to_owned(),
            lower: name.cow_to_ascii_lowercase().into_owned(),
        }
    }

    /// `names` split as a token set; none at all is an empty collection.
    pub fn class_names(names: &str) -> Self {
        let mut wanted: Vec<String> = Vec::new();
        for name in names.split(|c: char| c.is_ascii_whitespace()) {
            if !name.is_empty() && !wanted.iter().any(|held| held == name) {
                wanted.push(name.to_owned());
            }
        }
        if wanted.is_empty() {
            Self::Nothing
        } else {
            Self::ClassNames(wanted)
        }
    }

    /// Whether which elements it holds can change with an element's classes or the quirks
    /// mode, not only with the tree.
    #[must_use]
    pub fn reads_classes(&self) -> bool {
        matches!(self, Self::ClassNames(_))
    }

    /// Whether which elements it holds can change with an attribute other than `class`:
    /// `href` for [`Self::Links`], `name` for [`Self::Name`].
    #[must_use]
    pub fn reads_attributes(&self) -> bool {
        matches!(self, Self::Links | Self::Name(_))
    }

    /// The elements, in tree order.
    pub fn elements<'a, C: HasDocument>(
        &'a self,
        doc: &'a C::Document,
        root: NodeId,
    ) -> Box<dyn Iterator<Item = NodeId> + 'a> {
        match self {
            Self::Children => Box::new(
                doc.children(root)
                    .iter()
                    .copied()
                    .filter(|&id| doc.node_type(id) == NodeType::ElementNode),
            ),
            Self::All => Box::new(descendants::<C>(doc, root)),
            Self::TagName { name, lower } => Box::new(descendants::<C>(doc, root).filter(move |&id| {
                let wanted = if doc.namespace(id) == Some(HTML_NAMESPACE) {
                    lower
                } else {
                    name
                };
                doc.tag_name(id) == Some(wanted.as_str())
            })),
            Self::ClassNames(wanted) => {
                // in quirks mode classes compare ASCII case-insensitively
                let quirks = doc.quirks_mode() == QuirksMode::Quirks;
                Box::new(descendants::<C>(doc, root).filter(move |&id| {
                    let classes = doc.attribute(id, "class").unwrap_or_default();
                    wanted.iter().all(|name| {
                        classes.split(|c: char| c.is_ascii_whitespace()).any(|class| {
                            if quirks {
                                class.eq_ignore_ascii_case(name)
                            } else {
                                class == name
                            }
                        })
                    })
                }))
            }
            Self::HtmlNamed(names) => Box::new(descendants::<C>(doc, root).filter(move |&id| {
                doc.namespace(id) == Some(HTML_NAMESPACE) && doc.tag_name(id).is_some_and(|tag| names.contains(&tag))
            })),
            Self::Links => Box::new(descendants::<C>(doc, root).filter(move |&id| {
                doc.namespace(id) == Some(HTML_NAMESPACE)
                    && matches!(doc.tag_name(id), Some("a" | "area"))
                    && doc.attribute(id, "href").is_some()
            })),
            Self::Name(name) => Box::new(descendants::<C>(doc, root).filter(move |&id| {
                doc.namespace(id) == Some(HTML_NAMESPACE) && doc.attribute(id, "name") == Some(name.as_str())
            })),
            Self::Nothing => Box::new(std::iter::empty()),
        }
    }
}

/// `namedItem(key)` over a collection's `elements` (DOM 4.2.10.2): the first whose id is
/// `key`, or, for an HTML element, whose `name` attribute is; none for the empty key.
pub fn named_item<C: HasDocument>(doc: &C::Document, elements: &[NodeId], key: &str) -> Option<NodeId> {
    if key.is_empty() {
        return None;
    }
    elements.iter().copied().find(|&id| {
        doc.attribute(id, "id") == Some(key)
            || (doc.namespace(id) == Some(HTML_NAMESPACE) && doc.attribute(id, "name") == Some(key))
    })
}

/// A collection's supported property names (DOM 4.2.10.2): per element of `elements` its id,
/// then, for an HTML element, its `name` attribute; each once, none empty. Each comes with the
/// first element it names, which is what `namedItem` gives for it.
pub fn supported_names<C: HasDocument>(doc: &C::Document, elements: &[NodeId]) -> Vec<(String, NodeId)> {
    let mut names: Vec<(String, NodeId)> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for &id in elements {
        let name = if doc.namespace(id) == Some(HTML_NAMESPACE) {
            doc.attribute(id, "name")
        } else {
            None
        };
        for key in [doc.attribute(id, "id"), name].into_iter().flatten() {
            if !key.is_empty() && seen.insert(key) {
                names.push((key.to_owned(), id));
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::document_impl::DocumentImpl;
    use crate::html_compile;
    use crate::parser::Html5Parser;
    use gosub_css3::system::Css3System;
    use gosub_interface::config::ModuleConfiguration;

    #[derive(Clone, Debug, PartialEq)]
    struct Config;

    impl ModuleConfiguration for Config {
        type CssSystem = Css3System;
        type Document = DocumentImpl<Self>;
        type HtmlParser = Html5Parser<'static, Self>;
    }

    type Doc = DocumentImpl<Config>;

    fn ids(doc: &Doc, found: &[NodeId]) -> Vec<String> {
        found
            .iter()
            .map(|&id| doc.attribute(id, "id").unwrap_or("-").to_owned())
            .collect()
    }

    fn elements_by_tag_name(doc: &Doc, root: NodeId, name: &str) -> Vec<NodeId> {
        Collection::tag_name(name).elements::<Config>(doc, root).collect()
    }

    fn elements_by_class_names(doc: &Doc, root: NodeId, names: &str) -> Vec<NodeId> {
        Collection::class_names(names).elements::<Config>(doc, root).collect()
    }

    fn by_id(doc: &Doc, id: &str) -> NodeId {
        doc.node_by_named_id(id).unwrap_or_else(|| panic!("no #{id}"))
    }

    fn none() -> InteractionState {
        InteractionState::default()
    }

    const PAGE: &str = "<!DOCTYPE html><body id=b><div id=a class='x y'><p id=p1 class=x></p>\
        <span id=s1><p id=p2 class='Y x'></p></span></div><p id=p3></p>\
        <svg id=svg><foreignObject id=fo></foreignObject></svg></body>";

    #[test]
    fn a_selector_finds_descendants_in_tree_order_and_not_the_root() {
        let doc = html_compile::<Config>(PAGE);
        let a = by_id(&doc, "a");
        let found = query_selector_all::<Config>(&doc, &none(), doc.root(), "p, div").expect("valid");
        assert_eq!(ids(&doc, &found), ["a", "p1", "p2", "p3"]);
        let found = query_selector_all::<Config>(&doc, &none(), a, "div, .x").expect("valid");
        assert_eq!(ids(&doc, &found), ["p1", "p2"]);
        let found = query_selector_all::<Config>(&doc, &none(), a, "div p").expect("valid");
        assert_eq!(
            ids(&doc, &found),
            ["p1", "p2"],
            "an ancestor outside the root still counts"
        );
        let found = query_selector_all::<Config>(&doc, &none(), doc.root(), "span > p:not(.y)").expect("valid");
        assert_eq!(ids(&doc, &found), ["p2"]);
    }

    #[test]
    fn a_string_that_is_not_a_selector_list_is_a_syntax_error() {
        let doc = html_compile::<Config>(PAGE);
        let refused = Err(MutationError::Syntax("not a valid selector"));
        for text in [
            "", " ", "p,", ",p", "p,,div", "p {}", "<p>", "#", "p)", "p >", "> p", "p ~", ":nosuch(", "[a",
        ] {
            assert_eq!(
                query_selector_all::<Config>(&doc, &none(), doc.root(), text),
                refused,
                "{text:?}"
            );
        }
        let found = query_selector_all::<Config>(&doc, &none(), doc.root(), " p , div ").expect("valid");
        assert_eq!(ids(&doc, &found), ["a", "p1", "p2", "p3"]);
        // `:scope` is the element the query runs on, which is never one of the results
        let a = by_id(&doc, "a");
        let found = query_selector_all::<Config>(&doc, &none(), a, ":scope > p, :scope").expect("valid");
        assert_eq!(ids(&doc, &found), ["p1"]);
        let found = query_selector_all::<Config>(&doc, &none(), a, ":is(span, :scope) > p").expect("valid");
        assert_eq!(ids(&doc, &found), ["p1", "p2"]);
        let found = query_selector_all::<Config>(&doc, &none(), a, "p:not(:scope > *)").expect("valid");
        assert_eq!(ids(&doc, &found), ["p2"]);
    }

    #[test]
    fn on_the_document_scope_is_the_root_element() {
        let doc = html_compile::<Config>(PAGE);
        let html = doc.children(doc.root())[1];
        let found = query_selector_all::<Config>(&doc, &none(), doc.root(), ":scope").expect("valid");
        assert_eq!(found, [html]);
        let found = query_selector_all::<Config>(&doc, &none(), doc.root(), ":scope > body").expect("valid");
        assert_eq!(ids(&doc, &found), ["b"]);
    }

    #[test]
    fn query_selector_is_the_first_of_query_selector_all() {
        let doc = html_compile::<Config>(PAGE);
        let root = doc.root();
        for text in ["p", ".x", "span p", "#nosuch", ":scope"] {
            assert_eq!(
                query_selector::<Config>(&doc, &none(), root, text),
                query_selector_all::<Config>(&doc, &none(), root, text).map(|found| found.first().copied()),
                "{text:?}"
            );
        }
        assert_eq!(
            query_selector::<Config>(&doc, &none(), root, "p >"),
            Err(MutationError::Syntax("not a valid selector"))
        );
    }

    #[test]
    fn tag_names_are_lower_cased_for_html_elements_only() {
        let doc = html_compile::<Config>(PAGE);
        let root = doc.root();
        assert_eq!(ids(&doc, &elements_by_tag_name(&doc, root, "P")), ["p1", "p2", "p3"]);
        assert_eq!(ids(&doc, &elements_by_tag_name(&doc, root, "foreignObject")), ["fo"]);
        assert!(elements_by_tag_name(&doc, root, "FOREIGNOBJECT").is_empty());
        let all = elements_by_tag_name(&doc, by_id(&doc, "a"), "*");
        assert_eq!(ids(&doc, &all), ["p1", "s1", "p2"]);
    }

    #[test]
    fn every_class_name_must_be_there() {
        let mut doc = html_compile::<Config>(PAGE);
        let root = doc.root();
        assert_eq!(ids(&doc, &elements_by_class_names(&doc, root, "x")), ["a", "p1", "p2"]);
        assert_eq!(ids(&doc, &elements_by_class_names(&doc, root, " y  x y")), ["a"]);
        assert!(elements_by_class_names(&doc, root, " \t").is_empty());
        doc.set_quirks_mode(QuirksMode::Quirks);
        assert_eq!(ids(&doc, &elements_by_class_names(&doc, root, "y X")), ["a", "p2"]);
    }

    #[test]
    fn supported_names_are_ids_then_html_names_in_order_each_once() {
        let doc = html_compile::<Config>(
            "<body><p id=a name=b></p><p name=c id=''></p><svg id=s name=n></svg>\
             <p id=b name=a></p><p name=''></p><i id=c></i></body>",
        );
        let elements = elements_by_tag_name(&doc, doc.root(), "*");
        let names = supported_names::<Config>(&doc, &elements);
        let named: Vec<(&str, &str)> = names
            .iter()
            .map(|(name, id)| (name.as_str(), doc.attribute(*id, "id").unwrap_or("-")))
            .collect();
        // `c` is the name of the element with the empty id, before `i#c`
        assert_eq!(named, [("a", "a"), ("b", "a"), ("c", ""), ("s", "s")]);
        assert!(supported_names::<Config>(&doc, &[]).is_empty());
    }

    const FORM: &str = "<!DOCTYPE html><body id=b><form id=f><input id=i><input id=c type=checkbox>\
        <input id=d type=checkbox checked><select id=s><option id=o1 selected><option id=o2></select>\
        </form><p id=p></p></body>";

    #[test]
    fn interaction_pseudo_classes_read_the_state() {
        let doc = html_compile::<Config>(FORM);
        let root = doc.root();
        let found = |state: &InteractionState, text: &str| {
            ids(
                &doc,
                &query_selector_all::<Config>(&doc, state, root, text).expect("valid"),
            )
        };
        for text in [":hover", ":focus", ":focus-visible", ":focus-within", ":active"] {
            assert!(found(&none(), text).is_empty(), "{text}");
        }
        assert_eq!(found(&none(), ":checked"), ["d", "o1"]);

        let mut state = InteractionState {
            hover_leaf: Some(by_id(&doc, "i")),
            focus: Some(by_id(&doc, "i")),
            ..InteractionState::default()
        };
        state.set_checked(by_id(&doc, "c"), Some(true));
        state.set_checked(by_id(&doc, "d"), Some(false));
        state.set_selected(by_id(&doc, "s"), Some(by_id(&doc, "o2")));
        // the html element has no id
        assert_eq!(found(&state, ":hover"), ["-", "b", "f", "i"]);
        assert_eq!(found(&state, ":focus"), ["i"]);
        assert!(found(&state, ":focus-visible").is_empty());
        assert_eq!(found(&state, ":focus-within"), ["-", "b", "f", "i"]);
        assert_eq!(found(&state, ":checked"), ["c", "o2"]);
        assert!(
            found(&state, ":active").is_empty(),
            ":active matches nothing, as in styling"
        );
        state.focus_visible = true;
        assert_eq!(found(&state, ":focus-visible"), ["i"]);
        let f = by_id(&doc, "f");
        let scoped = query_selector_all::<Config>(&doc, &state, f, ":hover").expect("valid");
        assert_eq!(ids(&doc, &scoped), ["i"], "the root is not one of its results");
        assert_eq!(
            query_selector::<Config>(&doc, &state, root, "p:hover, input:focus"),
            Ok(Some(by_id(&doc, "i")))
        );
    }

    #[test]
    fn matches_scopes_to_the_element_itself() {
        let doc = html_compile::<Config>(PAGE);
        let a = by_id(&doc, "a");
        let p1 = by_id(&doc, "p1");
        let yes = |id, text| matches::<Config>(&doc, &none(), id, text);
        assert_eq!(yes(p1, "p.x"), Ok(true));
        assert_eq!(yes(p1, "div > p"), Ok(true));
        assert_eq!(yes(p1, "span p"), Ok(false));
        assert_eq!(yes(a, ":scope"), Ok(true));
        assert_eq!(
            yes(p1, ":scope > p"),
            Ok(false),
            "the element is the scope, not its parent"
        );
        assert_eq!(yes(p1, ":root"), Ok(false));
        for text in ["", "p,", "p >", "[a"] {
            assert_eq!(
                yes(p1, text),
                Err(MutationError::Syntax("not a valid selector")),
                "{text:?}"
            );
        }
    }

    #[test]
    fn closest_walks_up_from_the_element_itself() {
        let doc = html_compile::<Config>(PAGE);
        let p2 = by_id(&doc, "p2");
        let up = |text| closest::<Config>(&doc, &none(), p2, text).map(|found| found.map(|id| ids(&doc, &[id])));
        assert_eq!(up("p"), Ok(Some(vec!["p2".to_owned()])), "itself first");
        assert_eq!(up("span"), Ok(Some(vec!["s1".to_owned()])));
        assert_eq!(up(".x"), Ok(Some(vec!["p2".to_owned()])));
        assert_eq!(up("div.y"), Ok(Some(vec!["a".to_owned()])));
        assert_eq!(up("html"), Ok(Some(vec!["-".to_owned()])));
        assert_eq!(up("svg, #p3, table"), Ok(None));
        assert_eq!(up(":scope"), Ok(Some(vec!["p2".to_owned()])));
        assert_eq!(up(":scope *"), Ok(None), "no ancestor is inside the scope");
        assert_eq!(up("div:has(:scope)"), Ok(Some(vec!["a".to_owned()])));
        assert_eq!(up("p >"), Err(MutationError::Syntax("not a valid selector")));
    }

    #[test]
    fn matches_and_closest_read_the_state() {
        let doc = html_compile::<Config>(FORM);
        let i = by_id(&doc, "i");
        let state = InteractionState {
            hover_leaf: Some(i),
            focus: Some(i),
            ..InteractionState::default()
        };
        assert_eq!(matches::<Config>(&doc, &none(), i, ":hover"), Ok(false));
        assert_eq!(matches::<Config>(&doc, &state, i, ":hover:focus"), Ok(true));
        assert_eq!(
            closest::<Config>(&doc, &state, i, "form:focus-within"),
            Ok(Some(by_id(&doc, "f")))
        );
        assert_eq!(closest::<Config>(&doc, &none(), i, "form:focus-within"), Ok(None));
    }
}
