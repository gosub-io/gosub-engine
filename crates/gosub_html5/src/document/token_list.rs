//! A token list over an element's attribute (DOM 7.1, `DOMTokenList`): the attribute's value
//! read as an ordered set of tokens, and the changes that write it back.
//!
//! The attribute is the state; nothing is kept beside it. A change writes the whole set back
//! through `Document::set_attribute`, which keeps the element's class list in step for
//! `class`. Tokens are the value's code units, so a lone surrogate a script put in one is kept.

use std::collections::HashSet;

use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_shared::dom_string::DomString;
use gosub_shared::node::NodeId;

use crate::document::mutation::MutationError;

/// The attribute's value split on ASCII whitespace, without repeats (an "ordered set").
pub fn tokens<C: HasDocument>(doc: &C::Document, element: NodeId, attribute: &str) -> Vec<DomString> {
    let Some(value) = doc.attributes(element).and_then(|a| a.get_dom(attribute)) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    value
        .split_ascii_whitespace()
        .filter(|token| seen.insert(token.clone()))
        .collect()
}

fn check_token(token: &DomString) -> Result<(), MutationError> {
    if token.is_empty() {
        return Err(MutationError::Syntax("the token is empty"));
    }
    if token.lossy().contains(|c: char| c.is_ascii_whitespace()) {
        return Err(MutationError::InvalidCharacter("the token contains whitespace"));
    }
    Ok(())
}

/// The "update steps": the set goes back into the attribute, unless there is no attribute and
/// nothing to put in one.
fn update<C: HasDocument>(doc: &mut C::Document, element: NodeId, attribute: &str, set: &[DomString]) {
    if set.is_empty() && doc.attribute(element, attribute).is_none() {
        return;
    }
    doc.set_attribute(element, attribute, DomString::join(set, " "));
}

/// "add(tokens...)". All tokens are checked before anything changes.
pub fn add<C: HasDocument>(
    doc: &mut C::Document,
    element: NodeId,
    attribute: &str,
    new: &[DomString],
) -> Result<(), MutationError> {
    for token in new {
        check_token(token)?;
    }
    let mut set = tokens::<C>(doc, element, attribute);
    let mut held: HashSet<DomString> = set.iter().cloned().collect();
    for token in new {
        if held.insert(token.clone()) {
            set.push(token.clone());
        }
    }
    update::<C>(doc, element, attribute, &set);
    Ok(())
}

/// "remove(tokens...)". All tokens are checked before anything changes.
pub fn remove<C: HasDocument>(
    doc: &mut C::Document,
    element: NodeId,
    attribute: &str,
    gone: &[DomString],
) -> Result<(), MutationError> {
    for token in gone {
        check_token(token)?;
    }
    let gone: HashSet<&DomString> = gone.iter().collect();
    let mut set = tokens::<C>(doc, element, attribute);
    set.retain(|t| !gone.contains(t));
    update::<C>(doc, element, attribute, &set);
    Ok(())
}

/// "toggle(token, force)": removes a present token and adds a missing one, unless `force` says
/// which way to go. Returns whether the token is there afterwards.
pub fn toggle<C: HasDocument>(
    doc: &mut C::Document,
    element: NodeId,
    attribute: &str,
    token: &DomString,
    force: Option<bool>,
) -> Result<bool, MutationError> {
    check_token(token)?;
    let mut set = tokens::<C>(doc, element, attribute);
    let present = set.contains(token);
    match (present, force) {
        (true, None | Some(false)) => {
            set.retain(|t| t != token);
            update::<C>(doc, element, attribute, &set);
            Ok(false)
        }
        (false, None | Some(true)) => {
            set.push(token.clone());
            update::<C>(doc, element, attribute, &set);
            Ok(true)
        }
        (present, _) => Ok(present),
    }
}

/// "replace(token, newToken)": `new` takes the place of `old`. Returns false, and changes
/// nothing, when `old` is not there.
pub fn replace<C: HasDocument>(
    doc: &mut C::Document,
    element: NodeId,
    attribute: &str,
    old: &DomString,
    new: &DomString,
) -> Result<bool, MutationError> {
    if old.is_empty() || new.is_empty() {
        return Err(MutationError::Syntax("the token is empty"));
    }
    check_token(old)?;
    check_token(new)?;
    let mut set = tokens::<C>(doc, element, attribute);
    let Some(at) = set.iter().position(|t| t == old) else {
        return Ok(false);
    };
    // the first of `old` and `new` becomes `new`; any other `new` goes
    let first = set.iter().position(|t| t == new).map_or(at, |of_new| of_new.min(at));
    set[first] = new.clone();
    let mut index = 0;
    set.retain(|t| {
        let keep = index == first || (t != old && t != new);
        index += 1;
        keep
    });
    update::<C>(doc, element, attribute, &set);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::builder::DocumentBuilderImpl;
    use crate::document::document_impl::DocumentImpl;
    use crate::node::HTML_NAMESPACE;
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

    fn element(doc: &mut Doc, class: Option<&str>) -> NodeId {
        let mut attributes = Attributes::new();
        if let Some(class) = class {
            attributes.insert("class".to_owned(), class.to_owned());
        }
        let root = doc.root();
        let node = doc.create_element("div", Some(HTML_NAMESPACE), attributes, Location::default());
        doc.attach(node, root, None).expect("a plain append");
        node
    }

    fn texts(tokens: &[&str]) -> Vec<DomString> {
        tokens.iter().map(|&t| DomString::from(t)).collect()
    }

    fn text(token: &str) -> DomString {
        DomString::from(token)
    }

    fn class(doc: &Doc, id: NodeId) -> Option<&str> {
        doc.attribute(id, "class")
    }

    #[test]
    fn the_set_is_the_attribute_split_on_whitespace_without_repeats() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, Some("  b a\tb\n\x0Cc  a "));
        assert_eq!(tokens::<Config>(&doc, e, "class"), ["b", "a", "c"]);
        let none = element(&mut doc, None);
        assert!(tokens::<Config>(&doc, none, "class").is_empty());
    }

    #[test]
    fn splitting_many_classes_is_linear() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let classes: Vec<String> = (0..50_000).map(|n| format!("c{n}")).collect();
        let e = element(&mut doc, Some(&classes.join(" ")));
        let started = std::time::Instant::now();
        let set = tokens::<Config>(&doc, e, "class");
        let took = started.elapsed();
        assert_eq!(set.len(), 50_000);
        // a quadratic split takes seconds here; the bound leaves room for a slow, loaded machine
        assert!(took < std::time::Duration::from_millis(1500), "took {took:?}");
    }

    #[test]
    fn adding_and_removing_many_classes_is_linear() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, None);
        let classes: Vec<String> = (0..50_000).map(|n| format!("c{n}")).collect();
        let new: Vec<&str> = classes.iter().map(String::as_str).collect();
        let new = texts(&new);
        let started = std::time::Instant::now();
        assert_eq!(add::<Config>(&mut doc, e, "class", &new), Ok(()));
        assert_eq!(tokens::<Config>(&doc, e, "class").len(), 50_000);
        assert_eq!(remove::<Config>(&mut doc, e, "class", &new), Ok(()));
        let took = started.elapsed();
        assert_eq!(class(&doc, e), Some(""));
        // a quadratic add or remove takes seconds here; the bound leaves room for a slow,
        // loaded machine
        assert!(took < std::time::Duration::from_millis(1500), "took {took:?}");
    }

    #[test]
    fn add_and_remove_write_the_set_back() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, Some(" a  b a "));
        assert_eq!(add::<Config>(&mut doc, e, "class", &texts(&["c", "a", "c"])), Ok(()));
        assert_eq!(class(&doc, e), Some("a b c"));
        assert!(doc.has_class(e, "c"));
        assert_eq!(remove::<Config>(&mut doc, e, "class", &texts(&["a", "x"])), Ok(()));
        assert_eq!(class(&doc, e), Some("b c"));
        assert!(!doc.has_class(e, "a"));
    }

    #[test]
    fn a_bad_token_is_refused_before_anything_changes() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, Some("a"));
        let empty = MutationError::Syntax("the token is empty");
        let space = MutationError::InvalidCharacter("the token contains whitespace");
        assert_eq!(add::<Config>(&mut doc, e, "class", &texts(&["b", ""])), Err(empty));
        assert_eq!(add::<Config>(&mut doc, e, "class", &texts(&["b", "c d"])), Err(space));
        assert_eq!(remove::<Config>(&mut doc, e, "class", &texts(&["a", ""])), Err(empty));
        assert_eq!(
            remove::<Config>(&mut doc, e, "class", &texts(&["a", "\tb"])),
            Err(space)
        );
        assert_eq!(toggle::<Config>(&mut doc, e, "class", &text(""), None), Err(empty));
        assert_eq!(toggle::<Config>(&mut doc, e, "class", &text("a b"), None), Err(space));
        // an empty token is a SyntaxError even when the other has whitespace
        assert_eq!(
            replace::<Config>(&mut doc, e, "class", &text("a b"), &text("")),
            Err(empty)
        );
        assert_eq!(
            replace::<Config>(&mut doc, e, "class", &text("a"), &text("b c")),
            Err(space)
        );
        assert_eq!(class(&doc, e), Some("a"));
    }

    #[test]
    fn removing_from_an_element_without_the_attribute_does_not_make_one() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, None);
        assert_eq!(remove::<Config>(&mut doc, e, "class", &texts(&["a"])), Ok(()));
        assert_eq!(
            toggle::<Config>(&mut doc, e, "class", &text("a"), Some(false)),
            Ok(false)
        );
        assert_eq!(class(&doc, e), None);

        // with the attribute there, an emptied set is written back, as ""
        let f = element(&mut doc, Some("a"));
        assert_eq!(remove::<Config>(&mut doc, f, "class", &texts(&["a"])), Ok(()));
        assert_eq!(class(&doc, f), Some(""));
        // and so is an unchanged one, normalised
        let g = element(&mut doc, Some(" b  b "));
        assert_eq!(remove::<Config>(&mut doc, g, "class", &texts(&["x"])), Ok(()));
        assert_eq!(class(&doc, g), Some("b"));
    }

    #[test]
    fn toggle_removes_or_adds_unless_forced() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, Some("a"));
        assert_eq!(toggle::<Config>(&mut doc, e, "class", &text("a"), Some(true)), Ok(true));
        assert_eq!(class(&doc, e), Some("a"));
        assert_eq!(toggle::<Config>(&mut doc, e, "class", &text("a"), None), Ok(false));
        assert_eq!(class(&doc, e), Some(""));
        assert_eq!(
            toggle::<Config>(&mut doc, e, "class", &text("b"), Some(false)),
            Ok(false)
        );
        assert_eq!(class(&doc, e), Some(""));
        assert_eq!(toggle::<Config>(&mut doc, e, "class", &text("b"), None), Ok(true));
        assert_eq!(toggle::<Config>(&mut doc, e, "class", &text("c"), Some(true)), Ok(true));
        assert_eq!(class(&doc, e), Some("b c"));
        assert_eq!(
            toggle::<Config>(&mut doc, e, "class", &text("b"), Some(false)),
            Ok(false)
        );
        assert_eq!(class(&doc, e), Some("c"));
    }

    #[test]
    fn replace_puts_the_new_token_in_the_first_place_of_either() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, Some("a b c"));
        assert_eq!(
            replace::<Config>(&mut doc, e, "class", &text("x"), &text("y")),
            Ok(false)
        );
        assert_eq!(class(&doc, e), Some("a b c"));
        assert_eq!(
            replace::<Config>(&mut doc, e, "class", &text("b"), &text("z")),
            Ok(true)
        );
        assert_eq!(class(&doc, e), Some("a z c"));
        // the new token is already there, after the old one
        assert_eq!(
            replace::<Config>(&mut doc, e, "class", &text("a"), &text("c")),
            Ok(true)
        );
        assert_eq!(class(&doc, e), Some("c z"));
        // the new token is already there, before the old one
        assert_eq!(
            replace::<Config>(&mut doc, e, "class", &text("z"), &text("c")),
            Ok(true)
        );
        assert_eq!(class(&doc, e), Some("c"));
        assert_eq!(
            replace::<Config>(&mut doc, e, "class", &text("c"), &text("c")),
            Ok(true)
        );
        assert_eq!(class(&doc, e), Some("c"));
    }

    #[test]
    fn a_lone_surrogate_in_a_token_is_kept() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, Some("\u{fffd} k"));
        let lone = DomString::from_utf16(&[0xD800]);
        let class_units = |doc: &Doc| {
            doc.attributes(e)
                .and_then(|a| a.get_dom("class"))
                .map(DomString::to_utf16)
        };
        // U+FFFD is another token
        assert_eq!(
            remove::<Config>(&mut doc, e, "class", std::slice::from_ref(&lone)),
            Ok(())
        );
        assert_eq!(class(&doc, e), Some("\u{fffd} k"));
        assert_eq!(replace::<Config>(&mut doc, e, "class", &lone, &text("x")), Ok(false));
        assert_eq!(toggle::<Config>(&mut doc, e, "class", &lone, Some(false)), Ok(false));
        assert_eq!(toggle::<Config>(&mut doc, e, "class", &lone, None), Ok(true));
        assert_eq!(class_units(&doc), Some(vec![0xFFFD, 0x20, 0x6B, 0x20, 0xD800]));
        assert_eq!(tokens::<Config>(&doc, e, "class")[2], lone);
        // a change elsewhere in the set writes the lone surrogate back as it is
        assert_eq!(add::<Config>(&mut doc, e, "class", &texts(&["k"])), Ok(()));
        assert_eq!(class_units(&doc), Some(vec![0xFFFD, 0x20, 0x6B, 0x20, 0xD800]));
        let low = DomString::from_utf16(&[0xDC00]);
        assert_eq!(replace::<Config>(&mut doc, e, "class", &lone, &low), Ok(true));
        assert_eq!(class_units(&doc), Some(vec![0xFFFD, 0x20, 0x6B, 0x20, 0xDC00]));
        assert_eq!(remove::<Config>(&mut doc, e, "class", &[low]), Ok(()));
        assert_eq!(class(&doc, e), Some("\u{fffd} k"));
    }

    #[test]
    fn a_token_with_a_lone_surrogate_is_checked_like_any_other() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, Some("a"));
        let spaced = DomString::from_utf16(&[0x61, 0x20, 0xD800]);
        assert_eq!(
            add::<Config>(&mut doc, e, "class", &[spaced]),
            Err(MutationError::InvalidCharacter("the token contains whitespace"))
        );
        assert_eq!(class(&doc, e), Some("a"));
    }
}
