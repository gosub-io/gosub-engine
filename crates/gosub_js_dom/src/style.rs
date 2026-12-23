//! `CSSStyleDeclaration` (CSSOM 6.7) as `element.style`: the declarations of the element's
//! `style` attribute; and as what `getComputedStyle` gives, the element's computed values.
//!
//! The attribute is the state. Each member splits it into declarations, and a change writes
//! the block back to it, where the cascade reads it. A value a script sets is parsed by
//! `gosub_css3` and checked against its property's grammar: one that does not match changes
//! nothing, and one that does is stored as the grammar serializes it (`#f00` as
//! `rgb(255, 0, 0)`). An attribute the page wrote is read as written.
//!
//! A shorthand is kept as set until a longhand under it is set or removed, and then gives way
//! to its longhands. `length`, `item()` and a longhand's value read the block with each
//! shorthand expanded, as a block holds longhands (CSSOM 6.6): after `style.gap = "1px 2px"`,
//! `style.rowGap` is `1px`. A shorthand whose longhands were set one by one reads `""`.
//!
//! A computed style reads each value from the layout the host lent (`LayoutQuery`), so it
//! follows the document as scripts change it, and throws a `NoModificationAllowedError` on
//! every change.

use std::cell::RefCell;

use gosub_css3::matcher::property_definitions::get_css_definitions;
use gosub_css3::matcher::shorthands::{expand_shorthand, longhands_of};
use gosub_css3::stylesheet::CssValue;
use gosub_css3::Css3;
use gosub_interface::css3::CssOrigin;
use gosub_js::{Args, DomString, ErrorKind, JsResult, Runtime, Scope, Thrown, ValueKind};
use gosub_js_api::dom_exception::{self, ErrorName};
use gosub_js_macros::{interface, Trace};
use gosub_shared::config::ParserConfig;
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
        // a declaration gosub_css3 does not accept is dropped, as when the attribute is parsed
        let declarations: Vec<Declaration> = parse(&value.to_string_lossy())
            .into_iter()
            .filter_map(|d| {
                let value = canonical(&d.name, &d.value)?;
                Some(Declaration { value, ..d })
            })
            .collect();
        store::<R>(s, this, &declarations)
    }

    #[attribute(readonly)]
    fn length<'s, R: Runtime>(this: &CSSStyleDeclarationData, s: &mut R::Scope<'s>) -> JsResult<u32> {
        let count = match &this.computed {
            Some(computed) => computed_names::<R>(s, this.element, computed)?.len(),
            None => expand(&declarations::<R>(s, this)?).len(),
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
        let declarations = expand(&declarations::<R>(s, this)?);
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
        Ok(lookup(&declarations, &name).map(|d| d.value).unwrap_or_default())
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
        let important = lookup(&declarations, &name).is_some_and(|d| d.important);
        Ok(if important { "important" } else { "" }.to_owned())
    }

    /// An empty value removes the property. A priority other than `""` or `important`, a value
    /// that is not one declaration's (`red; width: 0`), or one the property's grammar does not
    /// match (`width: red`), changes nothing.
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
        let (parsed, open, _) = scan(&format!("{name}: {value}"));
        let [declaration] = parsed.as_slice() else {
            return Ok(());
        };
        if open {
            return Ok(());
        }
        if declaration.name != name || declaration.important {
            return Ok(());
        }
        let Some(value) = canonical(&name, &declaration.value) else {
            return Ok(());
        };
        let mut declarations = declarations::<R>(s, this)?;
        // a shorthand over this property gives way to its longhands, and what this property
        // stands for in full goes: `border` replaces an earlier `border-top-color`
        materialise(&mut declarations, &name);
        let mine = covered(&name);
        declarations.retain(|d| d.name == name || !covered(&d.name).iter().all(|l| mine.contains(l)));
        let new = Declaration { name, value, important };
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
/// `style['font-size']`): the CSSOM has one attribute per supported property, and these are the
/// ones `gosub_css3` has a definition for.
pub(crate) fn properties() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = get_css_definitions()
        .properties
        .keys()
        .map(String::as_str)
        .filter(|name| !name.starts_with("--"))
        .collect();
    names.sort_unstable();
    names
}

/// Defines an accessor on the prototype for each of [`properties`], under its CSS name, its
/// camel-case one and, for a `-webkit-` one, its webkit-case one, plus `cssFloat` for `float`
/// (CSSOM 6.7.1).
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
        if (css.startsWith('-webkit-')) define('webkit' + camel.slice(6), css);
    }
    // legacy name aliases (css-cascade-4): the prefixed name sets the unprefixed property,
    // also where gosub_css3 defines the prefixed one apart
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
pub(crate) fn property_name(name: &str) -> String {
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
    Ok(collapse(parsed))
}

/// One declaration per property: of two, the last wins and keeps its place, unless only the
/// first is important.
fn collapse(declarations: impl IntoIterator<Item = Declaration>) -> Vec<Declaration> {
    let mut block: Vec<Declaration> = Vec::new();
    for declaration in declarations {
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
    block
}

thread_local! {
    /// The last block [`expand`] expanded, by its serialization: a script that walks a block
    /// with `item()` and reads each value expands the same one each time.
    static EXPANDED: RefCell<Option<(String, Vec<Declaration>)>> = const { RefCell::new(None) };
}

/// The block with each shorthand replaced by the longhands it sets.
fn expand(declarations: &[Declaration]) -> Vec<Declaration> {
    let key = serialize(declarations);
    let cached = EXPANDED.with_borrow(|last| {
        last.as_ref()
            .filter(|(text, _)| *text == key)
            .map(|(_, expanded)| expanded.clone())
    });
    if let Some(expanded) = cached {
        return expanded;
    }
    let expanded = collapse(
        declarations
            .iter()
            .flat_map(|d| longhands(d).unwrap_or_else(|| vec![d.clone()])),
    );
    EXPANDED.set(Some((key, expanded.clone())));
    expanded
}

/// The declaration of `name`: a longhand from the expanded block, where a later shorthand wins
/// over it, and a shorthand as the block holds it. The block is only expanded when a shorthand
/// in it covers `name`.
fn lookup(declarations: &[Declaration], name: &str) -> Option<Declaration> {
    let under_a_shorthand = declarations
        .iter()
        .any(|d| d.name != name && covered(&d.name).iter().any(|l| l == name));
    if under_a_shorthand {
        if let Some(declaration) = find(&expand(declarations), name) {
            return Some(declaration.clone());
        }
        // a shorthand that waits for a var() is not expanded: its longhands have no value yet,
        // but its priority
        if let Some(shorthand) = declarations
            .iter()
            .rev()
            .find(|d| d.name != name && covered(&d.name).iter().any(|l| l == name))
        {
            return Some(Declaration {
                name: name.to_owned(),
                value: String::new(),
                important: shorthand.important,
            });
        }
    }
    find(declarations, name).cloned()
}

/// The longhands `name` stands for: its expansion for a shorthand, itself otherwise.
fn covered(name: &str) -> Vec<String> {
    let longhands = longhands_of(name);
    if longhands.is_empty() {
        vec![name.to_owned()]
    } else {
        longhands
    }
}

/// The longhand declarations shorthand `declaration` sets, with its priority. `None` for a
/// longhand, and for a shorthand gosub_css3 cannot expand into longhands that read back as
/// written (see [`canonical`]).
fn longhands(declaration: &Declaration) -> Option<Vec<Declaration>> {
    if longhands_of(&declaration.name).is_empty() {
        return None;
    }
    if escaped_outside_a_string(&declaration.value) {
        return None;
    }
    let value = parse_value(&declaration.name, &declaration.value)?;
    let longhands = expand_shorthand(&declaration.name, &value)?;
    longhands
        .into_iter()
        .map(|(name, value)| {
            Some(Declaration {
                value: serialized(&name, &value)?,
                name,
                important: declaration.important,
            })
        })
        .collect()
}

/// Replaces each shorthand whose longhands overlap `name`'s, other than `name` itself, by its
/// longhands, in place, and keeps one declaration per property: of `margin: 0; margin-top: 5px`
/// the `margin-top` that wins is the second.
fn materialise(declarations: &mut Vec<Declaration>, name: &str) {
    let mine = covered(name);
    let mut index = 0;
    while index < declarations.len() {
        let declaration = &declarations[index];
        let overlaps = declaration.name != name && covered(&declaration.name).iter().any(|l| mine.contains(l));
        if overlaps {
            if let Some(longhands) = longhands(declaration) {
                let count = longhands.len();
                declarations.splice(index..=index, longhands);
                index += count;
                continue;
            }
        }
        index += 1;
    }
    *declarations = collapse(std::mem::take(declarations));
}

/// `value` of property `name` as gosub_css3 serializes it, `None` when it is not a value of the
/// property. A custom property takes any value that parses, kept as written, and so does a value
/// with an escape outside a string: gosub_css3 writes an identifier without its escapes, so
/// `a\,b` (one font family) would come back as `a,b` (two). A string it writes back escaped.
fn canonical(name: &str, value: &str) -> Option<String> {
    let parsed = parse_value(name, value)?;
    if name.starts_with("--") || escaped_outside_a_string(value) {
        return Some(value.trim().to_owned());
    }
    Some(serialized(name, &parsed).unwrap_or_else(|| value.trim().to_owned()))
}

/// Whether `value` has a `\` that is not inside a quoted string.
fn escaped_outside_a_string(value: &str) -> bool {
    let mut quote = None;
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (None, '\\') => return true,
            (Some(_), '\\') => {
                chars.next();
            }
            (Some(open), _) if ch == open => quote = None,
            (None, '"' | '\'') => quote = Some(ch),
            _ => {}
        }
    }
    false
}

/// `value` as gosub_css3 serializes it, when that text reads back as one value of `name`; a
/// number past f64's range comes out as `inf`, which does not.
fn serialized(name: &str, value: &CssValue) -> Option<String> {
    let text = value.to_string();
    parse_value(name, &text).is_some().then_some(text)
}

/// `value` of property `name`, parsed by gosub_css3 and in the canonical form of the
/// property's grammar; `None` when the grammar does not match it, or `name` is no property
/// gosub_css3 knows.
///
/// The declaration is parsed as the only one of a rule, and must stay that: a value that closes
/// the rule (`10px} *{color: red`) or adds a declaration (`10px; color: red`) is refused, so it
/// cannot reach the attribute, where the cascade would read it as more than one declaration.
/// So is one with a bracket it leaves open or did not open, or a `;` outside them (`10px;`).
/// Errors are not ignored: the parser would drop junk after the value (`2px ?`) and keep the
/// rest.
pub(crate) fn parse_value(name: &str, value: &str) -> Option<CssValue> {
    let (_, open, separated) = scan(value);
    if open || separated {
        return None;
    }
    let config = ParserConfig {
        ignore_errors: false,
        ..Default::default()
    };
    let sheet = Css3::parse_str(&format!("*{{{name}:{value}}}"), config, CssOrigin::Author, "").ok()?;
    let [rule] = sheet.rules.as_slice() else {
        return None;
    };
    let [declaration] = rule.declarations().as_slice() else {
        return None;
    };
    if declaration.important || !declaration.property.as_str().eq_ignore_ascii_case(name) {
        return None;
    }
    if name.starts_with("--") {
        return Some((*declaration.value).clone());
    }
    let definition = get_css_definitions().find_property(name)?;
    definition
        .canonical(declaration.value.to_slice())
        .map(CssValue::from_vec)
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

/// Removes the declaration of `name`, and of the longhands it stands for; the value it had,
/// `""` when it had none.
fn remove<'s, R: Runtime>(s: &mut R::Scope<'s>, this: &CSSStyleDeclarationData, name: &str) -> JsResult<String> {
    let mut declarations = declarations::<R>(s, this)?;
    let previous = lookup(&declarations, name).map(|d| d.value);
    let mine = covered(name);
    // a shorthand split into its longhands has no declaration of its own left, but still takes
    // them along
    let under = |d: &Declaration| covered(&d.name).iter().any(|l| mine.contains(l));
    if previous.is_none() && !declarations.iter().any(under) {
        return Ok(String::new());
    }
    // a longhand taken out of a shorthand leaves the shorthand's other longhands; a shorthand
    // takes everything under it
    materialise(&mut declarations, name);
    declarations.retain(|d| !covered(&d.name).iter().all(|l| mine.contains(l)));
    store::<R>(s, this, &declarations)?;
    Ok(previous.unwrap_or_default())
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

/// [`parse`], whether the block ends inside a string or a bracket, or on an escape, or closes a
/// bracket it did not open, and whether it has a `;` outside them.
fn scan(block: &str) -> (Vec<Declaration>, bool, bool) {
    let mut declarations = Vec::new();
    let mut escape_open = false;
    let mut unmatched = false;
    let mut separated = false;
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
            (None, ')' | ']' | '}') => match depth.checked_sub(1) {
                Some(outer) => depth = outer,
                None => unmatched = true,
            },
            (None, ';') if depth == 0 => {
                separated = true;
                declarations.extend(declaration(&current));
                current.clear();
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    declarations.extend(declaration(&current));
    (
        declarations,
        escape_open || unmatched || quote.is_some() || depth > 0,
        separated,
    )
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
