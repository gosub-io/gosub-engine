//! A token list over an element's attribute (DOM 7.1, `DOMTokenList`): the attribute's value
//! read as an ordered set of tokens, and the changes that write it back.
//!
//! The attribute is the state; nothing is kept beside it. A change writes the whole set back
//! through `Document::set_attribute`, which keeps the element's class list in step for
//! `class`.

use std::collections::HashSet;

use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_shared::node::NodeId;

use crate::document::mutation::{MutationError, Probe};

/// The attribute's value split on ASCII whitespace, without repeats (an "ordered set").
pub fn tokens<C: HasDocument>(doc: &C::Document, element: NodeId, attribute: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    doc.attribute(element, attribute)
        .unwrap_or_default()
        .split(|c: char| c.is_ascii_whitespace())
        .filter(|token| !token.is_empty() && seen.insert(*token))
        .map(str::to_owned)
        .collect()
}

fn check_token(token: &str) -> Result<(), MutationError> {
    if token.is_empty() {
        return Err(MutationError::Syntax("the token is empty"));
    }
    if token.contains(|c: char| c.is_ascii_whitespace()) {
        return Err(MutationError::InvalidCharacter("the token contains whitespace"));
    }
    Ok(())
}

/// The "update steps": the set goes back into the attribute, unless there is no attribute and
/// nothing to put in one.
fn update<C: HasDocument>(doc: &mut C::Document, element: NodeId, attribute: &str, set: &[String]) {
    if set.is_empty() && doc.attribute(element, attribute).is_none() {
        return;
    }
    doc.set_attribute(element, attribute, &set.join(" "));
}

/// "add(tokens...)". All tokens are checked before anything changes.
pub fn add<C: HasDocument>(
    doc: &mut C::Document,
    element: NodeId,
    attribute: &str,
    new: &[&str],
) -> Result<(), MutationError> {
    for token in new {
        check_token(token)?;
    }
    let mut set = tokens::<C>(doc, element, attribute);
    let mut held: HashSet<String> = set.iter().cloned().collect();
    for token in new {
        if held.insert((*token).to_owned()) {
            set.push((*token).to_owned());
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
    gone: &[Probe<'_>],
) -> Result<(), MutationError> {
    for token in gone {
        check_token(token.checked())?;
    }
    // a token that is not text matches nothing, so it is left out
    let gone: HashSet<&str> = gone
        .iter()
        .filter_map(|token| match token {
            Probe::Text(text) => Some(*text),
            Probe::NotText { .. } => None,
        })
        .collect();
    let mut set = tokens::<C>(doc, element, attribute);
    set.retain(|t| !gone.contains(t.as_str()));
    update::<C>(doc, element, attribute, &set);
    Ok(())
}

/// "toggle(token, force)": removes a present token and adds a missing one, unless `force` says
/// which way to go. Returns whether the token is there afterwards.
pub fn toggle<C: HasDocument>(
    doc: &mut C::Document,
    element: NodeId,
    attribute: &str,
    token: Probe<'_>,
    force: Option<bool>,
) -> Result<bool, MutationError> {
    check_token(token.checked())?;
    let mut set = tokens::<C>(doc, element, attribute);
    let present = set.iter().any(|t| token.is(t));
    match (present, force) {
        (true, None | Some(false)) => {
            set.retain(|t| !token.is(t));
            update::<C>(doc, element, attribute, &set);
            Ok(false)
        }
        (false, None | Some(true)) => {
            // a token that is not text is stored as its lossy text, which may be there
            let stored = token.checked();
            if !set.iter().any(|t| t == stored) {
                set.push(stored.to_owned());
            }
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
    old: Probe<'_>,
    new: &str,
) -> Result<bool, MutationError> {
    if old.checked().is_empty() || new.is_empty() {
        return Err(MutationError::Syntax("the token is empty"));
    }
    check_token(old.checked())?;
    check_token(new)?;
    let mut set = tokens::<C>(doc, element, attribute);
    let Some(at) = set.iter().position(|t| old.is(t)) else {
        return Ok(false);
    };
    // the first of `old` and `new` becomes `new`; any other `new` goes
    let first = set.iter().position(|t| t == new).map_or(at, |of_new| of_new.min(at));
    set[first] = new.to_owned();
    let mut index = 0;
    set.retain(|t| {
        let keep = index == first || (!old.is(t) && t != new);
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

    fn texts<'a>(tokens: &[&'a str]) -> Vec<Probe<'a>> {
        tokens.iter().map(|t| Probe::Text(t)).collect()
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
        let started = std::time::Instant::now();
        assert_eq!(add::<Config>(&mut doc, e, "class", &new), Ok(()));
        assert_eq!(tokens::<Config>(&doc, e, "class").len(), 50_000);
        assert_eq!(remove::<Config>(&mut doc, e, "class", &texts(&new)), Ok(()));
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
        assert_eq!(add::<Config>(&mut doc, e, "class", &["c", "a", "c"]), Ok(()));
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
        assert_eq!(add::<Config>(&mut doc, e, "class", &["b", ""]), Err(empty));
        assert_eq!(add::<Config>(&mut doc, e, "class", &["b", "c d"]), Err(space));
        assert_eq!(remove::<Config>(&mut doc, e, "class", &texts(&["a", ""])), Err(empty));
        assert_eq!(
            remove::<Config>(&mut doc, e, "class", &texts(&["a", "\tb"])),
            Err(space)
        );
        assert_eq!(
            toggle::<Config>(&mut doc, e, "class", Probe::Text(""), None),
            Err(empty)
        );
        assert_eq!(
            toggle::<Config>(&mut doc, e, "class", Probe::Text("a b"), None),
            Err(space)
        );
        // an empty token is a SyntaxError even when the other has whitespace
        assert_eq!(
            replace::<Config>(&mut doc, e, "class", Probe::Text("a b"), ""),
            Err(empty)
        );
        assert_eq!(
            replace::<Config>(&mut doc, e, "class", Probe::Text("a"), "b c"),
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
            toggle::<Config>(&mut doc, e, "class", Probe::Text("a"), Some(false)),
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
        assert_eq!(
            toggle::<Config>(&mut doc, e, "class", Probe::Text("a"), Some(true)),
            Ok(true)
        );
        assert_eq!(class(&doc, e), Some("a"));
        assert_eq!(
            toggle::<Config>(&mut doc, e, "class", Probe::Text("a"), None),
            Ok(false)
        );
        assert_eq!(class(&doc, e), Some(""));
        assert_eq!(
            toggle::<Config>(&mut doc, e, "class", Probe::Text("b"), Some(false)),
            Ok(false)
        );
        assert_eq!(class(&doc, e), Some(""));
        assert_eq!(toggle::<Config>(&mut doc, e, "class", Probe::Text("b"), None), Ok(true));
        assert_eq!(
            toggle::<Config>(&mut doc, e, "class", Probe::Text("c"), Some(true)),
            Ok(true)
        );
        assert_eq!(class(&doc, e), Some("b c"));
        assert_eq!(
            toggle::<Config>(&mut doc, e, "class", Probe::Text("b"), Some(false)),
            Ok(false)
        );
        assert_eq!(class(&doc, e), Some("c"));
    }

    #[test]
    fn replace_puts_the_new_token_in_the_first_place_of_either() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, Some("a b c"));
        assert_eq!(
            replace::<Config>(&mut doc, e, "class", Probe::Text("x"), "y"),
            Ok(false)
        );
        assert_eq!(class(&doc, e), Some("a b c"));
        assert_eq!(replace::<Config>(&mut doc, e, "class", Probe::Text("b"), "z"), Ok(true));
        assert_eq!(class(&doc, e), Some("a z c"));
        // the new token is already there, after the old one
        assert_eq!(replace::<Config>(&mut doc, e, "class", Probe::Text("a"), "c"), Ok(true));
        assert_eq!(class(&doc, e), Some("c z"));
        // the new token is already there, before the old one
        assert_eq!(replace::<Config>(&mut doc, e, "class", Probe::Text("z"), "c"), Ok(true));
        assert_eq!(class(&doc, e), Some("c"));
        assert_eq!(replace::<Config>(&mut doc, e, "class", Probe::Text("c"), "c"), Ok(true));
        assert_eq!(class(&doc, e), Some("c"));
    }

    #[test]
    fn a_token_that_is_not_text_is_checked_but_matches_nothing() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, Some("\u{fffd} k"));
        let unpaired = Probe::NotText { lossy: "\u{fffd}" };
        assert_eq!(remove::<Config>(&mut doc, e, "class", &[unpaired]), Ok(()));
        assert_eq!(class(&doc, e), Some("\u{fffd} k"));
        assert_eq!(replace::<Config>(&mut doc, e, "class", unpaired, "x"), Ok(false));
        assert_eq!(class(&doc, e), Some("\u{fffd} k"));
        let empty = Probe::NotText { lossy: "" };
        assert_eq!(
            replace::<Config>(&mut doc, e, "class", empty, "x"),
            Err(MutationError::Syntax("the token is empty"))
        );
        let spaced = Probe::NotText { lossy: "a \u{fffd}" };
        assert_eq!(
            remove::<Config>(&mut doc, e, "class", &[spaced]),
            Err(MutationError::InvalidCharacter("the token contains whitespace"))
        );
    }

    #[test]
    fn toggling_a_token_that_is_not_text_never_removes_a_held_one() {
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let e = element(&mut doc, Some("\u{fffd} k"));
        let unpaired = Probe::NotText { lossy: "\u{fffd}" };
        assert_eq!(toggle::<Config>(&mut doc, e, "class", unpaired, Some(false)), Ok(false));
        assert_eq!(class(&doc, e), Some("\u{fffd} k"));
        // added, as its lossy text, which is there already
        assert_eq!(toggle::<Config>(&mut doc, e, "class", unpaired, None), Ok(true));
        assert_eq!(class(&doc, e), Some("\u{fffd} k"));
        let f = element(&mut doc, Some("k"));
        assert_eq!(toggle::<Config>(&mut doc, f, "class", unpaired, None), Ok(true));
        assert_eq!(class(&doc, f), Some("k \u{fffd}"));
    }
}
