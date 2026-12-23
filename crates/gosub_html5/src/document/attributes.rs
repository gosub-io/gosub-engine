//! An element's attributes by name, as the DOM reads and changes them (DOM 4.9): the name
//! is lower-cased for an HTML element, and a name that cannot be an attribute's is refused.
//! Names compare by code units, so a lone surrogate a script puts in one is kept.
//!
//! The document has no attribute namespaces, so a qualified name is the attribute's name.
//! Every document here is an HTML document.

use std::borrow::Cow;

use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_shared::dom_string::DomString;
use gosub_shared::node::NodeId;

use crate::document::mutation::MutationError;
use crate::node::HTML_NAMESPACE;

/// `name` as the element's attribute list holds it: in ASCII lower case for an element in
/// the HTML namespace.
fn name_for<'n, C: HasDocument>(doc: &C::Document, element: NodeId, name: &'n DomString) -> Cow<'n, DomString> {
    if doc.namespace(element) == Some(HTML_NAMESPACE) && name.as_wtf8().iter().any(u8::is_ascii_uppercase) {
        Cow::Owned(name.to_ascii_lowercase())
    } else {
        Cow::Borrowed(name)
    }
}

/// Whether `name` is a "valid attribute local name" (DOM 4.9).
pub fn is_valid_attribute_local_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(|c: char| c.is_ascii_whitespace() || matches!(c, '\0' | '/' | '=' | '>'))
}

fn check_name(name: &DomString) -> Result<(), MutationError> {
    // a lone surrogate is none of the code points refused, and neither is the U+FFFD it reads as
    if is_valid_attribute_local_name(name.lossy()) {
        Ok(())
    } else {
        Err(MutationError::InvalidCharacter("not a valid attribute name"))
    }
}

/// "getAttribute": the value of `element`'s attribute `name`, lone surrogates kept.
pub fn get_attribute<'d, C: HasDocument>(
    doc: &'d C::Document,
    element: NodeId,
    name: &DomString,
) -> Option<&'d DomString> {
    doc.attributes(element)?.get_dom(&*name_for::<C>(doc, element, name))
}

/// The names of `element`'s attributes, in their order, lone surrogates kept.
pub fn attribute_names<C: HasDocument>(doc: &C::Document, element: NodeId) -> Vec<DomString> {
    doc.attributes(element)
        .map(|attributes| attributes.iter_dom().map(|(name, _)| name.clone()).collect())
        .unwrap_or_default()
}

/// "setAttribute": a new attribute goes last, a changed one keeps its place.
pub fn set_attribute<C: HasDocument>(
    doc: &mut C::Document,
    element: NodeId,
    name: &DomString,
    value: impl Into<DomString>,
) -> Result<(), MutationError> {
    check_name(name)?;
    let name = name_for::<C>(doc, element, name);
    doc.set_attribute(element, &*name, value);
    Ok(())
}

/// "removeAttribute". Nothing happens when there is no such attribute.
pub fn remove_attribute<C: HasDocument>(doc: &mut C::Document, element: NodeId, name: &DomString) {
    let name = name_for::<C>(doc, element, name);
    doc.remove_attribute(element, &*name);
}

/// "toggleAttribute": adds `name` with an empty value or removes it, unless `force` says which
/// way to go. Returns whether the attribute is there afterwards.
pub fn toggle_attribute<C: HasDocument>(
    doc: &mut C::Document,
    element: NodeId,
    name: &DomString,
    force: Option<bool>,
) -> Result<bool, MutationError> {
    check_name(name)?;
    let name = name_for::<C>(doc, element, name);
    let present = doc
        .attributes(element)
        .is_some_and(|attributes| attributes.contains_key(&*name));
    match (present, force) {
        (false, None | Some(true)) => {
            doc.set_attribute(element, &*name, "");
            Ok(true)
        }
        (true, None | Some(false)) => {
            doc.remove_attribute(element, &*name);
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
            assert_eq!(set_attribute::<Config>(&mut doc, id, &"viewBox".into(), "1"), Ok(()));
        }
        assert_eq!(attribute_names::<Config>(&doc, html), ["viewbox"]);
        assert_eq!(attribute_names::<Config>(&doc, svg), ["viewBox"]);
        assert_eq!(
            get_attribute::<Config>(&doc, html, &"VIEWBOX".into()).map(DomString::lossy),
            Some("1")
        );
        assert_eq!(get_attribute::<Config>(&doc, svg, &"viewbox".into()), None);

        remove_attribute::<Config>(&mut doc, html, &"ViewBox".into());
        assert!(attribute_names::<Config>(&doc, html).is_empty());
    }

    #[test]
    fn a_new_attribute_goes_last_and_a_changed_one_keeps_its_place() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, HTML_NAMESPACE);
        for (name, value) in [("a", "1"), ("b", "2"), ("a", "3"), ("c", "4")] {
            assert_eq!(set_attribute::<Config>(&mut doc, e, &name.into(), value), Ok(()));
        }
        assert_eq!(attribute_names::<Config>(&doc, e), ["a", "b", "c"]);
        assert_eq!(
            get_attribute::<Config>(&doc, e, &"a".into()).map(DomString::lossy),
            Some("3")
        );
    }

    #[test]
    fn an_invalid_name_is_refused_and_changes_nothing() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, HTML_NAMESPACE);
        let refused = MutationError::InvalidCharacter("not a valid attribute name");
        for name in ["", "a b", "a\tb", "a/b", "a=b", "a>b", "a\0b"] {
            assert_eq!(
                set_attribute::<Config>(&mut doc, e, &name.into(), "v"),
                Err(refused),
                "{name:?}"
            );
            assert_eq!(
                toggle_attribute::<Config>(&mut doc, e, &name.into(), None),
                Err(refused),
                "{name:?}"
            );
        }
        assert!(attribute_names::<Config>(&doc, e).is_empty());
        for name in ["1", "-", "a\u{b}b", "\u{e9}", "a\"b", "data-x"] {
            assert_eq!(
                set_attribute::<Config>(&mut doc, e, &name.into(), "v"),
                Ok(()),
                "{name:?}"
            );
        }
    }

    #[test]
    fn toggle_adds_or_removes_unless_forced() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, HTML_NAMESPACE);
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, &"hidden".into(), Some(false)),
            Ok(false)
        );
        assert_eq!(get_attribute::<Config>(&doc, e, &"hidden".into()), None);
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, &"Hidden".into(), None),
            Ok(true)
        );
        assert_eq!(
            get_attribute::<Config>(&doc, e, &"hidden".into()).map(DomString::lossy),
            Some("")
        );
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, &"hidden".into(), Some(true)),
            Ok(true)
        );
        assert_eq!(
            get_attribute::<Config>(&doc, e, &"hidden".into()).map(DomString::lossy),
            Some("")
        );
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, &"hidden".into(), None),
            Ok(false)
        );
        assert_eq!(get_attribute::<Config>(&doc, e, &"hidden".into()), None);
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, &"hidden".into(), Some(true)),
            Ok(true)
        );
        assert_eq!(
            toggle_attribute::<Config>(&mut doc, e, &"hidden".into(), Some(false)),
            Ok(false)
        );
        assert_eq!(get_attribute::<Config>(&doc, e, &"hidden".into()), None);
    }

    #[test]
    fn an_id_set_or_removed_is_found_or_not_by_id() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, HTML_NAMESPACE);
        assert_eq!(set_attribute::<Config>(&mut doc, e, &"ID".into(), "x"), Ok(()));
        assert_eq!(doc.node_by_named_id("x"), Some(e));
        assert_eq!(set_attribute::<Config>(&mut doc, e, &"id".into(), "y"), Ok(()));
        assert_eq!(doc.node_by_named_id("x"), None);
        assert_eq!(doc.node_by_named_id("y"), Some(e));
        remove_attribute::<Config>(&mut doc, e, &"id".into());
        assert_eq!(doc.node_by_named_id("y"), None);
    }

    #[test]
    fn a_name_with_a_lone_surrogate_is_its_own_attribute() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, HTML_NAMESPACE);
        let lone = DomString::from_utf16(&[0x64, 0xD800]);
        let upper = DomString::from_utf16(&[0x44, 0xD800]);
        assert_eq!(
            set_attribute::<Config>(&mut doc, e, &"d\u{fffd}".into(), "text"),
            Ok(())
        );
        assert_eq!(set_attribute::<Config>(&mut doc, e, &upper, "lone"), Ok(()));
        assert_eq!(
            attribute_names::<Config>(&doc, e),
            [DomString::from("d\u{fffd}"), lone.clone()]
        );
        assert_eq!(
            get_attribute::<Config>(&doc, e, &lone).map(DomString::lossy),
            Some("lone")
        );
        assert_eq!(
            get_attribute::<Config>(&doc, e, &"d\u{fffd}".into()).map(DomString::lossy),
            Some("text")
        );

        assert_eq!(toggle_attribute::<Config>(&mut doc, e, &upper, None), Ok(false));
        assert_eq!(get_attribute::<Config>(&doc, e, &lone), None);
        assert_eq!(toggle_attribute::<Config>(&mut doc, e, &lone, None), Ok(true));
        assert_eq!(get_attribute::<Config>(&doc, e, &lone).map(DomString::lossy), Some(""));
        remove_attribute::<Config>(&mut doc, e, &lone);
        assert_eq!(attribute_names::<Config>(&doc, e), [DomString::from("d\u{fffd}")]);
    }
}
