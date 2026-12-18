//! `CSSStyleDeclaration` (CSSOM 6.7) as `element.style`: the declarations of the element's
//! `style` attribute; and as what `getComputedStyle` gives, the element's computed values.
//!
//! The attribute is the state. Each member splits it into declarations, and a change writes
//! the block back to it, where the cascade reads it. Values are kept as text: nothing here
//! checks a value against its property's grammar, and a shorthand is not expanded into its
//! longhands, so `style.borderTop` reads `""` after `style.border = "1px solid"`.
//!
//! A computed style reads each value from the layout the host lent (`LayoutQuery`), so it
//! follows the document as scripts change it, and throws a `NoModificationAllowedError` on
//! every change.

use gosub_js::{Args, DomString, ErrorKind, JsResult, Runtime, Scope, Thrown, ValueKind};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::{interface, Trace};
use gosub_shared::node::NodeId;

use crate::realm::{change, query_layout, read};

/// Whose `style` attribute the declaration shows, or whose computed values.
#[derive(Trace)]
pub struct CSSStyleDeclarationData {
    #[trace(skip)]
    element: NodeId,
    #[trace(skip)]
    computed: Option<Computed>,
}

/// What a computed style is of: the element, or its pseudo-element `pseudo` (`before`).
/// `None` for a pseudo-element argument that did not parse, which gives a style with no
/// properties.
struct Computed {
    pseudo: Option<Option<String>>,
}

impl CSSStyleDeclarationData {
    pub(crate) fn new(element: NodeId) -> Self {
        Self {
            element,
            computed: None,
        }
    }
}

/// One declaration of the block: the property name, its value and whether it is `!important`.
#[derive(Clone, Debug, PartialEq)]
struct Declaration {
    name: String,
    value: String,
    important: bool,
}

pub struct CSSStyleDeclaration;

#[interface(name = "CSSStyleDeclaration", data = CSSStyleDeclarationData)]
impl CSSStyleDeclaration {
    #[attribute]
    fn css_text<'s, R: Runtime>(this: &CSSStyleDeclarationData, s: &mut R::Scope<'s>) -> JsResult<String> {
        if this.computed.is_some() {
            return Ok(String::new());
        }
        Ok(serialize(&declarations::<R>(s, this)?))
    }

    /// Replaces the block with the declarations `value` holds.
    fn set_css_text<'s, R: Runtime>(
        this: &CSSStyleDeclarationData,
        s: &mut R::Scope<'s>,
        value: DomString,
    ) -> JsResult<()> {
        read_only::<R>(s, this)?;
        store::<R>(s, this, &parse(&value.to_string_lossy()))
    }

    #[attribute(readonly)]
    fn length<'s, R: Runtime>(this: &CSSStyleDeclarationData, s: &mut R::Scope<'s>) -> JsResult<u32> {
        let count = match &this.computed {
            Some(computed) => computed_names::<R>(s, this.element, computed)?.len(),
            None => declarations::<R>(s, this)?.len(),
        };
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    /// The name of the declaration at `index`, `""` past the end.
    #[operation]
    fn item<'s, R: Runtime>(this: &CSSStyleDeclarationData, s: &mut R::Scope<'s>, index: u32) -> JsResult<String> {
        let index = usize::try_from(index).unwrap_or(usize::MAX);
        if let Some(computed) = &this.computed {
            let names = computed_names::<R>(s, this.element, computed)?;
            return Ok(names.get(index).cloned().unwrap_or_default());
        }
        let declarations = declarations::<R>(s, this)?;
        Ok(declarations.get(index).map(|d| d.name.clone()).unwrap_or_default())
    }

    #[operation]
    fn get_property_value<'s, R: Runtime>(
        this: &CSSStyleDeclarationData,
        s: &mut R::Scope<'s>,
        property: DomString,
    ) -> JsResult<String> {
        let name = property_name(&property.to_string_lossy());
        if let Some(computed) = &this.computed {
            return computed_value::<R>(s, this.element, computed, &name);
        }
        let declarations = declarations::<R>(s, this)?;
        Ok(find(&declarations, &name).map(|d| d.value.clone()).unwrap_or_default())
    }

    #[operation]
    fn get_property_priority<'s, R: Runtime>(
        this: &CSSStyleDeclarationData,
        s: &mut R::Scope<'s>,
        property: DomString,
    ) -> JsResult<String> {
        if this.computed.is_some() {
            return Ok(String::new());
        }
        let name = property_name(&property.to_string_lossy());
        let declarations = declarations::<R>(s, this)?;
        let important = find(&declarations, &name).is_some_and(|d| d.important);
        Ok(if important { "important" } else { "" }.to_owned())
    }

    /// An empty value removes the property. A priority other than `""` or `important`, or a
    /// value that is not one declaration's (`red; width: 0`), changes nothing.
    #[operation]
    fn set_property<'s, R: Runtime>(
        this: &CSSStyleDeclarationData,
        s: &mut R::Scope<'s>,
        property: DomString,
        value: Option<DomString>,
        #[optional] priority: Option<DomString>,
    ) -> JsResult<()> {
        read_only::<R>(s, this)?;
        let name = property_name(&property.to_string_lossy());
        // `[LegacyNullToEmptyString]`
        let value = value.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
        if value.trim().is_empty() {
            remove::<R>(s, this, &name)?;
            return Ok(());
        }
        let important = match priority.as_ref().map(DomString::to_string_lossy) {
            None => false,
            Some(priority) if priority.is_empty() => false,
            Some(priority) if priority.eq_ignore_ascii_case("important") => true,
            Some(_) => return Ok(()),
        };
        // a string or bracket left open would take the declarations after it along
        let (parsed, open) = scan(&format!("{name}: {value}"));
        let [declaration] = parsed.as_slice() else {
            return Ok(());
        };
        if open {
            return Ok(());
        }
        if declaration.name != name || declaration.important {
            return Ok(());
        }
        let mut declarations = declarations::<R>(s, this)?;
        let new = Declaration {
            name,
            value: declaration.value.clone(),
            important,
        };
        match declarations.iter_mut().find(|d| d.name == new.name) {
            Some(slot) => *slot = new,
            None => declarations.push(new),
        }
        store::<R>(s, this, &declarations)
    }

    /// Removes the property and returns the value it had, `""` when it had none.
    #[operation]
    fn remove_property<'s, R: Runtime>(
        this: &CSSStyleDeclarationData,
        s: &mut R::Scope<'s>,
        property: DomString,
    ) -> JsResult<String> {
        read_only::<R>(s, this)?;
        let name = property_name(&property.to_string_lossy());
        remove::<R>(s, this, &name)
    }
}

/// The properties a script reaches by name on a declaration (`style.fontSize`,
/// `style['font-size']`): the CSSOM has one attribute per supported property, and these are
/// the ones pages use most.
pub(crate) const PROPERTIES: &[&str] = &[
    "align-content",
    "align-items",
    "align-self",
    "animation",
    "animation-delay",
    "animation-direction",
    "animation-duration",
    "animation-fill-mode",
    "animation-iteration-count",
    "animation-name",
    "animation-play-state",
    "animation-timing-function",
    "appearance",
    "aspect-ratio",
    "background",
    "background-attachment",
    "background-clip",
    "background-color",
    "background-image",
    "background-origin",
    "background-position",
    "background-repeat",
    "background-size",
    "border",
    "border-bottom",
    "border-bottom-color",
    "border-bottom-left-radius",
    "border-bottom-right-radius",
    "border-bottom-style",
    "border-bottom-width",
    "border-collapse",
    "border-color",
    "border-left",
    "border-left-color",
    "border-left-style",
    "border-left-width",
    "border-radius",
    "border-right",
    "border-right-color",
    "border-right-style",
    "border-right-width",
    "border-spacing",
    "border-style",
    "border-top",
    "border-top-color",
    "border-top-left-radius",
    "border-top-right-radius",
    "border-top-style",
    "border-top-width",
    "border-width",
    "bottom",
    "box-shadow",
    "box-sizing",
    "caret-color",
    "clear",
    "clip",
    "clip-path",
    "color",
    "column-count",
    "column-gap",
    "columns",
    "content",
    "cursor",
    "direction",
    "display",
    "fill",
    "filter",
    "flex",
    "flex-basis",
    "flex-direction",
    "flex-flow",
    "flex-grow",
    "flex-shrink",
    "flex-wrap",
    "float",
    "font",
    "font-family",
    "font-size",
    "font-style",
    "font-variant",
    "font-weight",
    "gap",
    "grid",
    "grid-area",
    "grid-column",
    "grid-row",
    "grid-template-areas",
    "grid-template-columns",
    "grid-template-rows",
    "height",
    "hyphens",
    "inset",
    "justify-content",
    "left",
    "letter-spacing",
    "line-height",
    "list-style",
    "list-style-image",
    "list-style-position",
    "list-style-type",
    "margin",
    "margin-bottom",
    "margin-left",
    "margin-right",
    "margin-top",
    "max-height",
    "max-width",
    "min-height",
    "min-width",
    "object-fit",
    "object-position",
    "opacity",
    "order",
    "outline",
    "outline-color",
    "outline-offset",
    "outline-style",
    "outline-width",
    "overflow",
    "overflow-wrap",
    "overflow-x",
    "overflow-y",
    "padding",
    "padding-bottom",
    "padding-left",
    "padding-right",
    "padding-top",
    "pointer-events",
    "position",
    "resize",
    "right",
    "row-gap",
    "scroll-behavior",
    "stroke",
    "table-layout",
    "text-align",
    "text-decoration",
    "text-decoration-color",
    "text-decoration-line",
    "text-decoration-style",
    "text-indent",
    "text-overflow",
    "text-shadow",
    "text-transform",
    "top",
    "touch-action",
    "transform",
    "transform-origin",
    "transition",
    "transition-delay",
    "transition-duration",
    "transition-property",
    "transition-timing-function",
    "user-select",
    "vertical-align",
    "visibility",
    "white-space",
    "width",
    "will-change",
    "word-break",
    "word-spacing",
    "word-wrap",
    "writing-mode",
    "z-index",
];

/// Defines an accessor on the prototype for each of [`PROPERTIES`], under its CSS name and its
/// camel-case one, plus `cssFloat` for `float` (CSSOM 6.7.1).
pub(crate) const DEFINE_PROPERTIES: &str = "(function (proto, names) {
    // the operations as installed, so a page that replaces one does not change these
    const get = proto.getPropertyValue, set = proto.setProperty;
    const define = (key, css) => Object.defineProperty(proto, key, {
        get() { return get.call(this, css); },
        set(value) { set.call(this, css, value); },
        enumerable: true,
        configurable: true,
    });
    for (const css of names) {
        define(css, css);
        const camel = css.replace(/-([a-z])/g, (_, c) => c.toUpperCase());
        if (camel !== css) define(camel, css);
    }
    for (const css of ['transform', 'transition', 'animation', 'appearance', 'user-select']) {
        const camel = css.replace(/-([a-z])/g, (_, c) => c.toUpperCase());
        const prefixed = camel[0].toUpperCase() + camel.slice(1);
        define('webkit' + prefixed, css);
        define('Webkit' + prefixed, css);
    }
    define('cssFloat', 'float');
})";

/// Throws the `NoModificationAllowedError` of a change to a computed style.
fn read_only<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &CSSStyleDeclarationData) -> JsResult<()> {
    if this.computed.is_none() {
        return Ok(());
    }
    let message = "the style is computed: its properties are read-only";
    Err(dom_exception::throw::<R>(
        s,
        ErrorName::NoModificationAllowedError,
        message,
    ))
}

/// The computed value of `name`, from the layout the host lent; `""` with none, and for a
/// document the realm owns, which nothing lays out.
fn computed_value<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    element: NodeId,
    computed: &Computed,
    name: &str,
) -> JsResult<String> {
    let Some(pseudo) = &computed.pseudo else {
        return Ok(String::new());
    };
    query_layout::<R, _>(s, |layout, document| {
        document.map_or_else(String::new, |document| {
            layout.computed_value(document, element, pseudo.as_deref(), name)
        })
    })
}

/// The properties a computed style lists.
fn computed_names<'s, R: Runtime>(s: &mut R::Scope<'s>, element: NodeId, computed: &Computed) -> JsResult<Vec<String>> {
    let Some(pseudo) = &computed.pseudo else {
        return Ok(Vec::new());
    };
    query_layout::<R, _>(s, |layout, document| {
        document.map_or_else(Vec::new, |document| {
            layout.property_names(document, element, pseudo.as_deref())
        })
    })
}

/// The `pseudoElt` argument of `getComputedStyle` (CSSOM 7.2): one that does not start with a
/// colon is ignored, one that does is a pseudo-element selector, `None` when it is not one.
/// The CSS 2 pseudo-elements also take one colon.
fn pseudo_element(argument: &str) -> Option<Option<String>> {
    if !argument.starts_with(':') {
        return Some(None);
    }
    let mut argument = argument.to_owned();
    argument.make_ascii_lowercase();
    let name = match argument.strip_prefix("::") {
        Some(name) => name,
        None => argument
            .strip_prefix(':')
            .filter(|name| matches!(*name, "before" | "after" | "first-line" | "first-letter"))?,
    };
    const PSEUDO_ELEMENTS: &[&str] = &[
        "before",
        "after",
        "marker",
        "first-line",
        "first-letter",
        "placeholder",
        "selection",
        "backdrop",
        "file-selector-button",
    ];
    PSEUDO_ELEMENTS.contains(&name).then(|| Some(name.to_owned()))
}

/// `getComputedStyle(element, pseudoElt)` (CSSOM 7.2): a new computed style of `element`.
pub(crate) fn get_computed_style<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let element = args.get(0);
    let element = s
        .as_object(element)
        .and_then(|object| s.unwrap::<crate::Element>(object))
        .map(crate::node::NodeData::id);
    let Some(element) = element else {
        return Err(not_an_element::<R>(s));
    };
    let pseudo = args.get(1);
    let pseudo = if matches!(s.kind(pseudo), ValueKind::Undefined | ValueKind::Null) {
        Some(None)
    } else {
        let pseudo = s.to_string(pseudo)?;
        pseudo_element(&pseudo)
    };
    let data = CSSStyleDeclarationData {
        element,
        computed: Some(Computed { pseudo }),
    };
    Ok(s.new_instance::<CSSStyleDeclaration>(data)?.into())
}

fn not_an_element<'s, R: Runtime>(s: &mut R::Scope<'s>) -> Thrown {
    let message = "getComputedStyle: parameter 1 is not of type 'Element'";
    s.throw_error(ErrorKind::TypeError, message)
}

/// A property name as the block holds it: ASCII lower case, except a custom property's.
fn property_name(name: &str) -> String {
    let mut name = name.to_owned();
    if !name.starts_with("--") {
        name.make_ascii_lowercase();
    }
    name
}

fn find<'d>(declarations: &'d [Declaration], name: &str) -> Option<&'d Declaration> {
    declarations.iter().find(|d| d.name == name)
}

/// The block of the `style` attribute, one declaration per property: of two, the last wins
/// and keeps its place, unless only the first is important (CSSOM 6.7.1).
fn declarations<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &CSSStyleDeclarationData) -> JsResult<Vec<Declaration>> {
    let parsed = read::<R, _>(s, |doc| {
        doc.get_attribute(this.element, &DomString::from("style"))
            .map(|style| parse(&style.to_string_lossy()))
            .unwrap_or_default()
    })?;
    let mut block: Vec<Declaration> = Vec::with_capacity(parsed.len());
    for declaration in parsed {
        // an important declaration is not replaced by a later one that is not
        if block
            .iter()
            .any(|d| d.name == declaration.name && d.important && !declaration.important)
        {
            continue;
        }
        block.retain(|d| d.name != declaration.name);
        block.push(declaration);
    }
    Ok(block)
}

fn store<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    this: &CSSStyleDeclarationData,
    declarations: &[Declaration],
) -> JsResult<()> {
    let text = serialize(declarations);
    change::<R, _>(s, |doc| {
        doc.set_attribute(this.element, &DomString::from("style"), DomString::from(text))
    })
}

/// Removes every declaration of `name`; the value of the last one, `""` when there was none.
fn remove<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &CSSStyleDeclarationData, name: &str) -> JsResult<String> {
    let mut declarations = declarations::<R>(s, this)?;
    let Some(previous) = find(&declarations, name).map(|d| d.value.clone()) else {
        return Ok(String::new());
    };
    declarations.retain(|d| d.name != name);
    store::<R>(s, this, &declarations)?;
    Ok(previous)
}

/// "Serialize a CSS declaration block" (CSSOM 6.7.2), each declaration as written.
fn serialize(declarations: &[Declaration]) -> String {
    let mut text = String::new();
    for declaration in declarations {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&declaration.name);
        text.push_str(": ");
        text.push_str(&declaration.value);
        if declaration.important {
            text.push_str(" !important");
        }
        text.push(';');
    }
    text
}

/// The declarations of a block, in order: split on the `;` that are not inside a string, a
/// bracket or a comment, each at its first `:`. One without a name or a value is dropped, as
/// the CSS parser drops it.
fn parse(block: &str) -> Vec<Declaration> {
    scan(block).0
}

/// [`parse`], and whether the block ends inside a string or a bracket, or on an escape.
fn scan(block: &str) -> (Vec<Declaration>, bool) {
    let mut declarations = Vec::new();
    let mut escape_open = false;
    let mut current = String::new();
    let mut depth = 0u32;
    let mut quote = None;
    let mut chars = block.chars().peekable();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (_, '\\') => {
                current.push(ch);
                match chars.next() {
                    Some(escaped) => current.push(escaped),
                    None => escape_open = true,
                }
                continue;
            }
            (Some(open), _) if ch == open => quote = None,
            (Some(_), _) => {}
            (None, '/') if chars.peek() == Some(&'*') => {
                // a comment is dropped, up to its end; a space keeps the tokens on either side apart
                chars.next();
                current.push(' ');
                let mut previous = '\0';
                for inner in chars.by_ref() {
                    if previous == '*' && inner == '/' {
                        break;
                    }
                    previous = inner;
                }
                continue;
            }
            (None, '"' | '\'') => quote = Some(ch),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth = depth.saturating_sub(1),
            (None, ';') if depth == 0 => {
                declarations.extend(declaration(&current));
                current.clear();
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    declarations.extend(declaration(&current));
    (declarations, escape_open || quote.is_some() || depth > 0)
}

fn declaration(text: &str) -> Option<Declaration> {
    let (name, value) = text.split_once(':')?;
    let name = name.trim();
    let mut value = value.trim();
    let mut important = false;
    if let Some(at) = value.rfind('!') {
        if value[at + 1..].trim().eq_ignore_ascii_case("important") {
            important = true;
            value = value[..at].trim_end();
        }
    }
    if name.is_empty() || value.is_empty() {
        return None;
    }
    Some(Declaration {
        name: property_name(name),
        value: value.to_owned(),
        important,
    })
}

#[cfg(test)]
mod tests {
    use super::{parse, serialize, Declaration};

    fn declaration(name: &str, value: &str, important: bool) -> Declaration {
        Declaration {
            name: name.to_owned(),
            value: value.to_owned(),
            important,
        }
    }

    #[test]
    fn a_block_splits_on_the_semicolons_between_declarations() {
        assert_eq!(
            parse("COLOR: red;width:10px !IMPORTANT ; ; --My-Var: a"),
            vec![
                declaration("color", "red", false),
                declaration("width", "10px", true),
                declaration("--My-Var", "a", false),
            ]
        );
    }

    #[test]
    fn a_semicolon_in_a_string_a_bracket_or_a_comment_ends_nothing() {
        assert_eq!(
            parse("content: \"a;b\"; background: url(a;b) /* x; */; color: red"),
            vec![
                declaration("content", "\"a;b\"", false),
                declaration("background", "url(a;b)", false),
                declaration("color", "red", false),
            ]
        );
    }

    #[test]
    fn a_block_serializes_with_a_semicolon_after_each_declaration() {
        let block = [declaration("color", "red", false), declaration("width", "0", true)];
        assert_eq!(serialize(&block), "color: red; width: 0 !important;");
        assert_eq!(serialize(&[]), "");
    }
}
