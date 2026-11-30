//! Constraint validation (HTML 4.10.20): whether a control's value meets its constraints, and
//! what to tell the user when it does not. The spec leaves the wording to the browser; these
//! are the messages browsers show in English.

use super::{form_owner, input_type, live_value};
use crate::engine::edit;
use crate::engine::events::PickerKind;
use crate::html::{EngineDocument, RenderConfiguration};
use gosub_interface::document::Document as _;
use gosub_interface::interaction::InteractionSnapshot;
use gosub_shared::microsyntax::parse_floating_point_number;
use gosub_shared::node::NodeId;
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

const MISSING: &str = "Please fill out this field.";
const MISSING_CHECKBOX: &str = "Please check this box if you want to proceed.";
const MISSING_RADIO: &str = "Please select one of these options.";
const MISSING_SELECT: &str = "Please select an item in the list.";
const BAD_EMAIL: &str = "Please enter an email address.";
const BAD_URL: &str = "Please enter a URL.";
const BAD_NUMBER: &str = "Please enter a number.";

// Both patterns are fixed and compile; `None` would only mean the check is skipped.

/// A valid e-mail address (HTML 4.10.5.1.5).
static EMAIL: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^[a-zA-Z0-9.!#$%&'*+/=?^_`{|}~-]+@[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(?:\.[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)*$",
    )
    .ok()
});

/// A valid floating-point number (HTML 2.3.4.3): no leading `+`, no whitespace.
static FLOAT: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^-?(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$").ok());

/// A valid floating-point number as a value: one too large for a double is none (HTML 2.3.4.3,
/// "rules for parsing floating-point number values", step 15).
fn float(s: &str) -> Option<f64> {
    FLOAT
        .as_ref()
        .is_some_and(|re| re.is_match(s))
        .then(|| s.parse().ok())
        .flatten()
        .filter(|v: &f64| v.is_finite())
}

/// The controls of `form` that fail a constraint, in tree order, each with its message. The
/// controls are the ones whose form owner it is: inside it, or elsewhere naming it with
/// `form=`; one inside it that names another form is that form's. A `<template>`'s contents
/// are no controls.
pub fn invalid_controls<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    ix: &InteractionSnapshot,
    form: NodeId,
) -> Vec<(NodeId, String)> {
    let mut owned = Vec::new();
    let mut stack = vec![doc.tree_root(form)];
    while let Some(id) = stack.pop() {
        if doc.tag_name(id) == Some("template") {
            continue;
        }
        stack.extend(doc.children(id).iter().rev());
        if form_owner(doc, id) == Some(form) {
            owned.push(id);
        }
    }
    let groups = radio_groups(doc, ix, &owned);
    owned
        .into_iter()
        .filter_map(|id| Some((id, validity(doc, ix, &groups, id)?)))
        .collect()
}

/// What is wrong with `id`'s value, or `None` when it is valid or not validated at all.
fn validity<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    ix: &InteractionSnapshot,
    groups: &RadioGroups,
    id: NodeId,
) -> Option<String> {
    let tag = doc.tag_name(id)?;
    if disabled(doc, id) || in_datalist(doc, id) {
        return None;
    }
    let readonly = doc.attribute(id, "readonly").is_some();
    match tag {
        "textarea" if !readonly => text(doc, ix, id, None),
        "select" => select(doc, ix, id),
        "input" => match input_type(doc, id).as_str() {
            // A file input's selected files are not tracked yet, so it has no value to be
            // missing.
            "hidden" | "reset" | "button" | "submit" | "image" | "range" | "color" | "file" => None,
            "checkbox" => (required(doc, id) && !ix.is_checked::<C>(doc, id)).then(|| MISSING_CHECKBOX.to_string()),
            "radio" => radio(doc, ix, groups, id),
            _ if readonly => None,
            "number" => number(doc, ix, id),
            ty => match picker_kind(ty) {
                Some(kind) => date(doc, ix, id, kind),
                None => text(doc, ix, id, Some(ty)),
            },
        },
        _ => None,
    }
}

fn required<C: RenderConfiguration>(doc: &EngineDocument<C>, id: NodeId) -> bool {
    doc.attribute(id, "required").is_some()
}

/// Disabled itself, or inside a disabled `<fieldset>` other than in its first `<legend>`
/// (HTML 4.10.19.2): barred from constraint validation.
pub(super) fn disabled<C: RenderConfiguration>(doc: &EngineDocument<C>, id: NodeId) -> bool {
    if doc.attribute(id, "disabled").is_some() {
        return true;
    }
    let mut child = id;
    while let Some(parent) = doc.parent(child) {
        if doc.tag_name(parent) == Some("fieldset") && doc.attribute(parent, "disabled").is_some() {
            let legend = doc
                .children(parent)
                .iter()
                .copied()
                .find(|&c| doc.tag_name(c) == Some("legend"));
            if legend != Some(child) {
                return true;
            }
        }
        child = parent;
    }
    false
}

/// Inside a `<datalist>`: barred from constraint validation.
fn in_datalist<C: RenderConfiguration>(doc: &EngineDocument<C>, id: NodeId) -> bool {
    let mut cur = doc.parent(id);
    while let Some(p) = cur {
        if doc.tag_name(p) == Some("datalist") {
            return true;
        }
        cur = doc.parent(p);
    }
    false
}

fn picker_kind(ty: &str) -> Option<PickerKind> {
    Some(match ty {
        "date" => PickerKind::Date,
        "time" => PickerKind::Time,
        "datetime-local" => PickerKind::DateTimeLocal,
        "month" => PickerKind::Month,
        "week" => PickerKind::Week,
        _ => return None,
    })
}

/// Text fields and textareas: required, email/url syntax, `pattern`, and the lengths. `ty` is
/// the input type, `None` for a textarea; an unknown type (`textarea` too) is a text field.
fn text<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    ix: &InteractionSnapshot,
    id: NodeId,
    ty: Option<&str>,
) -> Option<String> {
    let raw = live_value(doc, ix, id);
    // Value sanitisation: no line breaks outside a textarea, and no outer whitespace in the
    // e-mail and URL kinds.
    let one_line = |s: &str| s.chars().filter(|c| !matches!(c, '\n' | '\r')).collect::<String>();
    let value = match ty {
        None => raw,
        Some("email" | "url") => trim(&one_line(&raw)).to_string(),
        _ => one_line(&raw),
    };
    if value.is_empty() {
        return required(doc, id).then(|| MISSING.to_string());
    }
    let multiple = ty == Some("email") && doc.attribute(id, "multiple").is_some();
    let values: Vec<&str> = if multiple {
        value.split(',').map(trim).collect()
    } else {
        vec![value.as_str()]
    };
    match ty {
        Some("email") if EMAIL.as_ref().is_some_and(|re| !values.iter().all(|v| re.is_match(v))) => {
            return Some(BAD_EMAIL.to_string())
        }
        Some("url") if url::Url::parse(&value).is_err() => return Some(BAD_URL.to_string()),
        _ => {}
    }
    if ty.is_some() {
        if let Some(pattern) = doc.attribute(id, "pattern") {
            // A pattern that does not compile on its own is no constraint at all, nor is one
            // this regex engine cannot run (lookaround, backreferences).
            let pattern = ascii_classes(pattern);
            let compiled = Regex::new(&pattern).and_then(|_| Regex::new(&format!("^(?:{pattern})$")));
            if let Ok(re) = compiled {
                if !values.iter().all(|v| re.is_match(v)) {
                    return Some(match doc.attribute(id, "title").filter(|t| !t.is_empty()) {
                        Some(title) => format!("Please match the requested format: {title}"),
                        None => "Please match the requested format.".to_string(),
                    });
                }
            }
        }
    }
    // The lengths only count once the user has edited the value: a page's own too-long value
    // is not the user's to fix.
    if ix.control_edit_state(id).is_some_and(|s| s.dirty) {
        let len = value.encode_utf16().count();
        let limit = |name| doc.attribute(id, name).and_then(non_negative_integer);
        if let Some(max) = limit("maxlength").filter(|max| len as u64 > *max) {
            return Some(format!(
                "Please use no more than {max} characters (you are currently using {len} characters)."
            ));
        }
        if let Some(min) = limit("minlength").filter(|min| (len as u64) < *min) {
            return Some(format!(
                "Please use at least {min} characters (you are currently using {len} characters)."
            ));
        }
    }
    None
}

/// Strip ASCII whitespace from both ends, as HTML does; other spaces are part of the value.
fn trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_ascii_whitespace())
}

/// `pattern` with `\d`, `\D`, `\w` and `\W` spelled as the ASCII classes they are in a
/// JavaScript regexp; in this regex engine they would match any Unicode digit or word
/// character. A nested class works both inside and outside brackets.
fn ascii_classes(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('d') => out.push_str("[0-9]"),
            Some('D') => out.push_str("[^0-9]"),
            Some('w') => out.push_str("[0-9A-Za-z_]"),
            Some('W') => out.push_str("[^0-9A-Za-z_]"),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// The radio groups among a form's controls by `name`, as [`edit::toggle`] groups them (the
/// form owner is the same for all of them): whether one is checked, and whether one is required.
type RadioGroups<'a> = HashMap<&'a str, (bool, bool)>;

fn radio_groups<'a, C: RenderConfiguration>(
    doc: &'a EngineDocument<C>,
    ix: &InteractionSnapshot,
    controls: &[NodeId],
) -> RadioGroups<'a> {
    let mut groups = RadioGroups::new();
    for &id in controls {
        if doc.tag_name(id) != Some("input") || input_type(doc, id) != "radio" {
            continue;
        }
        let Some(name) = doc.attribute(id, "name").filter(|n| !n.is_empty()) else {
            continue;
        };
        let group = groups.entry(name).or_default();
        group.0 |= ix.is_checked::<C>(doc, id);
        group.1 |= required(doc, id);
    }
    groups
}

/// A required radio button's group needs one checked; a radio without a name is a group of its
/// own.
fn radio<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    ix: &InteractionSnapshot,
    groups: &RadioGroups,
    id: NodeId,
) -> Option<String> {
    let (checked, required) = match doc.attribute(id, "name").and_then(|name| groups.get(name)) {
        Some(&group) => group,
        None => (ix.is_checked::<C>(doc, id), required(doc, id)),
    };
    (required && !checked).then(|| MISSING_RADIO.to_string())
}

/// A required `<select>` needs an option picked that is not its placeholder label option: the
/// first option in its list when that is empty-valued and a child of the select itself (not of
/// an `<optgroup>`), and the select is single-choice with a display size of 1 (HTML 4.10.7).
/// `size="0"` is a display size of 0, so such a select has no placeholder.
fn select<C: RenderConfiguration>(doc: &EngineDocument<C>, ix: &InteractionSnapshot, id: NodeId) -> Option<String> {
    if !required(doc, id) {
        return None;
    }
    let Some(selected) = ix.selected_option::<C>(doc, id) else {
        return Some(MISSING_SELECT.to_string());
    };
    let single_row = doc.attribute(id, "multiple").is_none()
        && doc.attribute(id, "size").and_then(non_negative_integer).unwrap_or(1) == 1;
    let first = doc.children(id).iter().find_map(|&c| match doc.tag_name(c) {
        Some("option") => Some(c),
        Some("optgroup") => doc
            .children(c)
            .iter()
            .copied()
            .find(|&o| doc.tag_name(o) == Some("option")),
        _ => None,
    });
    let placeholder = single_row
        && first == Some(selected)
        && doc.parent(selected) == Some(id)
        && super::option_value(doc, selected).is_empty();
    placeholder.then(|| MISSING_SELECT.to_string())
}

/// The rules for parsing non-negative integers (HTML 2.3.4.2): leading whitespace and a `+`
/// skipped, then the digits up to the first that is not one. The rules have no upper bound, so
/// a number too big for a `u64` saturates, as the document's own `size` does, instead of being
/// no number at all.
fn non_negative_integer(s: &str) -> Option<u64> {
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let s = s.strip_prefix('+').unwrap_or(s);
    s.bytes()
        .take_while(u8::is_ascii_digit)
        .map(|digit| u64::from(digit - b'0'))
        .fold(None, |value, digit| {
            Some(value.unwrap_or(0u64).saturating_mul(10).saturating_add(digit))
        })
}

/// `type=number`: what was typed must be a number, then required, `min`/`max` and `step`.
fn number<C: RenderConfiguration>(doc: &EngineDocument<C>, ix: &InteractionSnapshot, id: NodeId) -> Option<String> {
    let raw = live_value(doc, ix, id);
    let value = float(&raw);
    if value.is_none() && !raw.is_empty() {
        // Only what the user typed is bad input; a page's own bad value sanitises to empty.
        if ix.control_edit_state(id).is_some_and(|s| s.dirty) {
            return Some(BAD_NUMBER.to_string());
        }
    }
    let Some(value) = value else {
        return required(doc, id).then(|| MISSING.to_string());
    };
    let bound = |name| doc.attribute(id, name).and_then(parse_floating_point_number);
    let (min, max) = (bound("min"), bound("max"));
    // A bound is shown as it is: rounded, it could name a value that still fails.
    if let Some(min) = min.filter(|min| value < *min) {
        return Some(format!("Value must be greater than or equal to {min}."));
    }
    if let Some(max) = max.filter(|max| value > *max) {
        return Some(format!("Value must be less than or equal to {max}."));
    }
    // The step base: `min`, else the markup value, else zero.
    let base = min
        .or_else(|| doc.attribute(id, "value").and_then(parse_floating_point_number))
        .unwrap_or(0.0);
    let (low, high, step) = step_mismatch(doc, id, value, base, 1.0, 1.0)?;
    let in_range = |v: f64| v.is_finite() && min.is_none_or(|min| v >= min) && max.is_none_or(|max| v <= max);
    let shown = |v: f64| in_range(v).then(|| shown_on_step(v, base, step, in_range));
    Some(step_message(shown(low), shown(high)))
}

/// The allowed value step (HTML 4.10.5.3.8): `None` for `step="any"`; else the attribute in the
/// type's unit times `scale`, or the default when it is missing, not a number or not positive.
fn step<C: RenderConfiguration>(doc: &EngineDocument<C>, id: NodeId, default: f64, scale: f64) -> Option<f64> {
    match doc.attribute(id, "step") {
        // The keyword as it is, not trimmed.
        Some(s) if s.eq_ignore_ascii_case("any") => None,
        Some(s) => Some(parse_floating_point_number(s).filter(|s| *s > 0.0).unwrap_or(default) * scale),
        None => Some(default * scale),
    }
}

/// Whether `value` is a whole number of steps from `base`: whether it is the step value nearest
/// to it, as far as doubles can tell. Each of `value`, `base` and `step` may have been rounded
/// when it was read (0.1 is no double), by up to half a unit in its last place, and the step
/// one as often as there are steps; one that is its decimal exactly (2, 1.25) was not. The step
/// value made from them is rounded once more. Within that the two are the same, but never at
/// half a step or more: so far from the step values, the value is off them. A count too large
/// for a double is no mismatch: it cannot be told from a whole one. A step too large for a
/// double (a huge `step` scaled to milliseconds) leaves the base as the only step value a
/// double reaches.
fn on_step(value: f64, base: f64, step: f64) -> bool {
    if step.is_infinite() {
        return value == base;
    }
    let steps = step_count(value, base, step);
    if !steps.is_finite() {
        return true;
    }
    // The difference can lose low bits to rounding, and the count with them: what is left of
    // the value past the step value it names is stepped over once more.
    let count = steps.round();
    let nearest = count.mul_add(step, base);
    let rest = value - nearest;
    let more = (rest / step).round();
    let off = (-more).mul_add(step, rest).abs();
    let rounding = read_error(value) + read_error(base) + (count + more).abs() * read_error(step) + ulp(nearest) / 2.0;
    off <= rounding && off < step / 2.0
}

/// How far `x` can be from the number it was read from: nothing when it is the decimal it
/// prints as, else half a unit in its last place.
fn read_error(x: f64) -> f64 {
    if exact_decimal(x) {
        0.0
    } else {
        ulp(x) / 2.0
    }
}

/// Whether `x` is exactly its shortest decimal, `d` x 10^`q`: when that number is a double at
/// all, its odd part below 2^53, it is `x`.
fn exact_decimal(x: f64) -> bool {
    let printed = format!("{:e}", x.abs());
    let Some((mantissa, exponent)) = printed.split_once('e') else {
        return false;
    };
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let (Ok(d), Ok(exponent)) = (digits.parse::<u128>(), exponent.parse::<i32>()) else {
        return false;
    };
    if d == 0 {
        return true;
    }
    let odd = |n: u128| n >> n.trailing_zeros();
    let q = exponent - (digits.len() as i32 - 1);
    let scaled = if q >= 0 {
        // Past 5^22 the odd part is past 2^53 whatever `d` is.
        (q <= 22).then(|| odd(d) * 5u128.pow(q as u32))
    } else {
        5u128
            .checked_pow(q.unsigned_abs())
            .filter(|p| d % p == 0)
            .map(|p| odd(d / p))
    };
    scaled.is_some_and(|n| n < 1 << 53)
}

/// The distance from `x` to the next double away from zero.
fn ulp(x: f64) -> f64 {
    let x = x.abs();
    if !x.is_finite() {
        return f64::INFINITY;
    }
    f64::from_bits(x.to_bits() + 1) - x
}

/// How many steps `value` is from `base`. The difference of two large doubles can overflow
/// where the count does not: then each is divided first.
fn step_count(value: f64, base: f64, step: f64) -> f64 {
    let difference = value - base;
    if difference.is_finite() {
        difference / step
    } else {
        value / step - base / step
    }
}

/// `None` when `value` is on its step (see [`step`] for `default` and `scale`); else the step
/// values just below and above it, for the caller to keep the ones that are valid, and the step.
fn step_mismatch<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    id: NodeId,
    value: f64,
    base: f64,
    default: f64,
    scale: f64,
) -> Option<(f64, f64, f64)> {
    let step = step(doc, id, default, scale)?;
    if on_step(value, base, step) {
        return None;
    }
    if step.is_infinite() {
        let past = if value > base { f64::INFINITY } else { f64::NEG_INFINITY };
        return Some((base.min(past), base.max(past), step));
    }
    // Fused, so that a neighbour inside the range of a double is not lost to an overflowing
    // product on the way; then past the low bits the difference lost, as in [`on_step`].
    let low = step_count(value, base, step).floor().mul_add(step, base);
    let more = ((value - low) / step).floor();
    let low = if more.is_finite() { more.mul_add(step, low) } else { low };
    Some((low, low + step, step))
}

/// The step mismatch message, naming the valid values on either side that there are.
fn step_message(low: Option<String>, high: Option<String>) -> String {
    match (low, high) {
        (Some(low), Some(high)) => {
            format!("Please enter a valid value. The two nearest valid values are {low} and {high}.")
        }
        (Some(near), None) | (None, Some(near)) => {
            format!("Please enter a valid value. The nearest valid value is {near}.")
        }
        (None, None) => "Please enter a valid value.".to_string(),
    }
}

/// A computed step value for a message, without the noise of binary fractions (0.1 + 0.2 shows
/// as 0.3), unless rounding takes it off its step, onto another, or out of range.
fn shown_on_step(v: f64, base: f64, step: f64, in_range: impl Fn(f64) -> bool) -> String {
    let rounded: f64 = format!("{v:.12e}").parse().unwrap_or(v);
    let index = |v: f64| ((v - base) / step).round();
    if on_step(rounded, base, step) && index(rounded) == index(v) && in_range(rounded) {
        format!("{rounded}")
    } else {
        format!("{v}")
    }
}

/// The date and time kinds: required, then `min`/`max` and `step`, compared as numbers (HTML
/// 4.10.5.1.7-11: days and months since 1970, or milliseconds). A time range whose `min` is
/// after its `max` runs past midnight.
fn date<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    ix: &InteractionSnapshot,
    id: NodeId,
    kind: PickerKind,
) -> Option<String> {
    let value = edit::picker_value(doc, ix, id, kind);
    if value.is_empty() {
        return required(doc, id).then(|| MISSING.to_string());
    }
    let at = date_number(kind, &value)?;
    // A bound must be a valid string as it is: the value's sanitisation trims, a bound's not.
    let parsed = |name| {
        let raw = doc.attribute(id, name).filter(|raw| trim(raw) == *raw)?;
        let shown = edit::sanitize_picker_value(kind, raw);
        let at = date_number(kind, &shown)?;
        Some((shown, at))
    };
    let (min, max) = (parsed("min"), parsed("max"));
    let (low, high) = (min.as_ref().map(|(_, at)| *at), max.as_ref().map(|(_, at)| *at));
    let past_midnight = kind == PickerKind::Time && matches!((low, high), (Some(low), Some(high)) if low > high);
    let in_range = |at: f64| {
        if past_midnight {
            low.is_some_and(|low| at >= low) || high.is_some_and(|high| at <= high)
        } else {
            low.is_none_or(|low| at >= low) && high.is_none_or(|high| at <= high)
        }
    };
    if let (true, Some((min, _)), Some((max, _))) = (past_midnight, &min, &max) {
        if !in_range(at) {
            return Some(format!("Value must be {min} or later, or {max} or earlier."));
        }
    }
    if let Some((min, _)) = min.as_ref().filter(|(_, low)| !past_midnight && at < *low) {
        return Some(format!("Value must be {min} or later."));
    }
    if let Some((max, _)) = max.as_ref().filter(|(_, high)| !past_midnight && at > *high) {
        return Some(format!("Value must be {max} or earlier."));
    }
    // The default step and its scale to the number, and the default step base: the Monday of
    // 1970-W01 for a week, else zero.
    let (default, scale, start) = match kind {
        PickerKind::Date => (1.0, DAY, 0.0),
        PickerKind::Month => (1.0, 1.0, 0.0),
        PickerKind::Week => (1.0, 7.0 * DAY, -3.0 * DAY),
        PickerKind::Time | PickerKind::DateTimeLocal => (60.0, 1000.0, 0.0),
        PickerKind::Color => return None,
    };
    let base = low.or_else(|| parsed("value").map(|(_, at)| at)).unwrap_or(start);
    let (below, above, _) = step_mismatch(doc, id, at, base, default, scale)?;
    // A neighbour is named only when it is a value the control can hold: in range, and a whole
    // day, week or month (a step of 1.5 days lands between days) or a time before 24:00, which
    // is what converting it back checks.
    let shown = |n: f64| {
        let s = date_string(kind, n).filter(|_| in_range(n))?;
        let valid = !edit::sanitize_picker_value(kind, &s).is_empty() && date_number(kind, &s) == Some(n);
        valid.then_some(s)
    };
    Some(step_message(shown(below), shown(above)))
}

const DAY: f64 = 86_400_000.0;

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date `days` after 1970-01-01, the inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// Days since 1970-01-01 of the Monday of ISO week 1 of `year`: the week with 4 January in it.
fn week_one(year: i64) -> i64 {
    let jan4 = days_from_civil(year, 1, 4);
    // 1970-01-01 was a Thursday: day 0 is weekday 3, counting from Monday.
    jan4 - (jan4 + 3).rem_euclid(7)
}

/// A sanitised value of `kind` as the number HTML compares and steps it as.
fn date_number(kind: PickerKind, value: &str) -> Option<f64> {
    let int = |s: &str| s.parse::<i64>().ok();
    let millis = |t: &str| {
        let mut parts = t.split(':');
        let hours = int(parts.next()?)?;
        let minutes = int(parts.next()?)?;
        let seconds = parts.next().map_or(Some(0.0), |s| s.parse::<f64>().ok())?;
        Some(((hours * 60 + minutes) * 60) as f64 * 1000.0 + (seconds * 1000.0).round())
    };
    let days = |d: &str| {
        let mut parts = d.splitn(3, '-');
        Some(days_from_civil(
            int(parts.next()?)?,
            int(parts.next()?)?,
            int(parts.next()?)?,
        ))
    };
    match kind {
        PickerKind::Time => millis(value),
        PickerKind::Date => Some(days(value)? as f64 * DAY),
        PickerKind::Month => {
            let (year, month) = value.split_once('-')?;
            Some(((int(year)? - 1970) * 12 + int(month)? - 1) as f64)
        }
        PickerKind::Week => {
            let (year, week) = value.split_once("-W")?;
            Some((week_one(int(year)?) + (int(week)? - 1) * 7) as f64 * DAY)
        }
        PickerKind::DateTimeLocal => {
            let (day, time) = value.split_once('T')?;
            Some(days(day)? as f64 * DAY + millis(time)?)
        }
        PickerKind::Color => None,
    }
}

/// A number of [`date_number`] back as the valid string of `kind`. A time shows its seconds and
/// milliseconds only when it has them.
fn date_string(kind: PickerKind, n: f64) -> Option<String> {
    if !n.is_finite() {
        return None;
    }
    let n = n.round() as i64;
    let time = |ms: i64| {
        let (h, m, s, ms) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
        match (s, ms) {
            (0, 0) => format!("{h:02}:{m:02}"),
            (s, 0) => format!("{h:02}:{m:02}:{s:02}"),
            (s, ms) => format!("{h:02}:{m:02}:{s:02}.{ms:03}"),
        }
    };
    let date = |days: i64| {
        let (y, m, d) = civil_from_days(days);
        format!("{y:04}-{m:02}-{d:02}")
    };
    let day = DAY as i64;
    Some(match kind {
        PickerKind::Time => time(n.rem_euclid(day)),
        PickerKind::Date => date(n.div_euclid(day)),
        PickerKind::Month => format!("{:04}-{:02}", 1970 + n.div_euclid(12), n.rem_euclid(12) + 1),
        PickerKind::Week => {
            // The ISO year is the one the week's Thursday is in.
            let thursday = n.div_euclid(day) + 3;
            let (year, _, _) = civil_from_days(thursday);
            format!("{year:04}-W{:02}", (thursday - week_one(year)) / 7 + 1)
        }
        PickerKind::DateTimeLocal => format!("{}T{}", date(n.div_euclid(day)), time(n.rem_euclid(day))),
        PickerKind::Color => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers HTML gives the date kinds, and back.
    #[test]
    fn dates_go_to_numbers_and_back() {
        for (kind, value, number) in [
            (PickerKind::Date, "1970-01-01", 0.0),
            (PickerKind::Date, "1969-12-31", -DAY),
            (PickerKind::Date, "2000-02-29", 11_016.0 * DAY),
            (PickerKind::Date, "10000-01-01", 2_932_897.0 * DAY),
            (PickerKind::Month, "1970-01", 0.0),
            (PickerKind::Month, "1969-12", -1.0),
            (PickerKind::Month, "2024-03", 650.0),
            // 1970-W01 starts on Monday 1969-12-29; the default step base of a week.
            (PickerKind::Week, "1970-W01", -3.0 * DAY),
            (PickerKind::Week, "2020-W53", 18_624.0 * DAY),
            (PickerKind::Week, "2021-W01", 18_631.0 * DAY),
            (PickerKind::Time, "00:00", 0.0),
            (PickerKind::Time, "23:59:59.999", DAY - 1.0),
            (PickerKind::DateTimeLocal, "1970-01-02T01:00", DAY + 3_600_000.0),
        ] {
            assert_eq!(date_number(kind, value), Some(number), "{value}");
            assert_eq!(date_string(kind, number).as_deref(), Some(value), "{value}");
        }
    }

    #[test]
    fn a_double_is_its_decimal_only_when_nothing_was_rounded() {
        for x in [0.0, 2.0, 1.25, -9007199254740992.0, 86_400_000.0, 1e22, 0.5] {
            assert!(exact_decimal(x), "{x}");
        }
        for x in [0.1, 1e23, 1e308, 200000000000000.2, 1000000000000000.2, 5e-324] {
            assert!(!exact_decimal(x), "{x}");
        }
    }
}
