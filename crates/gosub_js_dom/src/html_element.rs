//! The HTML element interfaces with members of their own: `HTMLAnchorElement` (HTML 4.5.1),
//! `HTMLInputElement` (HTML 4.10.5) and `HTMLScriptElement` (HTML 4.12.1).

use gosub_js::{DomString, JsResult, Runtime};
use gosub_js_macros::interface;

use crate::element::HTMLElement;
use crate::node::NodeData;
use crate::realm::{self, change, read, write};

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
    /// The value a script set, or else the `value` attribute. A checkbox or radio button
    /// without the attribute is `on` (HTML 4.10.5.4, "default/on").
    #[attribute]
    fn value<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<DomString> {
        if let Some(value) = realm::input_value::<R>(s, this.id())? {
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

    /// Sets the value, not the attribute: the value is dirty from then on. A checkbox, radio,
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
        realm::set_input_value::<R>(s, this.id(), value)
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

    /// The checkedness a script set, or else whether the `checked` attribute is there.
    #[attribute]
    fn checked<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>) -> JsResult<bool> {
        if let Some(checked) = realm::input_checked::<R>(s, this.id())? {
            return Ok(checked);
        }
        read::<R, _>(s, |doc| {
            doc.get_attribute(this.id(), &DomString::from("checked")).is_some()
        })
    }

    fn set_checked<'s, R: Runtime>(this: &NodeData<R>, s: &mut R::Scope<'s>, value: bool) -> JsResult<()> {
        realm::set_input_checked::<R>(s, this.id(), value)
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
