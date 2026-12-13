//! Finding elements under a node (DOM 4.2.6, 4.4, 4.5): by selector, by qualified name and by
//! class names. Each walks the descendants of a root in tree order; the root itself is not
//! one of them, and neither are shadow trees.

use std::collections::HashSet;

use cow_utils::CowUtils;
use gosub_css3::matcher::styling::match_selector_in_scope;
use gosub_css3::parse_selector_list;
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
pub fn query_selector_all<C: HasDocument>(
    doc: &C::Document,
    root: NodeId,
    selectors: &str,
) -> Result<Vec<NodeId>, MutationError> {
    scope_match::<C, _>(doc, root, selectors, |found| found.collect())
}

/// The first element `query_selector_all` would give, found without looking further.
pub fn query_selector<C: HasDocument>(
    doc: &C::Document,
    root: NodeId,
    selectors: &str,
) -> Result<Option<NodeId>, MutationError> {
    scope_match::<C, _>(doc, root, selectors, |found| found.next())
}

/// Hands the matching elements below `root` to `take`. `:scope` is `root`, unless that is the
/// document: then there is no scoping root and `:scope` is `:root` (Selectors 4 :scope). There is
/// no interaction state here: `:hover`, `:focus` and their kind are the engine's state, not the
/// document's, and match nothing.
fn scope_match<C: HasDocument, T>(
    doc: &C::Document,
    root: NodeId,
    selectors: &str,
    take: impl FnOnce(&mut dyn Iterator<Item = NodeId>) -> T,
) -> Result<T, MutationError> {
    let Some(selector) = parse_selector_list(selectors) else {
        return Err(MutationError::Syntax("not a valid selector"));
    };
    let scoping_root = (doc.node_type(root) != NodeType::DocumentNode).then_some(root);
    let state = InteractionState::default();
    let ix = InteractionSnapshot::new::<C>(&state, doc);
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

    const PAGE: &str = "<!DOCTYPE html><body id=b><div id=a class='x y'><p id=p1 class=x></p>\
        <span id=s1><p id=p2 class='Y x'></p></span></div><p id=p3></p>\
        <svg id=svg><foreignObject id=fo></foreignObject></svg></body>";

    #[test]
    fn a_selector_finds_descendants_in_tree_order_and_not_the_root() {
        let doc = html_compile::<Config>(PAGE);
        let a = by_id(&doc, "a");
        let found = query_selector_all::<Config>(&doc, doc.root(), "p, div").expect("valid");
        assert_eq!(ids(&doc, &found), ["a", "p1", "p2", "p3"]);
        let found = query_selector_all::<Config>(&doc, a, "div, .x").expect("valid");
        assert_eq!(ids(&doc, &found), ["p1", "p2"]);
        let found = query_selector_all::<Config>(&doc, a, "div p").expect("valid");
        assert_eq!(
            ids(&doc, &found),
            ["p1", "p2"],
            "an ancestor outside the root still counts"
        );
        let found = query_selector_all::<Config>(&doc, doc.root(), "span > p:not(.y)").expect("valid");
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
                query_selector_all::<Config>(&doc, doc.root(), text),
                refused,
                "{text:?}"
            );
        }
        let found = query_selector_all::<Config>(&doc, doc.root(), " p , div ").expect("valid");
        assert_eq!(ids(&doc, &found), ["a", "p1", "p2", "p3"]);
        // `:scope` is the element the query runs on, which is never one of the results
        let a = by_id(&doc, "a");
        let found = query_selector_all::<Config>(&doc, a, ":scope > p, :scope").expect("valid");
        assert_eq!(ids(&doc, &found), ["p1"]);
        let found = query_selector_all::<Config>(&doc, a, ":is(span, :scope) > p").expect("valid");
        assert_eq!(ids(&doc, &found), ["p1", "p2"]);
        let found = query_selector_all::<Config>(&doc, a, "p:not(:scope > *)").expect("valid");
        assert_eq!(ids(&doc, &found), ["p2"]);
    }

    #[test]
    fn on_the_document_scope_is_the_root_element() {
        let doc = html_compile::<Config>(PAGE);
        let html = doc.children(doc.root())[1];
        let found = query_selector_all::<Config>(&doc, doc.root(), ":scope").expect("valid");
        assert_eq!(found, [html]);
        let found = query_selector_all::<Config>(&doc, doc.root(), ":scope > body").expect("valid");
        assert_eq!(ids(&doc, &found), ["b"]);
    }

    #[test]
    fn query_selector_is_the_first_of_query_selector_all() {
        let doc = html_compile::<Config>(PAGE);
        let root = doc.root();
        for text in ["p", ".x", "span p", "#nosuch", ":scope"] {
            assert_eq!(
                query_selector::<Config>(&doc, root, text),
                query_selector_all::<Config>(&doc, root, text).map(|found| found.first().copied()),
                "{text:?}"
            );
        }
        assert_eq!(
            query_selector::<Config>(&doc, root, "p >"),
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
}
