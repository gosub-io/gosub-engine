use compact_str::{CompactString, ToCompactString};
use cow_utils::CowUtils;
use log::warn;

use crate::media_query::MediaQueryList;
use crate::node::{Node as CssNode, NodeType, TypeSelectorName};
use crate::stylesheet::note_dropped;
use crate::stylesheet::MediaConditions;
use crate::stylesheet::{
    AttributeSelector, Combinator, CssDeclaration, CssRule, CssSelector, CssSelectorPart, CssStylesheet, CssValue,
    FontFace, ImportRule, MatcherType, NthKind, NthSelector, PropertyRule,
};
use crate::supports::SupportsCondition;
use crate::tokenizer::NumberKind;
use crate::value_pool::ValuePool;
use gosub_interface::css3::{CssDropped, CssDroppedKind, CssOrigin};
use gosub_shared::errors::{CssError, CssResult};
use gosub_shared::memory::{HeapSize as _, Walk};
use std::num::IntErrorKind;
use std::sync::Arc;

/*

Given the following css:

    * { color: red; }
    h1 { color: blue; }
    h3, h4 { color: rebeccapurple; }
    ul > li { color: green; }

this will parse to an AST, which this function turns into the following structure:

CssStylesheet
    Rule
        SelectorList
            SelectorGroup
                Selector: Universal *
    Rule
        SelectorList
            SelectorGroup
                part: Ident h1
    Rule
        SelectorList
            Selector
                part: Ident h3
            Selector
                part: Ident h4
    Rule
        SelectorList
            Selector
                part: Ident	ul
                part: Combinator	>
                part: Ident	li

In case of h3, h4, the SelectorList contains two entries in the SelectorList, each with a single Selector. But having 2 rules with each one single
selector list entry would have been the same thing:

    Rule
        SelectorList
            Selector
                part: Ident h3
    Rule
        SelectorList
            Selector
                part: Ident h4

in css:
    h3, h4 { color: rebeccapurple; }
vs
    h3 { color: rebeccapurple; }
    h4 { color: rebeccapurple; }
*/

/// The four pseudo-elements CSS2 allowed to be written with a single colon. Selectors Level 4
/// keeps them valid for compatibility; every other `:name` is a pseudo-class.
fn is_legacy_pseudo_element(name: &str) -> bool {
    name.eq_ignore_ascii_case("before")
        || name.eq_ignore_ascii_case("after")
        || name.eq_ignore_ascii_case("first-line")
        || name.eq_ignore_ascii_case("first-letter")
}

/// Whether `parts` is a valid argument of a forgiving selector list. A pseudo-element
/// invalidates it, as `:is()` cannot represent one (Selectors L4 §4.2); an unknown pseudo-class
/// already failed to parse. The lists of `:not()`, `:has()` and `of S` are not forgiving, so one
/// invalid member there invalidates the argument that holds them. Nested `:is()` and `:where()`
/// lists were filtered when they were converted.
fn is_valid_forgiving_argument(parts: &[CssSelectorPart]) -> bool {
    parts.iter().all(|part| match part {
        CssSelectorPart::PseudoElement(_) | CssSelectorPart::Slotted(_) => false,
        CssSelectorPart::Not(list) | CssSelectorPart::Has(list) => {
            list.iter().all(|complex| is_valid_forgiving_argument(complex))
        }
        CssSelectorPart::Nth(nth) => nth
            .of
            .iter()
            .flatten()
            .all(|complex| is_valid_forgiving_argument(complex)),
        _ => true,
    })
}

/// Converts the arguments of `:is()` or `:where()`, leaving out the invalid ones: the list is
/// forgiving, so they drop alone, and they count toward neither matching nor specificity. Each
/// member converts on its own, so one that fails here (`:nth-of-type(1 of .x)`) drops alone too.
fn convert_forgiving_selector_list(
    arguments: Vec<CssNode>,
    cx: &SelectorContext,
    parent: Option<&ParentRule>,
) -> Vec<Vec<CssSelectorPart>> {
    let mut list = vec![];
    for argument in arguments {
        let members = match argument.node_type {
            NodeType::SelectorList { selectors } => selectors,
            other => vec![CssNode::new(other, argument.location)],
        };
        for member in members {
            if let Ok(converted) = convert_selector_list(vec![member], false, cx, parent) {
                list.extend(
                    converted
                        .into_iter()
                        .filter(|complex| is_valid_forgiving_argument(complex)),
                );
            }
        }
    }
    list
}

/// Whether the `[`/`]` in `nodes` pair up into line-name lists whose every entry is an
/// identifier css-grid allows (css-grid-2 §7.2: any `<custom-ident>` except `span` and `auto`;
/// a `<custom-ident>` itself excludes the CSS-wide keywords and `default`). Function arguments
/// are checked the same way, each as its own list.
fn line_names_are_valid(nodes: &[CssNode]) -> bool {
    let mut open = false;
    for node in nodes {
        match &node.node_type {
            NodeType::Operator { value, .. } if value == "[" => {
                if open {
                    return false;
                }
                open = true;
            }
            NodeType::Operator { value, .. } if value == "]" => {
                if !open {
                    return false;
                }
                open = false;
            }
            NodeType::Ident { value } if open => {
                let excluded = [
                    "span",
                    "auto",
                    "default",
                    "initial",
                    "inherit",
                    "unset",
                    "revert",
                    "revert-layer",
                ];
                if excluded.iter().any(|k| value.eq_ignore_ascii_case(k)) {
                    return false;
                }
            }
            _ if open => return false,
            NodeType::Function { arguments, .. } if !line_names_are_valid(arguments) => return false,
            _ => {}
        }
    }
    !open
}

/// Whether every math expression in this value node spaces its `+` and `-` the way
/// css-values-4 §10.1 requires: whitespace on *both* sides.
///
/// The rule exists because the sign is otherwise part of the number - `calc(1px -2px)` is two
/// adjacent values, not a subtraction - and a UA that guessed would accept CSS no other UA does.
///
/// `in_math` tracks whether we are inside a math function's arguments, because the rule applies
/// only there: the `+` in `rgb(1 2 3 / +0.5)` is not arithmetic.
///
/// A `calc()` body is its own node type rather than a function with arguments, so it needs its
/// own arm - without one, `calc(1px+ 2px)` was folded to `3px` while the same expression inside
/// `min()` was rejected.
fn math_spacing_is_valid(node: &CssNode, in_math: bool) -> bool {
    match &node.node_type {
        NodeType::Operator {
            value,
            space_before,
            space_after,
        } if in_math && (value == "+" || value == "-") => *space_before && *space_after,
        NodeType::Function { name, arguments } => {
            // A math function nested anywhere still has to obey the rule, so the flag only ever
            // turns on as we descend.
            // A vendor-prefixed one too: `-webkit-calc()` is parsed and evaluated as `calc()`.
            let inside = in_math
                || crate::functions::registry::is_math(name)
                || crate::matcher::syntax_matcher::strip_vendor_prefix(name)
                    .is_some_and(crate::functions::registry::is_math);
            arguments.iter().all(|arg| math_spacing_is_valid(arg, inside))
        }
        // `calc()` is parsed by a path of its own and keeps its body as a flat token list, so it
        // is not a `Function` and has to be descended into separately. Everything in there is
        // arithmetic by definition.
        NodeType::Calc { tokens } => tokens.iter().all(|token| math_spacing_is_valid(token, true)),
        _ => true,
    }
}

/// Convert a functional pseudo-class's selector-list argument (as `:not()` takes) into one
/// compound per comma-separated selector. `relative` lets each open with a combinator, as the
/// relative selectors of `:has()` do.
fn convert_selector_list(
    arguments: Vec<CssNode>,
    relative: bool,
    cx: &SelectorContext,
    parent: Option<&ParentRule>,
) -> CssResult<Vec<Vec<CssSelectorPart>>> {
    let mut out = FlatSelectors::default();
    for argument in arguments {
        let selectors = match argument.node_type {
            NodeType::SelectorList { selectors } => selectors,
            // A single selector with no comma parses as a bare `Selector`.
            NodeType::Selector { children } => {
                convert_selector_children(children, &mut out, relative, cx, parent)?;
                continue;
            }
            _ => continue,
        };
        // Each selector of the list is a complex selector of its own.
        for selector in selectors {
            if let NodeType::Selector { children } = selector.node_type {
                convert_selector_children(children, &mut out, relative, cx, parent)?;
            }
        }
    }

    Ok(out.into_lists())
}

/// Converts the argument of an `:nth-*()` pseudo-class: `An+B` (or a bare integer), and for
/// `:nth-child()` and `:nth-last-child()` an optional `of S`.
fn convert_nth(
    kind: NthKind,
    arguments: Vec<CssNode>,
    cx: &SelectorContext,
    parent: Option<&ParentRule>,
) -> CssResult<NthSelector> {
    let Some(NodeType::Nth { nth, selector }) = arguments.into_iter().next().map(|node| node.node_type) else {
        return Err(CssError::new(&format!(":{}() without an argument", kind.name())));
    };

    // An integer outside the supported range is clamped, not invalid (css-values-4 §5.2). No
    // sibling index comes near i32::MAX, so a clamped coefficient matches what the exact one would.
    let integer = |text: &str| match text.parse::<i32>() {
        Ok(value) => Ok(value),
        Err(e) if *e.kind() == IntErrorKind::PosOverflow => Ok(i32::MAX),
        Err(e) if *e.kind() == IntErrorKind::NegOverflow => Ok(i32::MIN),
        Err(_) => Err(CssError::new(&format!("An+B coefficient {text:?} is not an integer"))),
    };
    let (a, b) = match nth.node_type {
        NodeType::AnPlusB { a, b } => (integer(&a)?, integer(&b)?),
        // `as` saturates, which is the clamp.
        NodeType::Number {
            value,
            kind: NumberKind::Integer,
        } => (0, value as i32),
        _ => return Err(CssError::new(&format!("invalid argument to :{}()", kind.name()))),
    };

    // `of S` is defined for the child-counting pair only (Selectors L4 §14.4).
    let of = match selector {
        Some(_) if kind.of_type() => return Err(CssError::new(&format!(":{}() takes no `of`", kind.name()))),
        Some(selector) => {
            let list = convert_selector_list(vec![*selector], false, cx, parent)?;
            if holds_pseudo_element(&list) {
                return Err(CssError::new(&format!(":{}() of a pseudo-element", kind.name())));
            }
            Some(list)
        }
        None => None,
    };

    Ok(NthSelector { kind, a, b, of })
}

/// Normalises the arguments of `:has()` into relative selectors that each open with exactly one
/// combinator: a selector written without one gets the descendant combinator the grammar implies
/// (Selectors L4 §3.4).
fn relative_selectors(list: Vec<Vec<CssSelectorPart>>) -> Vec<Vec<CssSelectorPart>> {
    list.into_iter()
        .map(|mut parts| {
            if !matches!(parts.first(), Some(CssSelectorPart::Combinator(_))) {
                parts.insert(0, CssSelectorPart::Combinator(Combinator::Descendant));
            }
            parts
        })
        .collect()
}

/// Whether a complex selector of `list` has a pseudo-element, which `:not()`, `:has()` and
/// `of S` cannot represent any more than `:is()` can. One nested deeper failed already.
fn holds_pseudo_element(list: &[Vec<CssSelectorPart>]) -> bool {
    list.iter()
        .flatten()
        .any(|part| matches!(part, CssSelectorPart::PseudoElement(_) | CssSelectorPart::Slotted(_)))
}

/// Whether `parts` has a `:has()`, also inside a `:not()` or an `of S`. The forgiving lists of
/// `:is()` and `:where()` are not looked into.
fn holds_has(parts: &[CssSelectorPart]) -> bool {
    parts.iter().any(|part| match part {
        CssSelectorPart::Has(_) => true,
        CssSelectorPart::Not(list) => list.iter().any(|complex| holds_has(complex)),
        CssSelectorPart::Nth(nth) => nth.of.iter().flatten().any(|complex| holds_has(complex)),
        _ => false,
    })
}

/// The argument of `:host()` and `::slotted()`, which is one compound selector: `p q` and
/// `p, q` are invalid (css-scoping-1 §3.2.1, §3.3).
fn one_compound(list: Vec<Vec<CssSelectorPart>>) -> CssResult<Vec<Vec<CssSelectorPart>>> {
    let compound = |parts: &[CssSelectorPart]| {
        !parts
            .iter()
            .any(|part| matches!(part, CssSelectorPart::Combinator(combinator) if *combinator != Combinator::Namespace))
    };
    match list.as_slice() {
        [parts] if compound(parts) => Ok(list),
        _ => Err(CssError::new("Invalid selector: expected one compound selector")),
    }
}

/// What converting a sheet's selectors needs to know of the sheet: the namespace prefixes its
/// `@namespace` rules declare, and whether it is the user-agent sheet.
pub(crate) struct SelectorContext {
    /// Each prefix and the URL it stands for. Prefixes are case-sensitive (css-namespaces-3 §2.1).
    namespaces: Vec<(CompactString, CompactString)>,
    /// Whether an `@namespace` rule may still come: only `@charset`, `@import`, layer statements
    /// and other `@namespace` rules may precede one (css-namespaces-3 §2.1).
    namespaces_open: bool,
    /// Whether an `@import` or `@namespace` rule was kept; a layer statement after one closes
    /// the `@namespace` window like any other rule.
    seen_import_or_namespace: bool,
    /// The user-agent sheet is the browser's own, written for an engine that puts classes and
    /// attributes after its internal pseudo-elements (`::-internal-reveal.reveal`). Those match
    /// nothing here, but it is no reason to drop the rules that hold them.
    user_agent: bool,
}

impl SelectorContext {
    pub(crate) fn new(origin: CssOrigin) -> Self {
        Self {
            namespaces: Vec::new(),
            namespaces_open: true,
            seen_import_or_namespace: false,
            user_agent: origin == CssOrigin::UserAgent,
        }
    }

    /// Declare `prefix`; a later declaration of a prefix replaces the earlier one.
    fn declare(&mut self, prefix: CompactString, url: CompactString) {
        match self.namespaces.iter_mut().find(|(known, _)| *known == prefix) {
            Some((_, known)) => *known = url,
            None => self.namespaces.push((prefix, url)),
        }
    }

    fn url(&self, prefix: &str) -> Option<&CompactString> {
        self.namespaces
            .iter()
            .find(|(known, _)| known == prefix)
            .map(|(_, url)| url)
    }
}

/// The user-action pseudo-classes, which may follow any pseudo-element (Selectors L4 §3.6.3).
const USER_ACTION_PSEUDO_CLASSES: [&str; 5] = ["active", "focus", "focus-visible", "focus-within", "hover"];

/// The pseudo-classes Blink takes after its scrollbar pseudo-elements.
const SCROLLBAR_PSEUDO_CLASSES: [&str; 15] = [
    "active",
    "corner-present",
    "decrement",
    "disabled",
    "double-button",
    "enabled",
    "end",
    "horizontal",
    "hover",
    "increment",
    "no-button",
    "single-button",
    "start",
    "vertical",
    "window-inactive",
];

/// The pseudo-elements that stand for an element of their own, and so take any pseudo-class after
/// them (css-pseudo-4 §5).
/// `::-webkit-file-upload-button` is the older name of `::file-selector-button`.
const ELEMENT_BACKED_PSEUDO_ELEMENTS: [&str; 4] = [
    "details-content",
    "file-selector-button",
    "part",
    "-webkit-file-upload-button",
];

fn pseudo_element_name(element: &CssSelectorPart) -> &str {
    match element {
        CssSelectorPart::PseudoElement(name) => name.as_str(),
        _ => "",
    }
}

/// Whether `part` may follow the pseudo-element `element` in a compound (Selectors L4 §3.6.3,
/// css-pseudo-4 §5).
///
/// Another pseudo-element may after `::slotted()` and an element-backed one, and otherwise only
/// as one of the defined pairs of [`is_sub_pseudo_element`]. After an element-backed one (`::part()`,
/// `::file-selector-button`, `::details-content`) any pseudo-class may, `:not()`, `:is()` and
/// `:where()` of anything included. After any other one only a user-action pseudo-class, a
/// pseudo-class the pseudo-element defines for itself, and `:not()`, `:is()` and `:where()` of
/// those alone; [`prune_after_pseudo_elements`] has already taken the rest out of an `:is()` or
/// a `:where()`. The only pseudo-elements known here to define pseudo-classes are the ones Blink
/// has: `::-webkit-scrollbar*` and `::-webkit-resizer` take the scrollbar ones, `::selection`
/// takes `:window-inactive`.
fn may_follow_pseudo_element(element: &CssSelectorPart, part: &CssSelectorPart) -> bool {
    let name = pseudo_element_name(element);
    if ELEMENT_BACKED_PSEUDO_ELEMENTS
        .iter()
        .any(|backed| name.eq_ignore_ascii_case(backed))
    {
        return matches!(
            part,
            CssSelectorPart::PseudoElement(_)
                | CssSelectorPart::Slotted(_)
                | CssSelectorPart::PseudoClass(_)
                | CssSelectorPart::Not(_)
                | CssSelectorPart::Is(_)
                | CssSelectorPart::Where(_)
                | CssSelectorPart::Nth(_)
                | CssSelectorPart::Lang(_)
                | CssSelectorPart::Has(_)
                | CssSelectorPart::Host(_)
        );
    }
    let own = own_pseudo_classes(name);
    match (element, part) {
        (CssSelectorPart::Slotted(_), CssSelectorPart::PseudoElement(_) | CssSelectorPart::Slotted(_)) => true,
        (_, CssSelectorPart::PseudoElement(next)) => is_sub_pseudo_element(name, next),
        (_, CssSelectorPart::Slotted(_)) => false,
        _ => is_state_after_pseudo_element(part, own),
    }
}

/// Whether `::name::next` is a pseudo-element a spec defines on another one: `::marker` of
/// `::before` and `::after` (css-pseudo-4 §4.2), `::scroll-marker` of `::column`
/// (css-overflow-5). Any other pair, `::before::before` too, is invalid.
fn is_sub_pseudo_element(name: &str, next: &str) -> bool {
    let is = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    ((is(name, "before") || is(name, "after")) && is(next, "marker"))
        || (is(name, "column") && is(next, "scroll-marker"))
}

/// The pseudo-classes the pseudo-element `name` defines for itself.
fn own_pseudo_classes(name: &str) -> &'static [&'static str] {
    let scrollbar = name
        .get(..17)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("-webkit-scrollbar"))
        || name.eq_ignore_ascii_case("-webkit-resizer");
    if scrollbar {
        &SCROLLBAR_PSEUDO_CLASSES
    } else if name.eq_ignore_ascii_case("selection") {
        &["window-inactive"]
    } else {
        &[]
    }
}

/// Take out of each `:is()` and `:where()` that follows a pseudo-element the arguments that may
/// not follow it, at any depth: inside one another and inside a `:not()`, innermost first. Both
/// take a forgiving list, so an argument that is invalid there is dropped alone and the rule
/// stays; what is left decides the specificity. `:not()` is not forgiving: its own arguments are
/// left to [`check_complex`].
fn prune_after_pseudo_elements(parts: &mut [CssSelectorPart]) {
    let mut own: Option<&'static [&'static str]> = None;
    for part in parts {
        match part {
            CssSelectorPart::Combinator(_) => own = None,
            CssSelectorPart::PseudoElement(name) => {
                let backed = ELEMENT_BACKED_PSEUDO_ELEMENTS
                    .iter()
                    .any(|backed| name.eq_ignore_ascii_case(backed));
                own = (!backed).then(|| own_pseudo_classes(name));
            }
            CssSelectorPart::Slotted(_) => own = Some(&[]),
            _ => {
                if let Some(own) = own {
                    prune_after_pseudo_element(part, own);
                }
            }
        }
    }
}

/// [`prune_after_pseudo_elements`] for one part that follows a pseudo-element taking the
/// pseudo-classes `own`.
fn prune_after_pseudo_element(part: &mut CssSelectorPart, own: &[&str]) {
    match part {
        CssSelectorPart::Is(list) | CssSelectorPart::Where(list) => {
            list.iter_mut()
                .flatten()
                .for_each(|inner| prune_after_pseudo_element(inner, own));
            list.retain(|complex| complex.iter().all(|inner| is_state_after_pseudo_element(inner, own)));
        }
        CssSelectorPart::Not(list) => list
            .iter_mut()
            .flatten()
            .for_each(|inner| prune_after_pseudo_element(inner, own)),
        _ => {}
    }
}

/// Whether `part` is a user-action pseudo-class, one of `own`, or a logical combination of
/// those. Pseudo-class names were lowercased when they were converted.
fn is_state_after_pseudo_element(part: &CssSelectorPart, own: &[&str]) -> bool {
    match part {
        CssSelectorPart::PseudoClass(name) => {
            USER_ACTION_PSEUDO_CLASSES.contains(&name.as_str()) || own.contains(&name.as_str())
        }
        CssSelectorPart::Not(list) | CssSelectorPart::Is(list) | CssSelectorPart::Where(list) => list
            .iter()
            .flatten()
            .all(|inner| is_state_after_pseudo_element(inner, own)),
        _ => false,
    }
}

/// Checks the shape of one complex selector (Selectors L4 §3.1): compounds joined by single
/// combinators, with none at either end - a relative selector may open with one - and at most
/// one type selector per compound, written first, and after a pseudo-element only what
/// [`may_follow_pseudo_element`] allows. The parser lets all of these through, so `p >`,
/// `p > > q`, `div/**/p`, `::before p` and an empty member of a list (`p,,q`) are caught here.
fn check_complex(parts: &[CssSelectorPart], relative: bool, user_agent: bool) -> CssResult<()> {
    let invalid = |why: &str| Err(CssError::new(format!("Invalid selector: {why}").as_str()));
    if parts.is_empty() {
        return invalid("empty selector");
    }

    // Parts of the current compound seen so far.
    let mut compound = 0;
    // The last pseudo-element of the current compound, if it has one. No combinator may follow
    // it; the user-agent sheet is let off the rest of `may_follow_pseudo_element`.
    let mut pseudo_element = None;
    for (i, part) in parts.iter().enumerate() {
        if let Some(element) = pseudo_element {
            let may_follow = match part {
                CssSelectorPart::Combinator(_) => false,
                _ if user_agent => true,
                _ => may_follow_pseudo_element(element, part),
            };
            if !may_follow {
                return invalid("a selector after a pseudo-element");
            }
        }
        match part {
            // `svg|p` is kept as `<url> | p`, and `|p` as `"" | p`: a namespace, then the type
            // it qualifies, all one compound.
            CssSelectorPart::Combinator(Combinator::Namespace) => {
                let qualifies = |part: Option<&CssSelectorPart>| {
                    matches!(part, Some(CssSelectorPart::Type(_) | CssSelectorPart::Universal))
                };
                if compound != 1 || !qualifies(parts.get(i - 1)) || !qualifies(parts.get(i + 1)) {
                    return invalid("a namespace that does not qualify a type selector");
                }
                continue;
            }
            CssSelectorPart::Combinator(_) => {
                if i == 0 && !relative {
                    return invalid("starts with a combinator");
                }
                if i > 0 && compound == 0 {
                    return invalid("two combinators in a row");
                }
                compound = 0;
                continue;
            }
            CssSelectorPart::Type(_) | CssSelectorPart::Universal => {
                let after_namespace = i > 0 && parts[i - 1] == CssSelectorPart::Combinator(Combinator::Namespace);
                if compound > 0 && !after_namespace {
                    return invalid("a type selector that is not first in its compound");
                }
            }
            CssSelectorPart::PseudoElement(_) | CssSelectorPart::Slotted(_) => pseudo_element = Some(part),
            _ => {}
        }
        compound += 1;
    }
    if compound == 0 {
        return invalid("ends with a combinator");
    }
    Ok(())
}

/// The language ranges of a `:lang()`, each as written (ident or string).
fn convert_lang_ranges(arguments: Vec<CssNode>) -> CssResult<Vec<CompactString>> {
    let Some(NodeType::Value { children }) = arguments.into_iter().next().map(|node| node.node_type) else {
        return Err(CssError::new(":lang() without language ranges"));
    };
    children
        .into_iter()
        .map(|child| match child.node_type {
            NodeType::Ident { value } | NodeType::String { value } => Ok(value),
            _ => Err(CssError::new("invalid language range in :lang()")),
        })
        .collect()
}

/// Selector parts laid end to end, one complex selector after another, which is how
/// `CssSelector` keeps them: building them that way spares a `Vec` per complex selector and the
/// one holding them.
#[derive(Default)]
struct FlatSelectors {
    parts: Vec<CssSelectorPart>,
    /// Where each complex selector after the first begins in `parts`.
    starts: Vec<usize>,
    /// Where the complex selector being built begins in `parts`.
    open: usize,
}

impl FlatSelectors {
    /// End the complex selector being built, which has to be a valid one: an empty one, as in
    /// `p,,q`, makes the whole list invalid (a compound with no parts would match every element
    /// vacuously).
    fn close(&mut self, relative: bool, user_agent: bool) -> CssResult<()> {
        if !user_agent {
            prune_after_pseudo_elements(&mut self.parts[self.open..]);
        }
        check_complex(&self.parts[self.open..], relative, user_agent)?;
        if self.open > 0 {
            self.starts.push(self.open);
        }
        self.open = self.parts.len();
        Ok(())
    }

    /// `None` when there is no complex selector at all.
    fn into_selector(self) -> Option<CssSelector> {
        (!self.parts.is_empty()).then(|| CssSelector::from_flat(self.parts, &self.starts))
    }

    fn into_lists(mut self) -> Vec<Vec<CssSelectorPart>> {
        if self.parts.is_empty() {
            return vec![];
        }
        let mut lists = Vec::with_capacity(self.starts.len() + 1);
        for &start in self.starts.iter().rev() {
            lists.push(self.parts.split_off(start));
        }
        lists.push(self.parts);
        lists.reverse();
        lists
    }
}

/// Convert the children of one `Selector` AST node into complex selectors, appended to `out`. A
/// comma ends one and starts the next. An error when any of them is invalid.
///
/// `parent` is the style rule the selector is nested in, which is what `&` stands for.
fn convert_selector_children(
    children: Vec<CssNode>,
    out: &mut FlatSelectors,
    relative: bool,
    cx: &SelectorContext,
    parent: Option<&ParentRule>,
) -> CssResult<()> {
    // One part per node but the commas, so the list is sized here rather than doubled into
    // place: `CssSelector` keeps this vector as it is given it, and the slots a doubling claimed
    // would stay unused for as long as the sheet is loaded.
    let commas = children
        .iter()
        .filter(|node| matches!(node.node_type, NodeType::Comma))
        .count();
    out.parts.reserve_exact(children.len() - commas);
    for node in children {
        let part = match node.node_type {
            NodeType::Ident { value } => CssSelectorPart::Type(value),
            NodeType::ClassSelector { value } => CssSelectorPart::Class(value),
            NodeType::Combinator { value } => {
                let combinator = match value.as_str() {
                    ">" => Combinator::Child,
                    "+" => Combinator::NextSibling,
                    "~" => Combinator::SubsequentSibling,
                    " " => Combinator::Descendant,
                    "||" => Combinator::Column,
                    "|" => Combinator::Namespace,
                    _ => return Err(CssError::new(format!("Unknown combinator: {value}").as_str())),
                };

                CssSelectorPart::Combinator(combinator)
            }
            NodeType::IdSelector { value } => CssSelectorPart::Id(value),
            NodeType::TypeSelector { namespace, value } => {
                // A namespace is kept as a type holding its URL, then the namespace combinator,
                // ahead of the type it qualifies; the matcher compares the URL with the
                // element's. The empty one of `|p` is no namespace at all.
                let url = match &namespace {
                    // `*|p` is `p` in any namespace, and so is a bare `p`: the default namespace
                    // an `@namespace` rule can set is not read.
                    None | Some(TypeSelectorName::Wildcard) => None,
                    Some(TypeSelectorName::Ident(prefix)) if prefix.is_empty() => Some(CompactString::default()),
                    // A prefix means only what an `@namespace` rule declares it to, so an
                    // undeclared one is invalid (Selectors L4 §5.3). That includes an escaped `\*`.
                    Some(TypeSelectorName::Ident(prefix)) => match cx.url(prefix) {
                        Some(url) => Some(url.clone()),
                        None => return Err(CssError::new(format!("Undeclared namespace prefix: {prefix}").as_str())),
                    },
                };
                if let Some(url) = url {
                    out.parts.extend([
                        CssSelectorPart::Type(url),
                        CssSelectorPart::Combinator(Combinator::Namespace),
                    ]);
                }
                match value {
                    TypeSelectorName::Wildcard => CssSelectorPart::Universal,
                    TypeSelectorName::Ident(value) => CssSelectorPart::Type(value),
                }
            }
            // CSS2 spelled the pseudo-*elements* with a single colon, and that is still
            // what most older stylesheets use (`.container:after` for the clearfix
            // idiom). The tokenizer can only see one colon and reports a pseudo-class,
            // so re-classify the four legacy names here - matching them as pseudo-classes
            // would silently generate no box at all.
            NodeType::PseudoClassSelector { value, .. } => {
                // `:not()` carries a real selector list, which the parser has already built. Keep
                // it structured instead of flattening it to the string ":not(.foo)": matched as an
                // opaque name it can never be evaluated, and the whole rule silently applies to
                // nothing.
                if let NodeType::Function { name, arguments } = value.node_type {
                    if name.eq_ignore_ascii_case("not") {
                        let list = convert_selector_list(arguments, false, cx, parent)?;
                        if holds_pseudo_element(&list) {
                            return Err(CssError::new("Invalid selector: :not() of a pseudo-element"));
                        }
                        CssSelectorPart::Not(list)
                    } else if let Some(kind) = NthKind::from_name(&name) {
                        CssSelectorPart::Nth(Box::new(convert_nth(kind, arguments, cx, parent)?))
                    } else if name.eq_ignore_ascii_case("lang") {
                        CssSelectorPart::Lang(convert_lang_ranges(arguments)?)
                    } else if name.eq_ignore_ascii_case("is") || name.eq_ignore_ascii_case("matches") {
                        CssSelectorPart::Is(convert_forgiving_selector_list(arguments, cx, parent))
                    } else if name.eq_ignore_ascii_case("where") {
                        CssSelectorPart::Where(convert_forgiving_selector_list(arguments, cx, parent))
                    } else if name.eq_ignore_ascii_case("has") {
                        // Rebuilding the parent costs a copy of it, so only for an argument that uses it.
                        let uses_parent = arguments.iter().any(|argument| count_nesting(argument) > 0);
                        let inside = parent.filter(|_| uses_parent).map(ParentRule::inside_has);
                        let parent = inside.as_ref().or(parent);
                        let list = convert_selector_list(arguments, true, cx, parent)?;
                        // Neither a pseudo-element nor another `:has()` may be inside one
                        // (Selectors L4 §4.5).
                        if holds_pseudo_element(&list) || list.iter().any(|complex| holds_has(complex)) {
                            return Err(CssError::new(
                                "Invalid selector: :has() of a pseudo-element or a :has()",
                            ));
                        }
                        CssSelectorPart::Has(relative_selectors(list))
                    } else if name.eq_ignore_ascii_case("host") {
                        // `:host(<selector>)` - the condition is matched against the host
                        // element itself, so it has to stay structured like `:not()`'s.
                        CssSelectorPart::Host(Some(one_compound(convert_selector_list(
                            arguments, false, cx, parent,
                        )?)?))
                    } else {
                        // Any other functional pseudo-class keeps its serialized form, which is
                        // what the matcher's name-based arms expect.
                        CssSelectorPart::PseudoClass(
                            CssNode::new(NodeType::Function { name, arguments }, node.location).to_compact_string(),
                        )
                    }
                } else {
                    let name = value.to_compact_string();
                    if is_legacy_pseudo_element(&name) {
                        CssSelectorPart::PseudoElement(name)
                    } else if name.eq_ignore_ascii_case("host") {
                        CssSelectorPart::Host(None)
                    } else {
                        // Pseudo-class names are ASCII case-insensitive; the matcher compares
                        // them lowercased.
                        CssSelectorPart::PseudoClass(name.cow_to_ascii_lowercase().into())
                    }
                }
            }
            NodeType::PseudoElementSelector { value, arguments } => {
                // `::slotted(<selector>)` keeps its argument; every other functional
                // pseudo-element is still matched by name alone.
                match arguments {
                    Some(args) if value.eq_ignore_ascii_case("slotted") => {
                        CssSelectorPart::Slotted(one_compound(convert_selector_list(vec![*args], false, cx, parent)?)?)
                    }
                    _ => CssSelectorPart::PseudoElement(value),
                }
            }
            NodeType::AttributeSelector {
                name,
                value,
                flags,
                matcher,
            } => {
                let matcher = match matcher {
                    None => MatcherType::None,

                    Some(matcher) => {
                        if let NodeType::Operator { value: op, .. } = &matcher.node_type {
                            match op.as_str() {
                                "=" => MatcherType::Equals,
                                "~=" => MatcherType::Includes,
                                "|=" => MatcherType::DashMatch,
                                "^=" => MatcherType::PrefixMatch,
                                "$=" => MatcherType::SuffixMatch,
                                "*=" => MatcherType::SubstringMatch,
                                _ => {
                                    warn!("Unsupported matcher: {matcher:?}");
                                    MatcherType::Equals
                                }
                            }
                        } else {
                            warn!("Unsupported matcher: {matcher:?}");
                            MatcherType::Equals
                        }
                    }
                };

                CssSelectorPart::Attribute(Box::new(AttributeSelector {
                    name,
                    matcher,
                    value,
                    case_insensitive: flags.eq_ignore_ascii_case("i"),
                }))
            }
            NodeType::NestingSelector => match parent {
                // A type selector comes first in its compound, so a parent that starts with one
                // goes in an `:is()` where the `&` is not first: `.c&` under `div` is `.c:is(div)`.
                Some(parent)
                    if matches!(
                        parent.reference.first(),
                        Some(CssSelectorPart::Type(_) | CssSelectorPart::Universal)
                    ) && out.parts[out.open..].last().is_some_and(
                        |part| !matches!(part, CssSelectorPart::Combinator(c) if *c != Combinator::Namespace),
                    ) =>
                {
                    CssSelectorPart::Is(vec![parent.reference.clone()])
                }
                Some(parent) => {
                    out.parts.extend_from_slice(&parent.reference);
                    continue;
                }
                // Outside every style rule `&` means `:scope`, which in a stylesheet is the root
                // element, and it adds no specificity (css-nesting-1 §3).
                None => CssSelectorPart::Where(vec![vec![CssSelectorPart::PseudoClass("root".into())]]),
            },
            NodeType::Comma => {
                out.close(relative, cx.user_agent)?;
                continue;
            }
            other => {
                // Both the text and the shape: the text says which selector an author has to
                // look at, the shape which node type the converter is missing.
                let part = CssNode::new(other, node.location);
                return Err(CssError::new(
                    format!("Unsupported selector part: {part} ({:?})", part.node_type).as_str(),
                ));
            }
        };
        out.parts.push(part);
    }

    out.close(relative, cx.user_agent)
}

/// A style rule as the rules nested in it see it: the selector `&` stands for.
///
/// Nested rules are flattened while the sheet is built, so `.a { &:hover {} .b {} }` reaches the
/// cascade as `.a:hover` and `.a .b` and nothing past the converter knows about nesting. `&` is
/// defined as `:is(<the parent's selector list>)` (css-nesting-1 §3). A parent with one complex
/// selector is written out instead where that means the same: it has the same specificity, and
/// the rule index and the ancestor filter can read a class that is not wrapped in `:is()`.
struct ParentRule {
    /// The parent's selector list, for declarations that follow a nested rule.
    selector: CssSelector,
    /// What `&` stands for at the start of a nested selector.
    leading: Vec<CssSelectorPart>,
    /// What `&` stands for everywhere else. It differs from `leading` when the parent has a
    /// combinator: in `.x &` under `.a .b`, `.x` may sit above, below or on the `.a`.
    reference: Vec<CssSelectorPart>,
    /// How many bytes one use of the parent's selector copies.
    weight: usize,
}

impl ParentRule {
    fn new(selector: CssSelector) -> Self {
        // `:is()` cannot represent a pseudo-element, and neither can `&`. A list left empty
        // matches nothing, which is what a rule nested in `.a::before` should match.
        let mut complexes: Vec<Vec<CssSelectorPart>> = selector
            .complexes()
            .filter(|complex| is_valid_forgiving_argument(complex))
            .map(<[_]>::to_vec)
            .collect();

        let (leading, reference) = if selector.complex_count() == 1 && complexes.len() == 1 {
            let own = complexes.remove(0);
            let reference = if own.iter().any(|part| matches!(part, CssSelectorPart::Combinator(_))) {
                vec![CssSelectorPart::Is(vec![own.clone()])]
            } else {
                own.clone()
            };
            (own, reference)
        } else {
            let list = vec![CssSelectorPart::Is(complexes)];
            (list.clone(), list)
        };
        let mut walk = Walk::new();
        selector.heap_size(&mut walk);
        let weight = walk.owned();

        Self {
            selector,
            leading,
            reference,
            weight,
        }
    }

    /// The parent as `&` means it inside `:has()`. A `:has()` cannot hold another one, so a parent
    /// selector with a `:has()` matches nothing there and has no specificity, as one with a
    /// pseudo-element does everywhere (<https://github.com/w3c/csswg-drafts/issues/9600>).
    fn inside_has(&self) -> Self {
        Self::new(CssSelector::new(
            self.selector.complexes().filter_map(without_has).collect(),
        ))
    }
}

/// `parts` with every selector that holds a `:has()` taken out of its `:is()` and `:where()`
/// lists, or `None` when a `:has()` stands anywhere else, which leaves nothing to match.
fn without_has(parts: &[CssSelectorPart]) -> Option<Vec<CssSelectorPart>> {
    let forgiving = |list: &[Vec<CssSelectorPart>]| list.iter().filter_map(|complex| without_has(complex)).collect();
    // One invalid selector invalidates a list that is not forgiving, but it may hold one that is.
    let strict =
        |list: &[Vec<CssSelectorPart>]| -> Option<Vec<_>> { list.iter().map(|complex| without_has(complex)).collect() };
    parts
        .iter()
        .map(|part| {
            Some(match part {
                CssSelectorPart::Has(_) => return None,
                CssSelectorPart::Is(list) => CssSelectorPart::Is(forgiving(list)),
                CssSelectorPart::Where(list) => CssSelectorPart::Where(forgiving(list)),
                CssSelectorPart::Not(list) => CssSelectorPart::Not(strict(list)?),
                CssSelectorPart::Host(Some(list)) => CssSelectorPart::Host(Some(strict(list)?)),
                CssSelectorPart::Nth(nth) => {
                    let mut nth = nth.clone();
                    if let Some(list) = &mut nth.of {
                        *list = strict(list)?;
                    }
                    CssSelectorPart::Nth(nth)
                }
                _ => part.clone(),
            })
        })
        .collect()
}

/// How many bytes nested style rules may still copy from their parents.
///
/// Every `&` copies the parent's selector, so `&& { && { ... } }` doubles it at each level and a
/// few dozen bytes would ask for gigabytes. It is bytes that are counted and not parts, because a
/// part can hold a name of any length. A rule past the budget is dropped.
///
/// Declarations that follow a nested rule copy the parent's selector too, for a rule of their own.
/// They have an allowance of their own as well: their rule was accepted, so they are not to be lost
/// because of what is nested in it or in the rules before it.
///
/// The budget grows with the source, so that what a page can ask for is bounded by what it sends,
/// in however many sheets it sends it. Real sheets copy about as many bytes as they have, and one
/// written to be as dense as possible, with a hundred rules nested in a list of sixty selectors,
/// about 500 times as many.
pub(crate) struct NestingBudget {
    /// For the selectors of nested rules.
    selectors: Allowance,
    /// For the selectors of declarations that follow a nested rule.
    declarations: Allowance,
}

impl NestingBudget {
    /// For any sheet, however short.
    const BASE: usize = 64 << 10;
    /// For each byte of its source.
    const PER_SOURCE_BYTE: usize = 1024;
    /// For one sheet, however long.
    const PER_SHEET: usize = 64 << 20;
    /// A parent's selector up to this size is free for its declarations. They take at least as many
    /// bytes to write as a short rule, and with a selector this small they cost no more than one.
    const SMALL: usize = 512;

    /// The budget of a sheet with `source_len` bytes of source.
    pub(crate) fn new(source_len: usize) -> Self {
        let sheet = source_len
            .saturating_mul(Self::PER_SOURCE_BYTE)
            .saturating_add(Self::BASE)
            .min(Self::PER_SHEET);
        let mut budget = Self {
            selectors: Allowance { rule: 0, sheet },
            declarations: Allowance { rule: 0, sheet },
        };
        budget.next_rule();
        budget
    }

    /// Start the next outermost rule.
    fn next_rule(&mut self) {
        self.selectors.next_rule();
        self.declarations.next_rule();
    }

    /// Take the `bytes` that a nested rule's selector copies.
    fn charge_selector(&mut self, bytes: usize) -> CssResult<()> {
        self.selectors.charge(bytes)
    }

    /// Take the `bytes` of a parent's selector for declarations that follow a nested rule.
    fn charge_declarations(&mut self, bytes: usize) -> CssResult<()> {
        if bytes <= Self::SMALL {
            return Ok(());
        }
        self.declarations.charge(bytes)
    }
}

/// One part of a [`NestingBudget`], in bytes.
struct Allowance {
    /// What the outermost style rule being converted has left.
    rule: usize,
    /// What the whole sheet has left.
    sheet: usize,
}

impl Allowance {
    /// For what is nested in one outermost rule.
    const PER_RULE: usize = 8 << 20;

    /// Start the next outermost rule. It gets half of what the sheet has left at most, so that one
    /// runaway rule does not take the rules after it along.
    fn next_rule(&mut self) {
        self.rule = Self::PER_RULE.min(self.sheet / 2);
    }

    /// Take `bytes`, or fail and take nothing when there are not that many.
    fn charge(&mut self, bytes: usize) -> CssResult<()> {
        if bytes > self.rule.min(self.sheet) {
            return Err(CssError::new("Nested selectors expand to too much"));
        }
        self.rule -= bytes;
        self.sheet -= bytes;
        Ok(())
    }
}

/// How many times `&` occurs in a selector node, at any depth: `:not(&)` contains it too.
fn count_nesting(node: &CssNode) -> usize {
    let in_all = |nodes: &[CssNode]| nodes.iter().map(count_nesting).sum();
    match &node.node_type {
        NodeType::NestingSelector => 1,
        NodeType::Selector { children } => in_all(children),
        NodeType::SelectorList { selectors } => in_all(selectors),
        NodeType::PseudoClassSelector { value } => count_nesting(value),
        NodeType::Function { arguments, .. } => in_all(arguments),
        NodeType::PseudoElementSelector { arguments, .. } => arguments.as_deref().map_or(0, count_nesting),
        NodeType::Nth { selector, .. } => selector.as_deref().map_or(0, count_nesting),
        _ => 0,
    }
}

/// The selector list of a rule nested in `parent`, as [`convert_selectors`] gives a top-level
/// one.
fn convert_nested_selectors(
    selectors: Vec<CssNode>,
    parent: &ParentRule,
    cx: &SelectorContext,
    budget: &mut NestingBudget,
) -> CssResult<Option<CssSelector>> {
    let mut parts = FlatSelectors::default();
    for node in selectors {
        let NodeType::Selector { children } = node.node_type else {
            continue;
        };
        convert_nested_selector(children, parent, cx, budget, &mut parts)?;
    }
    Ok(parts.into_selector())
}

/// Convert the selector list of a rule nested in `parent`, one complex selector at a time.
///
/// Each is a relative selector (css-nesting-1 §3.1): one that starts with a combinator, or that
/// has no `&` anywhere, gets the parent in front of it, so `> .b` is `& > .b` and `.b` is `& .b`.
/// The parts are checked once the parent is in, as a top-level selector's are: a type selector
/// or `*` comes first in its compound, and `&` does not change that, so `div&` is valid and
/// `&div` is not (css-nesting-1 §3).
fn convert_nested_selector(
    children: Vec<CssNode>,
    parent: &ParentRule,
    cx: &SelectorContext,
    budget: &mut NestingBudget,
    out: &mut FlatSelectors,
) -> CssResult<()> {
    let mut complexes = vec![vec![]];
    for node in children {
        if matches!(node.node_type, NodeType::Comma) {
            complexes.push(vec![]);
        } else if let Some(complex) = complexes.last_mut() {
            complex.push(node);
        }
    }

    for mut complex in complexes {
        // `.b,,.c` or a prelude with nothing in it, which invalidates the list as it does at the
        // top level.
        let Some(first) = complex.first() else {
            return Err(CssError::new("Invalid selector: empty selector"));
        };

        let uses: usize = complex.iter().map(count_nesting).sum();
        let explicit = matches!(first.node_type, NodeType::NestingSelector);
        let relative = matches!(first.node_type, NodeType::Combinator { .. });
        let implied = relative || uses == 0;
        budget.charge_selector(parent.weight.saturating_mul(uses + usize::from(implied)))?;

        if explicit || implied {
            out.parts.extend_from_slice(&parent.leading);
        }
        if explicit {
            complex.remove(0);
        } else if implied && !relative {
            out.parts.push(CssSelectorPart::Combinator(Combinator::Descendant));
        }
        convert_selector_children(complex, out, false, cx, Some(parent))?;
    }
    Ok(())
}

/// A location's line as the `u32` a [`CssDropped`] carries.
fn line_of(location: &gosub_shared::byte_stream::Location) -> u32 {
    u32::try_from(location.line).unwrap_or(u32::MAX)
}

/// Record that something on `line` was dropped.
fn drop_here(dropped: &mut Vec<CssDropped>, kind: CssDroppedKind, subject: impl Into<String>, line: u32) {
    note_dropped(
        dropped,
        CssDropped {
            kind,
            subject: subject.into(),
            line,
            stylesheet: None,
        },
    );
}

/// The selectors of a selector list, as one [`CssSelector`]. An error when a member is invalid,
/// which invalidates the whole list. An empty prelude (e.g. `/*.a, .b*/`, where the whole list
/// is commented out) fails as an empty selector; one with no selector node at all is `None`.
pub(crate) fn convert_selectors(selectors: Vec<CssNode>, cx: &SelectorContext) -> CssResult<Option<CssSelector>> {
    let mut parts = FlatSelectors::default();
    for node in selectors {
        let NodeType::Selector { children } = node.node_type else {
            continue;
        };
        convert_selector_children(children, &mut parts, false, cx, None)?;
    }
    Ok(parts.into_selector())
}

/// Add one style rule to the sheet from its prelude and block, and the rules nested in it after
/// it. An invalid rule adds nothing. Whether the rule itself was added.
///
/// It adds nothing and does nothing more: an invalid selector list invalidates the style rule it
/// belongs to and leaves the rest of the sheet standing (css-syntax-3 §9, selectors-4 §3.9). It
/// used to abandon the whole stylesheet, so a single selector this converter has no arm for - a
/// bare number, dimension or percentage in a compound - cost a page every rule its sheet had.
fn collect_rule(
    sheet: &mut SheetParts<'_>,
    line: u32,
    prelude: Option<Box<CssNode>>,
    block: Option<Box<CssNode>>,
    scope: Scope<'_>,
) -> bool {
    // The parser gives every style rule a selector list; a rule without one would match nothing.
    let Some(NodeType::SelectorList { selectors }) = prelude.map(|node| node.node_type) else {
        return false;
    };

    let selector = match scope.parent {
        Some(parent) => convert_nested_selectors(selectors, parent, sheet.selectors, sheet.nesting_budget),
        None => convert_selectors(selectors, sheet.selectors),
    };
    let selector = match selector {
        Ok(selector) => selector,
        Err(err) => {
            // One member of a selector list being invalid invalidates the whole list, and so
            // this rule - but only this rule.
            log::debug!("Rule dropped: {err}");
            drop_here(sheet.dropped, CssDroppedKind::InvalidSelector, err.to_string(), line);
            return false;
        }
    };
    // A selector list with no selector at all would match nothing.
    let Some(selector) = selector else {
        return false;
    };

    let mut rule = CssRule::new(selector, vec![], scope.media.cloned(), scope.layer);
    rule.line = line;

    let children = match block.map(|block| block.node_type) {
        Some(NodeType::Block { children }) => children,
        Some(_) => return false,
        None => vec![],
    };
    // An upper bound, and a close one: a rule's block is declarations and little else. The
    // alternative is doubling up to 85,136 slots for 37,706 declarations across a sheet.
    let declarations = children.iter().take_while(|child| is_declaration(child)).count();
    rule.declarations_mut().reserve_exact(declarations);

    let mut children = children.into_iter();
    let nested = loop {
        match children.next() {
            Some(child) if is_declaration(&child) => {
                if let Some(declaration) = convert_declaration(sheet.pool, sheet.dropped, child) {
                    rule.declarations_mut().push(declaration);
                }
            }
            other => break other,
        }
    };

    let Some(nested) = nested else {
        sheet.rules.push(rule);
        return true;
    };
    // The rule goes in before the ones nested in it: they come later in the order of appearance.
    let parent = ParentRule::new(rule.selector.clone());
    sheet.rules.push(rule);
    let scope = Scope {
        parent: Some(&parent),
        ..scope
    };
    collect_rules(sheet, std::iter::once(nested).chain(children), scope);
    true
}

fn is_declaration(node: &CssNode) -> bool {
    matches!(node.node_type, NodeType::Declaration { .. })
}

/// Build one declaration, or `None` when it is invalid or `node` is not a declaration.
fn convert_declaration(pool: &mut ValuePool, dropped: &mut Vec<CssDropped>, node: CssNode) -> Option<CssDeclaration> {
    let at = line_of(&node.location);
    let NodeType::Declaration {
        property,
        value,
        important,
    } = node.node_type
    else {
        return None;
    };

    // A math expression with an ill-spaced `+` or `-` makes the whole declaration
    // invalid, so it is checked before any value is converted. Dropping only the
    // offending value would leave `margin: 1px min(1px+ 2px, 9px)` behind as
    // `margin: 1px`, which is not what the author wrote and not what the cascade
    // should see.
    if value.iter().any(|node| !math_spacing_is_valid(node, false)) {
        drop_here(dropped, CssDroppedKind::InvalidValue, property, at);
        return None;
    }
    // Likewise a bracketed line-name list that is not one: brackets that do not pair
    // up (`random-item(auto, ])`), or a name css-grid excludes (`[auto]`, `[span]`).
    if !line_names_are_valid(&value) {
        drop_here(dropped, CssDroppedKind::InvalidValue, property, at);
        return None;
    }

    // Only a custom property can arrive with no value at all (`--x:;`, which the parser
    // lets through), and for one that is a value: it substitutes to nothing.
    if value.is_empty() && !property.starts_with("--") {
        drop_here(dropped, CssDroppedKind::InvalidValue, property, at);
        return None;
    }

    // A value already pooled is found from its nodes, so a repeat builds nothing. A lone
    // prefixed `display` keyword is looked up as the keyword it aliases.
    let alias = match value.as_slice() {
        [node] if property.eq_ignore_ascii_case("display") => match &node.node_type {
            // A quoted `"-webkit-box"` is a string, not the keyword.
            NodeType::Ident { value } => display_alias(value),
            _ => None,
        },
        _ => None,
    };
    let value = pool.get_or_build(value, alias, |value| {
        // Convert the nodes into CSS Values. A component value that does not convert
        // makes the declaration invalid (css-syntax-3 §9), so it is dropped whole: keeping
        // the tokens that did convert would leave `margin: 1px <unconvertible>` behind as
        // `margin: 1px`, which is not what the author wrote. A single component value, the
        // common case, is converted on its own rather than through a list of one.
        let value = match <[CssNode; 1]>::try_from(value) {
            Ok([node]) => CssValue::parse_ast_node(node),
            Err(nodes) => {
                let mut values = Vec::with_capacity(nodes.len());
                nodes
                    .into_iter()
                    .try_for_each(|node| CssValue::parse_ast_node(node).map(|value| values.push(value)))
                    .map(|()| CssValue::List(values))
            }
        }?;
        // The four prefixed `display` keywords the Compatibility Standard requires are
        // the standard values they alias. Resolved here so that every reader of a
        // stylesheet - the cascade and the CSSOM alike - sees the value they mean.
        Ok::<_, CssError>(resolve_display_alias(&property, value))
    });
    // One allocation per *distinct* value in the sheet, shared from here on by every rule
    // that writes it and every element those rules match.
    let value = match value {
        Ok(value) => value,
        Err(err) => {
            log::debug!("Declaration dropped, {property}: {err}");
            drop_here(dropped, CssDroppedKind::InvalidValue, property, at);
            return None;
        }
    };

    let property: crate::stylesheet::PropertyName = property.as_str().into();
    // A property with no definition is dropped by the expansion; said here, where the
    // line is known and every rule is seen, not only those an element uses.
    if !property.is_custom() && property.id().is_none() {
        drop_here(dropped, CssDroppedKind::UnknownProperty, property.as_str(), at);
    }
    Some(CssDeclaration {
        // Resolved to an id here, once, rather than by name on every rule expansion
        // and every element a pending declaration reaches.
        property,
        value,
        important,
    })
}

/// The prefixed `display` values the Compatibility Standard requires every engine to support,
/// and the standard value each one means.
///
/// This is the whole of the vendor-prefixed *value* support: a prefixed keyword any other
/// property is given is a value this engine does not implement, so the declaration is invalid
/// and the cascade falls back to the standard declaration beside it.
///
/// This used to be a blanket rule that stripped a known prefix from every string value of every
/// declaration. That accepted things no engine supports (`cursor: -webkit-grab` became `grab`)
/// and, worse, rewrote author-chosen names that merely start with a dash - an
/// `animation-name: -webkit-spin` ran a different animation than the one the page defined.
const DISPLAY_ALIASES: [(&str, &str); 4] = [
    ("-webkit-box", "flex"),
    ("-webkit-inline-box", "inline-flex"),
    ("-webkit-flex", "flex"),
    ("-webkit-inline-flex", "inline-flex"),
];

/// Resolve a prefixed `display` keyword to the value it aliases, leaving everything else alone.
pub(crate) fn resolve_display_alias(property: &str, value: CssValue) -> CssValue {
    if !property.eq_ignore_ascii_case("display") {
        return value;
    }
    let CssValue::String(keyword) = &value else {
        return value;
    };
    match display_alias(keyword) {
        Some(standard) => CssValue::String(standard.to_string()),
        None => value,
    }
}

/// The standard `display` keyword a prefixed one aliases.
pub(crate) fn display_alias(keyword: &str) -> Option<&'static str> {
    DISPLAY_ALIASES
        .iter()
        .find(|(alias, _)| keyword.eq_ignore_ascii_case(alias))
        .map(|(_, standard)| *standard)
}

/// Build an [`ImportRule`] from an `@import` prelude ([`NodeType::ImportList`]).
///
/// The children arrive in grammar order: the target, then an optional layer, an optional
/// `supports()`, and an optional media query list. Returns `None` when no target is present.
fn collect_import(prelude: &CssNode) -> Option<ImportRule> {
    let NodeType::ImportList { children } = &prelude.node_type else {
        return None;
    };

    let mut url = None;
    let mut layer = None;
    let mut supports = None;
    let mut media = None;

    for child in children {
        match &child.node_type {
            NodeType::String { value } if url.is_none() => url = Some(value.to_string()),
            NodeType::Url { url: value } if url.is_none() => url = Some(value.to_string()),
            NodeType::Ident { value } if value.eq_ignore_ascii_case("layer") => layer = Some(None),
            NodeType::Function { name, arguments } if name.eq_ignore_ascii_case("layer") => {
                let named = arguments.iter().find_map(|arg| match &arg.node_type {
                    NodeType::Ident { value } => Some(value.to_string()),
                    _ => None,
                });
                layer = Some(named);
            }
            // The parser hands the `supports(...)` interior back as raw text.
            NodeType::Raw { value } => supports = Some(SupportsCondition::parse_import_condition(value)),
            NodeType::MediaQueryList { .. } => media = Some(MediaQueryList::from_ast(child)),
            _ => {}
        }
    }

    Some(ImportRule {
        url: url?,
        layer,
        supports,
        media,
    })
}

/// The layer names in an `@layer` prelude, in the order they were written.
fn layer_names(prelude: &CssNode) -> Vec<String> {
    let NodeType::LayerList { layers } = &prelude.node_type else {
        return Vec::new();
    };
    layers
        .iter()
        .filter_map(|node| match &node.node_type {
            NodeType::Ident { value } => Some(value.to_string()),
            _ => None,
        })
        .collect()
}

/// A layer's full name: the one written, under the layer it was written inside.
fn qualify_layer(outer: Option<&str>, name: &str) -> String {
    match outer {
        Some(outer) => format!("{outer}.{name}"),
        None => name.to_string(),
    }
}

/// Record a layer under its full name, returning its index. A name already declared keeps the
/// place it first had: reopening a layer adds to it, it does not move it (css-cascade-5 §6.4.2).
///
/// Declaring `a.b` declares `a` as well, because `a` has to have a place of its own for `a.b` to
/// sort inside it.
fn register_layer(layers: &mut Vec<String>, name: &str) -> u32 {
    let mut path = String::new();
    let mut index = 0;
    for part in name.split('.') {
        if !path.is_empty() {
            path.push('.');
        }
        path.push_str(part);
        index = match layers.iter().position(|known| *known == path) {
            Some(known) => known,
            None => {
                layers.push(path.clone());
                layers.len() - 1
            }
        };
    }
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// What converting a sheet's nodes accumulates, gathered so the walk carries one thing rather
/// than nine. The media conditions, the current layer and the parent rule are not here: they are
/// scoped to the branch being walked rather than to the sheet, so they are in [`Scope`].
struct SheetParts<'a> {
    pool: &'a mut ValuePool,
    dropped: &'a mut Vec<CssDropped>,
    rules: &'a mut Vec<CssRule>,
    font_faces: &'a mut Vec<FontFace>,
    imports: &'a mut Vec<ImportRule>,
    property_rules: &'a mut Vec<PropertyRule>,
    layers: &'a mut Vec<String>,
    selectors: &'a mut SelectorContext,
    nesting_budget: &'a mut NestingBudget,
}

/// What encloses the node being walked. A top-level node is in none of these.
#[derive(Clone, Copy, Default)]
struct Scope<'a> {
    /// The `@media` conditions, outermost first.
    media: Option<&'a MediaConditions>,
    /// The cascade layer, as an index into [`SheetParts::layers`].
    layer: Option<u32>,
    /// The style rule, when the node is nested in one.
    parent: Option<&'a ParentRule>,
}

/// Walk a list of nodes, flattening at-rules and nested rules into a single rule list.
///
/// Every rule collected under the `@media` conditions in `scope` shares the list of them, and it
/// is evaluated against the live [`MediaEnvironment`](crate::media_query::MediaEnvironment) at
/// match time rather than here.
///
/// Inside a style rule the list can hold declarations: those after a nested rule, or directly in
/// a nested `@media`. Each run of them is a rule of its own with the parent's selector, in the
/// place it was written, so it wins over the nested rules before it (css-nesting-1 §4.1).
fn collect_rules(sheet: &mut SheetParts<'_>, nodes: impl IntoIterator<Item = CssNode>, scope: Scope<'_>) {
    let mut run: Option<CssRule> = None;
    for node in nodes {
        let Some(parent) = scope.parent.filter(|_| is_declaration(&node)) else {
            sheet.rules.extend(run.take());
            collect_node(sheet, node, scope);
            continue;
        };

        let line = line_of(&node.location);
        let Some(declaration) = convert_declaration(sheet.pool, sheet.dropped, node) else {
            continue;
        };
        if run.is_none() {
            if let Err(err) = sheet.nesting_budget.charge_declarations(parent.weight) {
                drop_here(sheet.dropped, CssDroppedKind::InvalidSelector, err.to_string(), line);
                continue;
            }
        }
        run.get_or_insert_with(|| {
            let mut rule = CssRule::new(parent.selector.clone(), vec![], scope.media.cloned(), scope.layer);
            rule.line = line;
            rule
        })
        .declarations_mut()
        .push(declaration);
    }
    sheet.rules.extend(run);
}

/// One node of [`collect_rules`]; called directly for a top-level node, which comes alone.
fn collect_node(sheet: &mut SheetParts<'_>, node: CssNode, scope: Scope<'_>) {
    let line = line_of(&node.location);
    let Scope { media, layer, parent } = scope;
    // Whether this node is a rule that has to follow every `@namespace` rule. One that is
    // dropped as invalid does not count, as it is ignored (css-syntax-3 §5.4.1, css-namespaces-3
    // §2.1).
    let ends_namespaces = match node.node_type {
        NodeType::Rule { prelude, block } => {
            if parent.is_none() {
                sheet.nesting_budget.next_rule();
            }
            collect_rule(sheet, line, prelude, block, scope)
        }
        // Only the conditional group rules and `@layer` blocks nest in a style rule
        // (css-nesting-1 §3.2). An `@import` or `@font-face` there is invalid.
        NodeType::AtRule { name, block, .. } if parent.is_some() && !(block.is_some() && nests_in_a_rule(&name)) => {
            drop_here(
                sheet.dropped,
                CssDroppedKind::UnsupportedAtRule,
                format!("@{name}"),
                line,
            );
            false
        }
        NodeType::AtRule {
            name,
            prelude,
            block: Some(block),
        } if name.eq_ignore_ascii_case("media") => {
            // Closed before the block is walked: an `@namespace` inside it is out of place too.
            sheet.selectors.namespaces_open = false;
            if let NodeType::Block { children } = block.node_type {
                // A missing or unparseable prelude yields an empty (always-matching) list,
                // so the block's sheet.rules stay visible rather than disappearing.
                let list = prelude.map(|node| MediaQueryList::from_ast(&node)).unwrap_or_default();
                let inner: MediaConditions = media
                    .into_iter()
                    .flat_map(|outer| outer.iter().cloned())
                    .chain(std::iter::once(Arc::new(list)))
                    .collect();
                let scope = Scope {
                    media: Some(&inner),
                    ..scope
                };
                collect_rules(sheet, children, scope);
            }
            true
        }
        NodeType::AtRule {
            name,
            prelude: Some(prelude),
            block: None,
        } if name.eq_ignore_ascii_case("import") => {
            // Per spec `@import` may only appear before any style rule; a later one is
            // invalid and ignored. Enforcing that keeps `splice_import`'s "imported sheet.rules
            // go in front" contract honest.
            if sheet.rules.is_empty() {
                if let Some(import) = collect_import(&prelude) {
                    sheet.imports.push(import);
                    sheet.selectors.seen_import_or_namespace = true;
                }
            } else {
                warn!("Ignoring @import that follows a style rule");
                drop_here(sheet.dropped, CssDroppedKind::UnsupportedAtRule, "@import", line);
            }
            false
        }
        NodeType::AtRule {
            name,
            prelude,
            block: Some(block),
        } if name.eq_ignore_ascii_case("supports") => {
            let condition = prelude.as_deref().and_then(|prelude| match &prelude.node_type {
                NodeType::Raw { value } if !value.trim().is_empty() => Some(value),
                _ => None,
            });
            match condition {
                // No condition is not a valid `@supports`: the block is dropped, and being
                // invalid, it leaves the `@namespace` window open.
                None => false,
                Some(condition) => {
                    sheet.selectors.namespaces_open = false;
                    // A supports condition asks about the engine, never the device, so it can be
                    // settled here: a false block contributes no sheet.rules at all, and a true
                    // one flattens away exactly like `@layer`.
                    if SupportsCondition::parse(condition).matches() {
                        if let NodeType::Block { children } = block.node_type {
                            collect_rules(sheet, children, scope);
                        }
                    }
                    true
                }
            }
        }
        // `@layer name { ... }`, or an anonymous `@layer { ... }`. The block's sheet.rules are
        // flattened into the sheet like any other conditional group, but they carry the
        // layer with them: which layer a rule sits in decides the cascade before specificity
        // is ever looked at (css-cascade-5 §6.4.1).
        NodeType::AtRule {
            name,
            prelude,
            block: Some(block),
        } if name.eq_ignore_ascii_case("layer") => {
            sheet.selectors.namespaces_open = false;
            // A nested `@layer b` inside `@layer a` is the layer `a.b`.
            let outer = layer.and_then(|index| sheet.layers.get(index as usize)).cloned();
            let declared = prelude.as_deref().map_or_else(Vec::new, layer_names);
            // At most one name may be given when there is a block.
            if declared.len() > 1 {
                drop_here(sheet.dropped, CssDroppedKind::UnsupportedAtRule, "@layer", line);
                return;
            }
            // An anonymous layer is its own layer every time, and cannot be reopened, so it gets
            // a name no author-written `@layer` can collide with. It sits inside `outer` all the
            // same.
            let name = declared
                .into_iter()
                .next()
                .unwrap_or_else(|| format!("%anonymous-{}", sheet.layers.len()));
            let inner = register_layer(sheet.layers, &qualify_layer(outer.as_deref(), &name));
            if let NodeType::Block { children } = block.node_type {
                let scope = Scope {
                    layer: Some(inner),
                    ..scope
                };
                collect_rules(sheet, children, scope);
            }
            true
        }
        // `@layer a, b;` sets the order of sheet.layers before either is filled in. It carries no
        // sheet.rules; naming them here is its whole purpose.
        NodeType::AtRule {
            name,
            prelude,
            block: None,
        } if name.eq_ignore_ascii_case("layer") => {
            let outer = layer.and_then(|index| sheet.layers.get(index as usize)).cloned();
            for declared in prelude.as_deref().map_or_else(Vec::new, layer_names) {
                register_layer(sheet.layers, &qualify_layer(outer.as_deref(), &declared));
            }
            // Layer statements may come before `@import` rules (css-cascade-5), and Blink takes
            // them before `@namespace` rules too; after either they are ordinary rules.
            sheet.selectors.seen_import_or_namespace
        }
        NodeType::AtRule {
            name,
            block: Some(block),
            ..
        } if name.eq_ignore_ascii_case("font-face") => {
            if let NodeType::Block { children } = block.node_type {
                if let Some(face) = collect_font_face(children, media) {
                    sheet.font_faces.push(face);
                }
            }
            true
        }
        NodeType::AtRule {
            name,
            prelude,
            block: Some(block),
        } if name.eq_ignore_ascii_case("property") => {
            match collect_property(prelude.map(|node| *node), *block, media) {
                Some(rule) => {
                    sheet.property_rules.push(rule);
                    true
                }
                None => {
                    drop_here(sheet.dropped, CssDroppedKind::InvalidValue, "@property", line);
                    false
                }
            }
        }
        NodeType::AtRule {
            name,
            prelude,
            block: None,
        } if name.eq_ignore_ascii_case("namespace") => {
            match prelude.as_deref().and_then(namespace_declaration) {
                Some((prefix, url)) if sheet.selectors.namespaces_open => {
                    match prefix {
                        Some(prefix) => sheet.selectors.declare(prefix, url),
                        // The default namespace is not read: a type without a prefix stays one
                        // in any namespace. The rule is still a valid one where it stands.
                        None => drop_here(sheet.dropped, CssDroppedKind::UnsupportedAtRule, "@namespace", line),
                    }
                    sheet.selectors.seen_import_or_namespace = true;
                }
                // One out of place or malformed.
                _ => drop_here(sheet.dropped, CssDroppedKind::UnsupportedAtRule, "@namespace", line),
            }
            false
        }
        // `@charset` only ever named the encoding, which is settled before CSS is parsed.
        NodeType::AtRule { name, .. } if name.eq_ignore_ascii_case("charset") => false,
        // An at-rule this engine does not implement (`@keyframes`, `@page`, `@container`),
        // or a known one in a shape it cannot use (`@media` with no block).
        NodeType::AtRule { name, prelude, block } => {
            drop_here(
                sheet.dropped,
                CssDroppedKind::UnsupportedAtRule,
                format!("@{name}"),
                line,
            );
            // A browser keeps the ones it implements, so they still close the window; one
            // nobody knows (`@foo;`) is ignored, and so is a known one without the block or the
            // prelude it needs (`@page;`, `@keyframes {}`).
            let has_prelude = prelude.as_deref().is_some_and(|prelude| match &prelude.node_type {
                NodeType::Container { children } => !children.is_empty(),
                _ => true,
            });
            block.is_some() && is_known_at_rule(&name, has_prelude)
        }
        // `<!--` and `-->` at the top level are ignored as well.
        _ => false,
    };
    if ends_namespaces {
        sheet.selectors.namespaces_open = false;
    }
}

/// The at-rules browsers implement that this engine reads no further than the name of. Either
/// way they are rules, so a later `@namespace` is out of place. The first ones are only valid
/// with a prelude (a name or a condition), so without one they are not rules at all.
fn is_known_at_rule(name: &str, has_prelude: bool) -> bool {
    let known = |list: &[&str]| list.iter().any(|known| name.eq_ignore_ascii_case(known));
    let needs_prelude = known(&[
        "container",
        "counter-style",
        "font-feature-values",
        "font-palette-values",
        "function",
        "keyframes",
        "position-try",
        "-webkit-keyframes",
    ]);
    (needs_prelude && has_prelude) || known(&["page", "scope", "starting-style", "view-transition"])
}

/// The prefix and URL of an `@namespace` rule's prelude, `[<prefix>] <url>|<string>`; no prefix
/// for the default namespace. `None` when the prelude is not of that shape.
fn namespace_declaration(prelude: &CssNode) -> Option<(Option<CompactString>, CompactString)> {
    let NodeType::Container { children } = &prelude.node_type else {
        return None;
    };
    let (prefix, url) = match children.as_slice() {
        [url] => (None, url),
        [CssNode {
            node_type: NodeType::Ident { value },
            ..
        }, url] => (Some(value.clone()), url),
        _ => return None,
    };
    match &url.node_type {
        NodeType::Url { url } | NodeType::String { value: url } => Some((prefix, url.clone())),
        _ => None,
    }
}

/// Whether this at-rule can hold style rules and declarations inside a style rule.
fn nests_in_a_rule(name: &str) -> bool {
    ["media", "supports", "layer"]
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
}

/// Build a [`PropertyRule`] from an `@property` rule, or `None` when the rule is invalid
/// (css-properties-values-api-1 §3): the prelude is not one custom property name, `syntax` or
/// `inherits` is missing or malformed, or a syntax other than `*` has no `initial-value`.
/// Unknown descriptors are ignored, and a later descriptor replaces an earlier one.
fn collect_property(prelude: Option<CssNode>, block: CssNode, media: Option<&MediaConditions>) -> Option<PropertyRule> {
    let NodeType::Container { children } = prelude?.node_type else {
        return None;
    };
    let [CssNode {
        node_type: NodeType::Ident { value: name },
        ..
    }] = children.as_slice()
    else {
        return None;
    };
    if !name.starts_with("--") {
        return None;
    }
    let NodeType::Block { children } = block.node_type else {
        return None;
    };

    let mut syntax = None;
    let mut inherits = None;
    let mut initial = None;
    for decl in children {
        let NodeType::Declaration { property, value, .. } = decl.node_type else {
            continue;
        };
        match property.cow_to_ascii_lowercase().as_ref() {
            "syntax" => {
                syntax = match value.as_slice() {
                    [CssNode {
                        node_type: NodeType::String { value },
                        ..
                    }] if !value.trim().is_empty() => Some(value.trim().to_string()),
                    _ => None,
                };
            }
            "inherits" => {
                inherits = match value.as_slice() {
                    [CssNode {
                        node_type: NodeType::Ident { value },
                        ..
                    }] if value.eq_ignore_ascii_case("true") => Some(true),
                    [CssNode {
                        node_type: NodeType::Ident { value },
                        ..
                    }] if value.eq_ignore_ascii_case("false") => Some(false),
                    _ => None,
                };
            }
            "initial-value" => {
                // The same conversion a custom property's declared value gets, so the initial
                // value substitutes exactly as a declared one would.
                let values: Option<Vec<CssValue>> = value
                    .into_iter()
                    .map(|node| CssValue::parse_ast_node(node).ok())
                    .collect();
                initial = values.map(|mut values| match values.len() {
                    1 => values.remove(0),
                    _ => CssValue::List(values),
                });
            }
            _ => {}
        }
    }

    let syntax = syntax?;
    if syntax != "*" && initial.is_none() {
        return None;
    }
    Some(PropertyRule {
        name: name.to_string(),
        syntax,
        inherits: inherits?,
        initial,
        media: media.cloned(),
        imported: false,
    })
}

/// Build a [`FontFace`] from the declarations inside an `@font-face` block. Requires a
/// `font-family` and at least one `src: url(...)`; returns `None` otherwise.
fn collect_font_face(nodes: Vec<CssNode>, media: Option<&MediaConditions>) -> Option<FontFace> {
    let mut family: Option<String> = None;
    let mut sources: Vec<String> = Vec::new();
    let mut unicode_range: Option<String> = None;

    for decl in nodes {
        let NodeType::Declaration {
            property,
            value: value_nodes,
            ..
        } = decl.node_type
        else {
            continue;
        };
        match property.cow_to_ascii_lowercase().as_ref() {
            "font-family" => {
                let name: String = value_nodes
                    .into_iter()
                    .filter_map(|n| CssValue::parse_ast_node(n).ok())
                    .filter_map(|v| match v {
                        CssValue::String(s) | CssValue::QuotedString(s) => Some(s),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let name = name.trim().trim_matches(['"', '\'']).trim().to_string();
                if !name.is_empty() {
                    family = Some(name);
                }
            }
            "src" => {
                // `src` is a descriptor, so a later declaration replaces an earlier one rather
                // than adding to it. The "bulletproof @font-face" idiom depends on that: it puts
                // a bare `src: url(...eot)` first for IE<9 and a full `src:` list after it for
                // everyone else. Appending instead of replacing leaves the IE-only EOT at the
                // head of the list, where it is fetched and rejected before any usable format.
                let mut entries: Vec<SrcEntry> = Vec::new();
                for n in value_nodes {
                    if let Ok(v) = CssValue::parse_ast_node(n) {
                        collect_src_entries(&v, &mut entries);
                    }
                }
                let supported: Vec<String> = entries
                    .into_iter()
                    .filter(|entry| source_is_supported(entry.format.as_deref(), &entry.techs))
                    .map(|entry| entry.url)
                    .collect();
                // A `src` with no supported entry is a parse error (CSS Fonts 4, "Parsing the
                // src descriptor"), so it is ignored and an earlier one stands.
                if !supported.is_empty() {
                    sources = supported;
                }
            }
            "unicode-range" => {
                // Reconstruct the raw range list; consumers scan it for `U+xxxx` tokens, so
                // the exact separator/spacing does not matter.
                let raw: String = value_nodes
                    .into_iter()
                    .filter_map(|n| CssValue::parse_ast_node(n).ok())
                    .filter_map(|v| match v {
                        CssValue::String(s) => Some(s),
                        CssValue::Comma => Some(",".to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                if !raw.trim().is_empty() {
                    unicode_range = Some(raw);
                }
            }
            _ => {}
        }
    }

    let family = family?;
    if sources.is_empty() {
        return None;
    }
    Some(FontFace {
        family,
        sources,
        unicode_range,
        media: media.cloned(),
    })
}

/// Whether a `src` entry is one this engine supports, so worth downloading (CSS Fonts 4,
/// "Parsing the src descriptor" and "Selecting items in the src"): no format hint, or one
/// naming a format the backends decode, and every `tech()` one they handle. An unknown or
/// unsupported format, or any unsupported tech, means the entry is skipped unfetched - the
/// spec's own example skips a fictitious `format("zebra")`.
///
/// Formats: WOFF, WOFF 2, TrueType and OpenType. Not `collection`, since nothing here picks
/// the face a `#fragment` names, as the spec requires; not `embedded-opentype` (IE only) or
/// `svg` (SVG fonts). Of the format strings, only the legacy ones the spec lists are
/// accepted; the `-variations` forms carry `tech(variations)`.
///
/// Techs: OpenType features, which every backend shapes, and variations, which at the least
/// render a variable font's default instance. Not the colour-font techs, `palettes` or
/// `incremental`, so an author's fallback for those is the one used.
fn source_is_supported(format: Option<&str>, techs: &[String]) -> bool {
    let tech_supported = |tech: &str| matches!(tech, "features-opentype" | "variations");
    let format_supported = match format {
        None => true,
        Some("woff" | "woff2" | "truetype" | "opentype") => true,
        Some("woff-variations" | "woff2-variations" | "truetype-variations" | "opentype-variations") => {
            tech_supported("variations")
        }
        Some(_) => false,
    };
    format_supported && techs.iter().all(|tech| tech_supported(tech))
}

/// Recursively collect `url(...)` targets from an `@font-face` `src` value, each paired with the
/// `format(...)` hint that follows it, if any.
/// One `url()` of a `src` list, with the `format()` and `tech()` hints that follow it, both
/// lowercased: format names and tech keywords are ASCII case-insensitive.
struct SrcEntry {
    url: String,
    format: Option<String>,
    techs: Vec<String>,
}

fn collect_src_entries(value: &CssValue, out: &mut Vec<SrcEntry>) {
    match value {
        CssValue::Function(name, args) if name.eq_ignore_ascii_case("url") => {
            if let Some(url) = args.iter().find_map(|a| match a {
                CssValue::String(s) => Some(s.trim_matches(['"', '\'']).to_string()),
                _ => None,
            }) {
                if !url.is_empty() {
                    out.push(SrcEntry {
                        url,
                        format: None,
                        techs: Vec::new(),
                    });
                }
            }
        }
        // A `format()` always follows the url it describes, so it belongs to the last one seen.
        CssValue::Function(name, args) if name.eq_ignore_ascii_case("format") => {
            let hint = args.iter().find_map(|a| match a {
                CssValue::String(s) | CssValue::QuotedString(s) => {
                    Some(s.trim_matches(['"', '\'']).cow_to_ascii_lowercase().into_owned())
                }
                _ => None,
            });
            if let (Some(hint), Some(last)) = (hint, out.last_mut()) {
                last.format = Some(hint);
            }
        }
        // As does a `tech()`, which may name several.
        CssValue::Function(name, args) if name.eq_ignore_ascii_case("tech") => {
            if let Some(last) = out.last_mut() {
                last.techs = args
                    .iter()
                    .filter_map(|a| match a {
                        CssValue::String(s) | CssValue::QuotedString(s) => {
                            Some(s.trim_matches(['"', '\'']).cow_to_ascii_lowercase().into_owned())
                        }
                        _ => None,
                    })
                    .collect();
            }
        }
        CssValue::List(list) => {
            for item in list {
                collect_src_entries(item, out);
            }
        }
        _ => {}
    }
}

/// Converts a CSS AST to a CSS stylesheet structure.
///
/// Only one thing can fail here, and it is not about the CSS: being handed something that is not
/// a stylesheet at all. Everything the sheet itself can get wrong - a selector this converter
/// has no arm for, a value that does not convert, an at-rule that makes no sense - invalidates
/// the rule, declaration or at-rule it belongs to and nothing else, which is what css-syntax-3 §9
/// requires. A sheet used to be lost whole to any one of them.
/// Fold one top-level node into a sheet being built.
///
/// The streaming counterpart of [`convert_ast_to_stylesheet`]: the parser hands over each rule
/// as it finishes it, the rule's nodes are converted here, and the caller drops them before the
/// next rule is parsed. `rules` accumulates across calls, which is what keeps `@import`'s "only
/// before any style rule" check honest, and so do `layers`, the `@namespace` prefixes in
/// `selectors` and `nesting_budget`. A top-level node starts outside every `@media`.
pub(crate) fn convert_node_into(
    node: CssNode,
    sheet: &mut CssStylesheet,
    layers: &mut Vec<String>,
    pool: &mut ValuePool,
    selectors: &mut SelectorContext,
    nesting_budget: &mut NestingBudget,
) {
    let mut parts = SheetParts {
        pool,
        dropped: &mut sheet.dropped,
        rules: &mut sheet.rules,
        font_faces: &mut sheet.font_faces,
        imports: &mut sheet.imports,
        property_rules: &mut sheet.property_rules,
        layers,
        selectors,
        nesting_budget,
    };
    collect_node(&mut parts, node, Scope::default());
}

/// Whether any declaration in the sheet uses a viewport-relative unit; see
/// [`CssStylesheet::uses_viewport_units`].
pub(crate) fn note_viewport_units(sheet: &mut CssStylesheet) {
    sheet.uses_viewport_units = sheet
        .rules
        .iter()
        .flat_map(|rule| rule.declarations().iter())
        .any(|decl| decl.value.uses_viewport_units());
}

pub fn convert_ast_to_stylesheet(css_ast: CssNode, origin: CssOrigin, url: &str) -> CssResult<CssStylesheet> {
    let NodeType::StyleSheet { children } = css_ast.node_type else {
        return Err(CssError::new("CSS AST must start with a stylesheet node"));
    };

    let mut sheet = CssStylesheet::new(origin, url);

    let mut layers = Vec::new();
    let mut pool = ValuePool::default();
    // The tree does not say how long its source was, so nested rules get the least there is.
    let mut nesting_budget = NestingBudget::new(0);
    let mut parts = SheetParts {
        pool: &mut pool,
        dropped: &mut sheet.dropped,
        rules: &mut sheet.rules,
        font_faces: &mut sheet.font_faces,
        imports: &mut sheet.imports,
        property_rules: &mut sheet.property_rules,
        layers: &mut layers,
        selectors: &mut SelectorContext::new(origin),
        nesting_budget: &mut nesting_budget,
    };
    collect_rules(&mut parts, children, Scope::default());
    sheet.layers = layers;
    // Recorded once here rather than asked per resize: a sheet using `vw`/`vh` must be
    // restyled whenever the viewport changes, while one that does not can keep its cached
    // computed values (see `CssStylesheet::uses_viewport_units`).
    note_viewport_units(&mut sheet);
    sheet.shrink_to_fit();
    Ok(sheet)
}

#[cfg(test)]
mod tests {

    /// The Compatibility Standard requires the four prefixed `display` keywords, and they mean
    /// the standard value they alias. Everything else prefixed is a value this engine does not
    /// implement, so it is left alone here and the grammar rejects it - it must not be quietly
    /// rewritten into the unprefixed keyword, which is what a blanket prefix-stripping rule did:
    /// it turned `animation-name: -webkit-spin` into a reference to a different animation.
    #[test]
    fn only_the_compat_display_keywords_are_aliased() {
        use crate::stylesheet::CssValue;
        let sheet = crate::Css3::parse_str(
            "a { display: -webkit-flex } b { display: -webkit-box } c { cursor: -webkit-grab } d { animation-name: -webkit-spin }",
            gosub_shared::config::ParserConfig { ignore_errors: true, ..Default::default() },
            gosub_interface::css3::CssOrigin::Author,
            "",
        )
        .expect("parses");
        let value_of = |rule: usize| (*sheet.rules[rule].declarations()[0].value).clone();
        assert_eq!(value_of(0), CssValue::String("flex".into()));
        assert_eq!(value_of(1), CssValue::String("flex".into()));
        assert_eq!(value_of(2), CssValue::String("-webkit-grab".into()));
        assert_eq!(value_of(3), CssValue::String("-webkit-spin".into()));
    }

    /// A string that spells a prefixed `display` keyword is a string, whatever the sheet pooled
    /// before it, and no `display` value.
    #[test]
    fn a_string_is_no_display_alias() {
        use crate::stylesheet::CssValue;
        for css in [
            r#"a { display: "-webkit-box" }"#,
            r#"a { display: flex } b { display: "-webkit-box" }"#,
        ] {
            let sheet = crate::Css3::parse_str(
                css,
                gosub_shared::config::ParserConfig {
                    ignore_errors: true,
                    ..Default::default()
                },
                gosub_interface::css3::CssOrigin::Author,
                "",
            )
            .expect("parses");
            let rule = sheet.rules.last().expect("a rule");
            let value = (*rule.declarations()[0].value).clone();
            assert_eq!(value, CssValue::QuotedString("-webkit-box".into()), "{css}");
            let definitions = crate::matcher::property_definitions::get_css_definitions();
            assert!(
                !definitions
                    .find_property("display")
                    .expect("display")
                    .matches(value.to_slice()),
                "{css}"
            );
        }
    }

    /// A prefixed `display` keyword is found in the pool as the keyword it aliases, not as the
    /// same spelling written for another property.
    #[test]
    fn a_display_alias_is_not_the_same_keyword_elsewhere() {
        use crate::stylesheet::CssValue;
        let sheet = crate::Css3::parse_str(
            "a { animation-name: -webkit-box } b { display: -webkit-box } c { display: flex }",
            gosub_shared::config::ParserConfig {
                ignore_errors: true,
                ..Default::default()
            },
            gosub_interface::css3::CssOrigin::Author,
            "",
        )
        .expect("parses");
        let value_of = |rule: usize| Arc::clone(&sheet.rules[rule].declarations()[0].value);
        assert_eq!(*value_of(0), CssValue::String("-webkit-box".into()));
        assert_eq!(*value_of(1), CssValue::String("flex".into()));
        assert!(Arc::ptr_eq(&value_of(1), &value_of(2)));
    }
    use super::*;
    use crate::media_query::MediaEnvironment;
    use crate::stylesheet::{NthKind, Specificity};
    use crate::Css3;
    use gosub_shared::config::ParserConfig;

    /// The report keeps the first drops in the sheet, whichever pass found them: a sheet whose
    /// conversion fills the report still lists what the parser skipped before that.
    #[test]
    fn a_full_report_keeps_the_earliest_drops() {
        use gosub_interface::css3::{CssDroppedKind as K, CssStylesheet as _};
        let mut css = String::from("y { : red }\n");
        for _ in 0..crate::stylesheet::MAX_DROPPED + 10 {
            css.push_str("x { dsiplay: block }\n");
        }
        let sheet = Css3::parse_str(
            &css,
            ParserConfig {
                ignore_errors: true,
                ..Default::default()
            },
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();
        let dropped = sheet.dropped();
        assert_eq!(dropped.len(), crate::stylesheet::MAX_DROPPED);
        assert_eq!(
            (dropped[0].kind, dropped[0].line),
            (K::InvalidDeclaration, 1),
            "{:?}",
            dropped[0]
        );
        assert!(dropped.windows(2).all(|w| w[0].line <= w[1].line), "in source order");
    }

    /// Everything the sheet says that the engine does not apply is reported once, with its
    /// kind, what it was and its line: the parse finds the unknown property, the selector, the
    /// at-rules and the badly spaced math; the grammar finds the rejected value when an element
    /// first uses its rule.
    #[test]
    fn a_sheet_reports_what_it_dropped() {
        use gosub_interface::css3::{CssDropped, CssDroppedKind as K, CssStylesheet as _};
        let sheet = Css3::parse_str(
            "a { dsiplay: block }\nb { color: 10px }\n.p-0.5 { color: green }\n@nonsense { }\n@keyframes spin { }\ni { margin: 1px min(1px+ 2px, 9px) }\n@charset \"utf-8\";",
            ParserConfig { ignore_errors: true, ..Default::default() },
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();
        let found = |sheet: &CssStylesheet| -> Vec<(K, String, u32)> {
            sheet
                .dropped()
                .into_iter()
                .map(
                    |CssDropped {
                         kind, subject, line, ..
                     }| (kind, subject, line),
                )
                .collect()
        };

        let parsed = found(&sheet);
        assert!(
            parsed.contains(&(K::UnknownProperty, "dsiplay".into(), 1)),
            "{parsed:?}"
        );
        assert!(
            parsed.iter().any(|(k, _, line)| *k == K::InvalidSelector && *line == 3),
            "{parsed:?}"
        );
        assert!(
            parsed.contains(&(K::UnsupportedAtRule, "@nonsense".into(), 4)),
            "{parsed:?}"
        );
        assert!(
            parsed.contains(&(K::UnsupportedAtRule, "@keyframes".into(), 5)),
            "{parsed:?}"
        );
        assert!(parsed.contains(&(K::InvalidValue, "margin".into(), 6)), "{parsed:?}");
        assert!(
            !parsed.iter().any(|(_, subject, _)| subject.contains("charset")),
            "@charset is not a drop"
        );
        assert!(
            !parsed.iter().any(|(_, subject, _)| subject == "color"),
            "not checked until used"
        );

        // The value is checked once per rule, however many elements use it.
        let _ = sheet.rules[1].expanded();
        let _ = sheet.rules[1].expanded();
        let used = found(&sheet);
        assert_eq!(
            used.iter()
                .filter(|entry| **entry == (K::InvalidValue, "color".to_string(), 2))
                .count(),
            1,
            "{used:?}"
        );
        assert_eq!(
            used.iter().filter(|(_, subject, _)| subject == "dsiplay").count(),
            1,
            "an unknown property is the parse's to report"
        );
    }

    /// A selector the parser already refuses is reported as an invalid selector too, at its line.
    #[test]
    fn a_sheet_reports_the_selectors_the_parser_refused() {
        use gosub_interface::css3::{CssDropped, CssDroppedKind as K, CssStylesheet as _};
        let sheet = Css3::parse_str(
            "p:nosuch { color: red }\n#1a { color: red }\np::nosuch { color: red }\na b { color: blue }",
            ParserConfig {
                ignore_errors: true,
                ..Default::default()
            },
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();
        assert_eq!(sheet.rules.len(), 1);
        let lines: Vec<u32> = sheet
            .dropped()
            .into_iter()
            .filter_map(|CssDropped { kind, line, .. }| (kind == K::InvalidSelector).then_some(line))
            .collect();
        assert_eq!(lines, [1, 2, 3]);
    }

    /// A selector this converter has no arm for invalidates its own rule and nothing else
    /// (css-syntax-3 §9). It used to fail the conversion of the whole stylesheet, so one
    /// `.p-0.5` - a class name the tokenizer reads as `.p-0` followed by the number `.5` - cost
    /// the page every rule the sheet had.
    #[test]
    fn an_unsupported_selector_drops_only_its_own_rule() {
        let stylesheet = Css3::parse_str(
            "a { color: red } .p-0.5 { color: green } b { color: blue }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        assert_eq!(stylesheet.rules.len(), 2, "both valid rules survive the invalid one");
        let kept: Vec<String> = stylesheet
            .rules
            .iter()
            .flat_map(|rule| rule.declarations())
            .map(|declaration| declaration.value.to_string())
            .collect();
        assert_eq!(kept, vec!["red", "blue"], "the rules either side of it are untouched");
    }

    /// One invalid member makes the whole selector list invalid, and so the rule it heads -
    /// but no other rule (selectors-4 §3.9). `h1` does not keep the declaration `h2` loses.
    #[test]
    fn an_invalid_member_drops_its_whole_selector_list() {
        let stylesheet = Css3::parse_str(
            "h1, .p-0.5, h2 { color: red } p { color: blue }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        assert_eq!(stylesheet.rules.len(), 1, "the list goes whole, its neighbour stays");
        assert_eq!(
            stylesheet.rules[0].declarations().first().unwrap().value.to_string(),
            "blue"
        );
    }

    /// A value component that does not convert makes its declaration invalid, and only it.
    /// `filter: progid:...` is IE's, and the tokenizer has a node type of its own for it.
    #[test]
    fn a_declaration_whose_value_does_not_convert_drops_only_itself() {
        let stylesheet = Css3::parse_str(
            "a { color: red; filter: progid:DXImageTransform.Microsoft.Alpha(opacity=65); display: block }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        assert_eq!(stylesheet.rules.len(), 1);
        let properties: Vec<&str> = stylesheet.rules[0]
            .declarations()
            .iter()
            .map(|declaration| declaration.property.as_str())
            .collect();
        assert_eq!(properties, vec!["color", "display"]);
    }

    /// One component value is the value itself, several are a list, and an empty value is kept
    /// only for a custom property. Units are folded to lowercase.
    #[test]
    fn declaration_values_take_the_shape_of_what_was_written() {
        use crate::stylesheet::CssValue;
        let stylesheet = Css3::parse_str(
            "a { width: 1PX; margin: 1px 2EM; --x:; color: ; }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let values: Vec<(&str, &CssValue)> = stylesheet.rules[0]
            .declarations()
            .iter()
            .map(|declaration| (declaration.property.as_str(), &*declaration.value))
            .collect();
        assert_eq!(
            values,
            vec![
                ("width", &CssValue::Unit(1.0, "px".into())),
                (
                    "margin",
                    &CssValue::List(vec![CssValue::Unit(1.0, "px".into()), CssValue::Unit(2.0, "em".into())])
                ),
                ("--x", &CssValue::List(vec![])),
            ]
        );
    }

    #[test]
    fn rule_with_fully_commented_out_selector_is_dropped() {
        // slashdot.org's classic.css ships `/*.a, .b*/{ ... }`. The empty prelude used to
        // survive as a single empty compound, which matches every element vacuously and
        // applied `height:64px; position:absolute` to the whole document.
        let stylesheet = Css3::parse_str(
            r#"
            /*#editor header .topic, #firehose article header .topic */{ height: 64px; position: absolute; }
            h1 { color: red; }
            "#,
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        assert_eq!(stylesheet.rules.len(), 1, "only the h1 rule survives");
        assert_eq!(
            stylesheet.rules[0].declarations().first().unwrap().property.as_str(),
            "color"
        );
    }

    #[test]
    fn selector_list_keeps_every_compound() {
        let stylesheet = Css3::parse_str(
            "h3, h4, .foo > .bar { color: red; }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        assert_eq!(stylesheet.rules.len(), 1);
        assert_eq!(
            stylesheet.rules[0].selector.complex_count(),
            3,
            "dropping empty compounds must not drop real ones"
        );
        let selector = &stylesheet.rules[0].selector;
        assert_eq!(selector.complex_at(0), [CssSelectorPart::Type("h3".into())]);
        assert_eq!(selector.complex_at(1), [CssSelectorPart::Type("h4".into())]);
        assert_eq!(
            selector.complex_at(2),
            [
                CssSelectorPart::Class("foo".into()),
                CssSelectorPart::Combinator(Combinator::Child),
                CssSelectorPart::Class("bar".into()),
            ]
        );
    }

    /// The selector of a style rule whose prelude is `text`, or `None` when the rule is dropped.
    fn prelude(text: &str, origin: CssOrigin) -> Option<Vec<Vec<CssSelectorPart>>> {
        let config = ParserConfig {
            ignore_errors: true,
            ..Default::default()
        };
        let sheet = Css3::parse_str(&format!("{text} {{ color: red }} x {{}}"), config, origin, "test.css").ok()?;
        let rule = sheet.rules.iter().find(|rule| !rule.declarations().is_empty())?;
        Some(rule.selector().complexes().map(<[_]>::to_vec).collect())
    }

    /// An invalid selector makes its whole list invalid, which drops the rule (Selectors L4 §3.9).
    /// The valid look-alikes stay.
    #[test]
    fn invalid_selectors_drop_their_rule() {
        for text in [
            ":nosuch",
            "p:nosuch",
            "a, :foo",
            "::nosuch",
            "::-moz-selection",
            "::-webkitfoo",
            "::slotted",
            "::not(p)",
            ":slotted(p)",
            "..x",
            "p..x",
            "#1a",
            "p#1a",
            "#/**/x",
            "# x",
            "p#",
            "#",
            "p > > q",
            "p + ~ q",
            "p >> span",
            "div/**/p",
            "p*",
            "a|b|c",
            "svg|p",
            "svg|*",
            ".a|p",
            ":has()",
            ":not()",
            ":not(p >)",
            ":not(> p)",
            ":has(p >)",
            ":has(> > p)",
            "p:nth-child(2 of q >)",
            "p,",
            ",p",
            "p,,div",
            "p, ,div",
            "p >",
            "> p",
            "p ~",
            "::before.a",
            "::before:first-child",
            "::-webkit-file-upload-button.a",
            "::before:nth-child(1)",
            "::before:lang(en)",
            "::before:not(.a)",
            "::before:horizontal",
            "::before:not(:not(.a))",
            "::before:not(.a, :hover)",
            "::marker:window-inactive",
            "p:hover::before:checked",
            "::before#a",
            "::before[a]",
            "::before p",
            "::before > p",
            "::before *",
            "::before::before",
            "p::before::after",
            "::after::before",
            "::marker::marker",
            "::first-line::marker",
            "::before::slotted(p)",
            "::selection::before",
            ":before.a",
            "::slotted(p).a",
            ":not(::before)",
            ":not(p::before)",
            ":not(:before)",
            ":has(::before)",
            ":has(> p::after)",
            ":has(:has(p))",
            ":has(:not(:has(p)))",
            "p:nth-child(1 of ::before)",
            "[a]/**/p",
            "[a b]",
            "[.a]",
            "[.a=b]",
            "[a=.b]",
            "[a=b x]",
            "[a=b ii]",
            "[a i]",
            ":host(p q)",
            ":host(p > q)",
            ":host(p, q)",
            "::slotted(p q)",
            "::slotted(p, q)",
            "::part()",
            "SVG|p",
        ] {
            assert_eq!(prelude(text, CssOrigin::Author), None, "{text}");
        }

        for text in [
            "p",
            "P",
            "*|p",
            "|p",
            "|*",
            "*|*",
            "#a1",
            "#-a",
            "#\\31 a",
            ".a.b",
            "p > q",
            "p ~ q",
            "p + q",
            "p q",
            ":is()",
            ":is(p >, q)",
            ":where(:nosuch)",
            ":has(> p, + q, ~ r, s)",
            ":not( p )",
            "::-webkit-scrollbar",
            "::-WeBkIt-x",
            ":-webkit-autofill",
            "p::before",
            "p:before",
            ":scope > p",
            ":SCOPE > p",
            ":First-Child",
            "[a=b i]",
            "[a=b S]",
            "[a=\"b\"i]",
            "[a] b",
            "::before:hover",
            "::before:HOVER:Focus",
            "::before:not(:hover)",
            "::before:is(:focus, :active):where(:focus-visible)",
            "::before::marker:focus-within",
            "::selection:window-inactive",
            "::-WEBKIT-SCROLLBAR:vertical",
            "::-webkit-scrollbar-thumb:window-inactive:enabled",
            "::-webkit-resizer:corner-present",
            "::before::marker",
            "::AFTER::Marker",
            "p:before::marker",
            "::column::scroll-marker",
            "::slotted(p)::before",
            "::part(a)::before",
            "::-webkit-scrollbar-thumb:horizontal:hover",
            "::-webkit-scrollbar-button:vertical:decrement",
            "input:unchecked",
            "video:-webkit-full-screen",
            ":host(p.a)",
            "::slotted(p.a)",
            "::part(a b)",
            ":has(:is(p))",
            "::part(foo):disabled",
            "::part(foo):first-child",
            "::part(foo):not(.a)",
            "::file-selector-button:disabled",
            "::file-selector-button:not(:disabled)",
            "::details-content:first-child",
            "::before:is(:hover, .a)",
            "::before:is(.a)",
            "::before:where(:hover, #x)",
            "::before:is(:hover, :first-child)",
            "::-webkit-file-upload-button:disabled",
            "::before:not(:not(:hover))",
        ] {
            assert!(prelude(text, CssOrigin::Author).is_some(), "{text}");
        }
        assert_eq!(
            prelude(":is(:nosuch, p)", CssOrigin::Author),
            prelude(":is(p)", CssOrigin::Author),
            "a forgiving list drops the invalid argument alone"
        );
        assert_eq!(
            prelude("::before:is(:hover, .a)", CssOrigin::Author),
            prelude("::before:is(:hover)", CssOrigin::Author),
            "after a pseudo-element, a forgiving list drops what may not follow it"
        );
        // At any depth, a `:not()`'s arguments included; what is left is judged as written.
        for (text, pruned) in [
            ("::before:not(:is(.a, :hover))", "::before:not(:is(:hover))"),
            ("::before:not(:where(.a, :hover))", "::before:not(:where(:hover))"),
            ("::before:not(:is(.a))", "::before:not(:is())"),
            ("::before:is(:is(.a, :hover))", "::before:is(:is(:hover))"),
            (
                "::before:is(:where(.a, :hover), :focus)",
                "::before:is(:where(:hover), :focus)",
            ),
            ("::before:where(:is(#x, :hover))", "::before:where(:is(:hover))"),
            ("::before:is(:not(:is(.a, :hover)))", "::before:is(:not(:is(:hover)))"),
            ("::before:is(:not(.a), :hover)", "::before:is(:hover)"),
        ] {
            let parts = prelude(text, CssOrigin::Author);
            assert!(parts.is_some(), "{text}");
            assert_eq!(parts, prelude(pruned, CssOrigin::Author), "{text}");
        }
        for text in ["::before:not(:is(.a, :hover))", "::before:is(:is(.a, :hover))"] {
            let sheet = Css3::parse_str(
                &format!("{text} {{}}"),
                ParserConfig::default(),
                CssOrigin::Author,
                "t.css",
            )
            .expect("the sheet parses");
            assert_eq!(
                sheet.rules[0].selector().specificity_at(0),
                Specificity::new(0, 1, 1),
                "{text}"
            );
        }
        let user_agent = prelude("::before:is(.a)", CssOrigin::UserAgent).expect("the rule is kept");
        assert_ne!(
            Some(user_agent),
            prelude("::before:is(.a)", CssOrigin::Author),
            "the user-agent sheet is not pruned"
        );
    }

    /// The user-agent sheet names pseudos of the browser it was written for
    /// (`:-internal-list-box`). They match nothing here, but their rules stay; a page's sheet gets
    /// no such pass.
    #[test]
    fn only_the_user_agent_sheet_may_name_unknown_pseudos() {
        for text in [
            "select:-internal-list-box",
            "input::-internal-input-suggested",
            "body:-webkit-full-page-media",
            "input::-internal-reveal.reveal",
            "input::-webkit-datetime-edit-year-field[disabled]",
        ] {
            assert!(prelude(text, CssOrigin::UserAgent).is_some(), "{text}");
            assert_eq!(prelude(text, CssOrigin::Author), None, "{text}");
        }
        for text in ["p >", "::before p", "::before > p"] {
            assert_eq!(
                prelude(text, CssOrigin::UserAgent),
                None,
                "its structure is checked all the same: {text}"
            );
        }
    }

    /// Whitespace before a comma, or at either end of a list member, is no descendant combinator.
    #[test]
    fn whitespace_next_to_a_comma_is_not_a_combinator() {
        let author = |text| prelude(text, CssOrigin::Author);
        for text in ["p , div", "p\n,div", "p /**/, div", "p\t,\tdiv"] {
            assert_eq!(author(text), author("p,div"), "{text:?}");
        }
        for (spaced, tight) in [
            (":not( p , div )", ":not(p,div)"),
            (":is( p , div )", ":is(p,div)"),
            (":has( > p , div )", ":has(>p,div)"),
            ("p:nth-child(1 of p , div )", "p:nth-child(1 of p,div)"),
        ] {
            assert_eq!(author(spaced), author(tight), "{spaced}");
        }
    }

    /// The whitespace after `]` is a descendant combinator: `[a] b` is two compounds.
    #[test]
    fn an_attribute_selector_ends_at_its_bracket() {
        let combinators = |text: &str| {
            prelude(text, CssOrigin::Author).map(|list| {
                list.iter()
                    .map(|complex| {
                        complex
                            .iter()
                            .filter(|part| **part == CssSelectorPart::Combinator(Combinator::Descendant))
                            .count()
                    })
                    .collect::<Vec<_>>()
            })
        };
        for (text, expected) in [
            ("[a] b", vec![1]),
            ("p[a] q, r", vec![1, 0]),
            ("[a] .b", vec![1]),
            ("[a=b i] p", vec![1]),
            ("[a] #x", vec![1]),
            ("[a] :hover", vec![1]),
            ("[ a ] p", vec![1]),
            ("[a] [b]", vec![1]),
            ("[a] > p", vec![0]),
            ("[a] , p", vec![0, 0]),
            ("[a]", vec![0]),
        ] {
            assert_eq!(combinators(text), Some(expected), "{text}");
        }
    }

    /// Pseudo-class names are kept lowercased, which is how the matcher compares them.
    #[test]
    fn pseudo_class_names_are_lowercased() {
        assert_eq!(
            prelude("a:HOVER:First-Child", CssOrigin::Author),
            prelude("a:hover:first-child", CssOrigin::Author)
        );
    }

    fn rules_of(css: &str) -> Vec<Vec<Vec<CssSelectorPart>>> {
        let config = ParserConfig {
            ignore_errors: true,
            ..Default::default()
        };
        let sheet = Css3::parse_str(&format!("{css} x {{}}"), config, CssOrigin::Author, "test.css").unwrap();
        sheet
            .rules
            .iter()
            .map(|rule| rule.selector().complexes().map(<[_]>::to_vec).collect())
            .collect()
    }

    /// A prefix stands for the namespace an `@namespace` rule gives it, as long as that rule comes
    /// before every style rule. An undeclared prefix makes its selector invalid.
    #[test]
    fn namespace_prefixes_are_the_ones_declared() {
        const SVG: &str = "http://www.w3.org/2000/svg";
        let svg_rect = vec![
            CssSelectorPart::Type(SVG.into()),
            CssSelectorPart::Combinator(Combinator::Namespace),
            CssSelectorPart::Type("rect".into()),
        ];
        let x = vec![vec![CssSelectorPart::Type("x".into())]];
        let dot = vec![CssSelectorPart::Class("dot".into())];

        for css in [
            format!("@namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@namespace svg url('{SVG}'); svg|rect, .dot {{}}"),
            format!("@namespace svg \"{SVG}\"; svg|rect, .dot {{}}"),
            format!("@charset \"utf-8\"; @import url(a.css); @namespace svg '{SVG}'; svg|rect, .dot {{}}"),
            format!("@namespace svg 'x'; @namespace svg '{SVG}'; svg|rect, .dot {{}}"),
            // What is ignored leaves the window open.
            format!("<!-- @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("--> @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@foo; @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("p > > q {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@layer a; @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@layer a; @import url(a.css); @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            // A known at-rule without its block is invalid, and ignored as well.
            format!("@keyframes k; @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@page; @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            // So is one without the name or condition it needs.
            format!("@keyframes {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@container {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@supports {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@supports  {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
        ] {
            assert_eq!(
                rules_of(&css),
                [vec![svg_rect.clone(), dot.clone()], x.clone()],
                "{css}"
            );
        }

        for css in [
            "svg|rect, .dot {}".to_string(),
            format!("@namespace SVG url({SVG}); svg|rect, .dot {{}}"),
            format!("p {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@media all {{ @namespace svg url({SVG}); }} svg|rect, .dot {{}}"),
            format!("@keyframes k {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@import url(a.css); @layer a; @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@layer a {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@function --f() {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@page {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@starting-style {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            // A condition that does not hold is still a condition.
            format!("@supports (nosuch: 1) {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@supports (display: block) {{}} @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            // A default namespace is a namespace rule all the same, so a layer statement after
            // it is an ordinary rule.
            format!("@namespace url(y); @layer a; @namespace svg url({SVG}); svg|rect, .dot {{}}"),
            format!("@namespace url({SVG}); svg|rect, .dot {{}}"),
        ] {
            let rules = rules_of(&css);
            assert!(!rules.iter().any(|rule| rule.contains(&dot)), "{css}");
        }

        // An escaped `|` belongs to the prefix or the name it is written in.
        assert_eq!(
            rules_of(&format!("@namespace a\\|b url({SVG}); a\\|b|rect {{}}")),
            [vec![svg_rect.clone()], x.clone()]
        );
        assert_eq!(
            rules_of(&format!("@namespace a url({SVG}); a|b\\|c {{}}")),
            [
                vec![vec![
                    CssSelectorPart::Type(SVG.into()),
                    CssSelectorPart::Combinator(Combinator::Namespace),
                    CssSelectorPart::Type("b|c".into()),
                ]],
                x.clone()
            ]
        );

        // A known gap, not what the spec asks: the default namespace is not read yet, so a type
        // without a prefix still matches in any namespace. This pins where it stands.
        let rect = vec![vec![CssSelectorPart::Type("rect".into())]];
        assert_eq!(
            rules_of(&format!("@namespace url({SVG}); rect {{}}")),
            [rect, x],
            "the default namespace is not read yet"
        );
    }

    /// `|p` keeps its type and adds no specificity of its own.
    #[test]
    fn a_type_in_no_namespace_counts_as_one_type() {
        let parts = prelude("|p", CssOrigin::Author).unwrap();
        assert_eq!(
            parts,
            [vec![
                CssSelectorPart::Type("".into()),
                CssSelectorPart::Combinator(Combinator::Namespace),
                CssSelectorPart::Type("p".into())
            ]]
        );
        assert_eq!(Specificity::from(parts[0].as_slice()), Specificity::new(0, 0, 1));
    }

    /// A `*` delimiter is the wildcard, but an escaped `\*` is an identifier like any other: as a
    /// prefix it needs an `@namespace` rule, and as a name it is the element named `*`
    /// (Selectors L4 section 5.1, 5.2).
    #[test]
    fn an_escaped_asterisk_is_an_identifier_not_the_wildcard() {
        use gosub_interface::css3::{CssDropped, CssDroppedKind as K, CssStylesheet as _};
        const SVG: &str = "http://www.w3.org/2000/svg";
        let in_svg = |part: CssSelectorPart| {
            vec![vec![
                CssSelectorPart::Type(SVG.into()),
                CssSelectorPart::Combinator(Combinator::Namespace),
                part,
            ]]
        };
        let x = vec![vec![CssSelectorPart::Type("x".into())]];
        let p = vec![vec![CssSelectorPart::Type("p".into())]];
        let star = vec![vec![CssSelectorPart::Type("*".into())]];
        let universal = vec![vec![CssSelectorPart::Universal]];

        assert_eq!(rules_of("*|p {}"), [p.clone(), x.clone()]);
        assert_eq!(rules_of("*|* {}"), [universal.clone(), x.clone()]);
        for text in ["\\*|p", "\\*|*", "*|p, \\*|p", ":not(\\*|p)"] {
            assert_eq!(prelude(text, CssOrigin::Author), None, "{text}");
        }
        // A forgiving list drops the member instead (Selectors L4 section 3.9).
        assert_eq!(
            prelude(":is(\\*|p, p)", CssOrigin::Author),
            prelude(":is(p)", CssOrigin::Author)
        );
        assert_eq!(
            rules_of(&format!("@namespace \\* url({SVG}); \\*|p {{}}")),
            [in_svg(CssSelectorPart::Type("p".into())), x.clone()]
        );
        assert_eq!(
            rules_of(&format!("@namespace \\* url({SVG}); *|p {{}}")),
            [p, x.clone()],
            "a declared prefix `*` leaves the wildcard alone"
        );

        assert_eq!(prelude("\\*", CssOrigin::Author), Some(star.clone()));
        assert_eq!(prelude("*", CssOrigin::Author), Some(universal));
        assert_eq!(rules_of("*|\\* {}"), [star.clone(), x.clone()]);
        assert_eq!(
            rules_of(&format!("@namespace svg url({SVG}); svg|\\* {{}}")),
            [in_svg(CssSelectorPart::Type("*".into())), x.clone()]
        );
        assert_eq!(
            rules_of(&format!("@namespace svg url({SVG}); svg|* {{}}")),
            [in_svg(CssSelectorPart::Universal), x]
        );
        assert_eq!(Specificity::from(star[0].as_slice()), Specificity::new(0, 0, 1));
        let svg_star = in_svg(CssSelectorPart::Type("*".into()));
        assert_eq!(Specificity::from(svg_star[0].as_slice()), Specificity::new(0, 0, 1));

        // The undeclared prefix is reported as an invalid selector, at its line.
        let sheet = Css3::parse_str(
            "p { color: red }\n\\*|p { color: red }",
            ParserConfig {
                ignore_errors: true,
                ..Default::default()
            },
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();
        assert_eq!(sheet.rules.len(), 1);
        let lines: Vec<u32> = sheet
            .dropped()
            .into_iter()
            .filter_map(|CssDropped { kind, line, .. }| (kind == K::InvalidSelector).then_some(line))
            .collect();
        assert_eq!(lines, [2]);
    }

    /// A type selector node writes an identifier `*` as `\*`, so its text does not read back as
    /// the wildcard.
    #[test]
    fn a_type_selector_node_keeps_an_escaped_asterisk_escaped() {
        use crate::node::TypeSelectorName;
        let node = |namespace, value| {
            CssNode::new(
                NodeType::TypeSelector { namespace, value },
                gosub_shared::byte_stream::Location::default(),
            )
        };
        let ident = |text: &str| TypeSelectorName::Ident(text.into());

        assert_eq!(node(None, TypeSelectorName::Wildcard).to_string(), "*");
        assert_eq!(node(None, ident("*")).to_string(), "\\*");
        assert_eq!(node(Some(TypeSelectorName::Wildcard), ident("p")).to_string(), "*|p");
        assert_eq!(node(Some(ident("*")), ident("p")).to_string(), "\\*|p");
        assert_eq!(node(Some(ident("svg")), ident("*")).to_string(), "svg|\\*");
        assert_eq!(node(Some(ident("")), ident("p")).to_string(), "|p");
    }

    #[test]
    fn flat_selectors_refuse_an_empty_complex() {
        let mut flat = FlatSelectors::default();
        flat.parts.push(CssSelectorPart::Class("a".into()));
        flat.close(false, false).unwrap();
        assert!(flat.close(false, false).is_err(), "an empty member of a list");
        flat.parts.push(CssSelectorPart::Class("b".into()));
        flat.close(false, false).unwrap();
        assert_eq!(
            flat.into_lists(),
            [
                vec![CssSelectorPart::Class("a".into())],
                vec![CssSelectorPart::Class("b".into())]
            ]
        );

        assert!(FlatSelectors::default().into_selector().is_none());
    }

    #[test]
    fn single_colon_before_after_are_pseudo_elements() {
        // The clearfix idiom `.container:after { clear: both }` depends on this: matched as a
        // pseudo-*class* the rule generates no box, and nothing contains the floats.
        let stylesheet = Css3::parse_str(
            ".a:after { content: \"\" } .b:hover { color: red }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let parts: Vec<_> = stylesheet.rules[0].selector.complex_at(0).to_vec();
        assert!(
            parts
                .iter()
                .any(|p| matches!(p, CssSelectorPart::PseudoElement(n) if n == "after")),
            "`:after` must become a pseudo-element, got {parts:?}"
        );

        let parts: Vec<_> = stylesheet.rules[1].selector.complex_at(0).to_vec();
        assert!(
            parts
                .iter()
                .any(|p| matches!(p, CssSelectorPart::PseudoClass(n) if n == "hover")),
            "a real pseudo-class must stay one, got {parts:?}"
        );
    }

    #[test]
    fn bulletproof_font_face_drops_the_ie_only_sources() {
        // slashdot's sdicon face, in the "bulletproof @font-face" shape: a bare EOT `src` for
        // IE<9 followed by a full list. The second `src` replaces the first, and the EOT and SVG
        // entries are dropped by their format hints, so the first source tried is one that works.
        let stylesheet = Css3::parse_str(
            r#"
            @font-face {
              font-family: 'sdicon';
              src: url("//example.org/sdicon.eot");
              src: url("//example.org/sdicon.eot#iefix") format("embedded-opentype"),
                   url("//example.org/sdicon.woff") format("woff"),
                   url("//example.org/sdicon.ttf") format("truetype"),
                   url("//example.org/sdicon.svg#sdicon") format("svg");
            }
            "#,
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let face = &stylesheet.font_faces[0];
        assert_eq!(face.family, "sdicon");
        assert_eq!(
            face.sources,
            vec!["//example.org/sdicon.woff", "//example.org/sdicon.ttf"]
        );
    }

    #[test]
    fn sources_without_a_format_hint_are_kept() {
        // No hint means no reason to reject it; an unknown format is skipped, unfetched.
        let stylesheet = Css3::parse_str(
            r#"
            @font-face {
              font-family: 'x';
              src: url("a.woff2") format("woff2"),
                   url("b.ttf"),
                   url("c.bin") format("some-future-format");
            }
            "#,
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        assert_eq!(stylesheet.font_faces[0].sources, vec!["a.woff2", "b.ttf"]);
    }

    /// The sources a single `@font-face` keeps, in order.
    fn font_face_sources(css: &str) -> Vec<String> {
        let stylesheet = Css3::parse_str(css, ParserConfig::default(), CssOrigin::Author, "test.css").unwrap();
        stylesheet
            .font_faces
            .first()
            .map(|f| f.sources.clone())
            .unwrap_or_default()
    }

    /// CSS Fonts 4's own example: a fictitious format is skipped and the next is used.
    #[test]
    fn an_unknown_format_is_skipped() {
        let sources = font_face_sources(
            r#"@font-face { font-family: x;
                src: url(ideal.woff2) format("woff2"), url(unsupported.zeb) format("zebra"),
                     url(basic.ttf) format("opentype"); }"#,
        );
        assert_eq!(sources, vec!["ideal.woff2", "basic.ttf"]);
    }

    /// Keywords and the spec's legacy strings name the same formats, case aside; a
    /// `-variations` string is its format plus `tech(variations)`. `collection` is skipped:
    /// nothing here picks the face its `#fragment` names.
    #[test]
    fn format_keywords_strings_and_variations() {
        let sources = font_face_sources(
            r#"@font-face { font-family: x;
                src: url(a) format(woff2), url(b) format("WOFF"), url(c) format(TrueType),
                     url(d) format("opentype-variations"), url(e) format("collection"),
                     url(f) format(collection); }"#,
        );
        assert_eq!(sources, vec!["a", "b", "c", "d"]);
    }

    /// Every tech must be supported: one that is not drops the entry, so the author's
    /// fallback is used.
    #[test]
    fn an_unsupported_tech_drops_the_source() {
        let sources = font_face_sources(
            r#"@font-face { font-family: x;
                src: url(color.otf) format(opentype) tech(color-COLRv1),
                     url(inc.otf) format(opentype) tech(incremental),
                     url(both.otf) format(opentype) tech(variations, color-SVG),
                     url(var.woff2) format(woff2) tech(variations, features-opentype),
                     url(plain.woff2) format(woff2); }"#,
        );
        assert_eq!(sources, vec!["var.woff2", "plain.woff2"]);
    }

    /// A `src` with nothing supported in it is a parse error, so the earlier one stands
    /// instead of the face losing every source.
    #[test]
    fn a_src_with_nothing_supported_leaves_the_earlier_one() {
        let sources = font_face_sources(
            r#"@font-face { font-family: x;
                src: url(a.woff2) format(woff2);
                src: url(b.eot) format("embedded-opentype"), url(c.svg) format(svg); }"#,
        );
        assert_eq!(sources, vec!["a.woff2"]);
    }

    #[test]
    fn not_keeps_its_argument_as_a_selector() {
        // Flattened to the string ":not(.skip)" this can never be evaluated, and the rule silently
        // matches nothing - which is how slashdot's badge styling disappeared.
        let stylesheet = Css3::parse_str(
            ".box > span:not(.skip) { color: red }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let parts = stylesheet.rules[0].selector.complex_at(0);
        let Some(CssSelectorPart::Not(inner)) = parts.last() else {
            panic!("expected a Not part, got {parts:?}");
        };
        assert_eq!(inner.len(), 1, "one compound in the argument");
        assert_eq!(inner[0], vec![CssSelectorPart::Class("skip".into())]);
    }

    #[test]
    fn not_accepts_a_selector_list() {
        let stylesheet = Css3::parse_str(
            "span:not(.a, .b) { color: red }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let parts = stylesheet.rules[0].selector.complex_at(0);
        let Some(CssSelectorPart::Not(inner)) = parts.last() else {
            panic!("expected a Not part, got {parts:?}");
        };
        assert_eq!(inner.len(), 2, "one compound per comma-separated argument");
    }

    #[test]
    fn not_contributes_its_most_specific_argument() {
        // Selectors L4 §17: `:not()` adds nothing itself, but its most specific argument counts.
        let stylesheet = Css3::parse_str(
            "b:not(#nope) { color: red } i:not(.c) { color: red } u:not(s) { color: red }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let spec = |i: usize| Specificity::from(stylesheet.rules[i].selector.complex_at(0));
        assert_eq!(spec(0), Specificity::new(1, 0, 1), "an id argument counts as an id");
        assert_eq!(spec(1), Specificity::new(0, 1, 1), "a class argument counts as a class");
        assert_eq!(spec(2), Specificity::new(0, 0, 2), "a type argument counts as a type");
    }

    #[test]
    fn nth_pseudo_classes_keep_their_arguments() {
        let stylesheet = Css3::parse_str(
            "li:nth-child(2n+1) { color: red } li:nth-child(EVEN) { color: red } \
             li:nth-last-child(3) { color: red } p:nth-of-type(-n+3) { color: red } \
             li:nth-child(odd of .x, #y) { color: red } li:nth-child(2 OF .x) { color: red } \
             li:nth-child(-n of .x) { color: red } li:nth-child(2n of .x) { color: red } \
             li:nth-child(2147483648n+1) { color: red } li:nth-child(-99999999999) { color: red }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let nth = |i: usize| match stylesheet.rules[i].selector.complex_at(0).last() {
            Some(CssSelectorPart::Nth(nth)) => (**nth).clone(),
            other => panic!("expected an Nth part, got {other:?}"),
        };
        assert_eq!((nth(0).kind, nth(0).a, nth(0).b), (NthKind::Child, 2, 1));
        assert_eq!((nth(1).a, nth(1).b), (2, 0), "even, case-insensitively");
        assert_eq!((nth(2).kind, nth(2).a, nth(2).b), (NthKind::LastChild, 0, 3));
        assert_eq!((nth(3).kind, nth(3).a, nth(3).b), (NthKind::OfType, -1, 3));
        assert_eq!(
            nth(4).of,
            Some(vec![
                vec![CssSelectorPart::Class("x".into())],
                vec![CssSelectorPart::Id("y".into())]
            ]),
            "`of S` keeps its list, without the space after `of`"
        );
        assert_eq!(
            nth(5).of,
            Some(vec![vec![CssSelectorPart::Class("x".into())]]),
            "`of`, case-insensitively"
        );
        assert_eq!(
            (nth(6).a, nth(6).b, nth(6).of.is_some()),
            (-1, 0, true),
            "`of` straight after the n, with no B"
        );
        assert_eq!((nth(7).a, nth(7).b, nth(7).of.is_some()), (2, 0, true));
        assert_eq!((nth(8).a, nth(8).b), (i32::MAX, 1), "a coefficient past i32 clamps");
        assert_eq!((nth(9).a, nth(9).b), (0, i32::MIN), "and so does a bare integer");

        let spec = |i: usize| Specificity::from(stylesheet.rules[i].selector.complex_at(0));
        assert_eq!(spec(0), Specificity::new(0, 1, 1), "a pseudo-class");
        assert_eq!(spec(4), Specificity::new(1, 1, 1), "plus the most specific of S");
    }

    /// `of S` belongs to the child-counting pair; on `:nth-of-type()` it makes the rule invalid.
    #[test]
    fn nth_of_type_rejects_of() {
        let stylesheet = Css3::parse_str(
            "p:nth-of-type(1 of .x) { color: red } b { color: red }",
            ParserConfig {
                ignore_errors: true,
                ..Default::default()
            },
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();
        assert_eq!(stylesheet.rules.len(), 1, "only `b` survives");
    }

    /// After `An+B` only `of` may follow; another word makes the rule invalid.
    #[test]
    fn nth_rejects_a_trailing_word() {
        let stylesheet = Css3::parse_str(
            "li:nth-child(2 foo) { color: red } b { color: red }",
            ParserConfig {
                ignore_errors: true,
                ..Default::default()
            },
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();
        assert_eq!(stylesheet.rules.len(), 1, "only `b` survives");
    }

    /// `:is()` and `:where()` take a forgiving selector list: an argument that does not parse is
    /// dropped on its own, and the rule keeps the others.
    #[test]
    fn is_where_drop_arguments_that_do_not_parse() {
        let stylesheet = Css3::parse_str(
            "a:is(.ok, :bogus(1)) { color: red } a:is(.ok, .a!) { color: red } \
             a:is(.ok, [x]]) { color: red } a:where(:bogus(1), .x > .y) { color: red } \
             a:is(.a , .b ) { color: red } a:is(., .ok) { color: red } a:is(.ok, .) { color: red } \
             a:is(#, .ok) { color: red } a:is(.a:, .ok) { color: red }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let list = |i: usize| match stylesheet.rules[i].selector.complex_at(0).last() {
            Some(CssSelectorPart::Is(list) | CssSelectorPart::Where(list)) => list.clone(),
            other => panic!("expected an Is or Where part, got {other:?}"),
        };
        let ok = vec![vec![CssSelectorPart::Class("ok".into())]];
        assert_eq!(list(0), ok, "an unknown functional pseudo-class");
        assert_eq!(list(1), ok, "a stray delimiter");
        assert_eq!(list(2), ok, "an unbalanced bracket");
        assert_eq!(
            list(3),
            vec![vec![
                CssSelectorPart::Class("x".into()),
                CssSelectorPart::Combinator(Combinator::Child),
                CssSelectorPart::Class("y".into()),
            ]],
            "the argument after a dropped one, without the space after the comma"
        );
        assert_eq!(
            list(4),
            vec![
                vec![CssSelectorPart::Class("a".into())],
                vec![CssSelectorPart::Class("b".into())]
            ],
            "space around the comma separates, it does not combine"
        );
        for i in 5..9 {
            assert_eq!(
                list(i),
                ok,
                "a failed argument that took the `,` or `)` after it, rule {i}"
            );
        }
    }

    /// An argument that parses but is invalid - an unknown pseudo-class or a pseudo-element, also
    /// inside `:not()` or `of S` - drops alone and counts toward nothing. A valid pseudo-class
    /// this engine does not match yet still counts.
    #[test]
    fn is_where_drop_invalid_arguments() {
        let stylesheet = Css3::parse_str(
            "a:is(.ok, #fake:unsupported) { color: red } a:is(.ok, ::before) { color: red } \
             a:is(.ok, :after) { color: red } a:is(.ok, :not(#x:bogus)) { color: red } \
             a:is(.ok, :nth-child(2 of #x:bogus)) { color: red } a:where(:bogus) { color: red } \
             a:is(.ok, #x:required) { color: red } a:is(.ok, :nth-of-type(1 of .x)) { color: red } \
             a:where(:nth-of-type(1 of .x), .ok) { color: red }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let list = |i: usize| match stylesheet.rules[i].selector.complex_at(0).last() {
            Some(CssSelectorPart::Is(list) | CssSelectorPart::Where(list)) => list.clone(),
            other => panic!("expected an Is or Where part, got {other:?}"),
        };
        let spec = |i: usize| Specificity::from(stylesheet.rules[i].selector.complex_at(0));
        let ok = vec![vec![CssSelectorPart::Class("ok".into())]];

        assert_eq!(list(0), ok, "an unknown pseudo-class");
        assert_eq!(spec(0), Specificity::new(0, 1, 1), "and its id does not count");
        assert_eq!(list(1), ok, "a pseudo-element");
        assert_eq!(list(2), ok, "a legacy single-colon pseudo-element");
        assert_eq!(list(3), ok, "an unknown pseudo-class inside :not()");
        assert_eq!(list(4), ok, "an unknown pseudo-class inside of S");
        assert_eq!(list(5), Vec::<Vec<CssSelectorPart>>::new(), "nothing left");
        assert_eq!(spec(5), Specificity::new(0, 0, 1), "which counts as nothing");
        assert_eq!(list(6).len(), 2, "a valid pseudo-class, matched or not, stays");
        assert_eq!(spec(6), Specificity::new(1, 1, 1), "and counts");
        assert_eq!(list(7), ok, "a member that fails to convert");
        assert_eq!(list(8), ok, "in either position");
    }

    #[test]
    fn is_where_and_matches_keep_their_selector_lists() {
        let stylesheet = Css3::parse_str(
            "a:is(.x, nav b) { color: red } a:where(#y) { color: red } a:matches(.z) { color: red }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let last = |i: usize| stylesheet.rules[i].selector.complex_at(0).last().cloned();
        let Some(CssSelectorPart::Is(inner)) = last(0) else {
            panic!("expected an Is part, got {:?}", last(0));
        };
        assert_eq!(inner.len(), 2, "one complex selector per comma-separated argument");
        assert_eq!(
            inner[1],
            vec![
                CssSelectorPart::Type("nav".into()),
                CssSelectorPart::Combinator(Combinator::Descendant),
                CssSelectorPart::Type("b".into()),
            ],
            "an argument may be a complex selector"
        );
        assert!(matches!(last(1), Some(CssSelectorPart::Where(_))));
        assert!(
            matches!(last(2), Some(CssSelectorPart::Is(_))),
            ":matches() is the old name of :is()"
        );

        let spec = |i: usize| Specificity::from(stylesheet.rules[i].selector.complex_at(0));
        assert_eq!(
            spec(0),
            Specificity::new(0, 1, 1),
            ":is() takes its most specific argument"
        );
        assert_eq!(spec(1), Specificity::new(0, 0, 1), ":where() adds nothing");
    }

    #[test]
    fn has_keeps_relative_selectors() {
        let stylesheet = Css3::parse_str(
            "a:has(> img) { color: red } a:has( + p, ~ .q) { color: red } a:has(.x .y) { color: red } \
             a:has(#i, .c) { color: red }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let has = |i: usize| match stylesheet.rules[i].selector.complex_at(0).last() {
            Some(CssSelectorPart::Has(list)) => list.clone(),
            other => panic!("expected a Has part, got {other:?}"),
        };
        let comb = CssSelectorPart::Combinator;
        assert_eq!(
            has(0),
            vec![vec![comb(Combinator::Child), CssSelectorPart::Type("img".into())]]
        );
        assert_eq!(
            has(1),
            vec![
                vec![comb(Combinator::NextSibling), CssSelectorPart::Type("p".into())],
                vec![comb(Combinator::SubsequentSibling), CssSelectorPart::Class("q".into())],
            ],
            "one combinator each, the space before it gone"
        );
        assert_eq!(
            has(2),
            vec![vec![
                comb(Combinator::Descendant),
                CssSelectorPart::Class("x".into()),
                comb(Combinator::Descendant),
                CssSelectorPart::Class("y".into()),
            ]],
            "no written combinator means descendant"
        );
        assert_eq!(
            Specificity::from(stylesheet.rules[3].selector.complex_at(0)),
            Specificity::new(1, 0, 1),
            ":has() counts its most specific argument"
        );
    }

    #[test]
    fn lang_keeps_its_language_ranges() {
        let stylesheet = Css3::parse_str(
            "p:lang(en) { color: red } p:lang(de, \"fr-*\") { color: red }",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let last = |i: usize| stylesheet.rules[i].selector.complex_at(0).last().cloned();
        assert_eq!(last(0), Some(CssSelectorPart::Lang(vec!["en".into()])));
        assert_eq!(
            last(1),
            Some(CssSelectorPart::Lang(vec!["de".into(), "fr-*".into()])),
            "a comma-separated list, idents and strings"
        );
        assert_eq!(
            Specificity::from(stylesheet.rules[0].selector.complex_at(0)),
            Specificity::new(0, 1, 1),
            "a pseudo-class"
        );
    }

    /// Only an `@property` rule with a custom property name, a `syntax` string and an
    /// `inherits` keyword registers anything, and a syntax other than `*` also needs an
    /// `initial-value`. An invalid one is reported and leaves the rules around it alone.
    #[test]
    fn property_rules_are_collected_when_valid() {
        let sheet = Css3::parse_str(
            r#"
            @property --a { syntax: "*"; inherits: false; initial-value: 0 0 #0000; }
            @property --b { syntax: '<length>'; inherits: TRUE; initial-value: 4px; unknown: 1; }
            @property --c { syntax: "*"; inherits: false; }
            @property --no-inherits { syntax: "*"; initial-value: 1px; }
            @property --no-syntax { inherits: true; initial-value: 1px; }
            @property --typed-no-initial { syntax: "<color>"; inherits: true; }
            @property --bad-inherits { syntax: "*"; inherits: yes; }
            @property no-dashes { syntax: "*"; inherits: true; }
            @media (max-width: 1px) { @property --d { syntax: "*"; inherits: true; } }
            h1 { color: red; }
            "#,
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        let names: Vec<&str> = sheet.property_rules.iter().map(|rule| rule.name.as_str()).collect();
        assert_eq!(names, ["--a", "--b", "--c", "--d"]);
        let [a, b, c, d] = sheet.property_rules.as_slice() else {
            panic!("four rules, checked above");
        };
        assert_eq!((a.syntax.as_str(), a.inherits), ("*", false));
        assert!(matches!(&a.initial, Some(CssValue::List(values)) if values.len() == 3));
        assert_eq!((b.syntax.as_str(), b.inherits), ("<length>", true));
        assert_eq!(b.initial, Some(CssValue::Unit(4.0, "px".into())));
        assert_eq!(c.initial, None, "the universal syntax may leave initial-value out");
        assert!(
            a.media.is_none() && d.media.is_some(),
            "the @media around a rule is kept"
        );
        assert_eq!(sheet.rules.len(), 1, "the h1 rule is still collected");
        let dropped = sheet.dropped.iter().filter(|drop| drop.subject == "@property").count();
        assert_eq!(dropped, 5, "{:?}", sheet.dropped);
    }

    #[test]
    fn font_face_rules_are_collected() {
        let stylesheet = Css3::parse_str(
            r#"
            @font-face {
              font-family: 'Source Serif 4';
              font-style: normal;
              font-weight: 600;
              src: url(https://example.com/ss.ttf) format('truetype');
              unicode-range: U+0000-00FF, U+0131, U+0152-0153;
            }
            h1 { color: red; }
            "#,
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        assert_eq!(stylesheet.rules.len(), 1, "the h1 rule is still collected");
        assert_eq!(stylesheet.font_faces.len(), 1);
        let face = &stylesheet.font_faces[0];
        assert_eq!(face.family, "Source Serif 4");
        assert_eq!(face.sources, vec!["https://example.com/ss.ttf".to_string()]);
        assert!(face.unicode_range.as_deref().unwrap_or("").contains("U+0000"));
    }

    #[test]
    fn layer_rules_are_flattened() {
        let stylesheet = Css3::parse_str(
            r#"
            @layer base {
                h1 { color: red; }
            }
            h2 { color: blue; }
            @layer utilities {
                h3 { font-size: 1em; }
            }
            "#,
            ParserConfig::default(),
            CssOrigin::User,
            "test.css",
        )
        .unwrap();

        assert_eq!(stylesheet.rules.len(), 3);
        assert_eq!(
            stylesheet.rules[0].selector.complex_at(0)[0],
            CssSelectorPart::Type("h1".into())
        );
        assert_eq!(
            stylesheet.rules[1].selector.complex_at(0)[0],
            CssSelectorPart::Type("h2".into())
        );
        assert_eq!(
            stylesheet.rules[2].selector.complex_at(0)[0],
            CssSelectorPart::Type("h3".into())
        );
    }

    #[test]
    fn layer_ordering_declaration_is_ignored() {
        let stylesheet = Css3::parse_str(
            r#"
            @layer base, utilities;
            h1 { color: red; }
            "#,
            ParserConfig::default(),
            CssOrigin::User,
            "test.css",
        )
        .unwrap();

        assert_eq!(stylesheet.rules.len(), 1);
    }

    /// Parse a one-rule stylesheet and return its declarations as `name: value` strings.
    fn declarations_of(css: &str) -> Vec<String> {
        Css3::parse_str(
            css,
            ParserConfig {
                ignore_errors: true,
                ..Default::default()
            },
            CssOrigin::Author,
            "test.css",
        )
        .expect("stylesheet should parse")
        .rules
        .first()
        .map(|rule| {
            rule.declarations()
                .iter()
                .map(|d| format!("{}: {}", d.property, d.value))
                .collect()
        })
        .unwrap_or_default()
    }

    #[test]
    fn math_functions_require_whitespace_around_plus_and_minus() {
        // css-values-4 §10.1: whitespace on *both* sides of `+` and `-`, or the declaration is
        // invalid. One space short is enough.
        assert_eq!(declarations_of("a{width:min(1px+ 2px, 9px)}"), Vec::<String>::new());
        assert_eq!(declarations_of("a{width:max(1px, 2px+ 3px)}"), Vec::<String>::new());
        assert_eq!(
            declarations_of("a{width:clamp(1px, 2px+ 3px, 9px)}"),
            Vec::<String>::new()
        );
        // `calc()` is parsed by a path of its own, so it needs checking in its own right - it
        // used to be exempt by accident and folded this to `calc(3px)`.
        assert_eq!(declarations_of("a{width:calc(1px+ 2px)}"), Vec::<String>::new());
        // Including through a nested group, which is a call with no name.
        assert_eq!(declarations_of("a{width:calc((1px+ 2px) * 2)}"), Vec::<String>::new());

        // Correctly spaced, so it still folds.
        assert_eq!(declarations_of("a{width:min(1px + 2px, 9px)}"), ["width: calc(3px)"]);
        assert_eq!(declarations_of("a{width:calc(1px + 2px)}"), ["width: calc(3px)"]);

        // The other half of the rule is not this stage's to enforce. `calc(1px -2px)` has no
        // operator in it at all - the tokenizer folded the sign into the number, which is
        // exactly why the spec demands the space - so it parses as two juxtaposed values and
        // survives to here. What rejects it is the matcher, which cannot read it as a sum.
        assert_eq!(declarations_of("a{width:calc(1px -2px)}"), ["width: calc(1px -2px)"]);
    }

    #[test]
    fn math_functions_other_than_calc_accept_a_parenthesized_group() {
        // css-values-4 §10.1: a `(` group may appear anywhere a `calc()` may, including as (or
        // inside) an argument of `round()`, `min()` and the rest. Only `calc()` used to be read
        // by the token parser that knows about groups; the others went through the generic value
        // parser, which has no arm for a bare `(` and so dropped the whole declaration - while
        // the very same call nested inside `calc()` was fine.
        assert_eq!(
            declarations_of("a{scale:round(down, (7 - 1) / 3, 1)}"),
            ["scale: calc(2)"]
        );
        assert_eq!(
            declarations_of("a{width:min((1px + 2px) * 2, 9px)}"),
            ["width: calc(6px)"]
        );
        assert_eq!(declarations_of("a{width:max(1px, (1px + 2px))}"), ["width: calc(3px)"]);
        assert_eq!(
            declarations_of("a{width:-webkit-calc((1px + 2px) * 2)}"),
            ["width: calc(6px)"]
        );
        // A token no expression may hold is a parse error of the declaration, as it has always
        // been inside `calc()`. Error recovery drops that declaration and nothing else.
        let sheet = Css3::parse_str(
            "a{width:min(1px, \"x\"); color: red} b{color: blue}",
            ParserConfig {
                ignore_errors: true,
                ..Default::default()
            },
            CssOrigin::Author,
            "test.css",
        )
        .expect("stylesheet should parse");
        assert_eq!(sheet.rules.len(), 2);
        assert_eq!(
            declarations_of("a{width:min(1px, \"x\"); color: red} b{color: blue}"),
            ["color: red"]
        );
        // The spacing rule reaches into the group here just as it does inside `calc()`.
        assert_eq!(
            declarations_of("a{width:min((1px+ 2px) * 2, 9px)}"),
            Vec::<String>::new()
        );
        // And into a vendor-prefixed math function, which is parsed as the unprefixed one.
        assert_eq!(
            declarations_of("a{width:-webkit-calc((1px+ 2px) * 2)}"),
            Vec::<String>::new()
        );
        assert_eq!(
            declarations_of("a{width:-webkit-min((1px+ 2px) * 2, 9px)}"),
            Vec::<String>::new()
        );
        // A substitution function inside the expression is no expression itself: its fallback
        // may hold any token, and the declaration waits for substitution as it would elsewhere.
        assert_eq!(
            declarations_of("a{width:min(var(--a, \"x\"), 10px)}"),
            ["width: min(var(--a, \"x\"), 10px)"]
        );
        assert_eq!(
            declarations_of("a{width:min(var(--a, #fff), 10px)}"),
            ["width: min(var(--a, rgb(255, 255, 255)), 10px)"]
        );
        assert_eq!(
            declarations_of("a{width:calc(var(--a, \"x\") + 1px)}"),
            ["width: calc(var(--a, \"x\") + 1px)"]
        );
    }

    #[test]
    fn one_bad_math_expression_drops_the_whole_declaration() {
        // Not just the offending value: `margin: 1px <invalid>` is invalid as a declaration, and
        // leaving `margin: 1px` behind would apply a value the author never wrote.
        assert_eq!(
            declarations_of("a{margin:1px min(1px+ 2px, 9px)}"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn the_whitespace_rule_is_only_for_math_functions() {
        // The `+` in an alpha value is a sign, not an operator, so no spacing is required.
        assert_eq!(
            declarations_of("a{color:rgb(1 2 3 / +0.5)}"),
            ["color: rgba(1, 2, 3, 0.5)"]
        );
        // And `*` and `/` need no whitespace even inside a math function.
        assert_eq!(declarations_of("a{width:min(1px*2, 9px)}"), ["width: calc(2px)"]);
    }

    #[test]
    fn a_comment_does_not_end_a_value_list() {
        // The whitespace/comment skip used to consume a single token, so a comment that followed
        // whitespace was handed to `parse_value`, which stopped the list there: this came out as
        // `margin: 1px`.
        assert_eq!(declarations_of("a{margin:1px /* c */ 2px}"), ["margin: 1px 2px"]);
    }

    /// Parse `css` and return its collected imports.
    fn imports_of(css: &str) -> Vec<crate::stylesheet::ImportRule> {
        Css3::parse_str(
            css,
            ParserConfig {
                ignore_errors: true,
                ..Default::default()
            },
            CssOrigin::Author,
            "test.css",
        )
        .expect("stylesheet should parse")
        .imports
    }

    #[test]
    fn imports_are_collected_in_every_target_form() {
        let imports = imports_of(
            r#"
            @import "plain.css";
            @import url("quoted.css");
            @import url(bare.css);
            "#,
        );
        let urls: Vec<&str> = imports.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(urls, vec!["plain.css", "quoted.css", "bare.css"]);
    }

    /// The common real-world form. Before the parser learned to read the trailing media query
    /// list, the leftover tokens failed the caller's semicolon check and the whole rule was
    /// discarded.
    #[test]
    fn import_carries_its_media_query_list() {
        let imports = imports_of(r#"@import url("mobile.css") screen and (max-width: 600px);"#);
        assert_eq!(imports.len(), 1, "the import must survive the trailing media query");
        assert_eq!(imports[0].url, "mobile.css");

        let media = imports[0].media.as_ref().expect("media query list recorded");
        let narrow = MediaEnvironment {
            width: 400.0,
            ..Default::default()
        };
        let wide = MediaEnvironment {
            width: 1200.0,
            ..Default::default()
        };
        assert!(media.matches(&narrow));
        assert!(!media.matches(&wide));
    }

    #[test]
    fn import_layer_forms() {
        // The bare keyword used to be peeked at but never consumed, which dropped the rule.
        let imports = imports_of(r#"@import "a.css" layer;"#);
        assert_eq!(imports.len(), 1, "bare `layer` must not drop the import");
        assert_eq!(imports[0].layer, Some(None));

        let imports = imports_of(r#"@import "a.css" layer(base);"#);
        assert_eq!(imports[0].layer, Some(Some("base".to_string())));

        let imports = imports_of(r#"@import "a.css";"#);
        assert_eq!(imports[0].layer, None);
    }

    /// `supports(display: grid)` contains a colon, which `parse_function` rejects - and the
    /// error used to take the whole `@import` with it. The interior is captured raw and run
    /// through the same evaluator `@supports` uses.
    #[test]
    fn import_supports_condition_is_evaluated() {
        let imports = imports_of(r#"@import "a.css" supports(display: grid);"#);
        assert_eq!(imports.len(), 1, "the import must survive its supports() condition");
        assert!(imports[0].supports.as_ref().expect("condition recorded").matches());

        let imports = imports_of(r#"@import "a.css" supports(display: bogus-value);"#);
        assert!(!imports[0].supports.as_ref().expect("condition recorded").matches());
    }

    /// All four optional parts at once, in grammar order.
    #[test]
    fn import_with_every_optional_part() {
        let imports =
            imports_of(r#"@import url("a.css") layer(base) supports(display: grid) screen and (min-width: 40em);"#);
        assert_eq!(imports.len(), 1);
        let import = &imports[0];
        assert_eq!(import.url, "a.css");
        assert_eq!(import.layer, Some(Some("base".to_string())));
        assert!(import.supports.as_ref().expect("supports").matches());
        assert!(import.media.as_ref().expect("media").matches(&MediaEnvironment {
            width: 800.0,
            ..Default::default()
        }));
    }

    /// `@import` is only valid before any style rule; a later one is ignored, which is what
    /// lets imported rules always be spliced in at the front.
    #[test]
    fn import_after_a_style_rule_is_ignored() {
        let imports = imports_of(
            r#"
            @import "first.css";
            h1 { color: red; }
            @import "too-late.css";
            "#,
        );
        let urls: Vec<&str> = imports.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(urls, vec!["first.css"]);
    }

    #[test]
    fn supports_block_is_kept_or_dropped_by_its_condition() {
        // A condition the engine satisfies: the inner rules flatten out, like `@layer`.
        let sheet = Css3::parse_str(
            r"
            @supports (display: grid) {
                h1 { color: red; }
            }
            @supports (display: bogus-value) {
                h2 { color: blue; }
            }
            ",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        assert_eq!(sheet.rules.len(), 1, "only the satisfied block contributes rules");
        assert_eq!(
            sheet.rules[0].selector.complex_at(0)[0],
            CssSelectorPart::Type("h1".into())
        );
    }

    /// `@media` inside `@supports` keeps its condition; the supports gate is resolved here and
    /// leaves no trace on the rule.
    #[test]
    fn media_nested_in_supports() {
        let sheet = Css3::parse_str(
            r"
            @supports (display: grid) {
                @media (min-width: 600px) {
                    h1 { color: red; }
                }
            }
            ",
            ParserConfig::default(),
            CssOrigin::Author,
            "test.css",
        )
        .unwrap();

        assert_eq!(sheet.rules.len(), 1);
        let media = sheet.rules[0].media.as_ref().expect("media condition survives");
        assert_eq!(media.len(), 1);
        assert!(media[0].matches(&MediaEnvironment {
            width: 800.0,
            ..Default::default()
        }));
        assert!(!media[0].matches(&MediaEnvironment {
            width: 400.0,
            ..Default::default()
        }));
    }

    #[test]
    fn convert_font_family() {
        let _stylesheet = Css3::parse_str(
            r#"
              body {
                border: 1px solid black;
                color: #ffffff;
                background-color: #121212;
                font-family: "Arial", sans-serif;
                margin: 0;
                padding: 0;
              }
            "#,
            ParserConfig::default(),
            CssOrigin::User,
            "test.css",
        )
        .unwrap();
    }

    #[test]
    fn convert_test() {
        let stylesheet = Css3::parse_str(
            r"
            h1 { color: red; }
            h3, h4 { border: 1px solid black; }
            ",
            ParserConfig::default(),
            CssOrigin::User,
            "test.css",
        )
        .unwrap();

        assert_eq!(
            stylesheet
                .rules
                .first()
                .unwrap()
                .declarations()
                .first()
                .unwrap()
                .property
                .as_str(),
            "color"
        );
        assert_eq!(
            *stylesheet.rules.first().unwrap().declarations().first().unwrap().value,
            CssValue::String("red".into())
        );

        assert_eq!(
            stylesheet
                .rules
                .get(1)
                .unwrap()
                .declarations()
                .first()
                .unwrap()
                .property
                .as_str(),
            "border"
        );
        assert_eq!(
            *stylesheet.rules.get(1).unwrap().declarations().first().unwrap().value,
            CssValue::List(vec![
                CssValue::Unit(1.0, "px".into()),
                CssValue::String("solid".into()),
                CssValue::String("black".into())
            ])
        );
    }

    /// The nesting tests' stylesheet, parsed the way a page's is.
    fn nested(css: &str) -> CssStylesheet {
        Css3::parse_str(
            css,
            ParserConfig {
                ignore_errors: true,
                ..Default::default()
            },
            CssOrigin::Author,
            "test.css",
        )
        .unwrap()
    }

    /// Selector parts as the text that would produce them.
    fn text(parts: &[CssSelectorPart]) -> String {
        let list = |name: &str, list: &[Vec<CssSelectorPart>]| {
            let members: Vec<String> = list.iter().map(|complex| text(complex)).collect();
            format!(":{name}({})", members.join(", "))
        };
        parts
            .iter()
            .map(|part| match part {
                CssSelectorPart::Universal => "*".to_string(),
                CssSelectorPart::Type(name) => name.to_string(),
                CssSelectorPart::Class(name) => format!(".{name}"),
                CssSelectorPart::Id(name) => format!("#{name}"),
                CssSelectorPart::PseudoClass(name) => format!(":{name}"),
                CssSelectorPart::PseudoElement(name) => format!("::{name}"),
                CssSelectorPart::Combinator(Combinator::Descendant) => " ".to_string(),
                CssSelectorPart::Combinator(Combinator::Child) => " > ".to_string(),
                CssSelectorPart::Combinator(Combinator::NextSibling) => " + ".to_string(),
                CssSelectorPart::Combinator(Combinator::SubsequentSibling) => " ~ ".to_string(),
                CssSelectorPart::Is(members) => list("is", members),
                CssSelectorPart::Where(members) => list("where", members),
                CssSelectorPart::Not(members) => list("not", members),
                CssSelectorPart::Has(members) => list("has", members),
                CssSelectorPart::Host(None) => ":host".to_string(),
                CssSelectorPart::Attribute(attribute) => format!("[{}]", attribute.name),
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// Every rule as `selector { property ... }`, in order, leaving out the ones with no
    /// declarations.
    fn flattened(css: &str) -> Vec<String> {
        nested(css)
            .rules
            .iter()
            .filter(|rule| !rule.declarations().is_empty())
            .map(|rule| {
                let selectors: Vec<String> = rule.selector.complexes().map(text).collect();
                let properties: Vec<&str> = rule.declarations().iter().map(|d| d.property.as_str()).collect();
                format!("{} {{ {} }}", selectors.join(", "), properties.join(" "))
            })
            .collect()
    }

    /// The selector a rule nested in `parent` ends up with.
    fn nested_selector(parent: &str, selector: &str) -> String {
        let rules = flattened(&format!("{parent} {{ {selector} {{ top: 0 }} }}"));
        assert_eq!(rules.len(), 1, "{parent} {{ {selector} }}: {rules:?}");
        rules[0].trim_end_matches(" { top }").to_string()
    }

    /// <https://github.com/gosub-io/gosub-engine/issues/1403>
    #[test]
    fn nested_rules_reach_the_stylesheet() {
        assert_eq!(
            flattened(".card { color: red; & .title { top: 0 } &:hover { left: 0 } .body { width: 0 } }"),
            [
                ".card { color }",
                ".card .title { top }",
                ".card:hover { left }",
                ".card .body { width }",
            ]
        );
    }

    #[test]
    fn the_nesting_selector_stands_for_the_parent() {
        for (parent, selector, expected) in [
            (".a", "&", ".a"),
            (".a", "&.b", ".a.b"),
            (".a", "div&", "div.a"),
            (".a", "& > .b", ".a > .b"),
            (".a", ".b &", ".b .a"),
            (".a", "& + &", ".a + .a"),
            (".a", "&&", ".a.a"),
            (".a", ":not(&)", ":not(.a)"),
            (".a", ".b:has(&)", ".b:has( .a)"),
            (".a", ":is(&, .b) .c", ":is(.a, .b) .c"),
            // A `:has()` cannot hold another one, so a parent with one matches nothing in there.
            (".a:has(b)", ".c:has(&)", ".c:has( :is())"),
            (".a:has(b), .d", ".c:has(> &)", ".c:has( > .d)"),
            (":is(.a:has(b), .d) .e", ".c:has(&)", ".c:has( :is(:is(.d) .e))"),
            (".a:not(:has(b))", ".c:has(&)", ".c:has( :is())"),
            (".a:not(:is(:has(b), .d))", ".c:has(&)", ".c:has( .a:not(:is(.d)))"),
            (".a:not(.e, :has(b))", ".c:has(&)", ".c:has( :is())"),
            (".a:has(b)", "&:has(.c)", ".a:has( b):has( .c)"),
            // A combinator in the parent only stays put at the start of the selector.
            (".a .b", "&.c", ".a .b.c"),
            (".a .b", ".c &", ".c :is(.a .b)"),
            (".a > .b", "& + &", ".a > .b + :is(.a > .b)"),
            (".a .b", ":not(&)", ":not(:is(.a .b))"),
            // A list is matched as one, so it stays one.
            (".a, .b", "&.c", ":is(.a, .b).c"),
            (".a , .b", "&.c", ":is(.a, .b).c"),
            (".a, .b", ".c &", ".c :is(.a, .b)"),
            (":host", "& .a", ":host .a"),
        ] {
            assert_eq!(nested_selector(parent, selector), expected, "{parent} {{ {selector} }}");
        }
    }

    #[test]
    fn a_relative_nested_selector_implies_the_parent() {
        for (parent, selector, expected) in [
            (".a", ".b", ".a .b"),
            (".a", "b", ".a b"),
            (".a", "> .b", ".a > .b"),
            (".a", "+ .b", ".a + .b"),
            (".a", "~ .b", ".a ~ .b"),
            (".a", ".b, .c", ".a .b, .a .c"),
            (".a", ".b , > .c", ".a .b, .a > .c"),
            (".a", ".b, .c &", ".a .b, .c .a"),
            // It starts with a combinator, so the parent goes in front whether or not `&` follows.
            (".a", "> .b &", ".a > .b .a"),
            // `&` inside a functional pseudo-class counts as one.
            (".a", ".b:not(&)", ".b:not(.a)"),
            (".a .b", "> .c", ".a .b > .c"),
            (".a, .b", ".c", ":is(.a, .b) .c"),
            (":host", ".a", ":host .a"),
        ] {
            assert_eq!(nested_selector(parent, selector), expected, "{parent} {{ {selector} }}");
        }
    }

    #[test]
    fn nested_rules_nest() {
        assert_eq!(
            flattened(".a { .b { top: 0; &:hover { left: 0; > i { width: 0 } } } } .z { top: 0 }"),
            [
                ".a .b { top }",
                ".a .b:hover { left }",
                ".a .b:hover > i { width }",
                ".z { top }",
            ]
        );
    }

    /// `&` is as specific as the most specific selector in the parent's list, as `:is()` is.
    #[test]
    fn a_nested_rule_takes_the_specificity_of_its_parent() {
        let specificity = |css: &str| {
            let sheet = nested(css);
            let last = sheet.rules.last().unwrap();
            let found = last.selector.complex().next().unwrap().1;
            found
        };
        assert_eq!(specificity("#a, .b { .c { top: 0 } }"), specificity("#a .c { top: 0 }"));
        assert_eq!(
            specificity(".a .b { &.c { top: 0 } }"),
            specificity(".a .b.c { top: 0 }")
        );
        assert_eq!(
            specificity(".a .b { .c & { top: 0 } }"),
            specificity(".c .a .b { top: 0 }")
        );
        // What `&` cannot stand for counts for nothing, as in a written `:is()`
        // (<https://github.com/w3c/csswg-drafts/issues/9600>).
        assert_eq!(
            specificity("#a::before, .b { .c { top: 0 } }"),
            specificity(".b .c { top: 0 }")
        );
    }

    /// Outside every rule `&` is the root element, at no specificity.
    #[test]
    fn a_top_level_nesting_selector_is_the_root() {
        assert_eq!(
            flattened("& { top: 0 } & .a { left: 0 }"),
            [":where(:root) { top }", ":where(:root) .a { left }"]
        );
        let sheet = nested("& { top: 0 }");
        assert_eq!(
            sheet.rules[0].selector.complex().next().unwrap().1,
            crate::stylesheet::Specificity::from(&[CssSelectorPart::Universal][..])
        );
    }

    /// Declarations after a nested rule stay after it, so they win a tie against it. They keep
    /// the parent's selector as it is written, not as `&`: in `.a, #b` the `.a` stays a class.
    #[test]
    fn declarations_after_a_nested_rule_keep_their_place() {
        assert_eq!(
            flattened(".a, #b { top: 0; & { left: 0 } width: 0; height: 0; .c { top: 0 } left: 0 }"),
            [
                ".a, #b { top }",
                ":is(.a, #b) { left }",
                ".a, #b { width height }",
                ":is(.a, #b) .c { top }",
                ".a, #b { left }",
            ]
        );
    }

    #[test]
    fn conditional_group_rules_nest() {
        let css = ".a { top: 0;
            @media print { left: 0; .b { width: 0 } @media (color) { height: 0 } }
            @supports (display: block) { width: 0; &:hover { height: 0 } }
            @supports (nonsense: 1) { left: 0 }
            right: 0; }";
        assert_eq!(
            flattened(css),
            [
                ".a { top }",
                ".a { left }",
                ".a .b { width }",
                ".a { height }",
                ".a { width }",
                ".a:hover { height }",
                ".a { right }",
            ]
        );
        let conditions: Vec<usize> = nested(css)
            .rules
            .iter()
            .map(|rule| rule.media.as_ref().map_or(0, |media| media.len()))
            .collect();
        assert_eq!(conditions, [0, 1, 1, 2, 0, 0, 0]);
    }

    #[test]
    fn layers_nest() {
        let sheet = nested("@layer x { .a { @layer y { top: 0; .b { left: 0 } } width: 0 } }");
        let layers: Vec<(&str, String)> = sheet
            .rules
            .iter()
            .filter(|rule| !rule.declarations().is_empty())
            .map(|rule| {
                (
                    sheet.layers[rule.layer.unwrap() as usize].as_str(),
                    text(rule.selector.complex_at(0)),
                )
            })
            .collect();
        assert_eq!(
            layers,
            [
                ("x.y", ".a".to_string()),
                ("x.y", ".a .b".to_string()),
                ("x", ".a".to_string())
            ]
        );

        // A layer without a name is inside the one around it as well.
        let sheet = nested("@layer x { .a { @layer { top: 0 } width: 0 } } @layer { .b { @layer { top: 0 } } }");
        let layers: Vec<&str> = sheet
            .rules
            .iter()
            .filter(|rule| !rule.declarations().is_empty())
            .map(|rule| sheet.layers[rule.layer.unwrap() as usize].as_str())
            .collect();
        assert_eq!(layers, ["x.%anonymous-1", "x", "%anonymous-2.%anonymous-3"]);
    }

    /// A block takes one layer name at most, so with two the at-rule is invalid. A statement takes
    /// as many as it likes.
    #[test]
    fn a_layer_block_with_two_names_is_dropped() {
        use gosub_interface::css3::{CssDroppedKind, CssStylesheet as _};
        let css = "@layer x, y { .a { top: 0 } }\n.b { @layer x, y { top: 0 } left: 0 }";
        assert_eq!(flattened(css), [".b { left }"]);
        let sheet = nested(css);
        assert!(sheet.layers.is_empty(), "{:?}", sheet.layers);
        let dropped: Vec<_> = sheet
            .dropped()
            .into_iter()
            .map(|d| (d.kind, d.subject, d.line))
            .collect();
        let layer = |line| (CssDroppedKind::UnsupportedAtRule, "@layer".to_string(), line);
        assert_eq!(dropped, [layer(1), layer(2)]);

        assert_eq!(nested("@layer x, y;").layers, ["x", "y"]);
    }

    /// `&` cannot stand for a pseudo-element, so a rule nested in one matches nothing, but the
    /// declarations of an `@media` nested in it are the pseudo-element's own.
    #[test]
    fn a_pseudo_element_parent_keeps_its_nested_declarations_only() {
        assert_eq!(
            flattened(".a::before { top: 0; & { left: 0 } @media print { width: 0 } }"),
            [".a::before { top }", ":is() { left }", ".a::before { width }"]
        );
        assert_eq!(nested_selector(".a::before, .b", "&"), ":is(.b)");
        assert_eq!(nested_selector(".a", "&::before"), ".a::before");
    }

    #[test]
    fn an_invalid_nested_rule_is_dropped_alone() {
        use gosub_interface::css3::{CssDroppedKind as K, CssStylesheet as _};
        let css = ".a { top: 0;\n.p-0.5 { left: 0 }\n.b > { left: 0 }\n@font-face { src: url(x) }\n@import 'x.css';\n.c { width: 0 } }\n.d { top: 0 }";
        assert_eq!(flattened(css), [".a { top }", ".a .c { width }", ".d { top }"]);

        let sheet = nested(css);
        assert!(sheet.imports.is_empty() && sheet.font_faces.is_empty());
        let dropped: Vec<(K, u32)> = sheet.dropped().into_iter().map(|d| (d.kind, d.line)).collect();
        assert_eq!(
            dropped,
            [
                (K::InvalidSelector, 2),
                (K::InvalidSelector, 3),
                (K::UnsupportedAtRule, 4),
                (K::UnsupportedAtRule, 5),
            ]
        );
    }

    /// A type selector comes first in its compound, and `&` is no exception.
    #[test]
    fn a_type_selector_after_the_nesting_selector_is_invalid() {
        for selector in [
            "&div",
            "&*",
            "&.b*",
            "&[x]div",
            ".b&div",
            "&&div",
            "> &div",
            ".c &div",
            ".c, &div",
            ":not(&div)",
            ":not(.c, &div)",
            ":has(&div)",
            ":nth-child(1 of &div)",
            "&|div",
            "&svg|a",
        ] {
            // The prefix is declared, so that `&svg|a` fails for the `&` alone.
            let css =
                format!("@namespace svg url(http://www.w3.org/2000/svg); .a {{ {selector} {{ top: 0 }} left: 0 }}");
            assert_eq!(flattened(&css), [".a { left }"], "{selector}");
        }
        assert_eq!(flattened("&div { top: 0 } .a { left: 0 }"), [".a { left }"]);

        for (selector, expected) in [
            ("div&", "div.a"),
            ("*&", "*.a"),
            ("& div", ".a div"),
            ("& > *", ".a > *"),
            ("&, div", ".a, .a div"),
            // Only the invalid selector is dropped from a list that forgives one. The `&` in it still
            // counts, so the parent is not put in front.
            (":is(&div, .c)", ":is(.c)"),
        ] {
            assert_eq!(nested_selector(".a", selector), expected, "{selector}");
        }
        assert_eq!(
            flattened("@namespace svg url(http://www.w3.org/2000/svg); .a { & svg|a { top: 0 } }").len(),
            1
        );
    }

    /// A parent that starts with a type selector keeps it first in its compound.
    #[test]
    fn a_parent_type_selector_stays_first_in_its_compound() {
        for (parent, selector, expected) in [
            ("div", ".c&", ".c:is(div)"),
            ("div.a", "[x]&", "[x]:is(div.a)"),
            ("div", "span&", "span:is(div)"),
            ("*", ".c&", ".c:is(*)"),
            ("div", "&.c", "div.c"),
            ("div", ".c &", ".c div"),
            ("div", ".c > &.d", ".c > div.d"),
        ] {
            assert_eq!(nested_selector(parent, selector), expected, "{parent} {{ {selector} }}");
        }
    }

    /// The space after an attribute selector is a descendant combinator like any other.
    #[test]
    fn the_space_after_an_attribute_selector_is_a_combinator() {
        for (selector, expected) in [
            ("&[x] div", ".a[x] div"),
            ("&[x]/**/ div", ".a[x] div"),
            ("&[x] .b", ".a[x] .b"),
            ("&[x].b", ".a[x].b"),
            ("&[x] > div", ".a[x] > div"),
            ("[x] &", "[x] .a"),
            ("&[x] , &[y] div", ".a[x], .a[y] div"),
            (":not([x] div)", ".a :not([x] div)"),
            (":not([x] , .b )", ".a :not([x], .b)"),
            (":is([x] , [y] )", ".a :is([x], [y])"),
        ] {
            assert_eq!(nested_selector(".a", selector), expected, "{selector}");
        }
        assert_eq!(
            flattened("[x] div { top: 0 } [x] , .b { left: 0 } [x] { width: 0 }"),
            ["[x] div { top }", "[x], .b { left }", "[x] { width }"]
        );
    }

    /// The space around a comma or in front of a selector is not a descendant combinator.
    #[test]
    fn the_space_around_a_selector_is_not_a_combinator() {
        assert_eq!(
            flattened(".a , .b { top: 0 } .a /**/ , /**/ .b { top: 0 } :not(.a , .b) { top: 0 }"),
            [".a, .b { top }", ".a, .b { top }", ":not(.a, .b) { top }"]
        );
        assert_eq!(
            flattened(".a { /**/ .b { top: 0 } ;; .c { top: 0 } @media all { } /**/ .d , & { top: 0 } left: 0; .e { top: 0 } }"),
            [
                ".a .b { top }",
                ".a .c { top }",
                ".a .d, .a { top }",
                ".a { left }",
                ".a .e { top }",
            ]
        );
    }

    /// A combinator stands between two compounds, so two in a row are invalid.
    #[test]
    fn consecutive_combinators_are_invalid() {
        for selector in [
            "> > .b",
            "& > > .b",
            ".b > > .c",
            ".b + ~ .c",
            ".b >> .c",
            ".b > /**/ > .c",
            ".c, > > .b",
            ":not(.b > > .c)",
            ":has(> > .c)",
            ":nth-child(1 of .b > > .c)",
        ] {
            let css = format!(".a {{ {selector} {{ top: 0 }} left: 0 }}");
            assert_eq!(flattened(&css), [".a { left }"], "{selector}");
        }
        assert_eq!(flattened(".a > > .b { top: 0 } .a { left: 0 }"), [".a { left }"]);

        for (selector, expected) in [
            ("> .b", ".a > .b"),
            (">.b>.c", ".a > .b > .c"),
            (" + .b , > .c ", ".a + .b, .a > .c"),
            (".b /**/ > /**/ .c", ".a .b > .c"),
            (":has( > .b)", ".a :has( > .b)"),
            (":is(.b > > .c, .d)", ".a :is(.d)"),
        ] {
            assert_eq!(nested_selector(".a", selector), expected, "{selector}");
        }
    }

    /// A combinator needs a compound after it, in an argument and in a parent too.
    #[test]
    fn a_selector_cannot_end_with_a_combinator() {
        for selector in [
            "& >",
            ".b >",
            ".b >, .c",
            ".c, .b +",
            ">",
            ":not(& >)",
            ":not(.b >, .c)",
            ":not(.c, .b ~)",
            ":has(& >)",
            ":has(>)",
            ":nth-child(1 of .b >)",
            ".b:not(.c:not(.d >))",
        ] {
            let css = format!(".a {{ {selector} {{ top: 0 }} left: 0 }}");
            assert_eq!(flattened(&css), [".a { left }"], "{selector}");
        }

        // An invalid parent takes along what is nested in it.
        for parent in [".a >", ".a >, .c", ".c, .a +", ":not(.a >)"] {
            let css = format!("{parent} {{ left: 0; .b {{ width: 200px }} }} .z {{ top: 0 }}");
            assert_eq!(flattened(&css), [".z { top }"], "{parent}");
        }

        for (selector, expected) in [
            (":has(> &)", ":has( > .a)"),
            (":has(> .b, + &)", ":has( > .b,  + .a)"),
            (":is(.b >, .c)", ".a :is(.c)"),
        ] {
            assert_eq!(nested_selector(".a", selector), expected, "{selector}");
        }
    }

    /// One empty selector in a list makes the whole list invalid.
    #[test]
    fn a_selector_list_cannot_have_an_empty_selector() {
        for selector in [
            ".b,",
            ", .b",
            ".b,, .c",
            ".b, /**/, .c",
            ",",
            "&,",
            ":not(.b,)",
            ":not(, .b)",
            ":not(.b,, .c)",
        ] {
            let css = format!(".a {{ {selector} {{ top: 0 }} left: 0 }}");
            assert_eq!(flattened(&css), [".a { left }"], "{selector}");
        }

        for parent in [".a,", ", .a", ".a,, .c"] {
            let css = format!("{parent} {{ left: 0; .b {{ top: 0 }} }} .z {{ top: 0 }}");
            assert_eq!(flattened(&css), [".z { top }"], "{parent}");
        }

        for (selector, expected) in [
            (".b, .c", ".a .b, .a .c"),
            (".b /**/ , /**/ .c", ".a .b, .a .c"),
            (":is(.b,)", ".a :is(.b)"),
            (":where(, .b,, .c)", ".a :where(.b, .c)"),
        ] {
            assert_eq!(nested_selector(".a", selector), expected, "{selector}");
        }
    }

    /// Rules nested in an invalid rule go with it.
    #[test]
    fn an_invalid_parent_takes_its_nested_rules_with_it() {
        assert_eq!(flattened(".p-0.5 { .b { top: 0 } } .c { top: 0 }"), [".c { top }"]);
    }

    /// The memory the selectors of a sheet take.
    fn selector_bytes(sheet: &CssStylesheet) -> usize {
        use gosub_shared::memory::{HeapSize as _, Walk};
        let mut walk = Walk::new();
        for rule in &sheet.rules {
            rule.selector.heap_size(&mut walk);
        }
        walk.owned()
    }

    /// What the selectors of `css` may take at most: its limit, and as much again for what each
    /// rule adds to the parent it copies.
    fn nesting_limit(css: &str) -> usize {
        2 * super::NestingBudget::new(css.len()).selectors.sheet
    }

    /// Each `&&` doubles the parent, so forty levels would be a million million parts. The levels
    /// that fit are kept, and the next outermost rule starts over.
    #[test]
    fn nesting_selectors_cannot_expand_without_bound() {
        use gosub_interface::css3::{CssDroppedKind, CssStylesheet as _};
        let bomb = format!(".a{{{}top:0{}}}", "&&{top:0;".repeat(40), "}".repeat(40));
        let css = format!("{bomb} .b {{ .c {{ top: 0 }} }}");
        let sheet = nested(&css);

        let bytes = selector_bytes(&sheet);
        assert!(bytes < nesting_limit(&css), "{bytes} bytes");
        assert!(sheet
            .dropped()
            .iter()
            .any(|d| d.kind == CssDroppedKind::InvalidSelector));
        assert_eq!(text(sheet.rules.last().unwrap().selector.complex_at(0)), ".b .c");
    }

    /// A name is copied along with the part that holds it, so a long one reaches the limit in fewer
    /// levels.
    #[test]
    fn long_names_count_toward_the_limit() {
        let name = "n".repeat(1024);
        for parent in [format!(".{name}"), format!("[title={name}]"), format!(":is(.{name})")] {
            let css = format!("{parent}{{{}top:0{}}}", "&&{".repeat(16), "}".repeat(16));
            let sheet = nested(&css);
            let bytes = selector_bytes(&sheet);
            assert!(bytes < nesting_limit(&css), "{bytes} bytes");
            assert!(sheet.rules.len() > 5, "{} rules", sheet.rules.len());
        }
    }

    /// The levels that fit are kept for every outermost rule, so a sheet of such rules has a limit
    /// of its own. What is not nested is not charged to it.
    #[test]
    fn many_expanding_rules_share_one_limit() {
        let bomb = format!(".a{{{}top:0{}}}", "&&{".repeat(16), "}".repeat(16));
        let css = format!("{} .b {{ .c {{ top: 0 }} }} .d {{ top: 0 }}", bomb.repeat(100));
        let sheet = nested(&css);

        let bytes = selector_bytes(&sheet);
        assert!(bytes < nesting_limit(&css), "{bytes} bytes");
        assert_eq!(text(sheet.rules.last().unwrap().selector.complex_at(0)), ".d");
    }

    /// A page can hold any number of sheets, so a short one is not given what a long one is.
    #[test]
    fn a_short_sheet_cannot_expand_to_much() {
        let css = format!(".a{{{}top:0{}}}", "&&{".repeat(16), "}".repeat(16)).repeat(15);
        assert!(css.len() < 1100);
        let bytes = selector_bytes(&nested(&css));
        assert!(bytes < 3 << 20, "{bytes} bytes");
    }

    /// Whatever is nested before them, in their own rule or in an earlier one, declarations that
    /// follow a nested rule are kept: the rule they are in was.
    #[test]
    fn declarations_after_nested_rules_are_kept_past_the_limit() {
        let levels = 16;
        let bomb = format!(".a{{{}top:0{}left:0}}", "&&{".repeat(levels), "}top:0;".repeat(levels));
        let list: Vec<String> = (0..20).map(|i| format!(".z{i}")).collect();
        let css = format!(
            "{} .y {{ .c {{ top: 0 }} color: red }} {} {{ .c {{ top: 0 }} color: red }}",
            bomb.repeat(100),
            list.join(", ")
        );
        let sheet = nested(&css);
        let bytes = selector_bytes(&sheet);
        assert!(bytes < 2 * nesting_limit(&css), "{bytes} bytes");

        let kept = |selector: &str, property: &str| {
            let has = |rule: &&CssRule| {
                text(rule.selector.complex_at(0)) == selector
                    && rule.declarations().iter().any(|d| d.property.to_string() == property)
            };
            sheet.rules.iter().filter(has).count()
        };
        assert_eq!(kept(".a", "left"), 100);
        assert_eq!(kept(".y", "color"), 1);
        assert_eq!(kept(".z0", "color"), 1);
    }

    /// They copy the parent's selector each time, so a long one many times over has a limit too.
    #[test]
    fn declarations_cannot_copy_a_long_selector_without_bound() {
        let list: Vec<String> = (0..2000).map(|i| format!(".a{i}")).collect();
        let css = format!("{} {{ {} }}", list.join(","), "@media all{top:0}".repeat(2000));
        let sheet = nested(&css);
        let bytes = selector_bytes(&sheet);
        assert!(bytes < nesting_limit(&css), "{bytes} bytes");
        assert!(sheet.rules.len() > 10, "{} rules", sheet.rules.len());
    }

    /// The densest sheet a person might write: many rules nested in a long list. All of it is kept.
    #[test]
    fn a_dense_sheet_stays_within_its_limit() {
        let list: Vec<String> = (0..60).map(|i| format!(".prose h{i} > a")).collect();
        let css = format!(
            "{} {{ {} }}",
            list.join(", "),
            "&:hover { top: 0; &::before { left: 0 } }".repeat(50)
        );
        assert_eq!(flattened(&css).len(), 100);
    }
}
