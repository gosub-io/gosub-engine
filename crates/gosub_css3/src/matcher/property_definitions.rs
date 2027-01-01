use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;
use std::sync::LazyLock;

use crate::matcher::property_ids::{PropertyId, PROPERTY_COUNT};
use crate::matcher::shorthands::{FixList, Shorthands};
use crate::matcher::syntax::GroupCombinators::Juxtaposition;
use crate::matcher::syntax::{CssSyntax, GroupCombinators, RangeType, SyntaxComponent};
use crate::matcher::syntax_matcher::{CssSyntaxTree, NUMERIC_DATATYPES};
use crate::stylesheet::CssValue;

/// Terminal data types that have no expandable grammar and are matched directly by
/// the syntax matcher rather than resolved from a value definition. This holds only:
/// genuine token primitives (`length`, `number`, `angle`, …), types with dedicated
/// match logic (`named-color`, `system-color`, `color()`, `hex-color`, `alpha()`),
/// and a few legacy/niche types no data source defines. Every value type that *does*
/// have a grammar is resolved from the definitions (webref / MDN `syntaxes.json`), so
/// it must NOT be listed here.
const BUILTIN_DATA_TYPES: [&str; 41] = [
    "age",
    "angle",
    "custom-ident",
    "dashed-ident",
    "decibel",
    "flex",
    "frequency",
    "gender",
    "hex-color",
    "id",
    "ident",
    "image-1D",
    "integer",
    "length",
    "number",
    "named-color",
    "semitones",
    "system-color",
    "percentage",
    "string",
    "target-name",
    "time",
    "uri",
    "url-set",
    "url-token",
    "x",
    "y",
    "declaration-value",
    "number-token",
    "autospace",
    "dimension",
    "resolution",
    "url",
    // An alpha value is a numeric leaf (`<number> | <percentage>`) with no
    // expandable grammar; matched explicitly in syntax_matcher so it can't act as
    // a wildcard inside `<color-function>`.
    "alpha()",
    // Leaf datatypes that only appear inside function-argument grammars (attr(),
    // element(), calc-size(), dynamic-range-limit-mix(), @property `<syntax>`). No
    // data source (webref/MDN) defines them, so they are matched opaquely.
    "attr-name",
    "attr-unit",
    "dynamic-range-limit",
    "hash-token",
    "intrinsic-size-keyword",
    "syntax",
    "zero",
];

/// The short form of a `display` value (css-display-3 §2.7): the two-keyword forms serialize
/// as the single keyword that means the same. `block flow` is `block`, `inline flow-root` is
/// `inline-block`, `inline flex` is `inline-flex`; in a `list-item` form a `flow` and a
/// `block` are implied and left out. Anything else is returned as it came.
fn display_short_form(values: Vec<CssValue>) -> Vec<CssValue> {
    let words: Vec<&str> = values
        .iter()
        .map(|v| match v {
            CssValue::String(s) => s.as_str(),
            _ => "",
        })
        .collect();
    if words.iter().any(|w| w.is_empty()) {
        return values;
    }
    let keyword = |s: &str| CssValue::String(s.to_string());
    let one = |s: &str| vec![keyword(s)];

    if words.contains(&"list-item") {
        // `<display-outside>? && [ flow | flow-root ]? && list-item`, in grammar order.
        let kept: Vec<CssValue> = words
            .iter()
            .filter(|w| !matches!(**w, "flow" | "block"))
            .map(|w| keyword(w))
            .collect();
        return kept;
    }
    match words.as_slice() {
        ["flow"] => one("block"),
        [outside, "flow"] => one(outside),
        ["block", inside @ ("flow-root" | "flex" | "grid" | "table")] => one(inside),
        ["inline", "flow-root"] => one("inline-block"),
        ["inline", "flex"] => one("inline-flex"),
        ["inline", "grid"] => one("inline-grid"),
        ["inline", "table"] => one("inline-table"),
        ["inline", "ruby"] => one("ruby"),
        _ => values,
    }
}

/// The short form of a `font` value (css-fonts-4 §3.9, CSSOM): the optional style, variant,
/// weight and width pieces are left out when they are `normal`, and so is a `/ normal`
/// line-height. The pieces arrive in grammar order already - style, variant, weight, width,
/// size, line-height, family - which is the canonical order.
fn font_short_form(values: Vec<CssValue>) -> Vec<CssValue> {
    let is_normal = |v: &CssValue| matches!(v, CssValue::String(s) if s.eq_ignore_ascii_case("normal"));
    let is_slash = |v: &CssValue| matches!(v, CssValue::Delim(s) if s == "/");
    let is_size = |v: &CssValue| match v {
        CssValue::Unit(..) | CssValue::Percentage(_) | CssValue::Zero | CssValue::Function(..) => true,
        CssValue::String(s) => matches!(
            s.as_str(),
            "xx-small"
                | "x-small"
                | "small"
                | "medium"
                | "large"
                | "x-large"
                | "xx-large"
                | "xxx-large"
                | "larger"
                | "smaller"
        ),
        _ => false,
    };
    // A system font (`font: menu`) is one keyword and has no pieces to drop.
    let Some(size) = values.iter().position(is_size) else {
        return values;
    };
    let mut out: Vec<CssValue> = values[..size].iter().filter(|v| !is_normal(v)).cloned().collect();
    out.push(values[size].clone());
    let mut rest = &values[size + 1..];
    if let [slash, line_height, after @ ..] = rest {
        if is_slash(slash) {
            if !is_normal(line_height) {
                out.push(slash.clone());
                out.push(line_height.clone());
            }
            rest = after;
        }
    }
    out.extend(rest.iter().cloned());
    out
}

/// Whether `text` can be written as an identifier as it is, with no escape: a letter, `_` or a
/// non-ASCII code point first (or `-` and then one of those), name code points after.
fn is_plain_ident(text: &str) -> bool {
    let start = |c: char| c.is_ascii_alphabetic() || c == '_' || !c.is_ascii();
    let name = |c: char| start(c) || c.is_ascii_digit() || c == '-';
    let rest = text.strip_prefix('-').unwrap_or(text);
    rest.chars().next().is_some_and(start) && rest.chars().all(name)
}

/// The CSS-wide keywords and `default`, which no `<custom-ident>` may be (css-values-4 §4.2).
fn is_reserved_ident(word: &str) -> bool {
    ["initial", "inherit", "unset", "revert", "revert-layer", "default"]
        .iter()
        .any(|reserved| word.eq_ignore_ascii_case(reserved))
}

/// `animation-name`: a `<keyframes-name>` string serializes as an identifier unless it is a keyword
/// the identifier may not be (css-animations-1 §3), so `"something"` is `something` and `"none"`
/// stays a string. Only a name that needs no escape is written as one; the rest stay strings,
/// which read back as the same name.
fn keyframes_name_form(values: Vec<CssValue>) -> Vec<CssValue> {
    values
        .into_iter()
        .map(|value| match value {
            CssValue::QuotedString(name)
                if is_plain_ident(&name) && !is_reserved_ident(&name) && !name.eq_ignore_ascii_case("none") =>
            {
                CssValue::String(name)
            }
            other => other,
        })
        .collect()
}

/// `font-family`: a quoted family name that a sequence of identifiers spells the same serializes
/// as that sequence (css-fonts-4 §2.1: the identifiers joined by single spaces are the name). A
/// name with a generic family or a CSS-wide keyword in it stays quoted, since unquoted it would
/// mean that keyword.
fn family_name_form(values: Vec<CssValue>) -> Vec<CssValue> {
    const GENERIC: [&str; 13] = [
        "serif",
        "sans-serif",
        "monospace",
        "cursive",
        "fantasy",
        "system-ui",
        "ui-serif",
        "ui-sans-serif",
        "ui-monospace",
        "ui-rounded",
        "math",
        "emoji",
        "fangsong",
    ];
    let mut out = Vec::with_capacity(values.len());
    for value in values {
        let CssValue::QuotedString(name) = &value else {
            out.push(value);
            continue;
        };
        let words: Vec<&str> = name.split(' ').collect();
        let spelled = words.iter().all(|word| {
            is_plain_ident(word)
                && !is_reserved_ident(word)
                && !GENERIC.iter().any(|generic| word.eq_ignore_ascii_case(generic))
        });
        if spelled {
            out.extend(words.iter().map(|word| CssValue::String((*word).to_string())));
        } else {
            out.push(value);
        }
    }
    out
}

/// The cells of one `grid-template-areas` row, or `None` when the row holds a trash token
/// (css-grid-2 §7.3): a name is a run of name code points, a null cell a run of `.`.
fn grid_area_cells(row: &str) -> Option<usize> {
    let name = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii();
    let mut chars = row.chars().peekable();
    let mut cells = 0;
    while let Some(c) = chars.next() {
        if c.is_ascii_whitespace() {
            continue;
        }
        let same: &dyn Fn(char) -> bool = if c == '.' {
            &|c| c == '.'
        } else if name(c) {
            &name
        } else {
            return None;
        };
        while chars.next_if(|&c| same(c)).is_some() {}
        cells += 1;
    }
    Some(cells)
}

/// What a property's grammar cannot say about the strings in it, and without which the
/// declaration is invalid. A value still holding a `var()` waits for substitution, as it does
/// for the grammar.
fn strings_are_valid(property: &str, input: &[CssValue]) -> bool {
    if crate::matcher::syntax_matcher::contains_substitution(input) {
        return true;
    }
    let mut strings = input.iter().filter_map(|value| match value {
        CssValue::QuotedString(text) => Some(text.as_str()),
        _ => None,
    });
    match property {
        // The string form of a `<keyframes-name>` excludes the empty string (css-animations-1 §3).
        "animation-name" => strings.all(|name| !name.is_empty()),
        // An OpenType language system tag, padded to four characters with spaces when shorter
        // (css-fonts-4 §6.13). A tag's characters are U+0020-U+007E, as for a feature tag;
        // an empty string is no tag.
        "font-language-override" => {
            strings.all(|tag| (1..=4).contains(&tag.len()) && tag.chars().all(|c| (' '..='~').contains(&c)))
        }
        // Every row holds at least one cell, and all rows the same number (css-grid-2 §7.3).
        "grid-template-areas" => {
            let mut columns = None;
            strings.all(|row| match grid_area_cells(row) {
                Some(cells) if cells > 0 => *columns.get_or_insert(cells) == cells,
                _ => false,
            })
        }
        _ => true,
    }
}

/// The `display` an element computes to when it is blockified (css-display-3 §2.7): absolutely
/// positioned, floated, or the root. An inline-level outer display becomes block-level and the
/// inner display is kept, in the short form: `inline-block` and `inline` become `block`,
/// `inline-table` becomes `table`, `inline flex` becomes `flex`. `display` is expected in its
/// short form already; anything not inline-level comes back unchanged.
#[must_use]
pub fn blockified_display(display: Vec<CssValue>) -> Vec<CssValue> {
    let words: Vec<&str> = display
        .iter()
        .map(|v| match v {
            CssValue::String(s) => s.as_str(),
            _ => "",
        })
        .collect();
    let keyword = |s: &str| CssValue::String(s.to_string());
    match words.as_slice() {
        ["inline" | "inline-block" | "run-in"] => vec![keyword("block")],
        ["inline-table"] => vec![keyword("table")],
        ["inline-flex"] => vec![keyword("flex")],
        ["inline-grid"] => vec![keyword("grid")],
        // `ruby` is `inline ruby`; blockified it is `block ruby`.
        ["ruby"] => vec![keyword("block"), keyword("ruby")],
        // A layout-internal box type has no block-level counterpart and becomes `block`.
        ["table-row-group"
        | "table-header-group"
        | "table-footer-group"
        | "table-row"
        | "table-cell"
        | "table-column-group"
        | "table-column"
        | "table-caption"
        | "ruby-base"
        | "ruby-text"
        | "ruby-base-container"
        | "ruby-text-container"] => vec![keyword("block")],
        // `inline list-item`, `inline flow-root list-item`, `run-in list-item`: the outer
        // display becomes block, which the short form leaves implied.
        [outside, rest @ ..] if matches!(*outside, "inline" | "run-in") && rest.contains(&"list-item") => {
            rest.iter().map(|w| keyword(w)).collect()
        }
        _ => display,
    }
}

/// Pushes `range` onto the numeric builtin leaves of `component` that do not already
/// carry a range. Used to propagate a range written on a value-type reference (e.g.
/// `<length-percentage [0,∞]>`) into the leaves of its resolved grammar, which have no
/// range of their own. Nested functions are left alone: a range on the reference does
/// not constrain arbitrary arguments of a function inside the resolved grammar.
fn apply_range(component: &mut SyntaxComponent, range: RangeType) {
    match component {
        SyntaxComponent::Builtin { range: existing, .. } if existing.is_empty() => {
            *existing = range;
        }
        SyntaxComponent::Group { components, .. } => {
            // A range on a reference (`<length [0,∞]>`) constrains the leaves of *this* use of
            // the type, so the shared subtree is copied before it is written to.
            for inner in Arc::make_mut(components) {
                apply_range(inner, range);
            }
        }
        _ => {}
    }
}

/// A CSS property definition including its type and initial value and optional expanded values if it's a shorthand property
#[derive(Debug, Clone)]
pub struct PropertyDefinition {
    /// Name of the property (ie: color, background etc)
    pub name: String,
    /// List of expanded (computed) properties if this property is a shorthand property
    pub computed: Vec<String>,
    /// Syntax tree of the property. This is a tree that describes the valid values for this property.
    pub syntax: CssSyntaxTree,
    /// True when the property inherits from parent nodes if not set
    pub inherited: bool,
    /// Initial value of the property, if any
    pub initial_value: Option<CssValue>,
    // True when this element is resolved
    pub resolved: bool,
    /// Shorthand resolver, used to expand computed values
    pub shorthands: Option<Shorthands>,
}

impl PropertyDefinition {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn expanded_properties(&self) -> Vec<String> {
        self.computed.clone()
    }

    #[must_use]
    pub fn syntax(&self) -> &CssSyntaxTree {
        &self.syntax
    }

    #[must_use]
    pub fn inherited(&self) -> bool {
        self.inherited
    }

    /// Returns true when this definition has an initial value
    #[must_use]
    pub fn has_initial_value(&self) -> bool {
        self.initial_value.is_some()
    }

    /// Returns the initial value
    #[must_use]
    pub fn initial_value(&self) -> CssValue {
        self.initial_value.clone().unwrap_or(CssValue::None)
    }

    /// Matches a list of values against the current definition
    #[must_use]
    pub fn matches(&self, input: &[CssValue]) -> bool {
        self.syntax.matches(input) && strings_are_valid(&self.name, input)
    }

    /// The canonical form of `input` for this property, or `None` when it is not a valid value;
    /// see [`CssSyntaxTree::canonical`]. A property whose spec defines a shorter serialization
    /// than its grammar produces gets it here: `display` (css-display-3 §2.7), and the strings of
    /// `animation-name` and `font-family` that an identifier spells the same.
    #[must_use]
    pub fn canonical(&self, input: &[CssValue]) -> Option<Vec<CssValue>> {
        if !strings_are_valid(&self.name, input) {
            return None;
        }
        let values = self.syntax.canonical(input)?;
        Some(match self.name.as_str() {
            "display" => display_short_form(values),
            "font" => font_short_form(values),
            "animation-name" => keyframes_name_form(values),
            "font-family" => family_name_form(values),
            _ => values,
        })
    }

    /// Matches `input` against this definition and, for a shorthand, records the longhands it
    /// expands to in `fix_list`.
    ///
    /// On a failed match the fix list is left exactly as it was. The resolver records a longhand
    /// the moment its piece of the grammar completes, and only a branch abandoned *before* that
    /// point is undone by its snapshot - so `border: 1px solid banana` used to leave
    /// `border-width: 1px` and `border-style: solid` behind after the declaration as a whole was
    /// rejected, and they reached the element as if the author had written them.
    pub fn matches_and_shorthands(&self, input: &[CssValue], fix_list: &mut FixList) -> bool {
        if !strings_are_valid(&self.name, input) {
            return false;
        }
        let Some(shorthands) = &self.shorthands else {
            if !self.syntax.matches(input) {
                return false;
            }
            // No shape map, which for a shorthand means its longhands cannot be told apart by
            // grammar alone. The spec still says exactly what each value means, so the ones
            // that are placed by position are expanded from those rules instead of being left
            // to set nothing.
            if self.is_shorthand() {
                crate::matcher::shorthands::expand_by_hand(self.name(), input, fix_list);
            }
            return true;
        };

        let before = fix_list.clone();
        let resolver = shorthands.get_resolver(fix_list);
        if self.syntax.matches_and_shorthands(input, resolver) {
            return true;
        }
        *fix_list = before;
        false
    }

    #[must_use]
    pub fn is_shorthand(&self) -> bool {
        self.computed.len() > 1
    }

    /// Whether a percentage specified for this property computes to a plain number: the
    /// properties whose computed value is "the specified number, clamped to [0,1]" (`opacity`
    /// and its kin) take `50%` as `0.5`.
    #[must_use]
    pub fn percentage_is_number(&self) -> bool {
        self.computed
            .iter()
            .any(|rule| rule == "specifiedValueNumberClipped0To1" || rule == "specifiedValueClipped0To1")
    }

    /// Whether this property can take a `<color>` at all.
    ///
    /// A colour keyword is a keyword until something says otherwise: `red` is a colour on
    /// `background-color` and a line name on `grid-row-start`. Asking the grammar is what tells
    /// the two apart, and it only has to be asked once, when the computed value is worked out.
    #[must_use]
    pub fn takes_color(&self) -> bool {
        // `<color>` is inlined into the grammar when the definitions load, so there is no node
        // by that name left to look for. What the expansion always begins with is the hex form,
        // and nothing else in CSS takes one, so its presence marks a colour slot.
        fn walks(component: &SyntaxComponent) -> bool {
            match component {
                SyntaxComponent::Builtin { datatype, .. } => datatype == "hex-color",
                SyntaxComponent::Group { components, .. } => components.iter().any(walks),
                // A gradient keeps its colours inside its own arguments, so a property that
                // takes one has its colour slot a level further down than the groups.
                SyntaxComponent::Function { arguments, .. } => arguments.as_deref().is_some_and(walks),
                _ => false,
            }
        }
        self.syntax.components.iter().any(walks)
    }

    /// Whether this property can take a `<line-width>`, whose keywords compute to lengths.
    ///
    /// The type is inlined like `<color>` is, so this looks for what it expands to: a group
    /// offering `thin`, `medium` and `thick` together. Each of those alone means something else
    /// somewhere - `thin` on `scrollbar-width`, `medium` in `font-size`'s `<absolute-size>`.
    #[must_use]
    pub fn takes_line_width(&self) -> bool {
        fn is_keyword(component: &SyntaxComponent, word: &str) -> bool {
            matches!(component, SyntaxComponent::GenericKeyword { keyword, .. } if keyword == word)
        }
        fn walks(component: &SyntaxComponent) -> bool {
            match component {
                SyntaxComponent::Group { components, .. } => {
                    ["thin", "medium", "thick"]
                        .iter()
                        .all(|word| components.iter().any(|c| is_keyword(c, word)))
                        || components.iter().any(walks)
                }
                // `column-rule-width` has its widths inside `repeat()`.
                SyntaxComponent::Function { arguments, .. } => arguments.as_deref().is_some_and(walks),
                _ => false,
            }
        }
        self.syntax.components.iter().any(walks)
    }

    /// The range a computed value for this property has to lie in, if it has one.
    ///
    /// css-values-4 §10.12: a math function is *not* range-checked when it is parsed, because
    /// its result is not known then - `width: calc(-5px)` is a perfectly valid declaration. What
    /// the range does instead is clamp the result at computed-value time. So the same `[0,∞]`
    /// that rejects the literal `width: -5px` turns `calc(-5px)` into `0px` rather than throwing
    /// the declaration away.
    ///
    /// Two things can name the range, and they are not the same thing:
    ///
    /// * The **grammar**, for `<length-percentage [0,∞]>` and its kin. Read below.
    /// * The property's **computed-value line**, for the handful of properties whose range lives
    ///   in prose rather than in the syntax - `opacity` is `<number> | <percentage>` with no
    ///   bounds written on it at all, and css-color-4 says the computed value is "the specified
    ///   number, clamped to the range [0,1]". That one applies to every value, not only to math
    ///   results, which is why `opacity: 1.5` computes to `1`.
    #[must_use]
    pub fn computed_range(&self) -> Option<(Option<f64>, Option<f64>)> {
        // The prose rule is the property's own computed-value definition, so it wins over
        // anything the grammar happens to say.
        if self
            .computed
            .iter()
            .any(|rule| rule == "specifiedValueNumberClipped0To1" || rule == "specifiedValueClipped0To1")
        {
            return Some((Some(0.0), Some(1.0)));
        }

        let mut seen = false;
        let mut min: Option<f64> = None;
        let mut max: Option<f64> = None;

        for range in top_level_numeric_ranges(&self.syntax.components) {
            // The value matched *some* alternative and there is no record of which, so the
            // clamp has to be the widest any of them would allow. An arm with no bound at all
            // makes that side unbounded: `z-index: auto | <integer>` clamps nothing.
            let (arm_min, arm_max) = (range.min_bound(), range.max_bound());
            if seen {
                min = match (min, arm_min) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    _ => None,
                };
                max = match (max, arm_max) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
            } else {
                seen = true;
                min = arm_min;
                max = arm_max;
            }
        }

        (min.is_some() || max.is_some()).then_some((min, max))
    }
}

/// Whether the only number a property's value can be is an `<integer>`.
///
/// css-values-4 §10.9 has a math function in an `<integer>` slot *rounded* to the nearest
/// integer at computed-value time rather than rejected for not being one - `z-index: calc(1 / 2)`
/// is `1`. Descends through groups the way [`top_level_numeric_ranges`] does, and answers no when
/// a `<number>` or a dimension is among the alternatives: `line-height: <number> | <length> |
/// ...` must keep its `1.5`.
fn takes_integer(components: &[SyntaxComponent]) -> bool {
    fn kinds(components: &[SyntaxComponent], found: &mut Vec<String>) {
        for component in components {
            match component {
                SyntaxComponent::Group { components, .. } => kinds(components, found),
                // A function's arguments count too: `add(<integer>)` is an integer slot, and a
                // `<number>` inside a function would make the property's numbers ambiguous.
                SyntaxComponent::Function {
                    arguments: Some(arguments),
                    ..
                } => kinds(std::slice::from_ref(&**arguments), found),
                SyntaxComponent::Builtin { datatype, .. } | SyntaxComponent::Definition { datatype, .. }
                    if NUMERIC_DATATYPES.contains(&datatype.as_str()) && !found.contains(datatype) =>
                {
                    found.push(datatype.clone());
                }
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    kinds(components, &mut found);
    found.iter().any(|kind| kind == "integer") && found.iter().all(|kind| kind == "integer" || kind == "percentage")
}

/// The ranges written on the numeric alternatives a property's value can be.
///
/// Descends through groups, because `auto | <length-percentage [0,∞]> | min-content` is one
/// group of alternatives, and stops at a function, because the range on `fit-content(<length
/// [0,∞]>)`'s *argument* constrains the argument rather than the property.
fn top_level_numeric_ranges(components: &[SyntaxComponent]) -> Vec<RangeType> {
    let mut ranges = Vec::new();
    for component in components {
        match component {
            SyntaxComponent::Group { components, .. } => ranges.extend(top_level_numeric_ranges(components)),
            SyntaxComponent::Builtin { datatype, range, .. } | SyntaxComponent::Definition { datatype, range, .. }
                if NUMERIC_DATATYPES.contains(&datatype.as_str()) =>
            {
                ranges.push(*range);
            }
            _ => {}
        }
    }
    ranges
}

/// A syntax definition that can be used to resolve a property definition
#[derive(Debug, Clone)]
pub struct SyntaxDefinition {
    /// Actual syntax, as the definitions file writes it. Resolution reads this and never
    /// writes it back: the resolved form lives in [`CssDefinitions::shared_types`], so a type
    /// replaced through [`CssDefinitions::add_syntax`] can still be rebuilt from its own source.
    pub syntax: CssSyntaxTree,
    pub ty: SyntaxType,
}

/// Whether a value-definition entry named itself as a value type.
///
/// There used to be a third case, `Quoted`, for the `<'property'>` form. Nothing ever read it,
/// and nothing ever legitimately produced it either: the loader read each name through
/// `serde_json::Value::to_string`, which wraps it in JSON quotes, and mistook that quote for the
/// CSS one - so every *bare* name in the file was tagged `Quoted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntaxType {
    Definition,
    None,
}

/// A resolved property, together with the answers about it that the cascade would otherwise
/// work out again for every element it applies to.
///
/// [`PropertyDefinition::takes_color`], [`PropertyDefinition::takes_line_width`] and
/// [`PropertyDefinition::computed_range`] all read the resolved value grammar, which is a tree a
/// few hundred nodes deep for a property like `background-image`. None of the answers can change
/// once the definitions are loaded, so they are settled here instead - as is the initial value, which used to be cloned out of an `Option` on
/// every lookup.
#[derive(Debug, Clone)]
struct ResolvedProperty {
    definition: PropertyDefinition,
    /// Exactly what [`PropertyDefinition::initial_value`] answers.
    initial: CssValue,
    takes_color: bool,
    takes_line_width: bool,
    /// Whether an `<integer>` is the only number the grammar allows; see [`takes_integer`].
    takes_integer: bool,
    computed_range: Option<(Option<f64>, Option<f64>)>,
}

/// Defines a list of CSS properties and its syntax.
#[derive(Debug, Clone)]
pub struct CssDefinitions {
    /// Every resolved property, indexed by [`PropertyId::index`], so the cascade reaches a
    /// definition by array index rather than by hashing a name. A property with no id - `--*`,
    /// or anything a hand-built definition set names that the generated ids do not - is kept in
    /// a slot past the ids.
    resolved: Vec<Option<ResolvedProperty>>,
    /// Which slot of `resolved` each property name sits in. This is the name-keyed door, for
    /// the parser and the syntax matcher; the cascade uses the ids.
    resolved_at: HashMap<String, usize>,
    /// Where [`CssDefinitions::resolve`] accumulates its work, drained into `resolved` when the
    /// pass is done. Resolution is recursive and looks up what it has already resolved by name,
    /// which is why it is a map of its own rather than the table above.
    resolved_properties: HashMap<String, PropertyDefinition>,
    /// All defined properties
    pub properties: HashMap<String, PropertyDefinition>,
    /// List of syntax elements for resolving the properties
    pub syntax: HashMap<String, SyntaxDefinition>,
    /// Each named type's resolved components, shared by every reference to it.
    ///
    /// Resolution used to hand every reference its own deep copy, so `<color>` - referenced by
    /// dozens of properties, and by other types which are themselves referenced - was stored
    /// once per mention. The tree is immutable once resolved, so the copies were identical;
    /// this hands out one `Arc` instead, and the property trees become a DAG over the types.
    shared_types: HashMap<String, Arc<[SyntaxComponent]>>,
    /// Whether the builtin named types have been freed after the initial load.
    ///
    /// They are load-time scaffolding - resolution inlines them into the property trees and
    /// nothing reads them afterwards - but a caller that adds a property later and resolves
    /// again needs them back, so this records that they must be reloaded first.
    syntax_released: bool,
    /// Datatypes currently being resolved, used to break reference cycles in
    /// self-referential grammars (e.g. the calc() family). Transient during `resolve`.
    resolving: std::collections::HashSet<String>,
}

impl Default for CssDefinitions {
    fn default() -> Self {
        Self::new()
    }
}

impl CssDefinitions {
    #[must_use]
    pub fn new() -> Self {
        CssDefinitions {
            resolved: Vec::new(),
            resolved_at: HashMap::new(),
            resolved_properties: HashMap::new(),
            properties: HashMap::new(),
            syntax: HashMap::new(),
            shared_types: HashMap::new(),
            syntax_released: false,
            resolving: std::collections::HashSet::new(),
        }
    }

    /// Load the CSS definitions resource files
    pub fn load() {
        let _ = CSS_DEFINITIONS.len();
    }

    /// Add a new property definition
    pub fn add_property(&mut self, name: &str, property: PropertyDefinition) {
        self.properties.insert(name.to_string(), property);
    }

    /// Add a new syntax definition, replacing one of the same name.
    ///
    /// Anything already resolved through the previous definition is dropped: every named type
    /// in `shared_types` may have been built from the one being replaced, directly or through
    /// another type, and there is no cheap way to tell which. They are a cache of resolution
    /// and rebuild from the definitions on the next pass, so throwing them away is enough.
    pub fn add_syntax(&mut self, name: &str, syntax: SyntaxDefinition) {
        self.syntax.insert(name.to_string(), syntax);
        self.shared_types.clear();
    }

    /// Bring the builtin named types back if they were freed after the initial load.
    ///
    /// Entries the caller added themselves win: this fills in what is missing rather than
    /// replacing the map, so adding a type of your own and resolving behaves as it always did.
    pub(crate) fn reload_released_syntax(&mut self) {
        if !self.syntax_released {
            return;
        }
        let builtin: HashMap<String, SyntaxDefinition> = get_values();
        for (name, definition) in builtin {
            self.syntax.entry(name).or_insert(definition);
        }
        self.syntax_released = false;
    }

    /// Find a specific property by name. The name-keyed door into the definitions, for the
    /// parser and the syntax matcher; the cascade goes through [`CssDefinitions::definition`].
    #[must_use]
    pub fn find_property(&self, name: &str) -> Option<&PropertyDefinition> {
        self.entry_by_name(name).map(|entry| &entry.definition)
    }

    /// The definition of the property `id` names, when this set has one.
    #[must_use]
    pub fn definition(&self, id: PropertyId) -> Option<&PropertyDefinition> {
        self.entry(id).map(|entry| &entry.definition)
    }

    /// The initial value of the property `id` names, the same value
    /// [`PropertyDefinition::initial_value`] answers - worked out once when the definitions
    /// loaded rather than on every lookup.
    #[must_use]
    pub fn initial_value(&self, id: PropertyId) -> Option<CssValue> {
        self.entry(id).map(|entry| entry.initial.clone())
    }

    /// Whether the property `id` names can take a `<color>`; see
    /// [`PropertyDefinition::takes_color`].
    #[must_use]
    pub fn takes_color(&self, id: PropertyId) -> bool {
        self.entry(id).is_some_and(|entry| entry.takes_color)
    }

    /// Whether the property `id` names can take a `<line-width>`; see
    /// [`PropertyDefinition::takes_line_width`].
    #[must_use]
    pub fn takes_line_width(&self, id: PropertyId) -> bool {
        self.entry(id).is_some_and(|entry| entry.takes_line_width)
    }

    /// Whether an `<integer>` is the only number the property `id` names can be, so a math
    /// function's result is rounded to one at computed-value time; see [`takes_integer`].
    #[must_use]
    pub fn takes_integer(&self, id: PropertyId) -> bool {
        self.entry(id).is_some_and(|entry| entry.takes_integer)
    }

    /// The range a computed value for the property `id` names has to lie in; see
    /// [`PropertyDefinition::computed_range`].
    #[must_use]
    pub fn computed_range(&self, id: PropertyId) -> Option<(Option<f64>, Option<f64>)> {
        self.entry(id).and_then(|entry| entry.computed_range)
    }

    fn entry(&self, id: PropertyId) -> Option<&ResolvedProperty> {
        self.resolved.get(id.index())?.as_ref()
    }

    fn entry_by_name(&self, name: &str) -> Option<&ResolvedProperty> {
        let slot = *self.resolved_at.get(name)?;
        self.resolved.get(slot)?.as_ref()
    }

    /// Returns the length of the property definitions
    #[must_use]
    pub fn len(&self) -> usize {
        self.resolved_at.len()
    }

    /// Returns true when the properties definitions are empty
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.resolved_at.is_empty()
    }

    /// Resolves all elements in the definitions
    pub fn resolve(&mut self) {
        self.reload_released_syntax();
        // The named types resolved by the last pass. A caller may have replaced a definition
        // one of them was built from since, and this is the only place a resolved named type
        // is kept, so starting empty is what makes the pass read the definitions as they are
        // now - for the replaced type and for everything that reached it.
        self.shared_types.clear();
        let mut names = self.properties.keys().cloned().collect::<Vec<String>>();
        names.sort();

        for name in names {
            self.resolve_property(&name);
        }

        self.build_id_table();
    }

    /// Move what `resolve` produced into the id-indexed table, working out the per-property
    /// facts that never change while it goes.
    fn build_id_table(&mut self) {
        let mut resolved: Vec<Option<ResolvedProperty>> = Vec::with_capacity(PROPERTY_COUNT);
        resolved.resize_with(PROPERTY_COUNT, || None);
        let mut resolved_at = HashMap::with_capacity(self.resolved_properties.len());

        // Sorted, so the slots handed out past the ids do not depend on hash order.
        let mut names: Vec<String> = self.resolved_properties.keys().cloned().collect();
        names.sort();

        for name in names {
            let Some(definition) = self.resolved_properties.remove(&name) else {
                continue;
            };
            let slot = match PropertyId::from_name(&name) {
                Some(id) => id.index(),
                // No id: `--*`, or a name only a hand-built definition set knows. It still needs
                // a slot, just not one the cascade can reach.
                None => {
                    resolved.push(None);
                    resolved.len() - 1
                }
            };
            let entry = ResolvedProperty {
                initial: definition.initial_value(),
                takes_color: definition.takes_color(),
                takes_line_width: definition.takes_line_width(),
                takes_integer: takes_integer(&definition.syntax.components),
                computed_range: definition.computed_range(),
                definition,
            };
            resolved[slot] = Some(entry);
            resolved_at.insert(name, slot);
        }

        self.resolved = resolved;
        self.resolved_at = resolved_at;
    }

    /// Resolves a property definition (recursively)
    fn resolve_property(&mut self, name: &str) {
        if self.resolved_properties.contains_key(name) {
            // Property already resolved
            return;
        }

        // Resolve the element
        let Some(mut element) = self.properties.get(name).cloned() else {
            // Property not found to resolve
            return;
        };
        let mut resolved_components = vec![];
        for component in &element.syntax.components {
            let component = self.resolve_component(component, name);
            resolved_components.push(component);
        }

        element.syntax.components = resolved_components;
        element.resolved = true;
        self.resolved_properties.insert(name.to_string(), element);
    }

    /// Resolves a datatype against the property definitions (for property references and
    /// property-named datatypes). Returns None when no such property exists.
    fn resolve_property_reference(
        &mut self,
        datatype: &str,
        multipliers: &[crate::matcher::syntax::SyntaxComponentMultiplier],
    ) -> Option<SyntaxComponent> {
        // This datatype is not resolved yet.
        if !self.resolved_properties.contains_key(datatype) {
            if let Some(property_element) = self.properties.get(datatype) {
                let name = property_element.name.clone();
                self.resolve_property(name.as_str());
            }
        }

        let resolved_prop = self.resolved_properties.get(datatype)?;
        // If the resolved syntax is just a single element (be it a group, or a single
        // element), return that component.
        if resolved_prop.syntax.components.len() == 1 {
            let mut component = resolved_prop.syntax.components[0].clone();
            component.update_multipliers(multipliers.to_vec());
            return Some(component);
        }
        // Otherwise, we return a group with the components
        Some(SyntaxComponent::Group {
            components: resolved_prop.syntax.components.as_slice().into(),
            combinator: Juxtaposition,
            multipliers: multipliers.to_vec(),
        })
    }

    pub fn resolve_component(&mut self, component: &SyntaxComponent, prop_name: &str) -> SyntaxComponent {
        match component {
            SyntaxComponent::Definition {
                datatype,
                quoted,
                range,
                multipliers,
            } => {
                // A quoted reference (`<'name'>`) denotes a PROPERTY per the CSS value
                // definition syntax, so resolve it from the property grammar before
                // anything else - a same-named value type (e.g. the `<top>` used by
                // `<shape>`) must not shadow the property reference in `inset: <'top'>{1,4}`.
                if *quoted && datatype != prop_name {
                    if let Some(resolved) = self.resolve_property_reference(datatype, multipliers) {
                        return resolved;
                    }
                }

                // First step: Resolve by looking the definition up in the syntax defintions.
                if self.syntax.contains_key(datatype) {
                    // Cycle guard: if this datatype is already being resolved further up
                    // the stack, don't recurse into it again. Self-referential grammars
                    // (notably the calc() family, now reachable because function arguments
                    // are resolved) would otherwise recurse forever. Leaving the reference
                    // as an unresolved Definition is harmless: it only occurs at the
                    // recursive position of such grammars (e.g. calc(), whose arguments are
                    // kept as an opaque string and never matched against this grammar).
                    if self.resolving.contains(datatype) {
                        return component.clone();
                    }

                    // One `Arc` per named type, resolved once and handed to every reference.
                    // This is the only cache of the resolution: `self.syntax` keeps the grammar
                    // as it was written and is never resolved in place, so replacing a named
                    // type through `add_syntax` leaves nothing built from the old one behind -
                    // the types that referenced it rebuild from their own source too. It used
                    // to be resolved in place under a `resolved` flag, which could not be
                    // undone, because by then the source it would have to be rebuilt from had
                    // been overwritten by the result.
                    let shared = match self.shared_types.get(datatype) {
                        Some(shared) => Arc::clone(shared),
                        None => {
                            // Borrowed out rather than copied: resolving needs `&mut self`, and
                            // a copy of every named type's grammar alongside its resolved form
                            // is 525 trees the pass would hold twice. Nothing reads the entry
                            // while it is out - a reference to this datatype from inside its own
                            // resolution is the cycle the guard above answers, and it answers it
                            // from `resolving`, before looking at the grammar.
                            let mut source = CssSyntaxTree::new(Vec::new());
                            if let Some(entry) = self.syntax.get_mut(datatype) {
                                std::mem::swap(&mut entry.syntax, &mut source);
                            }

                            self.resolving.insert(datatype.clone());
                            let resolved = self.resolve_syntax(&source, prop_name);
                            self.resolving.remove(datatype);

                            if let Some(entry) = self.syntax.get_mut(datatype) {
                                entry.syntax = source;
                            }

                            let shared: Arc<[SyntaxComponent]> = resolved.components.as_slice().into();
                            self.shared_types.insert(datatype.clone(), Arc::clone(&shared));
                            shared
                        }
                    };

                    // A range written on the reference (e.g. `<length-percentage [0,∞]>`)
                    // constrains the numeric leaves of the resolved value type, which have
                    // no range of their own. Push it down so the leaves enforce it - and that
                    // belongs to this reference alone, so it takes a copy of its own.
                    let components = if range.is_empty() {
                        shared
                    } else {
                        let mut owned = shared.to_vec();
                        for component in &mut owned {
                            apply_range(component, *range);
                        }
                        owned.into()
                    };

                    return SyntaxComponent::Group {
                        components,
                        combinator: Juxtaposition,
                        multipliers: multipliers.clone(),
                    };
                }

                // Second step: check if the data type is a built-in datatype. Built-ins are
                // terminal value types (e.g. `<flex>` = an `fr` value) and must take
                // precedence over a same-named property: the property-reference form is the
                // quoted `<'flex'>`, whereas bare `<flex>` is the value type. Without this
                // ordering `<flex>` would resolve to the `flex` shorthand's grammar and an
                // `fr` track size (`grid-template-columns: 1fr`) would never match.
                if BUILTIN_DATA_TYPES.contains(&datatype.as_str()) {
                    return SyntaxComponent::Builtin {
                        datatype: datatype.clone(),
                        range: *range,
                        multipliers: multipliers.clone(),
                        percent_sibling: false,
                    };
                }

                // Third step: Resolve by looking the definition up in the properties

                // Don't resolve in properties when the datatype is the same as the
                // property name (for instance: inset-area)
                if datatype != prop_name {
                    if let Some(resolved) = self.resolve_property_reference(datatype, multipliers) {
                        return resolved;
                    }
                }

                // Nothing defines this datatype. That means the compiled-in definitions are
                // inconsistent - a stylesheet cannot reach here, since a datatype name only
                // ever comes from those files - so it is a bug in our own data rather than in
                // the page. It used to be a `panic!`, which answered a corrupt lookup table by
                // killing the browser.
                //
                // Leaving the reference unresolved is what the cycle guard above already does,
                // and the matcher handles it: `SyntaxComponent::Definition` matches nothing
                // (see `match_component_single`). So the property that named it stops matching
                // and every other property is unaffected, which is the smallest correct blast
                // radius for our own data being wrong.
                log::error!(
                    "Unknown datatype {datatype:?} in the definitions for {prop_name:?}; leaving it unresolved"
                );
                component.clone()
            }
            SyntaxComponent::Group {
                components,
                combinator,
                multipliers,
            } => {
                // Resolve this group and return a new group with resolved components
                let mut resolved_components = Vec::with_capacity(components.len());
                for component in components.iter() {
                    resolved_components.push(self.resolve_component(component, prop_name));
                }

                // `<length-percentage>` resolves to `[ <length> | <percentage> ]`, and that
                // group is the only place a `<length>` leaf can tell that a percentage may be
                // mixed into it: `width: min(1px, 10%)` is valid, `border-width: min(1px, 10%)`
                // is not, and the leaf being matched is `<length>` both times. Mark the numeric
                // leaves that have a `<percentage>` among their alternatives, here, where the
                // group is still in view.
                if *combinator == GroupCombinators::ExactlyOne
                    && resolved_components
                        .iter()
                        .any(|c| matches!(c, SyntaxComponent::Builtin { datatype, .. } if datatype == "percentage"))
                {
                    for component in &mut resolved_components {
                        if let SyntaxComponent::Builtin {
                            datatype,
                            percent_sibling,
                            ..
                        } = component
                        {
                            if NUMERIC_DATATYPES.contains(&datatype.as_str()) {
                                *percent_sibling = true;
                            }
                        }
                    }
                }

                SyntaxComponent::Group {
                    components: resolved_components.into(),
                    combinator: *combinator,
                    multipliers: multipliers.clone(),
                }
            }
            SyntaxComponent::Function {
                name,
                arguments,
                multipliers,
            } => {
                // Resolve the argument grammar too, otherwise it keeps unresolved
                // `<datatype>` definitions that the matcher cannot match against.
                SyntaxComponent::Function {
                    name: name.clone(),
                    arguments: arguments
                        .as_ref()
                        .map(|arg| Box::new(self.resolve_component(arg, prop_name))),
                    multipliers: multipliers.clone(),
                }
            }
            _ => {
                // This component does not need any resolving
                component.clone()
            }
        }
    }

    // Resolve all the components from a given syntax tree
    fn resolve_syntax(&mut self, syntax: &CssSyntaxTree, prop_name: &str) -> CssSyntaxTree {
        let mut resolved_components = vec![];

        for component in &syntax.components {
            resolved_components.push(self.resolve_component(component, prop_name));
        }

        CssSyntaxTree {
            components: resolved_components,
        }
    }
}

pub static CSS_DEFINITIONS: LazyLock<CssDefinitions, fn() -> CssDefinitions> = LazyLock::new(parse_definition_files);

#[cfg(feature = "unresolved_syntax")]
pub static CSS_VALUES: LazyLock<indexmap::IndexMap<String, SyntaxDefinition>> = LazyLock::new(get_values);
#[cfg(feature = "unresolved_syntax")]
pub static CSS_PROPERTIES: LazyLock<indexmap::IndexMap<String, PropertyDefinition>> = LazyLock::new(get_properties);

pub const DEFINITIONS_VALUES: &str = include_str!("../../resources/definitions/definitions_values.json");
pub const DEFINITIONS_PROPERTIES: &str = include_str!("../../resources/definitions/definitions_properties.json");

/// One entry of `definitions_values.json`: a named value type and its grammar.
#[derive(serde::Deserialize)]
struct RawSyntax {
    name: String,
    syntax: String,
}

/// One entry of `definitions_properties.json`.
#[derive(serde::Deserialize)]
struct RawProperty {
    name: String,
    syntax: String,
    computed: Vec<String>,
    inherited: bool,
    initial: RawInitial,
}

/// The `initial` key, which is a value for a longhand and a list of covered longhands for a
/// shorthand - `margin`'s reads `["margin-top", "margin-right", ...]`, which is not a value.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum RawInitial {
    Value(String),
    Longhands(#[expect(dead_code, reason = "a shorthand's longhand list is not a value")] Vec<String>),
}

/// Descriptions of an initial value rather than the value itself. The file uses these where the
/// spec says the initial value is prose, so there is nothing to parse.
const INITIAL_IS_PROSE: &[&str] = &[
    "seeProse",
    "dependsOnUserAgent",
    "noneButOverriddenInUserAgentCSS",
    "noPracticalInitialValue",
    "autoForSmartphoneBrowsersSupportingInflation",
    "zoomForTheTopLevelNoneForTheRest",
];

impl RawInitial {
    /// The value as the file writes it, or `None` where the file gives a shorthand's longhand
    /// list instead. This is what the generated id tables carry.
    #[cfg(test)]
    fn source(&self) -> Option<&str> {
        match self {
            RawInitial::Value(text) => Some(text),
            RawInitial::Longhands(_) => None,
        }
    }

    /// The initial value this describes for the property `name`, if it describes one at all.
    fn value(&self, name: &str) -> Option<CssValue> {
        if let Some((_, value)) = INITIAL_OVERRIDES.iter().find(|(property, _)| *property == name) {
            return Some(initial_token(value));
        }

        let RawInitial::Value(text) = self else {
            // A shorthand's initial is its longhand list; the longhands carry the values.
            return None;
        };

        if INITIAL_IS_PROSE.contains(&text.as_str()) {
            return None;
        }

        // `text-align`'s entry names CSS 2's initial value, which depended on the direction. CSS
        // Text 3 §6.1 made it `start`, which is the same thing in either direction. Without a
        // value, `text-align: initial` resolved to nothing and the element inherited instead -
        // which is how a quirks-mode table's `text-align: initial` still took a `<center>`'s.
        if text == "startOrNamelessValueIfLTRRightIfRTL" {
            return Some(CssValue::String("start".to_string()));
        }

        // A function (`snapInterval(0px, 100%)`, a Microsoft extension) is not a value this can
        // read token by token.
        if text.contains(['(', ',']) {
            return None;
        }
        // Several values (`0% 0%`, `50% 50% 0`) are the list the stylesheet parser would make.
        let tokens: Vec<CssValue> = text.split_whitespace().map(initial_token).collect();
        Some(CssValue::from_vec(tokens))
    }
}

/// Initial values the definitions data gets wrong or leaves to the UA, by property.
const INITIAL_OVERRIDES: [(&str, &str); 4] = [
    // "depends on user agent": the family the engine's typed style falls back to. Without a value
    // `font-family: initial` resolved to nothing and kept the parent's family.
    ("font-family", "serif"),
    // The data says `black`, a copy of `flood-color`'s; css-filter-effects-1 §15.5 says 1.
    ("flood-opacity", "1"),
    // The same copy of `stop-color`'s initial; SVG 2 §13.2.3 says 1.
    ("stop-opacity", "1"),
    // css-fill-stroke-3 makes `stroke` a shorthand and the data lists its longhands; the engine
    // reads it as SVG 2's longhand, whose initial is `none` (SVG 2 §13.2).
    ("stroke", "none"),
];

/// One token of an initial value, as the stylesheet parser would read it: a bare zero is its
/// own variant, which every `<length>`, `<time>` and `<angle>` grammar accepts.
fn initial_token(text: &str) -> CssValue {
    if text == "0" {
        return CssValue::Zero;
    }
    // A quoted initial (`-ms-filter`'s `""`) is a string. The data writes none with an escape.
    if let Some(string) = text.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        return CssValue::QuotedString(string.to_string());
    }
    CssValue::parse_str(text).unwrap_or_else(|_| CssValue::String(text.to_string()))
}

/// Read one of the compiled-in definition files, entry by entry.
///
/// Entries are deserialized individually so that one malformed record costs one datatype rather
/// than the whole table, which is how `parse_syntax_file` already treats a grammar it cannot
/// compile. A file that is not a JSON array at all does cost the table - but it still *returns*.
/// Both of these used to be `expect`, and a corrupt lookup table is a bug in our own compiled-in
/// data, never something a page can cause: answering it by aborting the browser turns a
/// degradation into an outage. With no definitions every property takes the unvalidated path in
/// `compute_properties` and pages still render.
fn load_definitions<T: serde::de::DeserializeOwned>(text: &str, file: &str) -> Vec<T> {
    let entries: Vec<serde_json::Value> = match serde_json::from_str(text) {
        Ok(entries) => entries,
        Err(e) => {
            log::error!("{file} is not a JSON array, so no definitions were loaded from it: {e}");
            return Vec::new();
        }
    };

    entries
        .into_iter()
        .filter_map(|entry| match serde_json::from_value(entry) {
            Ok(parsed) => Some(parsed),
            Err(e) => {
                log::error!("skipping a malformed entry in {file}: {e}");
                None
            }
        })
        .collect()
}

fn get_values<M: Map<String, SyntaxDefinition>>() -> M {
    parse_syntax_file(load_definitions(DEFINITIONS_VALUES, "definitions_values.json"))
}

fn get_properties<M: Map<String, PropertyDefinition>>() -> M {
    parse_property_file(load_definitions(DEFINITIONS_PROPERTIES, "definitions_properties.json"))
}

/// Parses the internal CSS definition file
fn parse_definition_files() -> CssDefinitions {
    // parse all syntax, so we can use them in the properties
    let syntax = get_values();

    // Parse property definitions
    let properties = get_properties();

    // Create definition structure, and resolve all definitions
    let mut definitions = CssDefinitions {
        resolved: Vec::new(),
        resolved_at: HashMap::new(),
        resolved_properties: HashMap::new(),
        properties,
        syntax,
        shared_types: HashMap::new(),
        syntax_released: false,
        resolving: std::collections::HashSet::new(),
    };

    definitions.index_shorthands();
    definitions.resolve();

    // Load-time scaffolding, freed now that it has done its work.
    //
    // `syntax` holds the named types (`<color>`, `<length-percentage>`, ...), each one resolved
    // in its own right, and resolution copies whatever a property references into that
    // property's tree. So by this point every reference has been inlined and nothing reads the
    // map again - `index_shorthands` and `resolve`, both above, are its only readers in the
    // engine. Keeping it cost 525 entries holding 164,000 grammar nodes for the life of the
    // process, against 0 reads. `resolving` is the cycle guard, empty here by construction.
    definitions.syntax = HashMap::new();
    definitions.shared_types = HashMap::new();
    definitions.syntax_released = true;
    definitions.resolving = std::collections::HashSet::new();

    definitions
}

/// Main function to return the definitions. This will automatically load the definition files
/// and caches them if needed.
#[must_use]
pub fn get_css_definitions() -> &'static CssDefinitions {
    &CSS_DEFINITIONS
}

#[cfg(feature = "unresolved_syntax")]
pub fn get_css_values() -> &'static indexmap::IndexMap<String, SyntaxDefinition> {
    &CSS_VALUES
}

#[cfg(feature = "unresolved_syntax")]
pub fn get_css_properties() -> &'static indexmap::IndexMap<String, PropertyDefinition> {
    &CSS_PROPERTIES
}

trait Map<K, V> {
    fn new() -> Self;

    fn insert(&mut self, key: K, value: V);

    fn get(&self, key: &K) -> Option<&V>;
}

impl<K: Eq + Hash, V> Map<K, V> for HashMap<K, V> {
    fn new() -> Self {
        HashMap::new()
    }

    fn insert(&mut self, key: K, value: V) {
        self.insert(key, value);
    }

    fn get(&self, key: &K) -> Option<&V> {
        HashMap::get(self, key)
    }
}

#[cfg(feature = "unresolved_syntax")]
impl<K: Eq + Hash, V> Map<K, V> for indexmap::IndexMap<K, V> {
    fn new() -> Self {
        indexmap::IndexMap::new()
    }

    fn insert(&mut self, key: K, value: V) {
        self.insert(key, value);
    }

    fn get(&self, key: &K) -> Option<&V> {
        indexmap::IndexMap::get(self, key)
    }
}

/// Parses a syntax JSON import file
/// Parses a syntax JSON import file
fn parse_syntax_file<M: Map<String, SyntaxDefinition>>(entries: Vec<RawSyntax>) -> M {
    let mut syntaxes = M::new();

    for entry in entries {
        if entry.syntax.is_empty() {
            continue;
        }
        let ast = match CssSyntax::new(&entry.syntax).compile() {
            Ok(ast) => ast,
            Err(e) => {
                // Type-definition compilation failures are expected for some advanced CSS
                // grammar constructs (e.g. structural `{ }` blocks in @keyframes, bare `)`
                // literals inside `[ ]` in <general-enclosed>). These types are not used
                // in property value matching anyway, so log at debug rather than warn.
                log::debug!("Could not compile syntax for syntax {:?}: {:?}", entry.name, e);
                continue;
            }
        };

        // `<length>` names a value type; `abs()` is a legacy per-property grammar fragment.
        // This used to read the name through `serde_json::Value::to_string`, which wraps it in
        // JSON quotes, so it stripped a `"` first and every bare name came out tagged
        // `SyntaxType::Quoted` - a type meant for the `<'property'>` form, which this file does
        // not contain. Nothing ever read that tag, so removing it changes nothing.
        let (name, ty) = match entry.name.strip_prefix('<') {
            Some(rest) => (
                rest.strip_suffix('>').unwrap_or(rest).to_string(),
                SyntaxType::Definition,
            ),
            None => (entry.name, SyntaxType::None),
        };

        // Genuine token primitives are matched directly by the syntax matcher.
        // Don't let a value definition of the same name shadow the builtin: MDN,
        // for instance, defines `integer` as `<number-token>`, which would make
        // `<integer>` accept any token and defeat validation.
        if BUILTIN_DATA_TYPES.contains(&name.as_str()) {
            continue;
        }

        // The definitions carry many names in BOTH forms: a bracketed value type
        // `<scale()>` (the modern spec grammar, from webref value types / MDN
        // syntaxes) and a bare `scale()` (a legacy per-property grammar fragment
        // from webref). Both strip to the same key, and the bare form sorts
        // last, so it silently shadowed the modern grammar (e.g. scale() lost
        // its css-transforms-2 percentage form). Prefer the bracketed
        // Definition-typed entry over any other form.
        if ty != SyntaxType::Definition {
            if let Some(existing) = syntaxes.get(&name) {
                if existing.ty == SyntaxType::Definition {
                    continue;
                }
            }
        }

        syntaxes.insert(name, SyntaxDefinition { syntax: ast, ty });
    }

    // Resolve all typedefs since we now have loaded them all
    // typedef_resolve_all(&mut typedefs);
    syntaxes
}

/// Parses the JSON input into a CSS property definitions structure
/// Parses the JSON input into a CSS property definitions structure
fn parse_property_file<M: Map<String, PropertyDefinition>>(entries: Vec<RawProperty>) -> M {
    let mut properties = M::new();

    for entry in entries {
        // A property whose grammar will not compile is skipped, with the name in the log so it
        // can be found. This used to `panic!`, which meant one unparseable line of a data file
        // took the whole browser with it.
        let syntax = match CssSyntax::new(&entry.syntax).compile() {
            Ok(syntax) => syntax,
            Err(e) => {
                log::error!(
                    "Could not compile the grammar for {:?} ({:?}), so the property is unvalidated: {e:?}",
                    entry.name,
                    entry.syntax
                );
                continue;
            }
        };

        let initial_value = entry.initial.value(&entry.name);
        properties.insert(
            entry.name.clone(),
            PropertyDefinition {
                name: entry.name,
                syntax,
                computed: entry.computed,
                initial_value,
                inherited: entry.inherited,
                resolved: false,
                shorthands: None,
            },
        );
    }

    properties
}

#[cfg(test)]
mod tests {
    /// A grid track list with line names (`[a] 1px [b c]`) is valid and serializes without
    /// spaces inside the brackets. The value parser used to reject `[` outright.
    #[test]
    fn grid_line_names_parse_and_serialize() {
        use super::get_css_definitions;
        use crate::stylesheet::CssValue;
        let canonical = |css: &str| {
            let sheet = crate::Css3::parse_str(
                &format!("x {{ grid-template-columns: {css} }}"),
                gosub_shared::config::ParserConfig::default(),
                gosub_interface::css3::CssOrigin::Author,
                "t",
            )
            .expect("parse");
            // An invalid declaration is dropped at conversion, before the grammar sees it.
            let declaration = sheet
                .rules
                .first()
                .and_then(|rule| rule.declarations().first().cloned())?;
            let values = declaration.value.to_slice().to_vec();
            let def = get_css_definitions()
                .find_property("grid-template-columns")
                .expect("defined");
            def.canonical(&values).map(|v| CssValue::from_vec(v).to_string())
        };
        assert_eq!(canonical("[a] 1px [b c] 2px").as_deref(), Some("[a] 1px [b c] 2px"));
        assert_eq!(canonical("[] 150px [] 1fr []").as_deref(), Some("[] 150px [] 1fr []"));
        assert_eq!(
            canonical("repeat(auto-fit, [three] minmax(max-content, 6em) [four])").as_deref(),
            Some("repeat(auto-fit, [three] minmax(max-content, 6em) [four])")
        );
        assert_eq!(canonical("[a"), None, "an unclosed bracket is not a track list");
    }

    /// css-fonts-4 §3.9: the `font` shorthand serializes without its `normal` pieces and without
    /// a `/ normal` line-height, in grammar order.
    #[test]
    fn font_serializes_in_its_short_form() {
        use super::get_css_definitions;
        use crate::stylesheet::CssValue;
        let canonical = |css: &str| {
            let sheet = crate::Css3::parse_str(
                &format!("x {{ font: {css} }}"),
                gosub_shared::config::ParserConfig::default(),
                gosub_interface::css3::CssOrigin::Author,
                "t",
            )
            .expect("parse");
            let values = sheet.rules[0].declarations()[0].value.to_slice().to_vec();
            let def = get_css_definitions().find_property("font").expect("font");
            CssValue::from_vec(def.canonical(&values).expect("valid")).to_string()
        };
        assert_eq!(canonical("normal medium/normal sans-serif"), "medium sans-serif");
        assert_eq!(
            canonical("900 italic normal medium/normal sans-serif"),
            "italic 900 medium sans-serif"
        );
        assert_eq!(
            canonical("small-caps bolder normal italic xx-large/1.2 monospace"),
            "italic small-caps bolder xx-large / 1.2 monospace"
        );
        assert_eq!(canonical("menu"), "menu");
    }

    /// css-display-3 §2.7: the two-keyword `display` forms serialize as their single-keyword
    /// equivalent, and blockification keeps the inner display in that short form.
    #[test]
    fn display_serializes_in_its_short_form_and_blockifies() {
        use super::{blockified_display, get_css_definitions};
        use crate::stylesheet::CssValue;
        let canonical = |css: &str| {
            let values: Vec<CssValue> = css.split(' ').map(|w| CssValue::String(w.to_string())).collect();
            let def = get_css_definitions().find_property("display").expect("display");
            CssValue::from_vec(def.canonical(&values).expect("valid")).to_string()
        };
        assert_eq!(canonical("flow"), "block");
        assert_eq!(canonical("flow block"), "block");
        assert_eq!(canonical("flow-root inline"), "inline-block");
        assert_eq!(canonical("inline flex"), "inline-flex");
        assert_eq!(canonical("block ruby"), "block ruby");
        assert_eq!(canonical("list-item flow block"), "list-item");
        assert_eq!(canonical("inline flow-root list-item"), "inline flow-root list-item");
        assert_eq!(canonical("flow run-in list-item"), "run-in list-item");

        let blockified = |css: &str| {
            let values: Vec<CssValue> = css.split(' ').map(|w| CssValue::String(w.to_string())).collect();
            CssValue::from_vec(blockified_display(values)).to_string()
        };
        assert_eq!(blockified("inline"), "block");
        assert_eq!(blockified("inline-table"), "table");
        assert_eq!(blockified("inline-flex"), "flex");
        assert_eq!(blockified("inline list-item"), "list-item");
        assert_eq!(blockified("table-row-group"), "block");
        assert_eq!(blockified("flex"), "flex");
    }

    use super::*;
    use crate::colors::RgbColor;
    use crate::tokenizer::NumberKind;

    macro_rules! assert_false {
        ($e:expr) => {
            assert_eq!(false, $e);
        };
    }

    macro_rules! assert_true {
        ($e:expr) => {
            assert_eq!(true, $e);
        };
    }

    macro_rules! str {
        ($s:expr) => {
            CssValue::String($s.to_string())
        };
    }

    macro_rules! unit {
        ($v:expr, $u:expr) => {
            CssValue::Unit($v, $u.to_string())
        };
    }

    #[test]
    fn test_parse_definition_file() {
        // set the log level to WARN
        simple_logger::SimpleLogger::new()
            .with_level(log::LevelFilter::Warn)
            .init()
            .unwrap();
        assert_eq!(CSS_DEFINITIONS.len(), 666);
    }

    #[test]
    fn test_prop_border() {
        let definitions = get_css_definitions();
        let prop = definitions.find_property("border").unwrap();

        assert!(prop.clone().matches(&[
            unit!(1.0, "px"),
            str!("solid"),
            CssValue::Color(RgbColor::from("black").into()),
        ]));
        assert!(prop.clone().matches(&[
            CssValue::Color(RgbColor::from("black").into()),
            str!("solid"),
            unit!(1.0, "px"),
        ]));
        assert!(prop.clone().matches(&[
            str!("solid"),
            CssValue::Color(RgbColor::from("black").into()),
            unit!(1.0, "px"),
        ]));
        assert!(prop.clone().matches(&[unit!(1.0, "px")]));
        assert!(prop.clone().matches(&[str!("solid")]));
        assert!(prop
            .clone()
            .matches(&[str!("solid"), CssValue::Color(RgbColor::from("black").into()),]));
        assert!(prop
            .clone()
            .matches(&[str!("solid"), CssValue::Color(RgbColor::from("black").into()),]));
        assert_true!(prop.clone().matches(&[str!("solid")]));
        assert_false!(prop.clone().matches(&[str!("not-solid")]));
        assert_false!(prop.clone().matches(&[str!("solid"), str!("solid"), unit!(1.0, "px"),]));
    }

    /// Parse a real declaration `prop: value` and return its value list, exactly as
    /// the cascade would see it (functions like `rgb(0,0,0)` collapse to `Color`).
    fn parse_decl_values(prop: &str, value: &str) -> Vec<CssValue> {
        use crate::Css3;
        use gosub_interface::css3::CssOrigin;
        use gosub_shared::config::ParserConfig;

        let css = format!("x {{ {prop}: {value}; }}");
        let config = ParserConfig {
            match_values: false,
            ignore_errors: true,
            ..Default::default()
        };
        let sheet = Css3::parse_str(&css, config, CssOrigin::Author, "corpus-test").expect("parse");
        let Some(decl) = sheet.rules.first().and_then(|r| r.declarations().first()) else {
            return vec![];
        };
        match &*decl.value {
            CssValue::List(v) => v.clone(),
            other => vec![other.clone()],
        }
    }

    /// A broad corpus exercising the matcher across many property/value combinations,
    /// including the newly data-driven value types. Prints every mismatch, then fails
    /// if any case disagrees with its expectation.
    /// Run with: cargo test -p gosub_css3 test_matcher_corpus --lib -- --nocapture
    #[test]
    fn test_matcher_corpus() {
        // property -> list of (value, should-match)
        let corpus: &[(&str, &[(&str, bool)])] = &[
            (
                "width",
                &[
                    ("10px", true),
                    ("0", true),
                    ("5em", true),
                    ("10.42%", true),
                    ("auto", true),
                    ("min-content", true),
                    ("fit-content(10px)", true),
                    ("fit-content(50%)", true),
                    // argument is validated: a color is not a <length-percentage>
                    ("fit-content(red)", false),
                    ("banana", false),
                    ("rgb(0,0,0)", false),
                    ("red", false),
                ],
            ),
            (
                "color",
                &[
                    ("red", true),
                    ("rebeccapurple", true),
                    ("#ff0000", true),
                    ("rgb(0,0,0)", true),
                    ("rgba(0,0,0,0.5)", true),
                    ("hsl(0,0%,0%)", true),
                    ("transparent", true),
                    ("banana", false),
                    ("10px", false),
                ],
            ),
            (
                "display",
                &[
                    ("block", true),
                    ("inline-block", true),
                    ("flex", true),
                    ("grid", true),
                    ("none", true),
                    ("banana", false),
                    ("10px", false),
                ],
            ),
            (
                "font-size",
                &[
                    ("12px", true),
                    ("1.5em", true),
                    ("large", true),
                    ("120%", true),
                    ("banana", false),
                ],
            ),
            ("opacity", &[("0.5", true), ("1", true), ("0", true), ("banana", false)]),
            (
                "z-index",
                &[("10", true), ("auto", true), ("banana", false), ("1.5", false)],
            ),
            (
                "position",
                &[
                    ("absolute", true),
                    ("relative", true),
                    ("static", true),
                    ("banana", false),
                ],
            ),
            (
                "text-align",
                &[("center", true), ("left", true), ("justify", true), ("banana", false)],
            ),
            (
                "overflow",
                &[("hidden", true), ("scroll", true), ("auto", true), ("banana", false)],
            ),
            (
                "line-height",
                &[("1.5", true), ("normal", true), ("20px", true), ("150%", true)],
            ),
            (
                "aspect-ratio",
                &[("auto", true), ("16 / 9", true), ("1", true), ("banana", false)],
            ),
            (
                "rotate",
                &[("45deg", true), ("none", true), ("1turn", true), ("banana", false)],
            ),
            (
                "transition-timing-function",
                &[
                    ("ease", true),
                    ("linear", true),
                    // multi-argument functions: comma-separated arguments must match
                    ("cubic-bezier(0.1, 0.7, 1, 0.1)", true),
                    ("steps(4, end)", true),
                    ("banana", false),
                ],
            ),
            (
                "box-shadow",
                &[
                    ("2px 2px", true),
                    ("2px 2px 4px red", true),
                    ("inset 2px 2px 4px red", true),
                    ("2px 2px red, 3px 3px blue", true),
                    ("banana", false),
                ],
            ),
            (
                // `<'margin-top'>{1,4}` - the 1-to-4 value box shorthand (ranged multiplier).
                "margin",
                &[
                    ("10px", true),
                    ("10px 20px", true),
                    ("1px 2px 3px", true),
                    ("1px 2px 3px 4px", true),
                    ("auto", true),
                    ("0 auto", true),
                    // A fifth value exceeds the {1,4} range.
                    ("1px 2px 3px 4px 5px", false),
                    ("banana", false),
                ],
            ),
            (
                // Same {1,4} shorthand shape, length-percentage only (no `auto`).
                "padding",
                &[("10px", true), ("1px 2px 3px 4px", true), ("auto", false)],
            ),
            (
                // `none | [ <'flex-grow'> <'flex-shrink'>? || <'flex-basis'> ]` - a `||`
                // any-order group with an embedded optional operand.
                "flex",
                &[
                    ("1", true),
                    ("1 1", true),
                    ("1 1 0%", true),
                    ("auto", true),
                    ("none", true),
                    ("banana", false),
                ],
            ),
            (
                // `<single-transition>#`. A single transition uses a `||` group of
                // property/time/easing. ("banana" is a valid <custom-ident>
                // transition-property, so it legitimately matches.)
                "transition",
                &[
                    ("all 0.3s ease", true),
                    ("opacity 0.3s", true),
                    ("0.3s", true),
                    // Comma-separated list where each item has multiple components: the
                    // separating comma must not be swallowed by a component's matcher.
                    ("opacity 0.3s, transform 0.5s", true),
                    ("opacity 0.3s ease, transform 0.5s 0.1s", true),
                    ("banana", true),
                ],
            ),
            (
                // `[ ... <'font-size'> [ / <'line-height'> ]? <'font-family'># ] | ...`
                // - exercises the `/` line-height separator inside a shorthand.
                "font",
                &[
                    ("12px serif", true),
                    ("italic bold 12px/1.5 serif", true),
                    ("banana", false),
                ],
            ),
            (
                // Track sizing exercises the `<flex>` (`fr`) value type, including inside
                // `minmax()`. `<flex>` is a builtin value type that must not be shadowed by
                // the same-named `flex` property.
                "grid-template-columns",
                &[
                    ("none", true),
                    ("1fr", true),
                    ("1fr 1fr", true),
                    ("100px auto", true),
                    ("minmax(100px, 1fr)", true),
                    ("banana", false),
                ],
            ),
            (
                // `[ <bg-layer> , ]* <final-bg-layer>` - a single layer needs no comma, and
                // additional layers are comma-separated. The generator rewrites the
                // linearized `<bg-layer>#? , <final-bg-layer>` idiom into this spec form.
                "background",
                &[
                    ("red", true),
                    ("url(a.png)", true),
                    ("url(a.png) no-repeat", true),
                    ("url(a.png), red", true),
                    ("url(a.png) no-repeat, url(b.png), blue", true),
                ],
            ),
        ];

        let defs = get_css_definitions();
        let (mut total, mut mismatches) = (0usize, Vec::new());
        for (prop, cases) in corpus {
            let Some(def) = defs.find_property(prop) else {
                mismatches.push(format!("NO-DEF for {prop}"));
                continue;
            };
            for (value, expected) in *cases {
                total += 1;
                let values = parse_decl_values(prop, value);
                let got = def.clone().matches(&values);
                if got != *expected {
                    mismatches.push(format!("{prop}: {value:?} -> match={got} (want {expected})"));
                }
            }
        }

        eprintln!("test_matcher_corpus: {}/{} passed", total - mismatches.len(), total);
        for m in &mismatches {
            eprintln!("  MISMATCH {m}");
        }
        assert!(mismatches.is_empty(), "{} matcher mismatches", mismatches.len());
    }

    /// Coverage for the multipliers not exercised by the combinator regression test
    /// (`*` zero-or-more, `!` at-least-one-in-group, and the ranged `{min,max}` form -
    /// as opposed to the fixed `{2}` count tested elsewhere).
    #[test]
    fn test_multiplier_coverage() {
        fn m(grammar: &str, vals: &[CssValue]) -> bool {
            CssSyntax::new(grammar).compile().expect("compile").matches(vals)
        }
        let (a, b) = (|| str!("a"), || str!("b"));

        // `*` - zero or more, so the empty input is valid.
        assert!(m("a*", &[]));
        assert!(m("a*", &[a()]));
        assert!(m("a*", &[a(), a(), a()]));

        // `!` - the group must produce at least one value even though every operand
        // inside it is individually optional.
        assert!(!m("[ a? b? ]!", &[]));
        assert!(m("[ a? b? ]!", &[a()]));
        assert!(m("[ a? b? ]!", &[b()]));
        assert!(m("[ a? b? ]!", &[a(), b()]));

        // `{min,max}` - a genuine range (not the fixed `{2}` count): 1..=3 here.
        assert!(!m("a{1,3}", &[]));
        assert!(m("a{1,3}", &[a()]));
        assert!(m("a{1,3}", &[a(), a(), a()]));
        assert!(!m("a{1,3}", &[a(), a(), a(), a()]));
    }

    /// A percentage mixed into a math function is only valid where the grammar has a
    /// `<percentage>` alternative next to the numeric leaf - which is what `<length-percentage>`
    /// and its kin resolve to - and `sign()` of a percentage carries that requirement with it.
    /// A percentage never adds to a plain number - there is no such type - and `sign()` must
    /// not launder that sum into a number: `calc(sign(1 + 10%) * 1px)` is invalid everywhere.
    #[test]
    fn a_percentage_never_combines_with_a_plain_number_inside_sign_or_abs() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        assert!(!ok("margin-left", "calc(sign(1 + 10%) * 1px)"));
        assert!(!ok("opacity", "sign(1 + 10%)"));
        assert!(!ok("opacity", "abs(1 + 10%)"));
        assert!(!ok("margin-left", "abs(1 + 10%)"));
        // A percentage next to a dimension is a `<length-percentage>`, which stays fine.
        assert!(ok("margin-left", "calc(sign(10px + 10%) * 1px)"));
        assert!(ok("margin-left", "abs(10px + 10%)"));
    }

    #[test]
    fn a_percentage_in_a_math_function_needs_a_percentage_alternative() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        // `<length-percentage>` takes the mix; `<angle>`, `<time>` and `<line-width>` do not.
        assert!(ok("width", "min(1px, 10%)"));
        assert!(ok("margin-left", "calc(100% - 20px)"));
        assert!(!ok("transform", "rotate(min(1deg, 0%))"));
        assert!(!ok("transition-delay", "max(1s, 0%)"));
        assert!(!ok("border-left-width", "min(1px, 0%)"));

        // `sign()` of a percentage is a number that is only valid where a percentage was
        // (css-values-4 §10.10); `abs()` keeps the percentage itself.
        assert!(!ok("font-weight", "sign(10%)"));
        assert!(!ok("tab-size", "calc(1px * sign(10%))"));
        assert!(ok("margin-left", "calc(sign(10%) * 100px)"));
        assert!(!ok("font-weight", "abs(1%)"));
        assert!(ok("margin-left", "abs(10%)"));
        // Two datatypes in one argument never resolve.
        assert!(!ok("font-weight", "sign(10px + 5rad)"));

        // A unary sign is not part of the calc grammar.
        assert!(!ok("transform", "rotate(atan2(30deg, + 0.26rad))"));
        assert!(!ok("width", "calc(-(1px + 2px))"));
        assert!(ok("width", "calc(-1 * (1px + 2px))"));

        // Grammars that webref still types as a plain `<length>`, patched to the current spec.
        assert!(ok("word-spacing", "calc(40% + 50px)"));
        assert!(ok("text-decoration-inset", "calc(10% - 1em) 0"));
    }

    /// Numeric range constraints (`<length [0,∞]>`, `<integer [1,∞]>`, ...) are enforced:
    /// a magnitude outside the declared range does not match. Covers both a range written
    /// directly on a builtin and one written on a value-type reference (`<length-percentage
    /// [0,∞]>`) that must be pushed into the resolved grammar's numeric leaves.
    #[test]
    fn test_range_enforcement() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        // `<length-percentage [0,∞]>` reference: the range reaches <length> and <percentage>.
        assert!(ok("width", "5px"));
        assert!(ok("width", "0"));
        assert!(!ok("width", "-5px"));
        assert!(!ok("width", "-5%"));
        // `<length-percentage [0,∞]>{1,4}` box shorthand.
        assert!(ok("padding", "5px"));
        assert!(!ok("padding", "-5px"));
        // `<number [0,∞]>` directly on a builtin.
        assert!(ok("flex-grow", "1"));
        assert!(!ok("flex-grow", "-1"));
        // `<integer [1,∞]>`: the lower bound excludes 0.
        assert!(ok("column-count", "1"));
        assert!(!ok("column-count", "0"));
        // `<time [0s,∞]>#`.
        assert!(ok("animation-duration", "1s"));
        assert!(!ok("animation-duration", "-1s"));
        // A datatype with no range constraint is unaffected (angle accepts negatives).
        assert!(ok("rotate", "-45deg"));
    }

    /// Regression tests for combinator/multiplier matching bugs fixed alongside
    /// box-shadow support.
    #[test]
    fn test_combinator_and_multiplier_matching() {
        fn m(grammar: &str, vals: &[CssValue]) -> bool {
            CssSyntax::new(grammar).compile().expect("compile").matches(vals)
        }
        // `&&` with an absent trailing optional operand.
        assert!(m("a && b?", &[str!("a")]));
        // `&&` where optional operands surround a multi-value operand.
        assert!(m("a? && [ b{2} ] && c?", &[str!("b"), str!("b")]));
        // A single-element group must keep its inner multiplier (`[ b{2} ]` == `b{2}`).
        assert!(m("[ b{2} ]", &[str!("b"), str!("b")]));
        assert!(!m("[ b{2} ]", &[str!("b")]));
        // `#` list stops at a non-comma and yields the rest to the next component.
        assert!(m("b# c?", &[str!("b"), str!("c")]));
        assert!(m("b# c", &[str!("b"), str!("c")]));
        // A bounded multiplier must not greedily consume beyond its maximum.
        assert!(m("a{2} b", &[str!("a"), str!("a"), str!("b")]));
        // `&&` with an optional operand whose real value appears after other operands.
        assert!(m("a? && b{2}", &[str!("b"), str!("b"), str!("a")]));
    }

    /// The CSS-wide keywords are valid as the sole value of every property (none of which
    /// list them in their grammar), but only when they stand alone.
    #[test]
    fn test_css_wide_keywords() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        for prop in [
            "color",
            "display",
            "margin",
            "width",
            "grid-template-columns",
            "box-shadow",
        ] {
            for kw in ["inherit", "initial", "unset", "revert", "revert-layer"] {
                assert!(ok(prop, kw), "{prop}: {kw} should match");
            }
        }
        // Must stand alone: a CSS-wide keyword combined with anything else is invalid,
        // and it must not leak into a property that would otherwise reject the token.
        assert!(!ok("margin", "inherit inherit"));
        assert!(!ok("color", "inherit red"));
        assert!(!ok("color", "banana"));
    }

    /// The `/` separating two `<grid-line>`s (and font-size/line-height etc.) is a
    /// structural delimiter. The `<custom-ident>` catch-all used to consume it - the
    /// optional ident tail in `[ <integer> && <custom-ident>? ]` ate the slash, so any
    /// `grid-column` with a numeric or span left side and a second grid-line failed.
    /// calc() bodies are preserved as raw text (the old stream-slice approach returned
    /// an empty string because the tokenizer pre-buffers tokens ahead of the stream
    /// position), and math functions substitute for numeric datatypes (CSS Values §10).
    /// Long-tail gaps found by the real-world corpus: the bare css-sizing-4
    /// `fit-content` keyword, any-order operand assignment that needs a different
    /// order than greedy first-fit (background-position keyword pairs, transition with
    /// the easing before the property name), and vendor-prefixed math functions.
    /// Micro-gaps surfaced by the 66k-file external corpus: `background-clip: text`
    /// (webref's <visual-box> misses it; use MDN's <bg-clip>), case-insensitive color
    /// keywords, and percentage scale() - the bare legacy `scale()` value def shadowed
    /// the modern bracketed `<scale()>` under one loader key (Definition-typed entries
    /// now win). The corpus's `margin-top: 0 \9` rejections are the IE hack, whose whole
    /// point is that modern parsers reject it - correct behavior, not a gap.
    #[test]
    fn test_external_corpus_micro_gaps() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        // css-backgrounds-4 background-clip values.
        assert!(ok("background-clip", "text"));
        assert!(ok("background-clip", "border-box"));
        assert!(ok("background-clip", "padding-box, border-box"));
        // CSS keywords are ASCII case-insensitive.
        assert!(ok("color", "graytext"));
        assert!(ok("color", "GrayText"));
        assert!(ok("color", "RED"));
        assert!(!ok("color", "not-a-color"));
        // css-transforms-2 percentage scales (bracketed defs win over bare legacy ones).
        assert!(ok("transform", "scale(70.71068%)"));
        assert!(ok("transform", "scaleY(80%)"));
        assert!(ok("transform", "scale(1.5)"));
        // The `\9` IE hack must keep failing: the escape decodes to a tab inside an
        // ident, which is not part of any grammar.
        assert!(!ok("margin-top", "0 \\9"));
    }

    #[test]
    fn test_corpus_long_tail() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        // css-sizing-4 bare fit-content keyword (webref only carries the function form).
        assert!(ok("width", "fit-content"));
        assert!(ok("height", "fit-content"));
        assert!(ok("max-width", "fit-content"));
        // Bare fit-content stays invalid where only the function form is allowed.
        assert!(!ok("grid-template-columns", "fit-content"));

        // Any-order (&&/||) groups retry rotated operand orders: greedy first-fit gave
        // `center` to the horizontal operand and left `left` homeless.
        assert!(ok("background-position", "center left"));
        assert!(ok("background-position", "center right 7px"));
        assert!(ok("background-position", "left center"));
        assert!(!ok("background-position", "left left"));
        assert!(ok("transition", "0.2s ease left"));
        assert!(ok("transition", "ease all 300ms"));

        // Vendor-prefixed math functions predate the unprefixed forms.
        assert!(ok("max-width", "-webkit-calc(100% - 44px)"));
        assert!(ok("width", "-moz-calc(50% + 10px)"));
        assert!(!ok("width", "-webkit-banana(1)"));
    }

    /// A prefixed keyword is matched against the grammar like any other value, and this
    /// engine implements none of them, so every one is invalid (css-syntax-3 §9). That is what
    /// makes the `display: -webkit-box; display: flex` fallback idiom work: the prefixed
    /// declaration is dropped and the standard one before or after it stands. Prefixed *math*
    /// functions stay accepted, since the prefix there names a function this engine does
    /// evaluate.
    #[test]
    fn test_vendor_prefixed_values() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        // The Compatibility Standard's four `display` aliases resolve to the value they name
        // when the stylesheet is built, so they reach the grammar as `flex`/`inline-flex`.
        assert!(ok("display", "-webkit-box"));
        assert!(ok("display", "-webkit-inline-flex"));
        // Nothing else prefixed is supported, on `display` or anywhere else.
        assert!(!ok("display", "-moz-box"));
        assert!(!ok("position", "-webkit-sticky"));
        assert!(!ok("cursor", "-webkit-grab"));
        assert!(!ok("width", "-webkit-fit-content"));
        assert!(!ok("width", "-moz-fit-content"));
        assert!(!ok("display", "box"));
        assert!(!ok("display", "-webkit-"));
        assert!(!ok("margin", "-webkit-foo 10px"));
        // A grammar that does list a prefixed keyword still matches it.
        assert!(ok("-moz-appearance", "button"));
    }

    /// `clip` accepts both rect() forms: the legacy comma-separated CSS2 shape (MDN's
    /// `<shape>`, dominant in real-world CSS) and the modern space-separated basic-shape
    /// `<rect()>`. Also guards the quoted-reference resolution order: `<'top'>` in
    /// `inset` must resolve to the top PROPERTY, not the `<top>` value type that
    /// `<shape>` uses.
    #[test]
    fn test_clip_rect_forms() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        assert!(ok("clip", "rect(0, 0, 0, 0)"));
        assert!(ok("clip", "rect(1px, 2px, 3px, 4px)"));
        assert!(ok("clip", "rect(auto, auto, auto, auto)"));
        assert!(ok("clip", "rect(0 0 0 0)"));
        assert!(ok("clip", "auto"));
        assert!(!ok("clip", "banana"));
        // <'top'> property references keep resolving to the property grammar, which
        // accepts percentages - the <top> value type (`<length> | auto`) does not.
        assert!(ok("inset", "10% 20%"));
        assert!(ok("inset", "auto"));
    }

    #[test]
    fn a_builtin_without_an_arm_accepts_anything() {
        let defs = get_css_definitions();
        let matches = |prop: &str, value: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, value))
        };

        // `<image>` is `<url> | <gradient>`, and being listed in `BUILTIN_DATA_TYPES` makes
        // `parse_syntax_file` skip the grammar the definitions carry for `<url>` - so with no arm
        // of its own it reached the permissive catch-all and `<image>` accepted every value there
        // is. That is what made `background: red` expand to `background-image: red` when the
        // shorthand resolver was tried.
        assert!(!matches("background-image", "red"));
        assert!(!matches("background-image", "banana"));
        assert!(!matches("background-image", "12px"));

        assert!(matches("background-image", "none"));
        assert!(matches("background-image", "url(x.png)"));
        assert!(matches("background-image", "linear-gradient(red, blue)"));
        // Upstream `<gradient>` stops at the css-images-3 set; the conic forms are patched back
        // in by the definitions generator.
        assert!(matches("background-image", "conic-gradient(red, blue)"));
        assert!(matches("background-image", "repeating-conic-gradient(red, blue)"));
    }

    #[test]
    fn a_zero_datatype_matches_only_a_zero() {
        let defs = get_css_definitions();
        let matches = |prop: &str, value: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, value))
        };

        // `<zero>` sits beside `<angle>` in the grammar of every transform function, so that
        // `rotate(0)` works - a bare `0` carries no unit and is therefore not an `<angle>`.
        // With no arm of its own it fell to the permissive catch-all and accepted anything,
        // which is what made `transform: rotate(banana)` valid.
        assert!(matches("transform", "rotate(0)"));
        assert!(matches("transform", "rotate(45deg)"));

        assert!(!matches("transform", "rotate(45px)"));
        assert!(!matches("transform", "rotate(banana)"));
        assert!(!matches("transform", "rotate(sin())"));
        // `sin()` gives a number, and a number is not an angle.
        assert!(!matches("transform", "rotate(sin(45deg))"));
        // An unknown function was always rejected; the argument grammar is the part that was not.
        assert!(!matches("transform", "banana(45deg)"));
    }

    #[test]
    fn test_calc_and_math_functions() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        // The parsed calc body must be the expression itself, as the values it is made of -
        // not the empty function it once was, and no longer a string anybody has to re-tokenize.
        let values = parse_decl_values("width", "calc(100% - 20px)");
        assert_eq!(
            values,
            vec![CssValue::Function(
                "calc".to_string(),
                vec![
                    CssValue::Percentage(100.0),
                    CssValue::Delim("-".to_string()),
                    CssValue::Unit(20.0, "px".to_string())
                ]
            )]
        );

        // Math functions match wherever a numeric datatype is expected.
        assert!(ok("width", "calc(100% - 20px)"));
        assert!(ok("width", "calc((100% - 10px) * 2)"));
        assert!(ok("height", "calc(100vh - 4rem)"));
        assert!(ok("margin-left", "calc(-1 * var(--gap))"));
        assert!(ok("top", "calc(50% + 10px)"));
        assert!(ok("font-size", "min(4vw, 2rem)"));
        assert!(ok("width", "clamp(10px, 50%, 100px)"));
        assert!(ok("z-index", "calc(1 + 1)"));
        // Non-math functions still do not match numeric contexts.
        assert!(!ok("width", "banana(1)"));

        // A math function's *arguments* are checked too. This used to be accepted on the
        // function's name alone, because a `calc()` body was opaque text nobody evaluated - so
        // `width: min(red, 50px)` was valid CSS as far as the engine was concerned, and a page
        // lost the fallback declaration that would otherwise have rendered.
        assert!(!ok("width", "min(red, 50px)"));
        assert!(!ok("border-left-width", "min(0s)"));
        assert!(!ok("border-left-width", "max(1px, 0dpi)"));
        assert!(!ok("border-left-width", "min(1py)"));
        // Malformed expressions, which no property accepts.
        assert!(!ok("border-left-width", "min()"));
        assert!(!ok("border-left-width", "min(1px 2px)"));
        assert!(!ok("border-left-width", "min(1px, , 2px)"));
        assert!(!ok("border-left-width", "clamp(1px, 2px)"));

        // Still accepted: a comparison this cannot fold yet is not a comparison that is wrong.
        assert!(ok("margin-left", "min(25px, max(15px, 1em))"));
        assert!(ok("margin-left", "calc(min(1em + 1px, 22px) - max(0.9em, 20px))"));
        // A length against a percentage is a legal `<length-percentage>`.
        assert!(ok("width", "min(1px, 20%)"));
        // And what cannot be read is not called invalid. `random()` stands in for whatever is
        // not implemented yet - `pow()` used to, and was overtaken.
        assert!(ok("width", "min(var(--a), 10px)"));
        assert!(ok("width", "calc(1px + random(1, 2))"));

        // Once a function *is* implemented, its result is typed like any other: `sin()` gives a
        // number, so adding it to a length is the error it always was.
        assert!(!ok("width", "calc(1px + sin(45deg))"));
        assert!(ok("width", "calc(1px * sin(45deg))"));
        // The same rule read the other way: an angle property takes the inverse functions,
        // which give one, and not the forward ones, which give a number.
        assert!(ok("rotate", "atan(1)"));
        assert!(!ok("rotate", "tan(45deg)"));

        // Note for whoever picks this up: the same check through `transform` does *not* hold -
        // `transform: rotate(45px)` and even `rotate(banana)` are accepted, though an unknown
        // function name is rejected. So a transform function's argument grammar is not reaching
        // the matcher, somewhere between `<transform-function>` and `<rotate()>`. It gates ~105
        // subtests: wpt's trig `-invalid` suites all assert through `transform: rotate(X)`.
    }

    /// A quoted string is a string whatever it holds. `[`, `]` and `/` used to be refused as
    /// grammar punctuation, which dropped every `content: "["` - Wikipedia's citation brackets.
    #[test]
    fn a_string_holding_punctuation_is_still_a_string() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        for v in [r#""[""#, r#""]""#, r#""/""#, r#""[" attr(title) "]""#, r#""x" / "alt""#] {
            assert!(ok("content", v), "content: {v} should match");
        }
        assert!(ok("font-family", r#""[", serif"#));
        // The punctuation itself stays structure.
        assert!(ok("font", "14px/1.5 serif"));
        assert!(ok("grid-template-columns", "[a] 10px [b c] 1fr"));
        assert!(!ok("content", r#""x" / / "alt""#));
    }

    #[test]
    fn test_grid_line_slash() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        for v in [
            "1",
            "auto",
            "span 2",
            "1 / 3",
            "1 / span 1",
            "span 2 / 4",
            "main-start",
            "1 / -1",
            "auto / auto",
            "2 main-end",
        ] {
            assert!(ok("grid-column", v), "grid-column: {v} should match");
        }
        assert!(ok("grid-row", "1 / span 2"));
        assert!(ok("grid-area", "1 / 1 / 2 / 2"));
        // A slash needs a grammar-level `/` to be valid: no bare slash spam.
        assert!(!ok("grid-column", "/"));
        assert!(!ok("grid-column", "1 / / 2"));
    }

    /// The grammar parser's numeric literal path used nom's `float`, which accepts the
    /// textual forms "inf"/"infinity"/"nan". That made it eat the front of grammar
    /// KEYWORDS: `infinite` (in `<single-animation-iteration-count>`) compiled to the
    /// unmatchable `Unit(inf, "inite")`, so `animation: shine 3s infinite` never matched.
    #[test]
    fn test_infinite_keyword() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        assert!(ok("animation-iteration-count", "infinite"));
        assert!(ok("animation-iteration-count", "3"));
        assert!(ok("animation", "shine 3s infinite"));
        assert!(ok("animation", "spin 2s linear infinite"));
        assert!(ok("animation", "fade-in 1s ease-out both"));
        assert!(ok("animation", "none"));
        // Numeric literals in grammars still work (`0` in e.g. flex-basis contexts).
        assert!(ok("flex", "1 1 0%"));
    }

    /// `<alpha()>` in `<color-function>` denotes a function named `alpha`, not a bare
    /// numeric. When its builtin arm matched Zero/Number/Percentage, any bare `0` matched
    /// `<color>` - so box-shadow's `&&` group let a leading `0` offset claim the
    /// shadow-color slot, rejecting every zero-offset shadow.
    #[test]
    fn test_zero_offset_shadows_and_alpha_function() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        // Zero-offset shadows, in every slot a bare 0 can occupy.
        assert!(ok("box-shadow", "0 0"));
        assert!(ok("box-shadow", "0 2px"));
        assert!(ok("box-shadow", "0 2px 5px"));
        assert!(ok("box-shadow", "0 2px 5px red"));
        assert!(ok("box-shadow", "0 2px 5px #00000026"));
        assert!(ok("box-shadow", "0 0.25em 0.5em 0 #00000019"));
        assert!(ok("box-shadow", "0 1px 2px 0 rgba(0,0,0,0.05)"));
        assert!(ok("box-shadow", "0 0 0 1px #fff"));
        // A bare numeric is NOT a color.
        assert!(!ok("color", "0"));
        assert!(!ok("background-color", "1"));
        // alpha() still matches as a colour function, in its relative form, the only form
        // css-color-5 defines.
        assert!(ok("color", "alpha(from red / 50%)"));
        assert!(!ok("color", "alpha(50%)"));
        // Colors themselves are unaffected, including 8-digit hex.
        assert!(ok("color", "#00000026"));
        assert!(ok("background-color", "#00000026"));
    }

    /// Grammar commas adjacent to an omitted optional component are elided (CSS Values &
    /// Units §2.2). webref's transform grammars use the css-transforms-1 forms with a
    /// literal comma before an optional argument (`scale( <number> , <number>? )`), so
    /// without elision every single-argument `scale()`/`translate()`/`skew()` failed.
    #[test]
    fn test_comma_elision() {
        fn m(grammar: &str, vals: &[CssValue]) -> bool {
            CssSyntax::new(grammar).compile().expect("compile").matches(vals)
        }
        let (a, b, comma) = (|| str!("a"), || str!("b"), || CssValue::Comma);

        // Trailing: `a , b?` accepts a lone `a`, and still accepts the full form.
        assert!(m("a , b?", &[a()]));
        assert!(m("a , b?", &[a(), comma(), b()]));
        // Leading: `a? , b` accepts a lone `b`.
        assert!(m("a? , b", &[b()]));
        assert!(m("a? , b", &[a(), comma(), b()]));
        // Elision only applies to omitted components: two present components still
        // require their separating comma, and a mandatory component can't be skipped.
        assert!(!m("a , b?", &[a(), b()]));
        assert!(!m("a? , b", &[a(), b()]));
        assert!(!m("a , b", &[a()]));

        let defs = get_css_definitions();
        let ok = |v: &str| {
            defs.find_property("transform")
                .unwrap()
                .clone()
                .matches(&parse_decl_values("transform", v))
        };
        for v in [
            "none",
            "scale(1)",
            "scale(1, 2)",
            "scaleX(1)",
            "rotate(45deg)",
            "translate(10px)",
            "translate(10px, 20px)",
            "matrix(1, 0, 0, 1, 0, 0)",
            "skewX(10deg)",
            "scale(1) rotate(45deg)",
        ] {
            assert!(ok(v), "transform: {v} should match");
        }
        // The elided comma must not legalize a missing separator.
        assert!(!ok("scale(1 2)"));
        assert!(!ok("banana(1)"));
    }

    /// A value containing a `var()`/`env()` substitution is valid at parse time for any
    /// property, wherever the substitution appears - its grammar cannot be checked until
    /// substitution happens (CSS Variables L1 §3).
    #[test]
    fn test_var_substitution() {
        let defs = get_css_definitions();
        let ok = |prop: &str, v: &str| {
            defs.find_property(prop)
                .unwrap_or_else(|| panic!("no def for {prop}"))
                .clone()
                .matches(&parse_decl_values(prop, v))
        };

        // Standalone, with fallback, nested in a function, and as one token of a shorthand.
        assert!(ok("color", "var(--tw-prose-body)"));
        assert!(ok("background-color", "var(--btn-bg, #fff)"));
        assert!(ok("width", "var(--layout-col-20)"));
        assert!(ok("border", "1px solid var(--grey-border)"));
        assert!(ok("color", "rgb(var(--r), 0, 0)"));
        assert!(ok("transform", "translate(var(--x), var(--y))"));
        assert!(ok("padding", "var(--pad-v) 0"));
        assert!(ok("font-size", "var(--fs)"));
        // env() defers the same way.
        assert!(ok("padding-top", "env(safe-area-inset-top)"));
        // No substitution present -> still validated normally.
        assert!(!ok("color", "banana"));
        assert!(!ok("color", "notavar(--x)"));
    }

    #[test]
    fn test_box_shadow_matching() {
        let defs = get_css_definitions();
        let def = defs.find_property("box-shadow").unwrap();
        let ok = |v: &str| def.clone().matches(&parse_decl_values("box-shadow", v));

        // Single shadow, all component combinations (offset / blur / spread / color /
        // position, in any order).
        assert!(ok("2px 2px"));
        assert!(ok("2px 2px 4px"));
        assert!(ok("2px 2px 4px 5px"));
        assert!(ok("2px 2px 4px red"));
        assert!(ok("red 2px 2px"));
        assert!(ok("inset 2px 2px"));
        assert!(ok("inset 2px 2px 4px red"));
        // Comma-separated list of shadows, with and without per-shadow colors.
        // webref decomposes box-shadow into sub-properties typed as comma-lists
        // (`box-shadow-color = <color>#`); when embedded in one shadow, that inner `#`
        // used to greedily consume the shadow-separating comma. The generator now strips
        // the trailing `#` from those value-type definitions, so both cases match.
        assert!(ok("2px 2px, 3px 3px"));
        assert!(ok("2px 2px red, 3px 3px blue"));
        // Invalid.
        assert!(!ok("banana"));
    }

    /// Replacing a named type has to reach the types that resolved through it.
    ///
    /// `<outer>` is defined in terms of `<inner>`, and the property in terms of `<outer>`. Once
    /// the first pass has resolved all three, replacing `<inner>` and resolving again must
    /// rebuild `<outer>` too - otherwise the property keeps validating against the grammar
    /// `<inner>` used to have, which is the value the author has just stopped writing.
    #[test]
    fn replacing_a_named_type_reaches_the_types_built_from_it() {
        let named = |source: &str| SyntaxDefinition {
            syntax: CssSyntax::new(source).compile().expect("named type should compile"),
            ty: SyntaxType::Definition,
        };

        let mut definitions = CssDefinitions::new();
        definitions.add_syntax("inner", named("foo"));
        definitions.add_syntax("outer", named("<inner>"));
        definitions.add_property(
            "testprop",
            PropertyDefinition {
                name: "testprop".to_string(),
                computed: vec![],
                syntax: CssSyntax::new("<outer>").compile().expect("property should compile"),
                inherited: false,
                initial_value: None,
                resolved: false,
                shorthands: None,
            },
        );
        definitions.resolve();

        let accepts = |definitions: &CssDefinitions, value: &str| {
            definitions
                .find_property("testprop")
                .expect("the property is defined")
                .matches(&[CssValue::String(value.to_string())])
        };

        assert!(accepts(&definitions, "foo"));
        assert!(!accepts(&definitions, "bar"));

        definitions.add_syntax("inner", named("bar"));
        definitions.resolve();

        assert!(
            accepts(&definitions, "bar"),
            "`<outer>` was rebuilt from the grammar `<inner>` had, not the one it has"
        );
        assert!(!accepts(&definitions, "foo"));
    }

    #[test]
    fn test_property_definitions() {
        let mut definitions = CssDefinitions::new();
        definitions.add_property(
            "color",
            PropertyDefinition {
                name: "color".to_string(),
                computed: vec![],
                syntax: CssSyntax::new("color()").compile().expect("Could not compile syntax"),
                inherited: false,
                initial_value: None,
                resolved: false,
                shorthands: None,
            },
        );
        definitions.resolve();

        assert_eq!(definitions.len(), 1);
        assert!(definitions.find_property("color").is_some());
        assert!(definitions.find_property("border-top-style").is_none());

        definitions.add_property(
            "border-style",
            PropertyDefinition {
                name: "border-style".to_string(),
                computed: vec![
                    "border-top-style".to_string(),
                    "border-right-style".to_string(),
                    "border-bottom-style".to_string(),
                    "border-left-style".to_string(),
                ],
                syntax: CssSyntax::new("").compile().expect("Could not compile syntax"),
                inherited: false,
                initial_value: Some(str!("thick".to_string())),
                resolved: false,
                shorthands: None,
            },
        );

        definitions.resolve();

        assert_eq!(definitions.len(), 2);
        assert!(definitions.find_property("border-style").is_some());
    }

    /*
    #[test]
    fn test_azimuth() {
        let definitions = parse_definition_files();
        let def = definitions.find_property("azimuth").unwrap();

        assert_true!(def.clone().matches(vec![unit!(361.0, "deg")]));

        assert_false!(def.clone().matches(vec![unit!(20.0, "blaat")]));

        assert_true!(def
            .clone()
            .matches(vec![unit!(std::f32::consts::FRAC_PI_2, "rad")]));
        assert_true!(def.clone().matches(vec![CssValue::Zero]));

        assert_true!(def.clone().matches(vec![unit!(360.0, "deg")]));
        assert_true!(def.clone().matches(vec![unit!(360.0, "grad")]));
        assert_true!(def.clone().matches(vec![unit!(2.0, "grad")]));
        assert_true!(def.clone().matches(vec![unit!(-360.0, "grad")]));

        assert_false!(def.clone().matches(vec![str!("leftside")]));

        assert_true!(def.clone().matches(vec![str!("left-side")]));
        assert_true!(def.clone().matches(vec![str!("left")]));
        assert_true!(def.clone().matches(vec![str!("center")]));
        assert_true!(def.clone().matches(vec![str!("rightwards")]));
        assert_true!(def
            .clone()
            .matches(vec![str!("far-right"), str!("behind"),]));
        assert_true!(def.clone().matches(vec![str!("behind")]));
    }
     */

    #[test]
    fn test_background_color() {
        let definitions = get_css_definitions();
        let def = definitions.find_property("background-color").unwrap();

        assert_true!(def.clone().matches(&[str!("transparent")]));

        assert_true!(def.clone().matches(&[str!("red")]));
        // System colors
        assert_true!(def.clone().matches(&[str!("Canvas")]));
        assert_true!(def.clone().matches(&[str!("CanvasText")]));
        assert_true!(def.clone().matches(&[str!("CanvasText")]));
        assert_true!(def.clone().matches(&[str!("Menu")]));

        assert_true!(def.clone().matches(&[str!("blue")]));
        assert_true!(def
            .clone()
            .matches(&[CssValue::Color(RgbColor::from("#ff0000").into())]));
        assert_true!(def.clone().matches(&[str!("rebeccapurple")]));

        assert_false!(def.clone().matches(&[str!("thiscolordoesnotexist")]));
    }

    #[test]
    fn test_background_attachments() {
        let definitions = get_css_definitions();
        let def = definitions.find_property("background-attachment").unwrap();

        assert_true!(def.clone().matches(&[str!("scroll")]));
        assert_true!(def.clone().matches(&[str!("fixed")]));

        assert_false!(def.clone().matches(&[str!("incorrect")]));
        assert_false!(def.clone().matches(&[str!("rebeccapurple")]));
        assert_false!(def.clone().matches(&[CssValue::Zero]));
    }

    #[test]
    fn test_background_position() {
        let definitions = get_css_definitions();
        let def = definitions.find_property("background-position").unwrap();

        // background-position: left 10px;
        assert_true!(def.clone().matches(&[str!("left"), unit!(10.0, "px"),]));

        // background-position: left 10px top 20px;
        assert_true!(def
            .clone()
            .matches(&[str!("left"), unit!(10.0, "px"), str!("top"), unit!(20.0, "px"),]));

        // background-position: right 15% bottom 5%;
        assert_true!(def.clone().matches(&[
            str!("right"),
            CssValue::Percentage(15.0),
            str!("bottom"),
            CssValue::Percentage(5.0),
        ]));

        // background-position: center center;
        assert_true!(def.clone().matches(&[str!("center"), str!("center"),]));

        // background-position: 75% 50%;
        assert_true!(def
            .clone()
            .matches(&[CssValue::Percentage(75.0), CssValue::Percentage(50.0),]));

        // background-position: 75%;
        assert_true!(def.clone().matches(&[CssValue::Percentage(75.0),]));

        // background-position: top 10px center;
        assert_true!(def.clone().matches(&[str!("top"), unit!(10.0, "px"), str!("center"),]));

        // background-position: bottom 20px right 30px;
        assert_true!(def
            .clone()
            .matches(&[str!("bottom"), unit!(20.0, "px"), str!("right"), unit!(30.0, "px"),]));

        // background-position: 20% 80%;
        assert_true!(def
            .clone()
            .matches(&[CssValue::Percentage(20.0), CssValue::Percentage(80.0),]));

        // background-position: left 5px bottom 15px, right 10px top 20px;
        assert_true!(def.clone().matches(&[
            str!("left"),
            unit!(5.0, "px"),
            str!("bottom"),
            unit!(15.0, "px"),
            CssValue::Comma,
            str!("right"),
            unit!(10.0, "px"),
            str!("top"),
            unit!(20.0, "px"),
        ]));

        // background-position: center top 35px;
        assert_true!(def.clone().matches(&[str!("center"), str!("top"), unit!(35.0, "px"),]));

        // background-position: left 45% bottom 25%;
        assert_true!(def.clone().matches(&[
            str!("left"),
            CssValue::Percentage(45.0),
            str!("bottom"),
            CssValue::Percentage(25.0),
        ]));

        // background-position: right 10% top 50px;
        assert_true!(def.clone().matches(&[
            str!("right"),
            CssValue::Percentage(10.0),
            str!("top"),
            unit!(50.0, "px"),
        ]));

        // // background-position: 0% 0%, 100% 100%;
        assert_true!(def.clone().matches(&[
            CssValue::Percentage(0.0),
            CssValue::Percentage(0.0),
            CssValue::Comma,
            CssValue::Percentage(100.0),
            CssValue::Percentage(100.0),
        ]));

        // background-position: left top, right bottom;
        assert_true!(def.clone().matches(&[
            str!("left"),
            str!("top"),
            CssValue::Comma,
            str!("right"),
            str!("bottom"),
        ]));

        // background-position: 100% 0, 0 100%;
        assert_true!(def.clone().matches(&[
            CssValue::Percentage(100.0),
            CssValue::Zero,
            CssValue::Comma,
            CssValue::Zero,
            CssValue::Percentage(100.0),
        ]));

        // background-position: left 25px bottom, center top;
        assert_true!(def.clone().matches(&[
            str!("left"),
            unit!(25.0, "px"),
            str!("bottom"),
            CssValue::Comma,
            str!("center"),
            str!("top"),
        ]));

        // background-position: top 10% left 20%, bottom 10% right 20%;
        assert_true!(def.clone().matches(&[
            str!("top"),
            CssValue::Percentage(10.0),
            str!("left"),
            CssValue::Percentage(20.0),
            CssValue::Comma,
            str!("bottom"),
            CssValue::Percentage(10.0),
            str!("right"),
            CssValue::Percentage(20.0),
        ]));

        // background-position: 10px 30px, 90% 10%;
        assert_true!(def.clone().matches(&[
            unit!(10.0, "px"),
            unit!(30.0, "px"),
            CssValue::Comma,
            CssValue::Percentage(90.0),
            CssValue::Percentage(10.0),
        ]));

        // background-position: top right, bottom left 15px;
        assert_true!(def.clone().matches(&[
            str!("top"),
            str!("right"),
            CssValue::Comma,
            str!("bottom"),
            str!("left"),
            unit!(15.0, "px"),
        ]));

        // background-position: 50% 25%, 25% 75%;
        assert_true!(def.clone().matches(&[
            CssValue::Percentage(50.0),
            CssValue::Percentage(25.0),
            CssValue::Comma,
            CssValue::Percentage(25.0),
            CssValue::Percentage(75.0),
        ]));

        // background-position: right 5% bottom 5%, left 5% top 5%;
        assert_true!(def.clone().matches(&[
            str!("right"),
            CssValue::Percentage(5.0),
            str!("bottom"),
            CssValue::Percentage(5.0),
            CssValue::Comma,
            str!("left"),
            CssValue::Percentage(5.0),
            str!("top"),
            CssValue::Percentage(5.0),
        ]));
    }

    #[test]
    fn test_margin() {
        let definitions = get_css_definitions();
        let def = definitions.find_property("margin").unwrap();

        println!("margin def: {:?}", def.syntax);

        assert!(def.clone().matches(&[unit!(1.0, "px")]));

        assert!(def.clone().matches(&[unit!(1.0, "px"), unit!(2.0, "px")]));

        assert!(def
            .clone()
            .matches(&[unit!(1.0, "px"), unit!(2.0, "px"), unit!(3.0, "px")]));

        assert!(def
            .clone()
            .matches(&[unit!(1.0, "px"), unit!(2.0, "px"), unit!(3.0, "px"), unit!(4.0, "px"),]));
    }

    #[test]
    fn test_font_var() {
        let definitions = get_css_definitions();
        let def = definitions.find_property("font-variation-settings").unwrap();

        assert_true!(def.matches(&[str!("normal")]));

        let tag = |tag: &str| CssValue::QuotedString(tag.to_string());
        assert_true!(def.matches(&[tag("wgth"), CssValue::Number(100.0, NumberKind::Integer)]));
        // An axis tag is a `<string>`; an identifier is not one.
        assert_false!(def.matches(&[str!("wgth"), CssValue::Number(100.0, NumberKind::Integer)]));

        assert_true!(def.matches(&[
            tag("wgth"),
            CssValue::Number(100.0, NumberKind::Integer),
            CssValue::Comma,
            tag("ital"),
            CssValue::Number(100.0, NumberKind::Integer)
        ]));
    }
}

/// The generated property ids are a second copy of what `definitions_properties.json` says, so
/// they can drift from it - a regenerated JSON with a property added, removed or reclassified
/// leaves the ids describing the old data, and nothing about that fails to compile.
///
/// So the ids are re-derived here from the same embedded JSON and compared against the generated
/// module, entry by entry. A failure means [`crate::matcher::property_ids`] needs regenerating:
///
/// ```text
/// cargo run -p generate_definitions -- --property-ids
/// ```
#[cfg(test)]
mod generated_ids {
    use super::{RawProperty, DEFINITIONS_PROPERTIES};
    use crate::matcher::property_ids::{
        LonghandId, PropertyId, ShorthandId, ALL_LONGHAND_IDS, ALL_SHORTHAND_IDS, LONGHAND_COUNT, PROPERTY_COUNT,
        SHORTHAND_COUNT,
    };

    /// The properties of the embedded JSON, split the way the generator splits them: everything
    /// whose `computed` list names more than one thing is a shorthand, `--*` is neither.
    fn derived() -> (Vec<RawProperty>, Vec<RawProperty>) {
        let mut properties: Vec<RawProperty> =
            serde_json::from_str(DEFINITIONS_PROPERTIES).expect("the embedded property JSON parses");
        properties.retain(|property| property.name != "--*");
        properties.sort_by(|a, b| a.name.cmp(&b.name));
        properties
            .into_iter()
            .partition(|property| property.computed.len() <= 1)
    }

    #[test]
    fn property_ids_match_the_definitions() {
        let (longhands, shorthands) = derived();

        assert_eq!(longhands.len(), LONGHAND_COUNT, "longhand count");
        assert_eq!(shorthands.len(), SHORTHAND_COUNT, "shorthand count");
        assert_eq!(LONGHAND_COUNT + SHORTHAND_COUNT, PROPERTY_COUNT);
        assert_eq!(ALL_LONGHAND_IDS.len(), LONGHAND_COUNT);
        assert_eq!(ALL_SHORTHAND_IDS.len(), SHORTHAND_COUNT);

        for (index, property) in longhands.iter().enumerate() {
            let id = LonghandId::from_index(index).expect("every longhand slot is filled");
            assert_eq!(id.name(), property.name, "longhand {index}");
            assert_eq!(id.index(), index, "longhand {} is not at its own index", property.name);
            assert_eq!(id.inherited(), property.inherited, "{} inherited", property.name);
            assert!(!PropertyId::Longhand(id).is_shorthand(), "{}", property.name);
            assert_eq!(
                PropertyId::from_name(&property.name),
                Some(PropertyId::Longhand(id)),
                "{} by name",
                property.name
            );
        }

        for (index, property) in shorthands.iter().enumerate() {
            let id = ShorthandId::from_index(index).expect("every shorthand slot is filled");
            assert_eq!(id.name(), property.name, "shorthand {index}");
            assert_eq!(id.inherited(), property.inherited, "{} inherited", property.name);
            assert_eq!(
                PropertyId::Shorthand(id).index(),
                LONGHAND_COUNT + index,
                "{} slot",
                property.name
            );
            assert_eq!(
                PropertyId::from_name(&property.name),
                Some(PropertyId::Shorthand(id)),
                "{} by name",
                property.name
            );
            let expanded: Vec<&str> = id.longhands().iter().map(|longhand| longhand.name()).collect();
            assert_eq!(expanded, property.computed, "{} longhands", property.name);
        }
    }

    /// The initial value in the table is the one the JSON gives, so step 3 can parse it there
    /// rather than reaching back into the definitions.
    #[test]
    fn generated_initial_values_match_the_definitions() {
        let (longhands, shorthands) = derived();
        for (index, property) in longhands.iter().enumerate() {
            let id = LonghandId::from_index(index).expect("every longhand slot is filled");
            assert_eq!(id.initial_source(), property.initial.source(), "{}", property.name);
        }
        for (index, property) in shorthands.iter().enumerate() {
            let id = ShorthandId::from_index(index).expect("every shorthand slot is filled");
            assert_eq!(id.initial_source(), property.initial.source(), "{}", property.name);
        }
    }

    /// Property names are ASCII case-insensitive (css-syntax-3 §3.3).
    #[test]
    fn a_name_is_found_whatever_its_case() {
        let color = PropertyId::from_name("color").expect("color is a property");
        assert_eq!(PropertyId::from_name("COLOR"), Some(color));
        assert_eq!(PropertyId::from_name("Color"), Some(color));
        assert_eq!(
            PropertyId::from_name("BorDer-Top-Width").map(PropertyId::name),
            Some("border-top-width")
        );
        assert_eq!(PropertyId::from_name("colour"), None);
        assert_eq!(PropertyId::from_name("--brand"), None);
        assert_eq!(PropertyId::from_name(""), None);
    }
}

#[cfg(test)]
mod initial_values {
    use super::*;
    use crate::matcher::property_ids::{LonghandId, PropertyId, LONGHAND_COUNT};

    /// Longhands whose initial value still does not match their own grammar, and why. Each is a
    /// vendor or draft property whose data disagrees with its grammar; none is read by the engine.
    const KNOWN_MISMATCHES: [&str; 14] = [
        // Microsoft's `snapInterval()` and "depends on the user agent".
        "-ms-content-zoom-snap-points",
        "-ms-scroll-snap-points-x",
        "-ms-scroll-snap-points-y",
        "-ms-scrollbar-3dlight-color",
        "-ms-scrollbar-base-color",
        // Old WebKit spellings (`border`, `padding`, `source-over`) of the standard mask values.
        "-webkit-mask-clip",
        "-webkit-mask-composite",
        "-webkit-mask-origin",
        "-webkit-box-reflect",
        // `all` has no initial value of its own.
        "all",
        // Drafts whose data has moved on from its grammar.
        "initial-letter-align",
        "position-visibility",
        "speak-as",
        "text-emphasis-position",
    ];

    /// Every longhand's initial value is a value its own grammar accepts, so `initial` means
    /// what the property's definition says - and not nothing, which it used to for the
    /// properties whose initial is `none`, several values, or a bare `0`.
    #[test]
    fn every_initial_value_matches_its_grammar() {
        let definitions = get_css_definitions();
        let mut mismatched = Vec::new();
        for index in 0..LONGHAND_COUNT {
            let id = PropertyId::Longhand(LonghandId::from_index(index).expect("every slot is filled"));
            let definition = definitions.definition(id).expect("every longhand has a definition");
            let tokens = match definitions.initial_value(id) {
                Some(CssValue::List(tokens)) => tokens,
                Some(value) => vec![value],
                None => Vec::new(),
            };
            if !definition.matches(&tokens) && !KNOWN_MISMATCHES.contains(&id.name()) {
                mismatched.push(format!("{} = {:?}", id.name(), id.initial_source()));
            }
        }
        assert!(
            mismatched.is_empty(),
            "initial values that do not match their grammar:\n{}",
            mismatched.join("\n")
        );
    }
}
