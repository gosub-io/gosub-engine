//! `HTMLFormElement` (HTML 4.10.3) and `HTMLOptionElement` (4.10.10), and in script the
//! constraint validation API (4.10.20.3), the `Option` constructor and `input.files`.
//!
//! What is left out, for now: `elements`, `length` and `reset` take the controls in the
//! form, not those that name it with a `form` attribute; a select has one selected option
//! (no `multiple`) and cannot have none; and only `requestSubmit` validates, a submit button
//! the user or a script clicks submits without looking at the constraints.

use gosub_html5::document::query::Collection;
use gosub_js::{DomString, ErrorKind, JsResult, Runtime, Scope};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_api::location::{self, Navigation};
use gosub_js_macros::interface;
use gosub_shared::node::NodeId;

use crate::element::HTMLElement;
use crate::event::{fire_cancelable, FireAt};
use crate::html_collection::HTMLCollectionData;
use crate::node::NodeData;
use crate::realm::{self, change, change_interaction, dom, read, settle, write};
use crate::tree::DomTree;
use crate::window::shim;

/// The listed elements (HTML 4.10.2), which `form.elements` holds.
const LISTED: &[&str] = &["button", "fieldset", "input", "object", "output", "select", "textarea"];

pub struct HTMLFormElement;

// interface HTMLFormElement : HTMLElement, its controls and submit/reset
#[interface(name = "HTMLFormElement", extends = HTMLElement)]
impl HTMLFormElement {
    /// The listed elements in the form, live. Not `[SameObject]` here: a new collection
    /// each time.
    #[attribute(readonly)]
    fn elements<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<R::Object<'s>> {
        realm::collection::<R>(s, HTMLCollectionData::of(this.id(), Collection::HtmlNamed(LISTED)))
    }

    #[attribute(readonly)]
    fn length<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u32> {
        read::<R, _>(s, |doc| controls(doc, this.id()).len() as u32)
    }

    /// Submits the form as it is: no `submit` event and no validation (HTML 4.10.21.3 with
    /// "submitted from submit()" set). A form that is not connected does nothing.
    #[operation]
    fn submit<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<()> {
        let form = this.id();
        if read::<R, _>(s, |doc| doc.is_connected(form))? {
            location::ask::<R>(s, Navigation::Submit { form, submitter: None })?;
        }
        Ok(())
    }

    /// Submits the form as a button would: the `submit` event first, which may cancel it.
    /// `submitter` must be a submit button of this form. The constraints are checked by the
    /// script wrapper put over this (see `FORMS`).
    #[operation]
    fn request_submit<'s, R: Runtime>(
        this: &NodeData<R>,
        s: &mut R::Scope<'s>,
        #[optional] submitter: Option<R::Value<'s>>,
    ) -> JsResult<()> {
        let form = this.id();
        // null, undefined and any other value that is no object: no submitter
        let submitter = match submitter.and_then(|value| s.as_object(value)) {
            None => None,
            Some(object) => {
                let Some(id) = s.unwrap::<crate::node::Node>(object).map(|node| node.id()) else {
                    return Err(s.throw_error(ErrorKind::TypeError, "requestSubmit: the submitter is not a node"));
                };
                if !read::<R, _>(s, |doc| is_submit_button(doc, id))? {
                    return Err(s.throw_error(
                        ErrorKind::TypeError,
                        "requestSubmit: the submitter is not a submit button",
                    ));
                }
                if read::<R, _>(s, |doc| crate::activation::form_owner(doc, id))? != Some(form) {
                    let message = "requestSubmit: the submitter is not in this form";
                    return Err(dom_exception::throw::<R>(s, ErrorName::NotFoundError, message));
                }
                Some(id)
            }
        };
        crate::activation::submit::<R>(s, form, submitter)
    }

    /// Fires `reset`, and unless a listener cancels it, puts every control back to what its
    /// markup says: the typed values, checkedness and picked options are dropped.
    #[operation]
    fn reset<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<()> {
        let form = this.id();
        if !dom::<R>(s)?.resetting.borrow_mut().insert(form) {
            return Ok(());
        }
        let fired = fire_cancelable::<R>(s, FireAt::Node(form), "reset", true);
        dom::<R>(s)?.resetting.borrow_mut().remove(&form);
        if !fired? {
            return Ok(());
        }
        let controls = read::<R, _>(s, |doc| controls(doc, form))?;
        change_interaction::<R, _>(s, |state| {
            for id in controls {
                state.set_edit(id, None);
                state.set_checked(id, None);
                state.set_selected(id, None);
            }
        })
    }
}

pub struct HTMLOptionElement;

// interface HTMLOptionElement : HTMLElement, without form and disabled
#[interface(name = "HTMLOptionElement", extends = HTMLElement)]
impl HTMLOptionElement {
    /// Whether the option is its select's selected one: the one the user or a script picked,
    /// else the one the markup selects. One without a select keeps its own selectedness, by
    /// default its `selected` attribute.
    #[attribute]
    fn selected<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        let option = this.id();
        let Some(select) = read::<R, _>(s, |doc| select_of(doc, option))? else {
            if let Some(own) = own_selectedness::<R>(s, option)? {
                return Ok(own);
            }
            return read::<R, _>(s, |doc| {
                doc.get_attribute(option, &DomString::from("selected")).is_some()
            });
        };
        Ok(selected_option::<R>(s, select)? == Some(option))
    }

    /// Selects the option in its select. Unselecting the selected one selects the first option
    /// that is not disabled, which may be this one: a select here always has one ("ask for a
    /// reset", HTML 4.10.7).
    fn set_selected<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: bool) -> JsResult<()> {
        let option = this.id();
        let Some(select) = read::<R, _>(s, |doc| select_of(doc, option))? else {
            return change_interaction::<R, _>(s, |state| state.set_checked(option, Some(value)));
        };
        if value {
            change_interaction::<R, _>(s, |state| state.set_selected(select, Some(option)))
        } else if selected_option::<R>(s, select)? == Some(option) {
            let first = read::<R, _>(s, |doc| {
                options(doc, select)
                    .into_iter()
                    .find(|&o| doc.get_attribute(o, &DomString::from("disabled")).is_none())
            })?;
            change_interaction::<R, _>(s, |state| state.set_selected(select, first))
        } else {
            Ok(())
        }
    }

    /// Reflects the `selected` attribute.
    #[attribute]
    fn default_selected<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        read::<R, _>(s, |doc| {
            doc.get_attribute(this.id(), &DomString::from("selected")).is_some()
        })
    }

    fn set_default_selected<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: bool) -> JsResult<()> {
        let name = DomString::from("selected");
        change::<R, _>(s, |doc| doc.toggle_attribute(this.id(), &name, Some(value)).map(|_| ()))
    }

    /// Its place in its select's options; 0 without a select.
    #[attribute(readonly)]
    fn index<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<u32> {
        let option = this.id();
        read::<R, _>(s, |doc| {
            select_of(doc, option)
                .and_then(|select| options(doc, select).iter().position(|&o| o == option))
                .unwrap_or(0) as u32
        })
    }

    /// The text, with white space stripped and collapsed.
    #[attribute]
    fn text<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<String> {
        read::<R, _>(s, |doc| option_text(doc, this.id()))
    }

    /// As `textContent`.
    fn set_text<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        let id = this.id();
        let former = write::<R, _>(s, |doc| {
            let former = doc.children(id).to_vec();
            doc.replace_all_with_text(id, value);
            former
        })?;
        settle::<R>(s, &former)
    }

    /// The `value` attribute, else the text.
    #[attribute]
    fn value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        read::<R, _>(s, |doc| crate::html_element::option_value(doc, this.id()))
    }

    fn set_value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        let name = DomString::from("value");
        change::<R, _>(s, |doc| doc.set_attribute(this.id(), &name, value))
    }

    /// The `label` attribute, else the text.
    #[attribute]
    fn label<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        read::<R, _>(s, |doc| match doc.get_attribute(this.id(), &DomString::from("label")) {
            Some(label) => label.clone(),
            None => DomString::from(option_text(doc, this.id())),
        })
    }

    fn set_label<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: DomString) -> JsResult<()> {
        let name = DomString::from("label");
        change::<R, _>(s, |doc| doc.set_attribute(this.id(), &name, value))
    }
}

/// The listed elements under `form`, in tree order.
fn controls(doc: &dyn DomTree, form: NodeId) -> Vec<NodeId> {
    let mut found = Vec::new();
    let mut stack: Vec<NodeId> = doc.children(form).iter().rev().copied().collect();
    while let Some(node) = stack.pop() {
        if LISTED.iter().any(|name| doc.is_html_named(node, name)) {
            found.push(node);
        }
        stack.extend(doc.children(node).iter().rev());
    }
    found
}

/// A `button` of type submit (its default) or an `input` of type submit or image.
fn is_submit_button(doc: &dyn DomTree, id: NodeId) -> bool {
    let kind = doc
        .get_attribute(id, &DomString::from("type"))
        .map(|kind| kind.to_ascii_lowercase().to_string_lossy().into_owned());
    if doc.is_html_named(id, "button") {
        return !matches!(kind.as_deref(), Some("reset" | "button"));
    }
    doc.is_html_named(id, "input") && matches!(kind.as_deref(), Some("submit" | "image"))
}

/// The select an option is in: its parent, or the parent of its `optgroup`.
pub(crate) fn select_of(doc: &dyn DomTree, option: NodeId) -> Option<NodeId> {
    let parent = doc.parent(option)?;
    if doc.is_html_named(parent, "select") {
        return Some(parent);
    }
    let grand = doc.parent(parent).filter(|_| doc.is_html_named(parent, "optgroup"))?;
    doc.is_html_named(grand, "select").then_some(grand)
}

/// The options of `select` (HTML 4.10.7, "list of options"): its `option` children and those
/// of its `optgroup` children, in tree order.
pub(crate) fn options(doc: &dyn DomTree, select: NodeId) -> Vec<NodeId> {
    let mut found = Vec::new();
    for &child in doc.children(select) {
        if doc.is_html_named(child, "option") {
            found.push(child);
        } else if doc.is_html_named(child, "optgroup") {
            found.extend(doc.children(child).iter().filter(|&&o| doc.is_html_named(o, "option")));
        }
    }
    found
}

/// The selected option of `select`: the one the user or a script picked while it is still
/// one of its options, else the one the markup selects.
pub(crate) fn selected_option<'s, R: Runtime>(s: &mut R::Scope<'s>, select: NodeId) -> JsResult<Option<NodeId>> {
    let picked = change_interaction::<R, _>(s, |state| state.selected.get(&select).copied())?;
    read::<R, _>(s, |doc| {
        picked
            .filter(|&option| doc.has_node(option) && select_of(doc, option) == Some(select))
            .or_else(|| doc.selected_option(select))
    })
}

/// After an insertion of `moved`: an option a script selected while it had no select, now in
/// one, is that select's selected option (`new Option(text, value, false, true)` appended).
/// The option's own selectedness is dropped either way: in a select it is the select's.
pub(crate) fn options_inserted<'s, R: Runtime>(s: &mut R::Scope<'s>, moved: &[NodeId]) -> JsResult<()> {
    let owned = change_interaction::<R, _>(s, |state| !state.checked.is_empty())?;
    if !owned {
        return Ok(());
    }
    let found = read::<R, _>(s, |doc| {
        let mut found = Vec::new();
        for &node in moved {
            let candidates = if doc.is_html_named(node, "optgroup") {
                doc.children(node).to_vec()
            } else {
                vec![node]
            };
            for option in candidates {
                if doc.is_html_named(option, "option") {
                    if let Some(select) = select_of(doc, option) {
                        found.push((select, option));
                    }
                }
            }
        }
        found
    })?;
    change_interaction::<R, _>(s, |state| {
        for (select, option) in found {
            if let Some(own) = state.checked.remove(&option) {
                if own {
                    state.set_selected(select, Some(option));
                }
            }
        }
    })
}

/// The selectedness a script gave `option` while it had no select. Kept in the checkedness
/// map, which no option is otherwise in.
fn own_selectedness<'s, R: Runtime>(s: &mut R::Scope<'s>, option: NodeId) -> JsResult<Option<bool>> {
    change_interaction::<R, _>(s, |state| state.checked.get(&option).copied())
}

/// An option's text: its descendants' text, white space stripped and collapsed.
fn option_text(doc: &dyn DomTree, option: NodeId) -> String {
    let text = doc.text_content(option).unwrap_or_default();
    text.to_string_lossy()
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Puts the constraint validation API, `Option` and `input.files` on the realm, and the
/// validation in front of `requestSubmit`. After the interfaces and `document`.
pub(crate) fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    shim::<R>(s, FORMS, &[global.into()]).map(drop)
}

/// Validity (HTML 4.10.20.3) is worked out from the attributes and the value each time it is
/// asked for: valueMissing, typeMismatch (email, url), patternMismatch, rangeUnderflow and
/// rangeOverflow (number and range), stepMismatch (number and range), customError. tooLong
/// and tooShort are for a value the user edited, which a script cannot tell from one a
/// script set, and badInput needs the user's input: those three are always false.
const FORMS: &str = r#"(function (window) {
    'use strict';
    const document = window.document;
    const call = Function.prototype.call.bind(Function.prototype.call);
    const Event_ = window.Event;
    const RegExp_ = RegExp;
    const ElementProto = window.Element.prototype;
    const getAttribute = ElementProto.getAttribute;
    const hasAttribute = ElementProto.hasAttribute;
    const setAttribute = ElementProto.setAttribute;
    const localNameOf = Object.getOwnPropertyDescriptor(ElementProto, 'localName').get;
    const dispatch = window.EventTarget.prototype.dispatchEvent;
    const createElement = window.Document.prototype.createElement;
    const createTextNode = window.Document.prototype.createTextNode;
    const appendChild = window.Node.prototype.appendChild;
    const parentNode = Object.getOwnPropertyDescriptor(window.Node.prototype, 'parentNode').get;
    const Input = window.HTMLInputElement.prototype;
    const Select = window.HTMLSelectElement.prototype;
    const TextArea = window.HTMLTextAreaElement.prototype;
    const Form = window.HTMLFormElement.prototype;
    const Option_ = window.HTMLOptionElement.prototype;
    const inputValue = Object.getOwnPropertyDescriptor(Input, 'value').get;
    const inputType = Object.getOwnPropertyDescriptor(Input, 'type').get;
    const inputChecked = Object.getOwnPropertyDescriptor(Input, 'checked').get;
    const selectValue = Object.getOwnPropertyDescriptor(Select, 'value').get;
    const selectedIndex = Object.getOwnPropertyDescriptor(Select, 'selectedIndex').get;
    const selectOptions = Object.getOwnPropertyDescriptor(Select, 'options').get;
    const textAreaValue = Object.getOwnPropertyDescriptor(TextArea, 'value').get;
    const formElements = Object.getOwnPropertyDescriptor(Form, 'elements').get;
    const nativeRequestSubmit = Form.requestSubmit;
    const DOMException_ = window.DOMException;
    const Element_ = window.Element;
    const optionSelected = Object.getOwnPropertyDescriptor(Option_, 'selected').set;
    const optionValue = Object.getOwnPropertyDescriptor(Option_, 'value').get;

    function define(proto, name, get, set) {
        Object.defineProperty(proto, name, { get: get, set: set, enumerable: true, configurable: true });
    }
    function method(proto, name, fn) {
        Object.defineProperty(proto, name, { value: fn, writable: true, enumerable: true, configurable: true });
    }

    const custom = new WeakMap();
    function kindOf(element) {
        if (Input.isPrototypeOf(element)) { return 'input'; }
        if (Select.isPrototypeOf(element)) { return 'select'; }
        if (TextArea.isPrototypeOf(element)) { return 'textarea'; }
        return null;
    }
    function kindOrThrow(element) {
        const kind = kindOf(element);
        if (kind === null) { throw new TypeError('Illegal invocation'); }
        return kind;
    }
    function attr(element, name) { return call(getAttribute, element, name); }
    // the form owner: the form its `form` attribute names, else its nearest form ancestor
    function ownerOf(element) {
        if (has(element, 'form')) {
            const named = document.getElementById(attr(element, 'form'));
            return named !== null && Form.isPrototypeOf(named) ? named : null;
        }
        for (let node = call(parentNode, element); node !== null; node = call(parentNode, node)) {
            if (node.nodeType === 1 && call(localNameOf, node) === 'form') { return node; }
        }
        return null;
    }
    function has(element, name) { return call(hasAttribute, element, name); }
    function disabled(element) {
        if (has(element, 'disabled')) { return true; }
        for (let node = call(parentNode, element); node !== null; node = call(parentNode, node)) {
            if (node.nodeType === 1 && call(localNameOf, node) === 'fieldset' && has(node, 'disabled')) { return true; }
        }
        return false;
    }
    // "candidate for constraint validation"
    function willValidate(element) {
        const kind = kindOrThrow(element);
        if (disabled(element)) { return false; }
        if (kind === 'input') {
            const type = call(inputType, element);
            if (type === 'hidden' || type === 'reset' || type === 'button') { return false; }
            if (has(element, 'readonly') && type !== 'checkbox' && type !== 'radio' && type !== 'file') { return false; }
        }
        if (kind === 'textarea' && has(element, 'readonly')) { return false; }
        for (let node = call(parentNode, element); node !== null; node = call(parentNode, node)) {
            if (node.nodeType === 1 && call(localNameOf, node) === 'datalist') { return false; }
        }
        return true;
    }
    function valueOf(element, kind) {
        if (kind === 'input') { return call(inputValue, element); }
        if (kind === 'select') { return call(selectValue, element); }
        return call(textAreaValue, element);
    }
    function number(value) {
        if (!/^-?(\d+|\d*\.\d+)([eE][-+]?\d+)?$/.test(value)) { return NaN; }
        return Number(value);
    }
    function flags(element) {
        const kind = kindOrThrow(element);
        const result = {
            valueMissing: false, typeMismatch: false, patternMismatch: false, tooLong: false, tooShort: false,
            rangeUnderflow: false, rangeOverflow: false, stepMismatch: false, badInput: false,
            customError: (custom.get(element) || '') !== '',
        };
        if (!willValidate(element)) { return result; }
        const value = valueOf(element, kind);
        const type = kind === 'input' ? call(inputType, element) : kind;
        if (has(element, 'required')) {
            if (type === 'checkbox') {
                result.valueMissing = !call(inputChecked, element);
            } else if (type === 'radio') {
                const name = attr(element, 'name');
                let checked = call(inputChecked, element);
                if (!checked && name) {
                    // its radio button group: the same name and the same form owner
                    const owner = ownerOf(element);
                    const all = document.getElementsByName(name);
                    for (let i = 0; i < all.length; i++) {
                        if (kindOf(all[i]) === 'input' && call(inputType, all[i]) === 'radio' &&
                            ownerOf(all[i]) === owner && call(inputChecked, all[i])) { checked = true; }
                    }
                }
                result.valueMissing = !checked;
            } else if (kind === 'select') {
                // nothing selected, or its placeholder: a first option with an empty value,
                // right in a select that shows one line
                const index = call(selectedIndex, element);
                const size = parseInt(attr(element, 'size') || '1', 10);
                const lines = has(element, 'multiple') || size > 1;
                const first = index === 0 ? call(selectOptions, element)[0] : null;
                result.valueMissing = index < 0 || (!lines && first !== null &&
                    call(parentNode, first) === element && call(optionValue, first) === '');
            } else {
                result.valueMissing = value === '';
            }
        }
        if (value === '' || kind === 'select') { return result; }
        if (type === 'email') {
            const one = /^[a-zA-Z0-9.!#$%&'*+\/=?^_`{|}~-]+@[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(?:\.[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)*$/;
            const list = has(element, 'multiple') ? value.split(',').map(function (v) { return v.trim(); }) : [value];
            result.typeMismatch = list.some(function (v) { return !one.test(v); });
        } else if (type === 'url') {
            try { new window.URL(value); } catch (e) { result.typeMismatch = true; }
        }
        const pattern = attr(element, 'pattern');
        const patterned = ['text', 'search', 'url', 'tel', 'email', 'password'];
        if (pattern !== null && kind === 'input' && patterned.indexOf(type) >= 0) {
            try {
                result.patternMismatch = !new RegExp_('^(?:' + pattern + ')$', 'v').test(value);
            } catch (e) {
                // a pattern that does not compile is not applied
            }
        }
        if (type === 'number' || type === 'range') {
            const n = number(value);
            const low = number(attr(element, 'min') || (type === 'range' ? '0' : ''));
            const high = number(attr(element, 'max') || (type === 'range' ? '100' : ''));
            if (!isNaN(n)) {
                if (!isNaN(low) && n < low) { result.rangeUnderflow = true; }
                if (!isNaN(high) && n > high) { result.rangeOverflow = true; }
                const stepAttr = attr(element, 'step');
                if (stepAttr === null || stepAttr.toLowerCase() !== 'any') {
                    const step = number(stepAttr || '');
                    const size = step > 0 ? step : 1;
                    // the step base: min, else the value attribute, else 0
                    const written = number(attr(element, 'value') || '');
                    const base = !isNaN(low) ? low : !isNaN(written) ? written : 0;
                    const steps = (n - base) / size;
                    if (Math.abs(steps - Math.round(steps)) > 1e-9) { result.stepMismatch = true; }
                }
            }
        }
        return result;
    }
    function valid(element) {
        const f = flags(element);
        for (const key in f) { if (f[key]) { return false; } }
        return true;
    }

    function ValidityState() { throw new TypeError('Illegal constructor'); }
    const states = new WeakMap();
    function stateOf(state) {
        const element = states.get(state);
        if (element === undefined) { throw new TypeError('Illegal invocation'); }
        return element;
    }
    ['valueMissing', 'typeMismatch', 'patternMismatch', 'tooLong', 'tooShort', 'rangeUnderflow',
        'rangeOverflow', 'stepMismatch', 'badInput', 'customError'].forEach(function (name) {
        define(ValidityState.prototype, name, function () { return flags(stateOf(this))[name]; });
    });
    define(ValidityState.prototype, 'valid', function () { return valid(stateOf(this)); });
    Object.defineProperty(ValidityState.prototype, Symbol.toStringTag, { value: 'ValidityState', configurable: true });
    const validities = new WeakMap();

    function messageOf(element) {
        const f = flags(element);
        if (f.customError) { return custom.get(element); }
        if (f.valueMissing) { return 'Please fill out this field.'; }
        if (f.typeMismatch) { return 'Please enter a valid value.'; }
        if (f.patternMismatch) { return 'Please match the requested format.'; }
        if (f.tooLong || f.tooShort) { return 'Please use the requested length.'; }
        if (f.rangeUnderflow || f.rangeOverflow || f.stepMismatch) { return 'Please enter a value in range.'; }
        return '';
    }
    // "check validity": fires a cancelable `invalid` at an invalid element
    function check(element) {
        if (!willValidate(element) || valid(element)) { return true; }
        call(dispatch, element, new Event_('invalid', { cancelable: true }));
        return false;
    }

    [Input, Select, TextArea].forEach(function (proto) {
        define(proto, 'willValidate', function () { return willValidate(this); });
        define(proto, 'validity', function () {
            kindOrThrow(this);
            let state = validities.get(this);
            if (state === undefined) {
                state = Object.create(ValidityState.prototype);
                states.set(state, this);
                validities.set(this, state);
            }
            return state;
        });
        define(proto, 'validationMessage', function () { return willValidate(this) ? messageOf(this) : ''; });
        method(proto, 'checkValidity', function checkValidity() { return check(this); });
        method(proto, 'reportValidity', function reportValidity() { return check(this); });
        method(proto, 'setCustomValidity', function setCustomValidity(error) {
            kindOrThrow(this);
            custom.set(this, String(error));
        });
    });

    function checkForm(form) {
        const elements = call(formElements, form);
        let ok = true;
        for (let i = 0; i < elements.length; i++) {
            if (kindOf(elements[i]) !== null && !check(elements[i])) { ok = false; }
        }
        return ok;
    }
    method(Form, 'checkValidity', function checkValidity() { return checkForm(this); });
    method(Form, 'reportValidity', function reportValidity() { return checkForm(this); });
    // "submit" step 6.4: unless the form or the submitter says novalidate, an invalid form is
    // not submitted
    // a control's form owner (HTML 4.10.17.3): the form its `form` attribute names, else the
    // nearest form ancestor
    function formOwner(element) {
        const named = attr(element, 'form');
        if (named !== null) {
            const found = document.getElementById(named);
            return found !== null && call(localNameOf, found) === 'form' ? found : null;
        }
        for (let node = call(parentNode, element); node !== null; node = call(parentNode, node)) {
            if (node.nodeType === 1 && call(localNameOf, node) === 'form') { return node; }
        }
        return null;
    }
    function isSubmitButton(element) {
        const name = call(localNameOf, element);
        const type = (attr(element, 'type') || '').toLowerCase();
        if (name === 'button') { return type !== 'reset' && type !== 'button'; }
        return name === 'input' && (type === 'submit' || type === 'image');
    }
    // HTML 4.10.3: the submitter is checked first (steps 1.1-1.2), then "submit" step 6.4:
    // unless the form or the submitter says novalidate, an invalid form is not submitted
    method(Form, 'requestSubmit', function requestSubmit() {
        const submitter = arguments.length > 0 ? arguments[0] : undefined;
        const given = submitter !== undefined && submitter !== null;
        if (given) {
            if (!(submitter instanceof Element_) || !isSubmitButton(submitter)) {
                throw new TypeError('requestSubmit: the submitter is not a submit button');
            }
            if (formOwner(submitter) !== this) {
                throw new DOMException_('requestSubmit: the submitter is not in this form', 'NotFoundError');
            }
        }
        const skip = has(this, 'novalidate') || (given && has(submitter, 'formnovalidate'));
        if (!skip && !checkForm(this)) { return; }
        return call(nativeRequestSubmit, this, submitter);
    });

    // FileList: what a file input holds, which is nothing as no file can be picked yet
    function FileList() { throw new TypeError('Illegal constructor'); }
    const lists = new WeakSet();
    define(FileList.prototype, 'length', function () {
        if (!lists.has(this)) { throw new TypeError('Illegal invocation'); }
        return 0;
    });
    method(FileList.prototype, 'item', function item() { return null; });
    Object.defineProperty(FileList.prototype, Symbol.iterator, { value: Array.prototype.values, writable: true, configurable: true });
    Object.defineProperty(FileList.prototype, Symbol.toStringTag, { value: 'FileList', configurable: true });
    const files = new WeakMap();
    define(Input, 'files', function () {
        if (call(inputType, this) !== 'file') { return null; }
        let list = files.get(this);
        if (list === undefined) {
            list = Object.create(FileList.prototype);
            lists.add(list);
            files.set(this, list);
        }
        return list;
    }, function () {});

    // `new Option(text, value, defaultSelected, selected)` (HTML 4.10.10)
    const Option = function Option(text, value, defaultSelected, selected) {
        if (new.target === undefined) { throw new TypeError("Constructor Option requires 'new'"); }
        const option = call(createElement, document, 'option');
        if (text !== undefined && String(text) !== '') { call(appendChild, option, call(createTextNode, document, String(text))); }
        if (value !== undefined) { call(setAttribute, option, 'value', String(value)); }
        if (defaultSelected) { call(setAttribute, option, 'selected', ''); }
        // its selectedness is the fourth argument, else what `selected` says
        if (selected !== undefined) { call(optionSelected, option, !!selected); }
        return option;
    };
    Object.defineProperty(Option, 'prototype', { value: Option_, writable: false });

    for (const [name, value] of [['ValidityState', ValidityState], ['FileList', FileList], ['Option', Option]]) {
        if (value !== Option) {
            Object.defineProperty(value.prototype, 'constructor', { value: value, writable: true, configurable: true });
        }
        Object.defineProperty(window, name, { value: value, writable: true, configurable: true });
    }
})"#;
