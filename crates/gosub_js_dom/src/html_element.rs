//! The HTML element interfaces with members of their own: `HTMLAnchorElement` (HTML 4.5.1),
//! `HTMLInputElement` (HTML 4.10.5), `HTMLSelectElement` (4.10.7), `HTMLTextAreaElement`
//! (4.10.11) and `HTMLScriptElement` (HTML 4.12.1).

use gosub_js::{DomString, JsResult, Runtime};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::interface;

use crate::element::HTMLElement;
use crate::node::NodeData;
use gosub_interface::document::ControlEditState;
use gosub_interface::interaction::InteractionState;
use gosub_shared::node::NodeId;

use crate::realm::{change, change_interaction, read, settle, write};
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

// interface HTMLInputElement : HTMLElement, its type, the value and checkedness members, and
// the selection offsets
#[interface(name = "HTMLInputElement", extends = HTMLElement)]
impl HTMLInputElement {
    /// The `type` attribute's state as its keyword in lower case; `text` for a missing or
    /// unknown one (HTML 4.10.5).
    #[attribute(name = "type")]
    fn kind<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| input_type(doc, this.id()).to_owned())
    }

    fn set_kind<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "type", &value)
    }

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

    /// Reflects the `disabled` attribute.
    #[attribute]
    fn disabled<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        read::<R, _>(s, |doc| {
            doc.get_attribute(this.id(), &DomString::from("disabled")).is_some()
        })
    }

    fn set_disabled<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: bool) -> JsResult<()> {
        write::<R, _>(s, |doc| {
            if value {
                let _ = doc.set_attribute(this.id(), &DomString::from("disabled"), DomString::default());
            } else {
                doc.remove_attribute(this.id(), &DomString::from("disabled"));
            }
        })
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

    /// Where the selection starts, in code units; the caret when nothing is selected, the end
    /// of the value before the user or a script put it anywhere. Null for an input that has
    /// no selection, such as a checkbox (HTML 4.10.5.2.10).
    #[attribute]
    fn selection_start<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<u32>> {
        Ok(selection::<R>(s, this)?.map(|(start, _)| start))
    }

    /// Moves the caret there, ending a selection; a value past the end is the end. Nothing
    /// happens before the user or a script gave the input a value of its own.
    fn set_selection_start<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: u32) -> JsResult<()> {
        set_caret::<R>(s, this, value)
    }

    /// Where the selection ends, in code units; the caret when nothing is selected.
    #[attribute]
    fn selection_end<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<Option<u32>> {
        Ok(selection::<R>(s, this)?.map(|(_, end)| end))
    }

    /// As the `selectionStart` setter.
    fn set_selection_end<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: u32) -> JsResult<()> {
        set_caret::<R>(s, this, value)
    }
}

/// The keyword of input `id`'s type: its `type` attribute when that names one, else `text`
/// (HTML 4.10.5, the "missing value default" and "invalid value default").
fn input_type(doc: &dyn DomTree, id: NodeId) -> &'static str {
    const TYPES: [&str; 22] = [
        "hidden",
        "text",
        "search",
        "tel",
        "url",
        "email",
        "password",
        "date",
        "month",
        "week",
        "time",
        "datetime-local",
        "number",
        "range",
        "color",
        "checkbox",
        "radio",
        "file",
        "submit",
        "image",
        "reset",
        "button",
    ];
    let written = doc
        .get_attribute(id, &DomString::from("type"))
        .and_then(DomString::as_str);
    written
        .and_then(|t| TYPES.into_iter().find(|known| t.eq_ignore_ascii_case(known)))
        .unwrap_or("text")
}

/// Whether input `id` is of a type the selection members apply to (HTML 4.10.5.1): text,
/// search, URL, telephone and password.
fn has_selection(doc: &dyn DomTree, id: NodeId) -> bool {
    matches!(input_type(doc, id), "text" | "search" | "url" | "tel" | "password")
}

/// The selection of text input `this` as (start, end) in code units, or `None` for an input
/// without one.
fn selection<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &NodeData<R>) -> JsResult<Option<(u32, u32)>> {
    let id = this.id();
    if !read::<R, _>(s, |doc| has_selection(doc, id))? {
        return Ok(None);
    }
    let edit = change_interaction::<R, _>(s, |state| {
        state.edits.get(&id).map(|e| (e.value.clone(), e.caret, e.anchor))
    })?;
    let (value, caret, anchor) = match edit {
        Some(edit) => edit,
        None => {
            let value = read::<R, _>(s, |doc| {
                doc.get_attribute(id, &DomString::from("value"))
                    .map(|v| v.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })?;
            let end = value.chars().count();
            (value, end, None)
        }
    };
    let units = |chars: usize| value.chars().take(chars).map(char::len_utf16).sum::<usize>() as u32;
    let (a, b) = (units(caret), units(anchor.unwrap_or(caret)));
    Ok(Some((a.min(b), a.max(b))))
}

/// Puts the caret of text input `this` at `units` code units into its value.
fn set_caret<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &NodeData<R>, units: u32) -> JsResult<()> {
    let id = this.id();
    if !read::<R, _>(s, |doc| has_selection(doc, id))? {
        let message = "this input has no selection";
        return Err(dom_exception::throw::<R>(s, ErrorName::InvalidStateError, message));
    }
    change_interaction::<R, _>(s, |state| {
        if let Some(edit) = state.edits.get_mut(&id) {
            let mut seen = 0;
            let caret = edit
                .value
                .chars()
                .take_while(|c| {
                    seen += c.len_utf16();
                    seen <= units as usize
                })
                .count();
            edit.caret = caret;
            edit.anchor = None;
        }
    })
}

pub struct HTMLTextAreaElement;

// interface HTMLTextAreaElement : HTMLElement, its value members only
#[interface(name = "HTMLTextAreaElement", extends = HTMLElement)]
impl HTMLTextAreaElement {
    /// The raw value: what the user or a script made it, else the default value.
    #[attribute]
    fn value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        let id = this.id();
        if let Some(value) = change_interaction::<R, _>(s, |state| state.edits.get(&id).map(|e| e.value.clone()))? {
            return Ok(DomString::from(value));
        }
        read::<R, _>(s, |doc| child_text(doc, id))
    }

    /// Sets the raw value; the default value, the element's text, stays. `null` is the empty
    /// string.
    fn set_value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: Option<DomString>) -> JsResult<()> {
        let value = value.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
        let id = this.id();
        change_interaction::<R, _>(s, |state| set_edit_value(state, id, value))
    }

    /// The element's child text content (HTML 4.10.11).
    #[attribute]
    fn default_value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        read::<R, _>(s, |doc| child_text(doc, this.id()))
    }

    /// Replaces the children with the text, as `textContent` does.
    fn set_default_value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        let former = write::<R, _>(s, |doc| {
            let former = doc.children(this.id()).to_vec();
            doc.replace_all_with_text(this.id(), value);
            former
        })?;
        settle::<R>(s, &former)
    }
}

pub struct HTMLSelectElement;

// interface HTMLSelectElement : HTMLElement, its value only
#[interface(name = "HTMLSelectElement", extends = HTMLElement)]
impl HTMLSelectElement {
    /// The value of the selected option: the one the user picked, else the one the markup
    /// and the scripts selected; `""` for none.
    #[attribute]
    fn value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        let id = this.id();
        let picked = change_interaction::<R, _>(s, |state| state.selected.get(&id).copied())?;
        read::<R, _>(s, |doc| {
            let option = picked
                .filter(|&option| doc.has_node(option))
                .or_else(|| doc.selected_option(id));
            option.map(|option| option_value(doc, option)).unwrap_or_default()
        })
    }

    /// Selects the first of its options with the value `value`. HTML selects none when no
    /// option has it; here the selection stays, a bug: the interaction state has no "none"
    /// for a select.
    fn set_value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        let id = this.id();
        let found = read::<R, _>(s, |doc| {
            let mut stack: Vec<NodeId> = doc.children(id).iter().rev().copied().collect();
            while let Some(node) = stack.pop() {
                if doc.is_html_named(node, "option") {
                    if option_value(doc, node) == value {
                        return Some(node);
                    }
                } else if doc.is_html_named(node, "optgroup") {
                    stack.extend(doc.children(node).iter().rev());
                }
            }
            None
        })?;
        match found {
            Some(option) => change_interaction::<R, _>(s, |state| state.set_selected(id, Some(option))),
            None => Ok(()),
        }
    }
}

/// The concatenated data of `id`'s text children (HTML's "child text content").
fn child_text(doc: &dyn DomTree, id: NodeId) -> DomString {
    let text: String = doc
        .children(id)
        .iter()
        .filter_map(|&child| doc.text(child))
        .map(|text| text.to_string_lossy().into_owned())
        .collect();
    DomString::from(text)
}

/// An option's value: its `value` attribute, else its text with white space stripped and
/// collapsed (HTML 4.10.10).
fn option_value(doc: &dyn DomTree, option: NodeId) -> DomString {
    if let Some(value) = doc.get_attribute(option, &DomString::from("value")) {
        return value.clone();
    }
    let text = doc
        .text_content(option)
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    DomString::from(text.split_ascii_whitespace().collect::<Vec<_>>().join(" "))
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

    /// Reflects the `type` attribute.
    #[attribute]
    fn r#type<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        read::<R, _>(s, |doc| {
            doc.get_attribute(this.id(), &DomString::from("type"))
                .cloned()
                .unwrap_or_default()
        })
    }

    fn set_type<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        set::<R>(s, this, "type", &value)
    }

    /// True for a script a script made, until `async` is set (the "force async" flag), and
    /// for one with an `async` attribute.
    #[attribute]
    fn r#async<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        if crate::realm::dom::<R>(s)?.forced_async.borrow().contains(&this.id()) {
            return Ok(true);
        }
        read::<R, _>(s, |doc| {
            doc.get_attribute(this.id(), &DomString::from("async")).is_some()
        })
    }

    fn set_async<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: bool) -> JsResult<()> {
        crate::realm::dom::<R>(s)?.forced_async.borrow_mut().remove(&this.id());
        let name = DomString::from("async");
        change::<R, _>(s, |doc| doc.toggle_attribute(this.id(), &name, Some(value)).map(|_| ()))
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
