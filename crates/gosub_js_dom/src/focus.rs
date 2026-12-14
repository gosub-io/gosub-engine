//! Focus from script: `focus()`, `blur()` and `document.activeElement` (HTML 6.6), over the
//! focus in the interaction state the host lent, which is the engine's.
//!
//! Whether an element can take focus is read from its markup only: one that is not rendered
//! takes it too, as there is no layout here to ask.

use gosub_interface::script::{DomEvent, EventDetail, EventTarget};
use gosub_js::{DomString, JsResult, Runtime};
use gosub_shared::node::NodeId;

use crate::realm::{change_interaction, read};
use crate::tree::DomTree;
use crate::ui_event::fire_event;

/// The input types that are not typed into: focus on them shows no ring for a click.
const NOT_TEXT: [&str; 10] = [
    "checkbox", "radio", "button", "submit", "reset", "image", "file", "color", "range", "hidden",
];

fn attribute<'d>(doc: &'d dyn DomTree, id: NodeId, name: &str) -> Option<&'d DomString> {
    doc.get_attribute(id, &DomString::from(name))
}

/// Whether element `id` is a focusable area (HTML 6.6.2), from its markup.
fn focusable(doc: &dyn DomTree, id: NodeId) -> bool {
    if !doc.is_connected(id) || !doc.is_html_element(id) {
        return false;
    }
    let disabled = attribute(doc, id, "disabled").is_some();
    let named = |name: &str| doc.is_html_named(id, name);
    if named("input") {
        let hidden = attribute(doc, id, "type")
            .and_then(DomString::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("hidden"));
        return !disabled && !hidden;
    }
    if named("textarea") || named("select") || named("button") {
        return !disabled;
    }
    if (named("a") || named("area")) && attribute(doc, id, "href").is_some() {
        return true;
    }
    attribute(doc, id, "tabindex").is_some()
        || attribute(doc, id, "contenteditable")
            .and_then(DomString::as_str)
            .is_some_and(|v| !v.eq_ignore_ascii_case("false"))
}

/// Whether focus on `id` shows its ring: a control the user types into.
fn takes_text(doc: &dyn DomTree, id: NodeId) -> bool {
    if doc.is_html_named(id, "textarea") {
        return true;
    }
    doc.is_html_named(id, "input")
        && attribute(doc, id, "type")
            .and_then(DomString::as_str)
            .is_none_or(|t| !NOT_TEXT.iter().any(|n| t.eq_ignore_ascii_case(n)))
}

/// `element.focus()`: focus moves to `id` when it can take it, with its events.
pub(crate) fn focus<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    let Some(ring) = read::<R, _>(s, |doc| focusable(doc, id).then(|| takes_text(doc, id)))? else {
        return Ok(());
    };
    let before = change_interaction::<R, _>(s, |state| {
        if state.focus == Some(id) {
            return None;
        }
        let before = state.focus.replace(id);
        state.focus_visible = ring;
        Some(before)
    })?;
    match before {
        Some(before) => focus_moved::<R>(s, before, Some(id)),
        None => Ok(()),
    }
}

/// `element.blur()`: the focus goes to the viewport when `id` has it, with its events.
pub(crate) fn blur<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<()> {
    let had = change_interaction::<R, _>(s, |state| {
        let had = state.focus == Some(id);
        if had {
            state.focus = None;
            state.focus_visible = false;
        }
        had
    })?;
    if had {
        focus_moved::<R>(s, Some(id), None)?;
    }
    Ok(())
}

/// `document.activeElement`: the focused element, else the body.
pub(crate) fn active_element<'s, R: Runtime>(s: &mut R::Scope<'s>, document: NodeId) -> JsResult<Option<NodeId>> {
    let focus = change_interaction::<R, _>(s, |state| state.focus)?;
    read::<R, _>(s, |doc| match focus {
        Some(id) if doc.is_connected(id) && doc.owner_document(id) == document => Some(id),
        _ => doc.body(document),
    })
}

/// The events of a focus move, in the order of UI Events 5.2.2: `blur` and `focusout` at
/// what had it, then `focus` and `focusin` at what has it now. A node that left the document
/// gets none.
pub(crate) fn focus_moved<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    before: Option<NodeId>,
    after: Option<NodeId>,
) -> JsResult<()> {
    let connected = |s: &mut R::Scope<'s>, id: Option<NodeId>| -> JsResult<Option<NodeId>> {
        match id {
            Some(id) if read::<R, _>(s, |doc| doc.is_connected(id))? => Ok(Some(id)),
            _ => Ok(None),
        }
    };
    let (before, after) = (connected(s, before)?, connected(s, after)?);
    let event = |target: NodeId, kind: &str, bubbles: bool, related: Option<NodeId>| {
        DomEvent::new(
            EventTarget::Node(target),
            kind,
            bubbles,
            false,
            EventDetail::Focus { related },
        )
    };
    if let Some(id) = before {
        fire_event::<R>(s, &event(id, "blur", false, after))?;
        fire_event::<R>(s, &event(id, "focusout", true, after))?;
    }
    if let Some(id) = after {
        fire_event::<R>(s, &event(id, "focus", false, before))?;
        fire_event::<R>(s, &event(id, "focusin", true, before))?;
    }
    Ok(())
}
