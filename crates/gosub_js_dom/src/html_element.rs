//! The HTML element interfaces with members of their own: `HTMLAnchorElement` (HTML 4.5.1),
//! `HTMLInputElement` (HTML 4.10.5) and `HTMLScriptElement` (HTML 4.12.1).

use gosub_js::{DomString, JsResult, Runtime};
use gosub_js_macros::interface;

use crate::element::HTMLElement;
use crate::node::NodeData;
use gosub_interface::document::ControlEditState;
use gosub_interface::interaction::InteractionState;
use gosub_shared::node::NodeId;

use crate::realm::{change, change_interaction, read, write};
use crate::tree::DomTree;

pub struct HTMLAnchorElement;

// interface HTMLAnchorElement : HTMLElement, with only href of HTMLHyperlinkElementUtils
#[interface(name = "HTMLAnchorElement", extends = HTMLElement)]
impl HTMLAnchorElement {
    /// The `href` attribute, resolved against the document's URL; as written when it does
    /// not resolve, `""` when there is none.
    #[attribute]
    fn href<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        url_attribute::<R>(s, this, "href")
    }

    fn set_href<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "href", &value)
    }
}

pub struct HTMLInputElement;

// interface HTMLInputElement : HTMLElement, the value and checkedness members
#[interface(name = "HTMLInputElement", extends = HTMLElement)]
impl HTMLInputElement {
    /// The value the user typed or a script set, or else the `value` attribute. A checkbox or
    /// radio button without the attribute is `on` (HTML 4.10.5.4, "default/on").
    #[attribute]
    fn value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        let id = this.id();
        if let Some(value) = change_interaction::<R, _>(s, |state| state.edits.get(&id).map(|e| e.value.clone()))? {
            return Ok(DomString::from(value));
        }
        read::<R, _>(s, |doc| {
            let checkable = doc
                .get_attribute(this.id(), &DomString::from("type"))
                .and_then(DomString::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("checkbox") || t.eq_ignore_ascii_case("radio"));
            match doc.get_attribute(this.id(), &DomString::from("value")) {
                Some(value) => value.clone(),
                None if checkable => DomString::from("on"),
                None => DomString::default(),
            }
        })
    }

    /// Sets the value, not the attribute: the value is dirty from then on, and a new one puts
    /// the caret after it (HTML 4.10.5.4, "value" mode). A checkbox, radio,
    /// hidden or button input has no value of its own and sets the attribute (HTML 4.10.5.4,
    /// the "default" and "default/on" modes). `null` is the empty string.
    fn set_value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: Option<DomString>) -> JsResult<()> {
        let value = value.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
        let attribute_mode = read::<R, _>(s, |doc| {
            doc.get_attribute(this.id(), &DomString::from("type"))
                .and_then(DomString::as_str)
                .is_some_and(|t| {
                    ["checkbox", "radio", "hidden", "submit", "image", "reset", "button"]
                        .iter()
                        .any(|mode| t.eq_ignore_ascii_case(mode))
                })
        })?;
        if attribute_mode {
            return change::<R, _>(s, |doc| {
                doc.set_attribute(this.id(), &DomString::from("value"), DomString::from(value))
            });
        }
        let id = this.id();
        change_interaction::<R, _>(s, |state| set_edit_value(state, id, value))
    }

    /// Reflects the `value` attribute.
    #[attribute]
    fn default_value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        read::<R, _>(s, |doc| {
            doc.get_attribute(this.id(), &DomString::from("value"))
                .cloned()
                .unwrap_or_default()
        })
    }

    fn set_default_value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "value", &value)
    }

    /// The checkedness the user or a script gave it, or else whether the `checked` attribute
    /// is there.
    #[attribute]
    fn checked<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        checkedness::<R>(s, this.id())
    }

    /// A radio button that becomes checked unchecks the others of its group (HTML 4.10.5.1.16).
    fn set_checked<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: bool) -> JsResult<()> {
        set_checkedness::<R>(s, this.id(), value)
    }

    /// Reflects the `checked` attribute.
    #[attribute]
    fn default_checked<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        read::<R, _>(s, |doc| {
            doc.get_attribute(this.id(), &DomString::from("checked")).is_some()
        })
    }

    fn set_default_checked<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: bool) -> JsResult<()> {
        write::<R, _>(s, |doc| {
            if value {
                let _ = doc.set_attribute(this.id(), &DomString::from("checked"), DomString::default());
            } else {
                doc.remove_attribute(this.id(), &DomString::from("checked"));
            }
        })
    }
}

pub struct HTMLScriptElement;

// interface HTMLScriptElement : HTMLElement, src and text
#[interface(name = "HTMLScriptElement", extends = HTMLElement)]
impl HTMLScriptElement {
    /// The `src` attribute, resolved against the document's URL.
    #[attribute]
    fn src<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        url_attribute::<R>(s, this, "src")
    }

    fn set_src<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "src", &value)
    }

    /// The text of the script's text node children, in order (HTML 4.12.1, "child text
    /// content").
    #[attribute]
    fn text<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        read::<R, _>(s, |doc| {
            DomString::concat(doc.children(this.id()).iter().filter_map(|&child| doc.text(child)))
        })
    }

    fn set_text<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        write::<R, _>(s, |doc| doc.replace_all_with_text(this.id(), value))
    }
}

/// A URL-reflecting attribute (HTML 2.6.1): resolved against the document's URL.
fn url_attribute<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &NodeData<R>, name: &str) -> JsResult<String> {
    read::<R, _>(s, |doc| match doc.get_attribute(this.id(), &DomString::from(name)) {
        Some(value) => {
            let value = value.to_string_lossy();
            doc.resolve_url(&value).unwrap_or_else(|| value.into_owned())
        }
        None => String::new(),
    })
}

fn set<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &NodeData<R>, name: &str, value: &DomString) -> JsResult<()> {
    let name = DomString::from(name);
    change::<R, _>(s, |doc| doc.set_attribute(this.id(), &name, value.clone()))
}

/// Gives text control `id` the value `value` as a script sets it: the caret goes after it when
/// it changed, and what the user typed is gone with the old value.
/// The checkedness the user or a script gave `id`, or else whether its `checked` attribute is
/// there.
pub(crate) fn checkedness<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId) -> JsResult<bool> {
    if let Some(checked) = change_interaction::<R, _>(s, |state| state.checked.get(&id).copied())? {
        return Ok(checked);
    }
    read::<R, _>(s, |doc| doc.get_attribute(id, &DomString::from("checked")).is_some())
}

/// Sets the checkedness of `id`; a radio button that becomes checked unchecks the others of
/// its group (HTML 4.10.5.1.16).
pub(crate) fn set_checkedness<'s, R: Runtime>(s: &mut R::Scope<'s>, id: NodeId, value: bool) -> JsResult<()> {
    let group = if value {
        read::<R, _>(s, |doc| radio_group(doc, id))?
    } else {
        Vec::new()
    };
    change_interaction::<R, _>(s, |state| {
        state.set_checked(id, Some(value));
        for other in group {
            state.set_checked(other, Some(false));
        }
    })
}

pub(crate) fn set_edit_value(state: &mut InteractionState, id: NodeId, value: String) {
    let caret = value.chars().count();
    match state.edits.get_mut(&id) {
        Some(edit) if edit.value == value => {}
        Some(edit) => {
            edit.value = value;
            edit.caret = caret;
            edit.anchor = None;
        }
        None => state.set_edit(id, Some(ControlEditState::new(value, caret))),
    }
}

/// The other radio buttons of `id`'s group: in its tree, with the same `name` and the same
/// form (HTML 4.10.5.1.16). The form is the nearest `form` ancestor; the `form` attribute is
/// not read. Empty for one that is not a radio button or has no name.
pub(crate) fn radio_group(doc: &dyn DomTree, id: NodeId) -> Vec<NodeId> {
    let name = DomString::from("name");
    let is_radio = |n: NodeId| {
        doc.is_html_named(n, "input")
            && doc
                .get_attribute(n, &DomString::from("type"))
                .and_then(DomString::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("radio"))
    };
    let form = |n: NodeId| {
        let mut current = doc.parent(n);
        while let Some(p) = current {
            if doc.is_html_named(p, "form") {
                return Some(p);
            }
            current = doc.parent(p);
        }
        None
    };
    let Some(group) = doc.get_attribute(id, &name).filter(|n| !n.is_empty() && is_radio(id)) else {
        return Vec::new();
    };
    let owner = form(id);
    let mut root = id;
    while let Some(parent) = doc.parent(root) {
        root = parent;
    }
    let mut others = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n != id && is_radio(n) && doc.get_attribute(n, &name) == Some(group) && form(n) == owner {
            others.push(n);
        }
        stack.extend(doc.children(n).iter().rev());
    }
    others
}
