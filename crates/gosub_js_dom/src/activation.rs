//! Activation behavior (HTML 6.4.4, and DOM 2.9 "dispatch" for an activation target): what a
//! `click` a script fires, through `click()` or `dispatchEvent`, does to the element it
//! reaches. A checkbox or radio button toggles before the listeners and is set back when one
//! cancels; after them a link is followed, a submit button submits its form and a label
//! clicks its control.
//!
//! A click the engine fires is the user's: the engine carries out what it does itself.

use gosub_js::{DomString, JsResult, Runtime};
use gosub_js_api::location::{self, Navigation};
use gosub_shared::node::NodeId;

use crate::event::{fire, FireAt};
use crate::html_element::{checkedness, radio_group, set_checkedness};
use crate::realm::{self, read};
use crate::tree::DomTree;

/// The activation target of a click and what is to be done with it.
pub(crate) enum Activation {
    /// A checkbox or radio button, toggled already; `before` is the checkedness of it and its
    /// group to set back, `was` its own.
    Check {
        id: NodeId,
        was: bool,
        before: Vec<(NodeId, Option<bool>)>,
    },
    /// An `a` or `area` with an `href`.
    Link(NodeId),
    /// A submit button of `form`.
    Submit { button: NodeId, form: NodeId },
    /// A `label`.
    Label(NodeId),
}

/// The activation target of a click at `target`: it, or, for a click that bubbles, the
/// nearest ancestor with an activation behavior. A checkbox or radio button is toggled here
/// ("legacy-pre-activation behavior").
pub(crate) fn before<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    target: NodeId,
    bubbles: bool,
) -> JsResult<Option<Activation>> {
    let found = read::<R, _>(s, |doc| {
        let mut node = Some(target);
        while let Some(id) = node {
            if let Some(kind) = kind(doc, id) {
                return Some(kind);
            }
            node = if bubbles { doc.parent(id) } else { None };
        }
        None
    })?;
    let Some(Kind::Check(id, radio)) = found else {
        return Ok(found.and_then(Kind::activation));
    };
    let group = read::<R, _>(s, |doc| if radio { radio_group(doc, id) } else { Vec::new() })?;
    let was = checkedness::<R>(s, id)?;
    let before = realm::change_interaction::<R, _>(s, |state| {
        std::iter::once(id)
            .chain(group)
            .map(|node| (node, state.checked.get(&node).copied()))
            .collect::<Vec<_>>()
    })?;
    set_checkedness::<R>(s, id, radio || !was)?;
    Ok(Some(Activation::Check { id, was, before }))
}

/// After the dispatch: a canceled click sets a checkbox or radio button back
/// ("legacy-canceled-activation behavior"), one that was not canceled runs the target's
/// activation behavior.
pub(crate) fn after<'s, R: Runtime>(s: &mut R::Scope<'s>, activation: Activation, canceled: bool) -> JsResult<()> {
    match activation {
        Activation::Check { before, .. } if canceled => realm::change_interaction::<R, _>(s, |state| {
            for (node, checked) in before {
                state.set_checked(node, checked);
            }
        }),
        _ if canceled => Ok(()),
        Activation::Check { id, was, .. } => {
            if checkedness::<R>(s, id)? != was && read::<R, _>(s, |doc| doc.is_connected(id))? {
                fire::<R>(s, FireAt::Node(id), "input", true)?;
                fire::<R>(s, FireAt::Node(id), "change", true)?;
            }
            Ok(())
        }
        Activation::Link(id) => {
            let href = read::<R, _>(s, |doc| {
                let target = attribute(doc, id, "target").unwrap_or_default();
                let target = target.trim();
                // another browsing context is not there to navigate
                let here = ["", "_self", "_top", "_parent"];
                if !here.iter().any(|name| target.eq_ignore_ascii_case(name)) {
                    return None;
                }
                let href = doc.get_attribute(id, &DomString::from("href"))?;
                Some((href.to_string_lossy().into_owned(), referrer_policy(doc, id)))
            })?;
            match href {
                Some((href, policy)) => location::follow::<R>(s, &href, policy),
                None => Ok(()),
            }
        }
        Activation::Submit { button, form } => submit::<R>(s, form, Some(button)),
        Activation::Label(id) => {
            let control = read::<R, _>(s, |doc| labeled_control(doc, id))?;
            match control {
                Some(control) => crate::element::click_element::<R>(s, control),
                None => Ok(()),
            }
        }
    }
}

/// HTML 4.10.21.3 "submit", steps 6 to 7.6 for a submission from a button: `submit` fired at
/// `form`, and unless it was canceled, the host asked to make the request. A form that is
/// not connected does nothing (step 2).
pub(crate) fn submit<'s, R: Runtime>(s: &mut R::Scope<'s>, form: NodeId, submitter: Option<NodeId>) -> JsResult<()> {
    let dom = realm::dom::<R>(s)?;
    if dom.submitting.borrow().contains(&form) || !read::<R, _>(s, |doc| doc.is_connected(form))? {
        return Ok(());
    }
    dom.submitting.borrow_mut().push(form);
    let fired = crate::ui_event::fire_submit::<R>(s, form, submitter);
    dom.submitting.borrow_mut().retain(|id| *id != form);
    // a listener may have taken the form out
    if fired? && read::<R, _>(s, |doc| doc.is_connected(form))? {
        location::ask::<R>(s, Navigation::Submit { form, submitter })?;
    }
    Ok(())
}

enum Kind {
    Check(NodeId, bool),
    Link(NodeId),
    Submit(NodeId, NodeId),
    Label(NodeId),
    /// An element whose activation behavior does nothing here; the elements around it get
    /// none either.
    Nothing,
}

impl Kind {
    fn activation(self) -> Option<Activation> {
        Some(match self {
            // made into one by `before`
            Kind::Check(id, _) => Activation::Check {
                id,
                was: false,
                before: Vec::new(),
            },
            Kind::Link(id) => Activation::Link(id),
            Kind::Submit(button, form) => Activation::Submit { button, form },
            Kind::Label(id) => Activation::Label(id),
            Kind::Nothing => return None,
        })
    }
}

fn attribute(doc: &dyn DomTree, id: NodeId, name: &str) -> Option<String> {
    doc.get_attribute(id, &DomString::from(name))
        .map(|value| value.to_string_lossy().into_owned())
}

/// The referrer policy link `id` asks for (HTML 4.6.4, "follow the hyperlink"):
/// `no-referrer` when its `rel` has `noreferrer`, which wins, else its `referrerpolicy`
/// attribute as written, for the host to parse.
fn referrer_policy(doc: &dyn DomTree, id: NodeId) -> Option<String> {
    let noreferrer = attribute(doc, id, "rel").is_some_and(|rel| {
        rel.split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case("noreferrer"))
    });
    if noreferrer {
        return Some("no-referrer".to_owned());
    }
    attribute(doc, id, "referrerpolicy")
}

/// Whether `id` has an activation behavior, if only one that does nothing.
pub(crate) fn activates(doc: &dyn DomTree, id: NodeId) -> bool {
    kind(doc, id).is_some()
}

/// What activation behavior `id` has, if any. A disabled input has none; a button always has
/// one, if only one that does nothing.
fn kind(doc: &dyn DomTree, id: NodeId) -> Option<Kind> {
    if (doc.is_html_named(id, "a") || doc.is_html_named(id, "area")) && attribute(doc, id, "href").is_some() {
        return Some(Kind::Link(id));
    }
    if doc.is_html_named(id, "label") {
        return Some(Kind::Label(id));
    }
    let disabled = attribute(doc, id, "disabled").is_some();
    let kind = attribute(doc, id, "type").unwrap_or_default();
    let is = |name: &str| kind.eq_ignore_ascii_case(name);
    if doc.is_html_named(id, "input") && !disabled {
        if is("checkbox") || is("radio") {
            return Some(Kind::Check(id, is("radio")));
        }
        if is("submit") || is("image") {
            return form_owner(doc, id).map(|form| Kind::Submit(id, form));
        }
    }
    // a missing or invalid type is the submit button state
    if doc.is_html_named(id, "button") {
        if !disabled && !is("button") && !is("reset") {
            if let Some(form) = form_owner(doc, id) {
                return Some(Kind::Submit(id, form));
            }
        }
        return Some(Kind::Nothing);
    }
    None
}

/// The form `id` belongs to: the one its `form` attribute names, or its nearest `form`
/// ancestor.
pub(crate) fn form_owner(doc: &dyn DomTree, id: NodeId) -> Option<NodeId> {
    if let Some(named) = doc.get_attribute(id, &DomString::from("form")) {
        let found = doc.element_by_id(doc.owner_document(id), named);
        return found.filter(|&form| doc.is_html_named(form, "form"));
    }
    let mut node = doc.parent(id);
    while let Some(parent) = node {
        if doc.is_html_named(parent, "form") {
            return Some(parent);
        }
        node = doc.parent(parent);
    }
    None
}

/// Whether `id` is a labelable element (HTML 4.10.2): a `label` can be for it.
fn labelable(doc: &dyn DomTree, id: NodeId) -> bool {
    if doc.is_html_named(id, "input") {
        return !attribute(doc, id, "type").is_some_and(|kind| kind.eq_ignore_ascii_case("hidden"));
    }
    ["button", "meter", "output", "progress", "select", "textarea"]
        .iter()
        .any(|name| doc.is_html_named(id, name))
}

/// The labeled control of `label` (HTML 4.10.4): the element its `for` names, or else its
/// first labelable descendant.
fn labeled_control(doc: &dyn DomTree, label: NodeId) -> Option<NodeId> {
    if let Some(named) = doc.get_attribute(label, &DomString::from("for")) {
        let found = doc.element_by_id(doc.owner_document(label), named);
        return found.filter(|&id| labelable(doc, id) && doc.is_connected(id));
    }
    let mut stack: Vec<NodeId> = doc.children(label).iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        if labelable(doc, id) {
            return Some(id);
        }
        stack.extend(doc.children(id).iter().rev());
    }
    None
}
