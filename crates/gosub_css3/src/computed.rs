//! Computed values as `getComputedStyle` reports them (CSSOM 7.2), read off the map the cascade
//! resolved for an element, each value computed.

use crate::matcher::property_definitions::get_css_definitions;
use crate::matcher::property_ids::PropertyId;
use crate::matcher::styling::CssProperties;
use crate::stylesheet::CssValue;

/// The computed value of `name` for `map`, the element's own resolved cascade.
///
/// Three questions in order, which is what a computed value is: what this element's cascade
/// settled, else what it inherits for a property that inherits, else the property's initial
/// value. The map answers the middle one itself - it carries the chain of what its ancestors
/// handed down - so nothing here has to walk the tree.
///
/// `None` for a map is an answer as well: an element the cascade has nothing for, and a
/// pseudo-element that generates no box, both report the initial value, the way a browser does
/// for an element no rule has touched.
pub fn value_of(map: Option<&CssProperties>, name: &str) -> Option<String> {
    // Blockification (css-display-3 2.7): an absolutely positioned or floated element's
    // computed `display` is the block-level form of what it specified.
    let blockify = name == "display" && {
        let position = value_of(map, "position").unwrap_or_default();
        let float = value_of(map, "float").unwrap_or_default();
        matches!(position.as_str(), "absolute" | "fixed") || matches!(float.as_str(), "left" | "right")
    };
    let finish = |values: Vec<CssValue>| -> String {
        let values = if blockify {
            crate::matcher::property_definitions::blockified_display(values)
        } else {
            values
        };
        CssValue::from_vec(values).to_string()
    };
    // Serialized in canonical form where the grammar knows one (`block flow` reads as `block`);
    // a computed value the grammar does not match, such as one already resolved past the
    // specified syntax, serializes as it is.
    let serialize = |computed: &CssValue| -> String {
        get_css_definitions()
            .find_property(name)
            .and_then(|definition| definition.canonical(computed.to_slice()))
            .map_or_else(|| computed.to_string(), finish)
    };

    if let Some((map, id)) = map.zip(PropertyId::from_name(name)) {
        // A declared value is the answer even when it is `none`: `display: none` is a value,
        // not an absence.
        if let Some(property) = map.get_id(id) {
            if !property.declared.is_empty() {
                let value = serialize(&property.computed);
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
        // Only a property that inherits by default may take its value from an ancestor, and
        // the map knows which ancestor settled it. The test has to be here: what the map hands
        // down carries the non-inheriting values too, because `inherit` and `unset` name them,
        // and reading one of those as an inherited value would give a `<div>` its parent's
        // width.
        if id.inherited() {
            if let Some(inherited) = map.inherited_value(id) {
                let value = serialize(inherited);
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }

    // Nothing declared anywhere: the property's initial value, which is what a browser reports
    // for an element no rule has touched. `font-size` is the one whose initial value is a
    // keyword that computes to a length (css-fonts-4 3.5): the cascade turns a declared
    // `medium` into `16px`, and an element nobody declared it on has to read the same.
    if name == "font-size" {
        return Some("16px".to_string());
    }
    let definition = get_css_definitions().find_property(name)?;
    definition
        .has_initial_value()
        .then(|| finish(definition.initial_value().into_vec()))
}

/// The value of custom property `name` (`--x`) in scope for `map`, as the cascade keeps it
/// (parsed: `#f00` reads `rgb(255, 0, 0)`, where CSS says as written); `None` for one
/// not in scope.
pub fn custom_value(map: Option<&CssProperties>, name: &str) -> Option<String> {
    let map = map?;
    map.custom_local
        .iter()
        .find(|(local, _)| local == name)
        .map(|(_, value)| value)
        .or_else(|| map.custom.get(name))
        .map(|value| value.to_string().trim().to_owned())
}

/// The properties a computed style lists: every longhand the engine knows, in alphabetical
/// order, the prefixed ones last.
pub fn property_names() -> Vec<String> {
    let mut names: Vec<String> = get_css_definitions()
        .properties
        .iter()
        .filter(|(_, definition)| !definition.is_shorthand())
        .map(|(name, _)| name.clone())
        .collect();
    names.sort_by(|a, b| (a.starts_with('-'), a).cmp(&(b.starts_with('-'), b)));
    names
}

/// Whether property `name` inherits by default.
pub fn inherits(name: &str) -> bool {
    PropertyId::from_name(name).is_some_and(PropertyId::inherited)
}

/// `value`, the computed value of `name` for `map` as [`value_of`] gives it, with the keywords
/// that still stand for a value resolved the way browsers report them: a border width keyword
/// as its length (`0px` under a border style of `none` or `hidden`), `currentcolor` and the
/// system colours as a colour, a font weight keyword as its number.
pub fn resolve_keywords(map: Option<&CssProperties>, name: &str, value: String) -> String {
    if let Some(side) = name.strip_suffix("-width").filter(|side| {
        matches!(
            *side,
            "border-top" | "border-right" | "border-bottom" | "border-left" | "outline" | "column-rule"
        )
    }) {
        let style = value_of(map, &format!("{side}-style")).unwrap_or_default();
        if matches!(style.as_str(), "none" | "hidden") {
            return "0px".to_owned();
        }
        return match value.as_str() {
            "thin" => "1px".to_owned(),
            "medium" => "3px".to_owned(),
            "thick" => "5px".to_owned(),
            _ => value,
        };
    }
    if name == "font-weight" {
        return match value.as_str() {
            "normal" => "400".to_owned(),
            "bold" => "700".to_owned(),
            _ => value,
        };
    }
    if name == "color" || name.ends_with("-color") {
        return match value.as_str() {
            "currentcolor" | "auto" if name != "color" => {
                let color = value_of(map, "color").unwrap_or_default();
                resolve_keywords(map, "color", color)
            }
            "canvastext" => "rgb(0, 0, 0)".to_owned(),
            "canvas" => "rgb(255, 255, 255)".to_owned(),
            "transparent" => "rgba(0, 0, 0, 0)".to_owned(),
            _ => value,
        };
    }
    value
}
