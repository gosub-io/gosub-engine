//! An element's attributes by name, as the DOM reads and changes them (DOM 4.9): the name
//! is lower-cased for an HTML element, and a name that cannot be an attribute's is refused.
//!
//! The document has no attribute namespaces, so a qualified name is the attribute's name.
//! Every document here is an HTML document.

use std::borrow::Cow;

use cow_utils::CowUtils;
use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_shared::dom_string::DomString;
use gosub_shared::node::NodeId;

use crate::document::mutation::{MutationError, Probe};
use crate::node::HTML_NAMESPACE;

/// `name` as the element's attribute list holds it: in ASCII lower case for an element in
/// the HTML namespace.
fn name_for<'n, C: HasDocument>(doc: &C::Document, element: NodeId, name: &'n str) -> Cow<'n, str> {
    if doc.namespace(element) == Some(HTML_NAMESPACE) {
        name.cow_to_ascii_lowercase()
    } else {
        Cow::Borrowed(name)
    }
}

/// Whether `name` is a "valid attribute local name" (DOM 4.9).
pub fn is_valid_attribute_local_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(|c: char| c.is_ascii_whitespace() || matches!(c, '\0' | '/' | '=' | '>'))
}

fn check_name(name: &str) -> Result<(), MutationError> {
    if is_valid_attribute_local_name(name) {
        Ok(())
    } else {
        Err(MutationError::InvalidCharacter("not a valid attribute name"))
    }
}

/// "getAttribute": the value of `element`'s attribute `name`, lone surrogates kept.
pub fn get_attribute<'d, C: HasDocument>(doc: &'d C::Document, element: NodeId, name: &str) -> Option<&'d DomString> {
    doc.attributes(element)?.get_dom(&name_for::<C>(doc, element, name))
}

/// The names of `element`'s attributes, in their order.
pub fn attribute_names<C: HasDocument>(doc: &C::Document, element: NodeId) -> Vec<String> {
    doc.attributes(element)
        .map(|attributes| attributes.iter().map(|(name, _)| name.clone()).collect())
        .unwrap_or_default()
}

/// "setAttribute": a new attribute goes last, a changed one keeps its place.
pub fn set_attribute<C: HasDocument>(
    doc: &mut C::Document,
    element: NodeId,
    name: &str,
    value: impl Into<DomString>,
) -> Result<(), MutationError> {
    check_name(name)?;
    let name = name_for::<C>(doc, element, name);
    doc.set_attribute(element, &name, value);
    Ok(())
}

/// "removeAttribute". Nothing happens when there is no such attribute.
pub fn remove_attribute<C: HasDocument>(doc: &mut C::Document, element: NodeId, name: &str) {
    let name = name_for::<C>(doc, element, name);
    doc.remove_attribute(element, &name);
}

/// "toggleAttribute": adds `name` with an empty value or removes it, unless `force` says which
/// way to go. Returns whether the attribute is there afterwards.
pub fn toggle_attribute<C: HasDocument>(
    doc: &mut C::Document,
    element: NodeId,
    name: Probe<'_>,
    force: Option<bool>,
) -> Result<bool, MutationError> {
    check_name(name.checked())?;
    let stored = name_for::<C>(doc, element, name.checked());
    let present = match name {
        Probe::Text(_) => doc.attribute(element, &stored).is_some(),
        Probe::NotText { .. } => false,
    };
    match (present, force) {
        (false, None | Some(true)) => {
            // a name that is not text is added as its lossy text; an attribute held under
            // that text is another attribute and keeps its value
            if doc.attribute(element, &stored).is_none() {
                doc.set_attribute(element, &stored, "");
            }
            Ok(true)
        }
        (true, None | Some(false)) => {
            doc.remove_attribute(element, &stored);
            Ok(false)
        }
        (present, _) => Ok(present),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::builder::DocumentBuilderImpl;
    use crate::document::document_impl::DocumentImpl;
    use crate::node::SVG_NAMESPACE;
    use crate::parser::Html5Parser;
    use gosub_css3::system::Css3System;
    use gosub_interface::config::ModuleConfiguration;
    use gosub_shared::attributes::Attributes;
    use gosub_shared::byte_stream::Location;

    #[derive(Clone, Debug, PartialEq)]
    struct Config;

    impl ModuleConfiguration for Config {
        type CssSystem = Css3System;
        type Document = DocumentImpl<Self>;
        type HtmlParser = Html5Parser<'static, Self>;
    }

    type Doc = DocumentImpl<Config>;

    fn element(doc: &mut Doc, namespace: &str) -> NodeId {
        let root = doc.root();
        let node = doc.create_element("e", Some(namespace), Attributes::new(), Location::default());
        doc.attach(node, root, None).expect("a plain append");
        node
    }

    #[test]
    fn an_html_element_lower_cases_the_name_and_other_elements_do_not() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let html = element(&mut doc, HTML_NAMESPACE);
        let svg = element(&mut doc, SVG_NAMESPACE);
        for id in [html, svg] {
            assert_eq!(set_attribute::<Config>(&mut doc, id, "viewBox", "1"), Ok(()));
        }
        assert_eq!(attribute_names::<Config>(&doc, html), ["viewbox"]);
        assert_eq!(attribute_names::<Config>(&doc, svg), ["viewBox"]);
        assert_eq!(
            get_attribute::<Config>(&doc, html, "VIEWBOX").map(DomString::lossy),
            Some("1")
        );
        assert_eq!(get_attribute::<Config>(&doc, svg, "viewbox"), None);

        remove_attribute::<Config>(&mut doc, html, "ViewBox");
        assert!(attribute_names::<Config>(&doc, html).is_empty());
    }

    #[test]
    fn a_new_attribute_goes_last_and_a_changed_one_keeps_its_place() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, HTML_NAMESPACE);
        for (name, value) in [("a", "1"), ("b", "2"), ("a", "3"), ("c", "4")] {
            assert_eq!(set_attribute::<Config>(&mut doc, e, name, value), Ok(()));
        }
        assert_eq!(attribute_names::<Config>(&doc, e), ["a", "b", "c"]);
        assert_eq!(get_attribute::<Config>(&doc, e, "a").map(DomString::lossy), Some("3"));
    }

    #[test]
    fn an_invalid_name_is_refused_and_changes_nothing() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, HTML_NAMESPACE);
        let refused = MutationError::InvalidCharacter("not a valid attribute name");
        for name in ["", "a b", "a\tb", "a/b", "a=b", "a>b", "a\0b"] {
            assert_eq!(
                set_attribute::<Config>(&mut doc, e, name, "v"),
                Err(refused),
                "{name:?}"
            );
            assert_eq!(
                toggle_attribute::<Config>(&mut doc, e, Probe::Text(name), None),
                Err(refused),
                "{name:?}"
            );
        }
        assert!(attribute_names::<Config>(&doc, e).is_empty());
        for name in ["1", "-", "a\u{b}b", "\u{e9}", "a\"b", "data-x"] {
            assert_eq!(set_attribute::<Config>(&mut doc, e, name, "v"), Ok(()), "{name:?}");
        }
    }

    #[test]
    fn toggle_adds_or_removes_unless_forced() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, HTML_NAMESPACE);
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, Probe::Text("hidden"), Some(false)),
            Ok(false)
        );
        assert_eq!(get_attribute::<Config>(&doc, e, "hidden"), None);
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, Probe::Text("Hidden"), None),
            Ok(true)
        );
        assert_eq!(
            get_attribute::<Config>(&doc, e, "hidden").map(DomString::lossy),
            Some("")
        );
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, Probe::Text("hidden"), Some(true)),
            Ok(true)
        );
        assert_eq!(
            get_attribute::<Config>(&doc, e, "hidden").map(DomString::lossy),
            Some("")
        );
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, Probe::Text("hidden"), None),
            Ok(false)
        );
        assert_eq!(get_attribute::<Config>(&doc, e, "hidden"), None);
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, Probe::Text("hidden"), Some(true)),
            Ok(true)
        );
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, Probe::Text("hidden"), Some(false)),
            Ok(false)
        );
        assert_eq!(get_attribute::<Config>(&doc, e, "hidden"), None);
    }

    #[test]
    fn an_id_set_or_removed_is_found_or_not_by_id() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, HTML_NAMESPACE);
        assert_eq!(set_attribute::<Config>(&mut doc, e, "ID", "x"), Ok(()));
        assert_eq!(doc.node_by_named_id("x"), Some(e));
        assert_eq!(set_attribute::<Config>(&mut doc, e, "id", "y"), Ok(()));
        assert_eq!(doc.node_by_named_id("x"), None);
        assert_eq!(doc.node_by_named_id("y"), Some(e));
        remove_attribute::<Config>(&mut doc, e, "id");
        assert_eq!(doc.node_by_named_id("y"), None);
    }

    #[test]
    fn toggling_a_name_that_is_not_text_never_removes_a_held_one() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, HTML_NAMESPACE);
        assert_eq!(set_attribute::<Config>(&mut doc, e, "data-\u{fffd}", "v"), Ok(()));
        let unpaired = Probe::NotText { lossy: "data-\u{fffd}" };
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, unpaired, Some(false)),
            Ok(false)
        );
        assert_eq!(
            get_attribute::<Config>(&doc, e, "data-\u{fffd}").map(DomString::lossy),
            Some("v")
        );
        assert_eq!(toggle_attribute::<Config>(&mut doc, e, unpaired, None), Ok(true));
        assert_eq!(attribute_names::<Config>(&doc, e), ["data-\u{fffd}"]);
        assert_eq!(
            get_attribute::<Config>(&doc, e, "data-\u{fffd}").map(DomString::lossy),
            Some("v")
        );
    }
}
