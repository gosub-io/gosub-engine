//! `DOMStringMap` (HTML 3.2.6.6) as `element.dataset`: the element's `data-*` attributes,
//! under camel-case names.
//!
//! Written without `#[interface]`, which has no named properties: `dataset.fooBar` is a
//! WebIDL named property, with a setter and a deleter.

use gosub_html5::document::attributes::is_valid_attribute_local_name;
use gosub_js::{Args, Class, DomString, IntoJs, JsResult, NamedProps, Runtime, Scope};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::Trace;
use gosub_shared::node::NodeId;

use crate::realm::{change, read, write};

/// Whose attributes the map shows.
#[derive(Trace)]
pub struct DOMStringMapData {
    #[trace(skip)]
    element: NodeId,
}

impl DOMStringMapData {
    pub(crate) fn new(element: NodeId) -> Self {
        Self { element }
    }
}

pub struct DOMStringMap;

impl<R: Runtime> Class<R> for DOMStringMap {
    type Data = DOMStringMapData;
    const NAME: &'static str = "DOMStringMap";
    const NAMED: Option<NamedProps<R>> = Some(NamedProps {
        names: names::<R>,
        supports: Some(supports::<R>),
        get: get::<R>,
        set: Some(set::<R>),
        delete: Some(delete::<R>),
        override_builtins: true,
        unenumerable: false,
    });
}

fn this<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<NodeId> {
    let this = args.this();
    match s.as_object(this).and_then(|o| s.unwrap::<DOMStringMap>(o)) {
        Some(data) => Ok(data.element),
        None => Err(s.throw_error(gosub_js::ErrorKind::TypeError, "Illegal invocation")),
    }
}

/// The name an attribute has in the map: `data-foo-bar` is `fooBar`. `None` for an attribute
/// that is not a `data-*` one, or has an ASCII upper-case letter.
fn name_of(attribute: &str) -> Option<String> {
    let rest = attribute.strip_prefix("data-")?;
    if rest.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let mut name = String::with_capacity(rest.len());
    let mut chars = rest.chars().peekable();
    while let Some(ch) = chars.next() {
        match chars.peek() {
            Some(next) if ch == '-' && next.is_ascii_lowercase() => {
                name.push(next.to_ascii_uppercase());
                chars.next();
            }
            _ => name.push(ch),
        }
    }
    Some(name)
}

/// The attribute a name stands for: `fooBar` is `data-foo-bar`. `None` for a name with a `-`
/// before an ASCII lower-case letter, which the setter refuses with a `SyntaxError`.
fn attribute_of(name: &str) -> Option<String> {
    let mut attribute = String::from("data-");
    let mut chars = name.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '-' && chars.peek().is_some_and(char::is_ascii_lowercase) {
            return None;
        }
        if ch.is_ascii_uppercase() {
            attribute.push('-');
            attribute.push(ch.to_ascii_lowercase());
        } else {
            attribute.push(ch);
        }
    }
    Some(attribute)
}

/// The value of the attribute that `name` is the map name of.
fn value_of<'s, R: Runtime>(s: &mut R::Scope<'s>, element: NodeId, name: &DomString) -> JsResult<Option<DomString>> {
    let Some(name) = name.as_str() else {
        return Ok(None);
    };
    read::<R, _>(s, |doc| {
        doc.attribute_names(element)
            .into_iter()
            .find(|attribute| attribute.as_str().and_then(name_of).as_deref() == Some(name))
            .and_then(|attribute| doc.get_attribute(element, &attribute).cloned())
    })
}

fn names<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<Vec<DomString>> {
    let element = this::<R>(s, args)?;
    let attributes = read::<R, _>(s, |doc| doc.attribute_names(element))?;
    Ok(attributes
        .iter()
        .filter_map(|attribute| attribute.as_str().and_then(name_of))
        .map(DomString::from)
        .collect())
}

fn supports<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, name: &DomString) -> JsResult<bool> {
    let element = this::<R>(s, args)?;
    Ok(value_of::<R>(s, element, name)?.is_some())
}

fn get<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, name: &DomString) -> JsResult<Option<R::Value<'s>>> {
    let element = this::<R>(s, args)?;
    match value_of::<R>(s, element, name)? {
        Some(value) => Ok(Some(<DomString as IntoJs<R>>::into_js(value, s)?)),
        None => Ok(None),
    }
}

fn set<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, name: &DomString) -> JsResult<()> {
    let element = this::<R>(s, args)?;
    let value = s.to_dom_string(args.get(0))?;
    let Some(attribute) = attribute_of(&name.to_string_lossy()) else {
        return Err(dom_exception::throw::<R>(
            s,
            ErrorName::SyntaxError,
            "a dataset name has no '-' before a lower-case letter",
        ));
    };
    if !is_valid_attribute_local_name(&attribute) {
        return Err(dom_exception::throw::<R>(
            s,
            ErrorName::InvalidCharacterError,
            "not a valid attribute name",
        ));
    }
    let attribute = DomString::from(attribute);
    change::<R, _>(s, |doc| doc.set_attribute(element, &attribute, value))
}

fn delete<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, name: &DomString) -> JsResult<bool> {
    let element = this::<R>(s, args)?;
    if let Some(attribute) = attribute_of(&name.to_string_lossy()) {
        let attribute = DomString::from(attribute);
        write::<R, _>(s, |doc| doc.remove_attribute(element, &attribute))?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{attribute_of, name_of};

    #[test]
    fn a_data_attribute_maps_to_a_camel_case_name() {
        assert_eq!(name_of("data-foo-bar").as_deref(), Some("fooBar"));
        assert_eq!(name_of("data-id").as_deref(), Some("id"));
        assert_eq!(name_of("data-a-1").as_deref(), Some("a-1"));
        assert_eq!(name_of("id"), None);
    }

    #[test]
    fn a_camel_case_name_maps_to_a_data_attribute() {
        assert_eq!(attribute_of("fooBar").as_deref(), Some("data-foo-bar"));
        assert_eq!(attribute_of("id").as_deref(), Some("data-id"));
        assert_eq!(attribute_of("foo-bar"), None);
    }
}
