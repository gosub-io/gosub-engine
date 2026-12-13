//! Turn a cascaded property map into the typed [`ComputedStyle`] the render pipeline reads.
//!
//! This is the one place a CSS value becomes a typed field. Everything a consumer used to do
//! for itself - reading a colour keyword, deciding what `currentColor` means, zeroing a border
//! whose style is `none` - happens here, once per element, against the parent's
//! already-computed struct.
//!
//! What is deliberately *not* here: percentages. A percentage needs a containing block, so it
//! travels on in [`LengthPercentage`] and layout settles it.
//!
//! The system colours and the `font-size` keywords are not here: they are computed-value
//! questions, and the cascade answers them for every consumer (`CssProperty::compute_value`).

use std::sync::{Arc, LazyLock};

use cow_utils::CowUtils;
use gosub_interface::style::{
    AlignValue, Anchor, AspectRatio, BackgroundBox, BackgroundImage, BackgroundLayer, BackgroundRepeat, BackgroundSize,
    BackgroundTile, BorderCollapse, BorderStyle, BoxShadow, BoxSizing, CaptionSide, Clear, Color, ComputedStyle,
    Display, EmptyCells, FlexDirection, FlexWrap, Float, FontStyle, FontWeight, GradientStop, GridAreas, GridAutoFlow,
    GridLine, LengthPercentage, LengthPercentageAuto, LetterSpacing, LineHeight, LinearGradient, ListStylePosition,
    ListStyleType, ObjectFit, Overflow, OverflowWrap, Paint, Position, Prop, RepeatCount, TabSize, TableLayout,
    TextAlign, TextDecorationLine, TextIndent, TextOverflow, TextShadow, TextTransform, TextWrap, TrackBreadth,
    TrackList, TrackListItem, TrackSize, TransformFunction, VerticalAlign, Visibility, WhiteSpace, WordBreak, ZIndex,
};

use crate::colors::resolve::{resolve_color, ColorContext};
use crate::colors::{CssColor, RgbColor};
use crate::matcher::keywords::{
    BorderCollapseKeyword, BorderTopStyleKeyword, BoxSizingKeyword, CaptionSideKeyword, ClearKeyword,
    EmptyCellsKeyword, FlexDirectionKeyword, Keyword, ListStylePositionKeyword, ObjectFitKeyword, OutlineStyleKeyword,
    OverflowWrapKeyword, OverflowXKeyword, TableLayoutKeyword, TextAlignKeyword, TextOverflowKeyword,
    TextWrapModeKeyword, TextWrapStyleKeyword, VisibilityKeyword, WhiteSpaceKeyword, WordBreakKeyword,
};
use crate::matcher::property_ids::{LonghandId, PropertyId, LONGHAND_COUNT, PROPERTY_COUNT};
use crate::matcher::shorthands::bg_position_axes;
use crate::matcher::styling::CssProperties;
use crate::stylesheet::CssValue;

const fn longhand(id: LonghandId) -> PropertyId {
    PropertyId::Longhand(id)
}

/// The value of one property on this element, or `None` when the map has no entry for it or the
/// entry never resolved to anything.
fn value(map: &CssProperties, id: PropertyId) -> Option<&CssValue> {
    match map.get_id(id) {
        Some(property) if !matches!(property.computed, CssValue::None) => Some(&property.computed),
        _ => None,
    }
}

/// The same, falling back to what the element inherits for `id`.
///
/// Only the properties that inherit are read this way, and only because this conversion has
/// always seen them: an element used to be given an entry for every inherited property any
/// ancestor had settled, so "what the cascade settled here" and "what this element inherits"
/// were one question. They are two now, and this keeps the answer the one it was.
fn value_or_inherited(map: &CssProperties, id: PropertyId) -> Option<&CssValue> {
    value(map, id).or_else(|| map.inherited_value(id))
}

/// The value of one physical side, settled together with the logical longhand that names the
/// same side.
///
/// css-logical-1 §4: `margin-left` and `margin-inline-start` are two spellings of one box side,
/// so the stronger of the two declarations wins wherever it was written - `.mx-auto
/// { margin-inline: auto }` and a later `.ml-4 { margin-left: 1rem }` end with the 1rem. The
/// pairing is fixed in the horizontal-tb, ltr writing mode this engine assumes.
fn side_value(map: &CssProperties, physical: LonghandId, logical: LonghandId) -> Option<&CssValue> {
    let strongest = |id| {
        map.get_id(longhand(id))
            .and_then(|property| property.declared.iter().max())
    };
    let (first, second) = match (strongest(physical), strongest(logical)) {
        (Some(physical_wins), Some(logical_wins)) if logical_wins > physical_wins => (logical, physical),
        (None, Some(_)) => (logical, physical),
        _ => (physical, logical),
    };
    value(map, longhand(first)).or_else(|| value(map, longhand(second)))
}

// ── Value readers, one per shape the cascade produces ────────────────────────

fn as_string(value: &CssValue) -> Option<&str> {
    match value {
        CssValue::String(string) => Some(string),
        _ => None,
    }
}

fn as_quoted_string(value: &CssValue) -> Option<&str> {
    match value {
        CssValue::QuotedString(string) => Some(string),
        _ => None,
    }
}

/// The keywords a value is made of: one for a single keyword, each of them for a value of
/// several (`block flex`, `safe center`), and `None` when any part is not a keyword.
///
/// A property whose grammar combines keywords arrives as a list when more than one is written,
/// and [`as_string`] alone reads none of it: `grid-auto-flow: column dense` used to leave the
/// flow at `row`, and `display: inline flex` left the element inline.
fn keyword_tokens(value: &CssValue) -> Option<&[CssValue]> {
    let tokens = match value {
        CssValue::List(items) => items.as_slice(),
        single => std::slice::from_ref(single),
    };
    tokens.iter().all(|token| as_string(token).is_some()).then_some(tokens)
}

#[expect(clippy::cast_possible_truncation, reason = "style values are carried at f32")]
fn as_number(value: &CssValue) -> Option<f32> {
    as_number_f64(value).map(|number| number as f32)
}

/// As [`as_number`], at the precision the value was parsed at.
fn as_number_f64(value: &CssValue) -> Option<f64> {
    match value {
        CssValue::Number(number, _) => Some(*number),
        // A bare `0` parses to its own variant; it is still the number zero.
        CssValue::Zero => Some(0.0),
        _ => None,
    }
}

/// `auto || <ratio>`, where a `<ratio>` is `<number> [ / <number> ]?`. A degenerate ratio is
/// `auto` (css-sizing-4 §5.1).
fn aspect_ratio(value: &CssValue) -> Option<AspectRatio> {
    let items = match value {
        CssValue::List(items) => items.as_slice(),
        single => std::slice::from_ref(single),
    };
    let auto = items
        .iter()
        .any(|item| matches!(item, CssValue::String(word) if word.eq_ignore_ascii_case("auto")));
    let numbers: Vec<f32> = items.iter().filter_map(as_number).collect();
    let ratio = match numbers.as_slice() {
        [] => None,
        [width] => Some(*width),
        [width, height] => Some(width / height),
        _ => return None,
    }
    .filter(|ratio| ratio.is_finite() && *ratio > 0.0);
    Some(match ratio {
        None => AspectRatio::Auto,
        Some(ratio) if auto => AspectRatio::AutoRatio(ratio),
        Some(ratio) => AspectRatio::Ratio(ratio),
    })
}

/// An `<integer>`. The grammar has already turned away anything fractional; the cast saturates
/// one too big for `i32`.
#[expect(clippy::cast_possible_truncation, reason = "an <integer>, saturated to i32")]
fn as_integer(value: &CssValue) -> Option<i32> {
    match value {
        CssValue::Number(number, _) => Some(*number as i32),
        CssValue::Zero => Some(0),
        _ => None,
    }
}

#[expect(clippy::cast_possible_truncation, reason = "style values are carried at f32")]
fn as_percentage(value: &CssValue) -> Option<f32> {
    match value {
        CssValue::Percentage(pct) => Some(*pct as f32),
        _ => None,
    }
}

#[expect(clippy::cast_possible_truncation, reason = "style values are carried at f32")]
fn as_unit(value: &CssValue) -> Option<(f32, &str)> {
    match value {
        CssValue::Unit(number, unit) => Some((*number as f32, unit)),
        _ => None,
    }
}

fn as_list(value: &CssValue) -> Option<&[CssValue]> {
    match value {
        CssValue::List(list) => Some(list),
        _ => None,
    }
}

fn as_function(value: &CssValue) -> Option<(&str, &[CssValue])> {
    match value {
        CssValue::Function(name, args) => Some((name, args)),
        _ => None,
    }
}

/// A `<length-percentage>` in the element's own font-size context.
///
/// Every length unit is already pixels by the time a value gets here: the computed stage
/// converts them all, the font-relative ones against this element's font-size, which is where
/// css-values says they belong.
fn length_percentage(value: &CssValue, _font_size: f32) -> Option<LengthPercentage> {
    if as_unit(value).is_some() {
        return Some(LengthPercentage::Px(value.unit_to_px()));
    }
    if let Some(pct) = as_percentage(value) {
        return Some(LengthPercentage::Percent(pct));
    }
    if let Some(("calc", terms)) = as_function(value) {
        return linear_calc(terms);
    }
    // A bare number in a length slot is read as pixels, which is what `top: 0` and `margin: 0`
    // rely on.
    as_number(value).map(LengthPercentage::Px)
}

/// A `calc()` the computed stage has simplified to a sum of a percentage and px - the shape every
/// linear expression over lengths and a percentage comes down to (`calc(100% - 2rem)` arrives as
/// `calc(100% - 32px)`).
///
/// Anything else is `None`: a `min()`, `max()` or `clamp()` over a percentage cannot be a sum,
/// and needs the basis before it has a value at all. The property is left unset, as it always
/// was, rather than guessed.
fn linear_calc(terms: &[CssValue]) -> Option<LengthPercentage> {
    let (mut px, mut percent) = (0.0_f32, 0.0_f32);
    let mut sign = 1.0_f32;
    for term in terms {
        match term {
            CssValue::Delim(op) if op == "+" => sign = 1.0,
            CssValue::Delim(op) if op == "-" => sign = -1.0,
            CssValue::Percentage(value) => percent += sign * *value as f32,
            CssValue::Unit(_, unit) if unit == "px" => px += sign * term.unit_to_px(),
            CssValue::Zero => {}
            other => {
                log::debug!("calc() that is not a sum of a length and a percentage, left unset: {other:?}");
                return None;
            }
        }
    }
    Some(match (px, percent) {
        (px, 0.0) => LengthPercentage::Px(px),
        (0.0, percent) => LengthPercentage::Percent(percent),
        (px, percent) => LengthPercentage::Calc { px, percent },
    })
}

/// The same, plus `auto`. Any keyword that is not a length is `auto` here: none of the
/// consumers act on one, and `auto` is what each of them falls back to.
fn length_percentage_auto(value: &CssValue, font_size: f32) -> LengthPercentageAuto {
    match length_percentage(value, font_size) {
        Some(LengthPercentage::Px(px)) => LengthPercentageAuto::Px(px),
        Some(LengthPercentage::Percent(pct)) => LengthPercentageAuto::Percent(pct),
        Some(LengthPercentage::Calc { px, percent }) => LengthPercentageAuto::Calc { px, percent },
        None => LengthPercentageAuto::Auto,
    }
}

/// A plain px length, for the properties whose value space holds nothing else. A percentage is
/// not one of them, so it leaves the property unset rather than being read as pixels.
fn length_px(value: &CssValue, font_size: f32) -> Option<f32> {
    match length_percentage(value, font_size)? {
        LengthPercentage::Px(px) => Some(px),
        LengthPercentage::Percent(_) | LengthPercentage::Calc { .. } => None,
    }
}

// ── Colours ──────────────────────────────────────────────────────────────────

/// A resolved colour, as the typed style carries it.
#[expect(clippy::cast_possible_truncation, reason = "a colour channel is a byte")]
#[expect(clippy::cast_sign_loss, reason = "a colour channel is never negative")]
fn to_color(color: CssColor) -> Color {
    let rgb = color.to_rgb();
    Color::rgba(rgb.r as u8, rgb.g as u8, rgb.b as u8, rgb.a as u8)
}

/// The colour a value names, or `None` when it names none - in which case the property keeps
/// whatever it would have had. `currentcolor` does not name one here; the properties it may
/// stand in read their colour through [`used_color`].
fn color(value: &CssValue) -> Option<Color> {
    resolve_color(value, &ColorContext::default()).color().map(to_color)
}

/// The colour a value names, with `currentcolor` standing for `current`, the element's own
/// `color`: the used value (see `gosub_interface::used`).
///
/// The computed value keeps `currentcolor` wherever it sits, so a colour function built on it -
/// `contrast-color(currentcolor)`, `color-mix(in srgb, currentcolor, red)` - arrives here still
/// a function. The typed colour fields are settled with this when the typed style is built,
/// which is the same answer as settling them at paint time: `color` is the only one of them
/// that inherits, and it is final by then. An inherited colour field would have to carry the
/// unresolved value instead.
pub(crate) fn used_color(value: &CssValue, current: Color) -> Option<Color> {
    let current = CssColor::from(RgbColor::new(
        f32::from(current.r),
        f32::from(current.g),
        f32::from(current.b),
        f32::from(current.a),
    ));
    let context = ColorContext { current: Some(current) };
    resolve_color(value, &context).color().map(to_color)
}

/// An SVG `<paint>`. A fallback colour after a `url()` is dropped.
fn paint(value: &CssValue) -> Option<Paint> {
    if is_keyword(value, "none") {
        return Some(Paint::None);
    }
    if is_keyword(value, "currentcolor") {
        return Some(Paint::CurrentColor);
    }
    if let Some(target) = first_url(value) {
        return Some(Paint::Url(Arc::from(target)));
    }
    color(value).map(Paint::Color)
}

// ── `url()` ──────────────────────────────────────────────────────────────────

/// The first `url(...)` target in a value tree, dequoted.
fn first_url(value: &CssValue) -> Option<&str> {
    if let Some((name, args)) = as_function(value) {
        if name.eq_ignore_ascii_case("url") {
            // The parser has taken the quotes off already; a quote left is part of the URL.
            if let Some(target) = args.iter().find_map(as_string) {
                return Some(target);
            }
        }
    }
    as_list(value)?.iter().find_map(first_url)
}

// ── Positions, backgrounds, transforms ───────────────────────────────────────

/// A value's comma-separated groups: one per layer of a `background-*` list, one per argument
/// of a function. A value with no comma is one group.
fn comma_groups(value: &CssValue) -> impl Iterator<Item = &[CssValue]> {
    grid_tokens(value).split(|token| matches!(token, CssValue::Comma))
}

/// One axis of a `<position>`, from the tokens `background-position-x`, `-y` or one half of
/// `object-position` hold: `center`, or an edge keyword, a length-percentage, or both.
///
/// `horizontal` says which edge keywords belong to this axis. The logical ones (`x-start`) are
/// the physical ones in the horizontal-tb, ltr writing mode this engine assumes.
fn anchor(tokens: &[CssValue], horizontal: bool, font_size: f32) -> Option<Anchor> {
    let (start, end) = if horizontal {
        (["left", "x-start"], ["right", "x-end"])
    } else {
        (["top", "y-start"], ["bottom", "y-end"])
    };
    let edge = |token: &CssValue| {
        if start.iter().any(|word| is_keyword(token, word)) {
            Some(false)
        } else if end.iter().any(|word| is_keyword(token, word)) {
            Some(true)
        } else {
            None
        }
    };
    match tokens {
        [only] if is_keyword(only, "center") => Some(Anchor::CENTER),
        [only] => match edge(only) {
            Some(from_end) => Some(Anchor {
                from_end,
                offset: LengthPercentage::ZERO,
            }),
            None => length_percentage(only, font_size).map(|offset| Anchor {
                from_end: false,
                offset,
            }),
        },
        [keyword, offset] => Some(Anchor {
            from_end: edge(keyword)?,
            offset: length_percentage(offset, font_size)?,
        }),
        _ => None,
    }
}

/// A whole `<position>` in one value, as `object-position` holds it: split into its two axes the
/// way the `background-position` shorthand is, then read per axis.
fn position(value: &CssValue, font_size: f32) -> Option<(Anchor, Anchor)> {
    let (x, y) = bg_position_axes(grid_tokens(value))?;
    Some((anchor(&x, true, font_size)?, anchor(&y, false, font_size)?))
}

/// One layer of `background-image`.
fn background_image(group: &[CssValue], current: Color) -> BackgroundImage {
    match group {
        [image] => {
            if is_keyword(image, "none") {
                return BackgroundImage::None;
            }
            if let Some(url) = first_url(image) {
                return BackgroundImage::Url(Arc::from(url));
            }
            match as_function(image) {
                Some((name, args)) if name.eq_ignore_ascii_case("linear-gradient") => {
                    linear_gradient(args, current).map_or(BackgroundImage::Other, BackgroundImage::Linear)
                }
                _ => BackgroundImage::Other,
            }
        }
        _ => BackgroundImage::Other,
    }
}

/// A `linear-gradient()`'s arguments: an optional direction, then the colour stops, with
/// `currentcolor` standing for `current`. `None` with fewer than two stops that name a colour.
fn linear_gradient(args: &[CssValue], current: Color) -> Option<LinearGradient> {
    let mut groups = args.split(|token| matches!(token, CssValue::Comma)).peekable();
    // `to bottom` when the direction is left out (css-images-3 §3.1.1).
    let mut angle_deg = 180.0;
    if let Some(angle) = groups.peek().and_then(|group| gradient_direction(group)) {
        angle_deg = angle;
        groups.next();
    }
    let stops: Vec<GradientStop> = groups
        .filter_map(|group| {
            let color = group.iter().find_map(|token| used_color(token, current))?;
            let position = group.iter().find_map(as_percentage).map(|pct| pct / 100.0);
            Some(GradientStop { color, position })
        })
        .collect();
    (stops.len() >= 2).then(|| LinearGradient {
        angle_deg,
        stops: Arc::from(stops),
    })
}

/// A gradient's direction in CSS degrees, or `None` when the group is a colour stop instead.
fn gradient_direction(group: &[CssValue]) -> Option<f32> {
    // The computed stage has already made every angle `deg`; the others are for a value that
    // reached here another way.
    if let [angle] = group {
        if let Some((value, unit)) = as_unit(angle) {
            return match unit.cow_to_ascii_lowercase().as_ref() {
                "deg" => Some(value),
                "grad" => Some(value * 0.9),
                "rad" => Some(value.to_degrees()),
                "turn" => Some(value * 360.0),
                _ => None,
            };
        }
    }
    // `to <side-or-corner>`.
    let (first, sides) = group.split_first()?;
    if !is_keyword(first, "to") {
        return None;
    }
    let has = |side: &str| sides.iter().any(|token| is_keyword(token, side));
    Some(match (has("top"), has("right"), has("bottom"), has("left")) {
        (true, false, false, false) => 0.0,
        (false, true, false, false) => 90.0,
        (false, false, true, false) => 180.0,
        (false, false, false, true) => 270.0,
        (true, true, false, false) => 45.0,
        (false, true, true, false) => 135.0,
        (false, false, true, true) => 225.0,
        (true, false, false, true) => 315.0,
        // The grammar admits nothing else.
        _ => 180.0,
    })
}

/// One layer of `background-size`.
fn background_size(group: &[CssValue], font_size: f32) -> Option<BackgroundSize> {
    let lpa = |token| length_percentage_auto(token, font_size);
    match group {
        [only] if is_keyword(only, "cover") => Some(BackgroundSize::Cover),
        [only] if is_keyword(only, "contain") => Some(BackgroundSize::Contain),
        // One value is the width; the height is `auto`.
        [width] => Some(BackgroundSize::Explicit(lpa(width), LengthPercentageAuto::Auto)),
        [width, height] => Some(BackgroundSize::Explicit(lpa(width), lpa(height))),
        _ => None,
    }
}

/// One layer of `background-repeat`, per axis.
fn background_repeat(group: &[CssValue]) -> Option<(BackgroundRepeat, BackgroundRepeat)> {
    let axis = |token: &CssValue| {
        Some(match as_string(token)?.cow_to_ascii_lowercase().as_ref() {
            "repeat" => BackgroundRepeat::Repeat,
            "space" => BackgroundRepeat::Space,
            "round" => BackgroundRepeat::Round,
            "no-repeat" => BackgroundRepeat::NoRepeat,
            _ => return None,
        })
    };
    match group {
        [only] if is_keyword(only, "repeat-x") => Some((BackgroundRepeat::Repeat, BackgroundRepeat::NoRepeat)),
        [only] if is_keyword(only, "repeat-y") => Some((BackgroundRepeat::NoRepeat, BackgroundRepeat::Repeat)),
        [both] => axis(both).map(|repeat| (repeat, repeat)),
        [x, y] => Some((axis(x)?, axis(y)?)),
        _ => None,
    }
}

/// One layer of `background-origin` or `background-clip`. `text` (css-backgrounds-4) is not
/// painted, so it is read as `border-box`.
fn background_box(group: &[CssValue]) -> Option<BackgroundBox> {
    match group {
        [only] => Some(match as_string(only)?.cow_to_ascii_lowercase().as_ref() {
            "border-box" | "text" => BackgroundBox::BorderBox,
            "padding-box" => BackgroundBox::PaddingBox,
            "content-box" => BackgroundBox::ContentBox,
            _ => return None,
        }),
        _ => None,
    }
}

/// A comma-separated background longhand, one group of tokens per layer. Empty when it is not
/// declared.
fn background_list(map: &CssProperties, id: LonghandId) -> Vec<&[CssValue]> {
    value(map, longhand(id))
        .map(|value| comma_groups(value).collect())
        .unwrap_or_default()
}

/// The entry of a background list at layer `index`, the list repeated as often as it needs to
/// be (css-backgrounds-3 §2.1).
fn cycled<'a>(groups: &[&'a [CssValue]], index: usize) -> Option<&'a [CssValue]> {
    groups.get(index % groups.len().max(1)).copied()
}

/// The box the background colour is clipped to: the `background-clip` of the bottom layer, the
/// last `background-image` layer, or of the only one when no image is declared (§3.2).
fn background_color_clip(map: &CssProperties) -> BackgroundBox {
    let layers = background_list(map, LonghandId::BackgroundImage).len().max(1);
    cycled(&background_list(map, LonghandId::BackgroundClip), layers - 1)
        .and_then(background_box)
        .unwrap_or(BackgroundTile::INITIAL.clip)
}

/// The background layers: one per `background-image` layer, each taking the size, position,
/// repeat, origin and clip at its index, the lists repeated as often as they need to be
/// (css-backgrounds-3 §2.1). A list longer than the images has its extra entries ignored.
fn background_layers(map: &CssProperties, current: Color, font_size: f32) -> Option<Arc<[BackgroundLayer]>> {
    let images = value(map, longhand(LonghandId::BackgroundImage))?;
    let list = |id| background_list(map, id);
    let sizes = list(LonghandId::BackgroundSize);
    let xs = list(LonghandId::BackgroundPositionX);
    let ys = list(LonghandId::BackgroundPositionY);
    let repeats = list(LonghandId::BackgroundRepeat);
    let origins = list(LonghandId::BackgroundOrigin);
    let clips = list(LonghandId::BackgroundClip);

    let initial = BackgroundTile::INITIAL;
    let layers: Vec<BackgroundLayer> = comma_groups(images)
        .enumerate()
        .map(|(index, image)| BackgroundLayer {
            image: background_image(image, current),
            tile: BackgroundTile {
                size: cycled(&sizes, index)
                    .and_then(|group| background_size(group, font_size))
                    .unwrap_or(initial.size),
                position: (
                    cycled(&xs, index)
                        .and_then(|group| anchor(group, true, font_size))
                        .unwrap_or(initial.position.0),
                    cycled(&ys, index)
                        .and_then(|group| anchor(group, false, font_size))
                        .unwrap_or(initial.position.1),
                ),
                repeat: cycled(&repeats, index)
                    .and_then(background_repeat)
                    .unwrap_or(initial.repeat),
                origin: cycled(&origins, index)
                    .and_then(background_box)
                    .unwrap_or(initial.origin),
                clip: cycled(&clips, index).and_then(background_box).unwrap_or(initial.clip),
            },
        })
        .collect();
    Some(Arc::from(layers))
}

/// An `<angle>` in degrees. The computed stage has already made every angle `deg`; the others
/// are for a value that reached here another way. A bare `0` is an angle too.
fn angle_deg(value: &CssValue) -> Option<f32> {
    if let Some((value, unit)) = as_unit(value) {
        return match unit.cow_to_ascii_lowercase().as_ref() {
            "deg" => Some(value),
            "grad" => Some(value * 0.9),
            "rad" => Some(value.to_degrees()),
            "turn" => Some(value * 360.0),
            _ => None,
        };
    }
    matches!(value, CssValue::Zero).then_some(0.0)
}

/// A `<number>` or `<percentage>` scale factor.
fn scale_factor(value: &CssValue) -> Option<f32> {
    as_number(value).or_else(|| as_percentage(value).map(|pct| pct / 100.0))
}

/// `rotate3d(x, y, z, angle)` as its 4x4 matrix (css-transforms-2 §16), or a plain rotation
/// when the axis is z.
///
/// The axis is taken as parsed, in f64, and normalised before it is narrowed: a tiny but valid
/// axis such as `1e-50, 0, 0` is zero in f32, or squares to zero, and would read as no rotation
/// at all. Only the true zero vector is one.
#[expect(clippy::cast_possible_truncation, reason = "style values are carried at f32")]
fn rotate3d(x: f64, y: f64, z: f64, degrees: f32) -> TransformFunction {
    // Scaled to its largest component first, so that squaring it cannot underflow or overflow.
    let largest = x.abs().max(y.abs()).max(z.abs());
    if largest == 0.0 {
        return TransformFunction::Matrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    }
    let (x, y, z) = (x / largest, y / largest, z / largest);
    let length = (x * x + y * y + z * z).sqrt();
    let (x, y, z) = ((x / length) as f32, (y / length) as f32, (z / length) as f32);
    if x == 0.0 && y == 0.0 {
        return TransformFunction::Rotate(degrees * z.signum());
    }
    let half = degrees.to_radians() / 2.0;
    let (sc, sq) = (half.sin() * half.cos(), half.sin() * half.sin());
    TransformFunction::Matrix3d([
        1.0 - 2.0 * (y * y + z * z) * sq,
        2.0 * (x * y * sq + z * sc),
        2.0 * (x * z * sq - y * sc),
        0.0,
        2.0 * (x * y * sq - z * sc),
        1.0 - 2.0 * (x * x + z * z) * sq,
        2.0 * (y * z * sq + x * sc),
        0.0,
        2.0 * (x * z * sq + y * sc),
        2.0 * (y * z * sq - x * sc),
        1.0 - 2.0 * (x * x + y * y) * sq,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
    ])
}

/// A translation, with a z part only when there is one.
fn translate3d(x: LengthPercentage, y: LengthPercentage, z: Option<f32>) -> TransformFunction {
    match z {
        Some(z) if z != 0.0 => TransformFunction::Translate3d(x, y, z),
        _ => TransformFunction::Translate(x, y),
    }
}

/// A scale, with a z part only when it is not 1.
fn scale3d(x: f32, y: f32, z: f32) -> TransformFunction {
    if z == 1.0 {
        return TransformFunction::Scale(x, y);
    }
    TransformFunction::Matrix3d([x, 0.0, 0.0, 0.0, 0.0, y, 0.0, 0.0, 0.0, 0.0, z, 0.0, 0.0, 0.0, 0.0, 1.0])
}

/// One `<transform-function>`, `None` when it is not one or its arguments do not fit.
fn transform_function(name: &str, args: &[CssValue], font_size: f32) -> Option<TransformFunction> {
    let args: Vec<&CssValue> = args.iter().filter(|arg| !matches!(arg, CssValue::Comma)).collect();
    // A `min()`, `max()` or `clamp()` over a percentage has no value until layout gives the
    // basis, which the typed style cannot carry. In a translation it is read as zero, as it was
    // before full transforms, rather than throwing the whole list away; any other argument that
    // is not a length still makes the list invalid.
    let lp = |value: &CssValue| {
        length_percentage(value, font_size).or_else(|| {
            as_function(value)
                .filter(|(name, _)| matches!(name.cow_to_ascii_lowercase().as_ref(), "min" | "max" | "clamp"))
                .map(|_| LengthPercentage::ZERO)
        })
    };
    let numbers = || args.iter().map(|arg| as_number(arg)).collect::<Option<Vec<f32>>>();
    let identity = TransformFunction::Matrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    let zero = LengthPercentage::ZERO;
    Some(match (name.cow_to_ascii_lowercase().as_ref(), args.as_slice()) {
        ("translate", [x]) => TransformFunction::Translate(lp(x)?, zero),
        ("translate", [x, y]) => TransformFunction::Translate(lp(x)?, lp(y)?),
        ("translate3d", [x, y, z]) => translate3d(lp(x)?, lp(y)?, Some(length_px(z, font_size)?)),
        ("translatex", [x]) => TransformFunction::Translate(lp(x)?, zero),
        ("translatey", [y]) => TransformFunction::Translate(zero, lp(y)?),
        ("translatez", [z]) => translate3d(zero, zero, Some(length_px(z, font_size)?)),
        // Without 3D rendering a perspective changes nothing on the plane.
        ("perspective", [_]) => identity,
        ("scale", [s]) => TransformFunction::Scale(scale_factor(s)?, scale_factor(s)?),
        ("scale", [x, y]) => TransformFunction::Scale(scale_factor(x)?, scale_factor(y)?),
        ("scale3d", [x, y, z]) => scale3d(scale_factor(x)?, scale_factor(y)?, scale_factor(z)?),
        ("scalex", [x]) => TransformFunction::Scale(scale_factor(x)?, 1.0),
        ("scaley", [y]) => TransformFunction::Scale(1.0, scale_factor(y)?),
        ("scalez", [z]) => scale3d(1.0, 1.0, scale_factor(z)?),
        ("rotate" | "rotatez", [a]) => TransformFunction::Rotate(angle_deg(a)?),
        ("rotatex", [a]) => rotate3d(1.0, 0.0, 0.0, angle_deg(a)?),
        ("rotatey", [a]) => rotate3d(0.0, 1.0, 0.0, angle_deg(a)?),
        ("rotate3d", [x, y, z, a]) => rotate3d(as_number_f64(x)?, as_number_f64(y)?, as_number_f64(z)?, angle_deg(a)?),
        ("skew", [x]) => TransformFunction::Skew(angle_deg(x)?, 0.0),
        ("skew", [x, y]) => TransformFunction::Skew(angle_deg(x)?, angle_deg(y)?),
        ("skewx", [x]) => TransformFunction::Skew(angle_deg(x)?, 0.0),
        ("skewy", [y]) => TransformFunction::Skew(0.0, angle_deg(y)?),
        ("matrix", [_, _, _, _, _, _]) => {
            let m = numbers()?;
            TransformFunction::Matrix([m[0], m[1], m[2], m[3], m[4], m[5]])
        }
        ("matrix3d", _) if args.len() == 16 => {
            let m: [f32; 16] = numbers()?.try_into().ok()?;
            TransformFunction::Matrix3d(m)
        }
        _ => return None,
    })
}

/// `transform`: `None` for `none`, and the whole list `None` when one function in it is not one
/// (an invalid value).
fn transform_list(value: &CssValue, font_size: f32) -> Option<Option<Arc<[TransformFunction]>>> {
    if is_keyword(value, "none") {
        return Some(None);
    }
    let functions = grid_tokens(value)
        .iter()
        .map(|token| {
            let (name, args) = as_function(token)?;
            transform_function(name, args, font_size)
        })
        .collect::<Option<Vec<_>>>()?;
    Some((!functions.is_empty()).then(|| Arc::from(functions)))
}

/// The `translate` property: `none`, or one to three lengths, the third (z) not shown in 2D.
fn translate_property(value: &CssValue, font_size: f32) -> Option<Option<TransformFunction>> {
    if is_keyword(value, "none") {
        return Some(None);
    }
    let lp = |value: &CssValue| length_percentage(value, font_size);
    Some(Some(match grid_tokens(value) {
        [x] => TransformFunction::Translate(lp(x)?, LengthPercentage::ZERO),
        [x, y] => TransformFunction::Translate(lp(x)?, lp(y)?),
        [x, y, z] => translate3d(lp(x)?, lp(y)?, Some(length_px(z, font_size)?)),
        _ => return None,
    }))
}

/// The `rotate` property: `none`, an angle, or an axis (`x`, `y`, `z` or three numbers) and an
/// angle.
fn rotate_property(value: &CssValue) -> Option<Option<TransformFunction>> {
    if is_keyword(value, "none") {
        return Some(None);
    }
    let tokens = grid_tokens(value);
    let (angle, axis) = match tokens {
        // The angle may come first, but a bare `0` there is the axis's x.
        [first, rest @ ..] if as_unit(first).is_some() && !rest.is_empty() => (angle_deg(first)?, rest),
        [rest @ .., last] => (angle_deg(last)?, rest),
        [] => return None,
    };
    Some(Some(match axis {
        [] => TransformFunction::Rotate(angle),
        [axis] if is_keyword(axis, "x") => rotate3d(1.0, 0.0, 0.0, angle),
        [axis] if is_keyword(axis, "y") => rotate3d(0.0, 1.0, 0.0, angle),
        [axis] if is_keyword(axis, "z") => TransformFunction::Rotate(angle),
        [x, y, z] => rotate3d(as_number_f64(x)?, as_number_f64(y)?, as_number_f64(z)?, angle),
        _ => return None,
    }))
}

/// The `scale` property: `none`, or one to three factors; one scales both axes.
fn scale_property(value: &CssValue) -> Option<Option<TransformFunction>> {
    if is_keyword(value, "none") {
        return Some(None);
    }
    Some(Some(match grid_tokens(value) {
        [s] => TransformFunction::Scale(scale_factor(s)?, scale_factor(s)?),
        [x, y] => TransformFunction::Scale(scale_factor(x)?, scale_factor(y)?),
        [x, y, z] => scale3d(scale_factor(x)?, scale_factor(y)?, scale_factor(z)?),
        _ => return None,
    }))
}

/// `transform-origin`: one or two of a length, a percentage or a keyword, then an optional z
/// length. A lone vertical keyword, or one written first, is the y.
fn transform_origin(value: &CssValue, font_size: f32) -> Option<(LengthPercentage, LengthPercentage, f32)> {
    let keyword = |value: &CssValue| -> Option<(Option<bool>, LengthPercentage)> {
        let pct = LengthPercentage::Percent;
        // Whether the keyword is horizontal (`Some(true)`), vertical, or either (`center`).
        Some(match as_string(value)?.cow_to_ascii_lowercase().as_ref() {
            "left" => (Some(true), pct(0.0)),
            "right" => (Some(true), pct(100.0)),
            "top" => (Some(false), pct(0.0)),
            "bottom" => (Some(false), pct(100.0)),
            "center" => (None, pct(50.0)),
            _ => return None,
        })
    };
    let one = |value: &CssValue| keyword(value).or_else(|| Some((None, length_percentage(value, font_size)?)));
    let center = LengthPercentage::Percent(50.0);
    let (first, second, z) = match grid_tokens(value) {
        [v] => {
            return match one(v)? {
                (Some(false), y) => Some((center, y, 0.0)),
                (_, x) => Some((x, center, 0.0)),
            };
        }
        [first, second] => (first, second, 0.0),
        [first, second, z] => (first, second, length_px(z, font_size)?),
        _ => return None,
    };
    let (a_axis, a) = one(first)?;
    let (b_axis, b) = one(second)?;
    // A keyword pair may come in either order; lengths are always x then y.
    if a_axis == Some(false) || b_axis == Some(true) {
        let keywords = keyword(first).is_some() && keyword(second).is_some();
        (keywords && a_axis != Some(true) && b_axis != Some(false)).then_some((b, a, z))
    } else {
        Some((a, b, z))
    }
}

/// `rect(top, right, bottom, left)`, commas or not, with `None` for an `auto` edge. `None` for
/// `auto` itself.
fn clip_rect(value: &CssValue, font_size: f32) -> Option<[Option<f32>; 4]> {
    let [function] = grid_tokens(value) else {
        return None;
    };
    let (name, args) = as_function(function)?;
    if !name.eq_ignore_ascii_case("rect") {
        return None;
    }
    let edges: Vec<&CssValue> = args.iter().filter(|arg| !matches!(arg, CssValue::Comma)).collect();
    let [top, right, bottom, left] = edges.as_slice() else {
        return None;
    };
    let edge = |value: &CssValue| {
        if is_keyword(value, "auto") {
            None
        } else {
            length_px(value, font_size)
        }
    };
    Some([edge(top), edge(right), edge(bottom), edge(left)])
}

/// `inset()` with one to four insets, spread over the sides as `margin` does; what follows
/// `round` is dropped. `None` for any other shape, a `<geometry-box>`, a `url()` and `none`.
fn clip_inset(value: &CssValue, font_size: f32) -> Option<[LengthPercentage; 4]> {
    let [function] = grid_tokens(value) else {
        return None;
    };
    let (name, args) = as_function(function)?;
    if !name.eq_ignore_ascii_case("inset") {
        return None;
    }
    let insets = args
        .iter()
        .take_while(|arg| !is_keyword(arg, "round"))
        .map(|arg| length_percentage(arg, font_size))
        .collect::<Option<Vec<_>>>()?;
    match *insets.as_slice() {
        [all] => Some([all; 4]),
        [vertical, horizontal] => Some([vertical, horizontal, vertical, horizontal]),
        [top, horizontal, bottom] => Some([top, horizontal, bottom, horizontal]),
        [top, right, bottom, left] => Some([top, right, bottom, left]),
        _ => None,
    }
}

// ── Grid ─────────────────────────────────────────────────────────────────────

/// A value as the token sequence the grid grammars are written over.
fn grid_tokens(value: &CssValue) -> &[CssValue] {
    match value {
        CssValue::List(items) => items,
        other => std::slice::from_ref(other),
    }
}

fn is_keyword(value: &CssValue, keyword: &str) -> bool {
    as_string(value).is_some_and(|word| word.eq_ignore_ascii_case(keyword))
}

fn is_delim(value: &CssValue, delim: &str) -> bool {
    matches!(value, CssValue::Delim(d) if d == delim)
}

/// One side of a track size. A bare number is only a length when it is `0`, the one length CSS
/// lets you write without a unit (`minmax(0, 1fr)`, Tailwind's equal-width grid).
fn track_breadth(value: &CssValue) -> Option<TrackBreadth> {
    if let Some((fr, unit)) = as_unit(value) {
        if unit.eq_ignore_ascii_case("fr") {
            return Some(TrackBreadth::Fr(fr));
        }
    }
    if let Some(word) = as_string(value) {
        return match word.cow_to_ascii_lowercase().as_ref() {
            "auto" => Some(TrackBreadth::Auto),
            "min-content" => Some(TrackBreadth::MinContent),
            "max-content" => Some(TrackBreadth::MaxContent),
            _ => None,
        };
    }
    if let Some(number) = as_number(value) {
        return (number == 0.0).then_some(TrackBreadth::Length(LengthPercentage::Px(0.0)));
    }
    length_percentage(value, 0.0).map(TrackBreadth::Length)
}

fn track_size(value: &CssValue) -> Option<TrackSize> {
    if let Some((name, args)) = as_function(value) {
        if name.eq_ignore_ascii_case("minmax") {
            let [min, CssValue::Comma, max] = args else {
                return None;
            };
            return Some(TrackSize::MinMax(track_breadth(min)?, track_breadth(max)?));
        }
        if name.eq_ignore_ascii_case("fit-content") {
            let [limit] = args else {
                return None;
            };
            return length_percentage(limit, 0.0).map(TrackSize::FitContent);
        }
        return None;
    }
    track_breadth(value).map(TrackSize::Single)
}

/// The items of a track list: tracks, `repeat()`s and `[line names]`. `None` when any part is
/// not something this reads, which leaves the property unset.
///
/// The grammar has already turned away what css-grid-1 §7.2.3.1 forbids - a `repeat()` inside a
/// `repeat()`, and a count below 1 - but this reads the same shape, so it does not take either
/// on trust. `in_repeat` is whether `tokens` are a `repeat()`'s own tracks.
fn track_items(tokens: &[CssValue], in_repeat: bool) -> Option<Vec<TrackListItem>> {
    let mut items = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if is_delim(token, "[") {
            let mut names = Vec::new();
            index += 1;
            while index < tokens.len() && !is_delim(&tokens[index], "]") {
                names.push(Arc::from(as_string(&tokens[index])?));
                index += 1;
            }
            items.push(TrackListItem::LineNames(Arc::from(names)));
        } else if let Some(("repeat", args)) = as_function(token) {
            if in_repeat {
                return None;
            }
            let comma = args.iter().position(|arg| matches!(arg, CssValue::Comma))?;
            let count = match &args[..comma] {
                // Any count of 1 or more is valid. One past what a `u16` holds is kept at
                // `u16::MAX`, which loses nothing: layout clamps the grid to 10,000 tracks
                // (css-grid-1 §5.4) long before that.
                [CssValue::Number(count, _)] if count.fract() == 0.0 && *count >= 1.0 =>
                {
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "a whole number from 1 up, capped to the range"
                    )]
                    RepeatCount::Count(count.min(f64::from(u16::MAX)) as u16)
                }
                [word] if is_keyword(word, "auto-fill") => RepeatCount::AutoFill,
                [word] if is_keyword(word, "auto-fit") => RepeatCount::AutoFit,
                _ => return None,
            };
            items.push(TrackListItem::Repeat(
                count,
                Arc::from(track_items(&args[comma + 1..], true)?),
            ));
        } else {
            items.push(TrackListItem::Track(track_size(token)?));
        }
        index += 1;
    }
    Some(items)
}

/// `grid-template-rows` and `-columns`: empty for `none`.
fn track_list(value: &CssValue) -> Option<TrackList> {
    if is_keyword(value, "none") {
        return Some(Arc::from([]));
    }
    track_items(grid_tokens(value), false).map(Arc::from)
}

/// `grid-auto-rows` and `-columns`: empty for the initial `auto`, which is what an implicit track
/// is when nothing sizes it.
fn auto_track_list(value: &CssValue) -> Option<TrackList> {
    if is_keyword(value, "auto") {
        return Some(Arc::from([]));
    }
    track_list(value)
}

/// A `<custom-ident>` as the grid grammars use it: letters, digits, `-` and `_`, not starting with
/// a digit.
fn custom_ident(value: &CssValue) -> Option<&str> {
    as_string(value).filter(|word| {
        !word.is_empty()
            && !word.starts_with(|c: char| c.is_ascii_digit())
            && word.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    })
}

fn grid_integer(value: &CssValue) -> Option<i16> {
    let number = as_number(value)?;
    #[expect(clippy::cast_possible_truncation, reason = "checked to be a whole number in range")]
    (number.fract() == 0.0 && (f32::from(i16::MIN)..=f32::from(i16::MAX)).contains(&number)).then_some(number as i16)
}

/// `<integer> && <custom-ident>`, in either order: `2 main-end` and `main-end 2` both name the
/// second line called `main-end`. A zero index is not a line (css-grid-2 forbids it).
fn index_and_name<'a>(first: &'a CssValue, second: &'a CssValue) -> Option<(i16, &'a str)> {
    let (index, name) = match (grid_integer(first), grid_integer(second)) {
        (Some(index), None) => (index, custom_ident(second)?),
        (None, Some(index)) => (index, custom_ident(first)?),
        _ => return None,
    };
    (index != 0).then_some((index, name))
}

/// A `<grid-line>` (css-grid-2 §8.3). Anything this does not recognise is `auto`.
fn grid_line(value: &CssValue) -> GridLine {
    let tokens = grid_tokens(value);
    match tokens {
        [word] if is_keyword(word, "auto") => GridLine::Auto,
        [span, count] if is_keyword(span, "span") && grid_integer(count).is_some_and(|n| n >= 0) =>
        {
            #[expect(clippy::cast_sign_loss, reason = "checked to be non-negative")]
            GridLine::Span(grid_integer(count).unwrap_or(1) as u16)
        }
        [span, name] if is_keyword(span, "span") && custom_ident(name).is_some() => {
            GridLine::NamedSpan(Arc::from(custom_ident(name).unwrap_or_default()), 1)
        }
        // A span counts forward only, so a negative integer here is not a span at all.
        [span, first, second] if is_keyword(span, "span") => match index_and_name(first, second) {
            #[expect(clippy::cast_sign_loss, reason = "checked to be positive")]
            Some((index, name)) if index > 0 => GridLine::NamedSpan(Arc::from(name), index as u16),
            _ => GridLine::Auto,
        },
        [line] if grid_integer(line).is_some() => GridLine::Line(grid_integer(line).unwrap_or(1)),
        [first, second] => match index_and_name(first, second) {
            Some((index, name)) => GridLine::Named(Arc::from(name), index),
            None => GridLine::Auto,
        },
        // A bare identifier is a named line. `grid-area: content` names an *area*, whose implicit
        // `content-start` / `content-end` lines layout derives from `grid-template-areas`, so the
        // same placement covers both spellings.
        [name] if custom_ident(name).is_some() => GridLine::Named(Arc::from(custom_ident(name).unwrap_or_default()), 1),
        _ => GridLine::Auto,
    }
}

/// `grid-template-areas`: one quoted string per row, a cell per whitespace-separated name, a run
/// of dots for a null cell. Empty for `none`.
fn grid_areas(value: &CssValue) -> Option<GridAreas> {
    if is_keyword(value, "none") {
        return Some(Arc::from([]));
    }
    let rows: Vec<Arc<[Option<Arc<str>>]>> = grid_tokens(value)
        .iter()
        .filter_map(as_quoted_string)
        .map(|row| {
            row.split_whitespace()
                .map(|cell| (!cell.chars().all(|c| c == '.')).then(|| Arc::from(cell)))
                .collect::<Vec<_>>()
                .into()
        })
        .collect();
    Some(Arc::from(rows))
}

// ── Keyword tables ───────────────────────────────────────────────────────────

fn display_of(keyword: &str) -> Display {
    match keyword {
        "block" => Display::Block,
        "flow-root" => Display::FlowRoot,
        "contents" => Display::Contents,
        "inline" => Display::Inline,
        "inline-block" => Display::InlineBlock,
        "none" => Display::None,
        "flex" => Display::Flex,
        "inline-flex" => Display::InlineFlex,
        "grid" => Display::Grid,
        "inline-grid" => Display::InlineGrid,
        "table" => Display::Table,
        "inline-table" => Display::InlineTable,
        "table-caption" => Display::TableCaption,
        "table-cell" => Display::TableCell,
        "table-footer-group" => Display::TableFooterGroup,
        "table-header-group" => Display::TableHeaderGroup,
        "table-row" => Display::TableRow,
        "table-row-group" => Display::TableRowGroup,
        "table-column" => Display::TableColumn,
        "table-column-group" => Display::TableColumnGroup,
        // `list-item` and `ruby` among others: no box type of their own here, and a block box
        // is the closest this engine has.
        _ => Display::Block,
    }
}

/// A `display` value, in its one-keyword or its multi-keyword form.
///
/// css-display-3 §2: `<display-outside> || <display-inside>`, with `block` for an outer type left
/// out and `flow` for an inner one. Each multi-keyword value lands on the box its one-keyword
/// spelling names: `inline flow-root` is `inline-block`, `block flex` is `flex`. A `list-item`
/// adds a marker to whatever box the rest names, and has no box type of its own here.
fn display(value: &CssValue) -> Option<Display> {
    let tokens = keyword_tokens(value)?;
    if let [single] = tokens {
        return as_string(single).map(display_of);
    }
    let mut inline = false;
    let mut inside = None;
    for token in tokens {
        if is_keyword(token, "inline") {
            inline = true;
        } else if !["block", "run-in", "list-item"]
            .iter()
            .any(|outer| is_keyword(token, outer))
        {
            inside = as_string(token).map(CowUtils::cow_to_ascii_lowercase);
        }
    }
    Some(match (inline, inside.as_deref()) {
        (false, None | Some("flow")) => Display::Block,
        (true, None | Some("flow")) => Display::Inline,
        (false, Some("flow-root")) => Display::FlowRoot,
        (true, Some("flow-root")) => Display::InlineBlock,
        (false, Some("flex")) => Display::Flex,
        (true, Some("flex")) => Display::InlineFlex,
        (false, Some("grid")) => Display::Grid,
        (true, Some("grid")) => Display::InlineGrid,
        (false, Some("table")) => Display::Table,
        (true, Some("table")) => Display::InlineTable,
        // `ruby` and `math`, as in [`display_of`]: a block box is the closest this engine has.
        (_, Some(_)) => Display::Block,
    })
}

/// Whether a `display` value names `list-item`, alone or with an outer and inner type.
fn names_list_item(value: &CssValue) -> bool {
    keyword_tokens(value).is_some_and(|tokens| tokens.iter().any(|token| is_keyword(token, "list-item")))
}

/// A `list-style-type`: a name picks a counter style, a `<string>` is the marker text itself.
fn list_style_type(value: &CssValue) -> Option<ListStyleType> {
    match value {
        CssValue::QuotedString(text) => Some(ListStyleType::String(Arc::from(text.as_str()))),
        CssValue::String(name) => Some(ListStyleType::from_name(name)),
        _ => None,
    }
}

/// A `<line-style>`. The four `border-*-style` longhands share that grammar, so the top side's
/// generated enum reads all four; a test holds the four keyword lists equal.
fn border_style_of(keyword: BorderTopStyleKeyword) -> BorderStyle {
    match keyword {
        BorderTopStyleKeyword::None => BorderStyle::None,
        BorderTopStyleKeyword::Hidden => BorderStyle::Hidden,
        BorderTopStyleKeyword::Solid => BorderStyle::Solid,
        BorderTopStyleKeyword::Dashed => BorderStyle::Dashed,
        BorderTopStyleKeyword::Dotted => BorderStyle::Dotted,
        BorderTopStyleKeyword::Double => BorderStyle::Double,
        BorderTopStyleKeyword::Groove => BorderStyle::Groove,
        BorderTopStyleKeyword::Ridge => BorderStyle::Ridge,
        BorderTopStyleKeyword::Inset => BorderStyle::Inset,
        BorderTopStyleKeyword::Outset => BorderStyle::Outset,
    }
}

/// The keyword a value spells, for a property whose grammar is a plain choice of keywords.
fn keyword<K: Keyword>(value: &CssValue) -> Option<K> {
    as_string(value).and_then(K::from_ident)
}

/// An alignment value, in any of the shapes css-align-3 gives one.
///
/// `safe` and `unsafe` say what happens when the item overflows its container (§4.4), `first`
/// and `last` pick the baseline set to align by (§4.2), and `legacy` beside a position says how
/// the value inherits (§6.3). None of them changes which alignment this element gets, which is
/// all layout reads, so the keyword left over decides. `legacy` on its own is its own value.
fn align(value: &CssValue) -> Option<AlignValue> {
    let tokens = keyword_tokens(value)?;
    let modifier = |token: &&CssValue| {
        ["safe", "unsafe", "first", "last", "legacy"]
            .iter()
            .any(|word| is_keyword(token, word))
    };
    tokens
        .iter()
        .find(|token| !modifier(token))
        .or(tokens.first())
        .and_then(as_string)
        .map(align_of)
}

fn align_of(keyword: &str) -> AlignValue {
    match keyword {
        "normal" => AlignValue::Normal,
        "auto" => AlignValue::Auto,
        "stretch" => AlignValue::Stretch,
        "center" => AlignValue::Center,
        "start" => AlignValue::Start,
        "end" => AlignValue::End,
        "flex-start" => AlignValue::FlexStart,
        "flex-end" => AlignValue::FlexEnd,
        "baseline" => AlignValue::Baseline,
        "space-between" => AlignValue::SpaceBetween,
        "space-around" => AlignValue::SpaceAround,
        "space-evenly" => AlignValue::SpaceEvenly,
        "legacy" => AlignValue::Legacy,
        _ => AlignValue::Other,
    }
}

// ── The conversion ───────────────────────────────────────────────────────────

/// The initial `border-*-width` and `outline-width`: `medium`, which every browser draws as
/// 3px. It only survives where the matching style says a border is drawn at all.
const MEDIUM_BORDER_WIDTH: f32 = 3.0;

/// The `font-size` a bare generic `monospace` family defaults to.
///
/// Chrome and Firefox both do this. They keep the `medium` keyword's identity through
/// inheritance and re-evaluate it per family; this approximates that by applying the quirk only
/// where nothing in the ancestor chain ever said how big the text should be.
const MONOSPACE_DEFAULT_FONT_SIZE: f32 = 13.0;

/// Read one longhand and, when it says something, write it to a field and record that the
/// element's own cascade had a value for it.
///
/// Which property that records comes from [`ENGINE_LONGHANDS`], and whether the value may be
/// the inherited one from the longhand's own definition: an inherited property reads what the
/// element settled or what it inherits, any other only what the element settled. Neither is
/// written at the call site, so neither can be written wrong there.
///
/// `$group` names the group's accessor rather than its field, because writing is what clones a
/// shared group: a group whose properties this element never declared is never reached for
/// writing and stays the one its parent or the initial style already holds.
macro_rules! read {
    ($map:expr, $style:expr, $id:ident, $group:ident, $field:ident, $read:expr) => {{
        let id = longhand(LonghandId::$id);
        let found = if id.inherited() {
            value_or_inherited($map, id)
        } else {
            value($map, id)
        };
        if let Some(read_value) = found.and_then($read) {
            $style.$group().$field = read_value;
            let prop = prop_of(LonghandId::$id);
            debug_assert!(prop.is_some(), "{} is read but not in ENGINE_LONGHANDS", id.name());
            if let Some(prop) = prop {
                $style.declared.set(prop);
            }
        }
    }};
    // A physical side and the logical longhand for the same side; see [`side_value`].
    ($map:expr, $style:expr, $id:ident | $logical:ident, $group:ident, $field:ident, $read:expr) => {{
        if let Some(read_value) = side_value($map, LonghandId::$id, LonghandId::$logical).and_then($read) {
            $style.$group().$field = read_value;
            if let Some(prop) = prop_of(LonghandId::$id) {
                $style.declared.set(prop);
            }
        }
    }};
}

// ── Which field group each property belongs to ───────────────────────────────

const G_INHERITED: u16 = 1 << 0;
const G_BOX: u16 = 1 << 1;
const G_SIZE: u16 = 1 << 2;
const G_MARGIN: u16 = 1 << 3;
const G_PADDING: u16 = 1 << 4;
const G_BORDER: u16 = 1 << 5;
const G_OUTLINE: u16 = 1 << 6;
const G_BACKGROUND: u16 = 1 << 7;
const G_INSET: u16 = 1 << 8;
const G_FLEX: u16 = 1 << 9;
const G_GRID: u16 = 1 << 10;

/// Every longhand the typed style reads: the [`Prop`] it answers for, and the field group it
/// lives in.
///
/// This is the one place the three are paired. The group table and [`prop_of`] are built from
/// it, and [`read!`] takes only the longhand. A longhand in the wrong group is never read - the
/// group's resolver does not run for an element that touched only other groups - so a test
/// declares each one at its initial value and checks its property is recorded.
///
/// A property can have more than one longhand (`inset-block-start` and `top`, the two halves of
/// `text-wrap`), and one longhand can feed two properties (`border-spacing`).
static ENGINE_LONGHANDS: &[(LonghandId, Prop, u16)] = &[
    // inherited
    (LonghandId::FontFamily, Prop::FontFamily, G_INHERITED),
    (LonghandId::FontSize, Prop::FontSize, G_INHERITED),
    (LonghandId::Color, Prop::Color, G_INHERITED),
    (LonghandId::FontStyle, Prop::FontStyle, G_INHERITED),
    (LonghandId::FontWeight, Prop::FontWeight, G_INHERITED),
    (LonghandId::LineHeight, Prop::LineHeight, G_INHERITED),
    (LonghandId::TextAlign, Prop::TextAlign, G_INHERITED),
    (LonghandId::TextTransform, Prop::TextTransform, G_INHERITED),
    (LonghandId::WhiteSpace, Prop::WhiteSpace, G_INHERITED),
    (LonghandId::OverflowWrap, Prop::OverflowWrap, G_INHERITED),
    (LonghandId::WordWrap, Prop::OverflowWrap, G_INHERITED),
    (LonghandId::WordBreak, Prop::WordBreak, G_INHERITED),
    (LonghandId::LetterSpacing, Prop::LetterSpacing, G_INHERITED),
    (LonghandId::TabSize, Prop::TabSize, G_INHERITED),
    (LonghandId::TextIndent, Prop::TextIndent, G_INHERITED),
    (LonghandId::CaptionSide, Prop::CaptionSide, G_INHERITED),
    (LonghandId::EmptyCells, Prop::EmptyCells, G_INHERITED),
    (LonghandId::ListStyleType, Prop::ListStyleType, G_INHERITED),
    (LonghandId::ListStylePosition, Prop::ListStylePosition, G_INHERITED),
    (LonghandId::ListStyleImage, Prop::ListStyleImage, G_INHERITED),
    (LonghandId::TextShadow, Prop::TextShadow, G_INHERITED),
    (LonghandId::BorderCollapse, Prop::BorderCollapse, G_INHERITED),
    (LonghandId::Visibility, Prop::Visibility, G_INHERITED),
    (LonghandId::Fill, Prop::Fill, G_INHERITED),
    (LonghandId::Stroke, Prop::Stroke, G_INHERITED),
    (LonghandId::TextDecorationLine, Prop::TextDecorationLine, G_INHERITED),
    (LonghandId::BorderSpacing, Prop::BorderSpacingX, G_INHERITED),
    (LonghandId::BorderSpacing, Prop::BorderSpacingY, G_INHERITED),
    // box
    (LonghandId::Display, Prop::Display, G_BOX),
    (LonghandId::Position, Prop::Position, G_BOX),
    (LonghandId::Float, Prop::Float, G_BOX),
    (LonghandId::Clear, Prop::Clear, G_BOX),
    (LonghandId::BoxSizing, Prop::BoxSizing, G_BOX),
    (LonghandId::OverflowX, Prop::OverflowX, G_BOX),
    (LonghandId::OverflowY, Prop::OverflowY, G_BOX),
    (LonghandId::TextOverflow, Prop::TextOverflow, G_BOX),
    (LonghandId::ZIndex, Prop::ZIndex, G_BOX),
    (LonghandId::Opacity, Prop::Opacity, G_BOX),
    (LonghandId::MixBlendMode, Prop::MixBlendMode, G_BOX),
    (LonghandId::Resize, Prop::Resize, G_BOX),
    (LonghandId::ScrollbarWidth, Prop::ScrollbarWidth, G_BOX),
    (LonghandId::AspectRatio, Prop::AspectRatio, G_BOX),
    (LonghandId::TextWrapMode, Prop::TextWrap, G_BOX),
    (LonghandId::TextWrapStyle, Prop::TextWrap, G_BOX),
    (LonghandId::TableLayout, Prop::TableLayout, G_BOX),
    (LonghandId::ObjectFit, Prop::ObjectFit, G_BOX),
    (LonghandId::ObjectPosition, Prop::ObjectPosition, G_BOX),
    (LonghandId::Transform, Prop::Transform, G_BOX),
    (LonghandId::Translate, Prop::Translate, G_BOX),
    (LonghandId::Rotate, Prop::Rotate, G_BOX),
    (LonghandId::Scale, Prop::Scale, G_BOX),
    (LonghandId::TransformOrigin, Prop::TransformOrigin, G_BOX),
    (LonghandId::Clip, Prop::Clip, G_BOX),
    (LonghandId::ClipPath, Prop::ClipPath, G_BOX),
    (LonghandId::VerticalAlign, Prop::VerticalAlign, G_BOX),
    // size
    (LonghandId::Width, Prop::Width, G_SIZE),
    (LonghandId::Height, Prop::Height, G_SIZE),
    (LonghandId::MinWidth, Prop::MinWidth, G_SIZE),
    (LonghandId::MinHeight, Prop::MinHeight, G_SIZE),
    (LonghandId::MaxWidth, Prop::MaxWidth, G_SIZE),
    (LonghandId::MaxHeight, Prop::MaxHeight, G_SIZE),
    // margin
    (LonghandId::MarginTop, Prop::MarginTop, G_MARGIN),
    (LonghandId::MarginRight, Prop::MarginRight, G_MARGIN),
    (LonghandId::MarginBottom, Prop::MarginBottom, G_MARGIN),
    (LonghandId::MarginLeft, Prop::MarginLeft, G_MARGIN),
    (LonghandId::MarginBlockStart, Prop::MarginTop, G_MARGIN),
    (LonghandId::MarginInlineEnd, Prop::MarginRight, G_MARGIN),
    (LonghandId::MarginBlockEnd, Prop::MarginBottom, G_MARGIN),
    (LonghandId::MarginInlineStart, Prop::MarginLeft, G_MARGIN),
    // padding
    (LonghandId::PaddingTop, Prop::PaddingTop, G_PADDING),
    (LonghandId::PaddingRight, Prop::PaddingRight, G_PADDING),
    (LonghandId::PaddingBottom, Prop::PaddingBottom, G_PADDING),
    (LonghandId::PaddingLeft, Prop::PaddingLeft, G_PADDING),
    (LonghandId::PaddingBlockStart, Prop::PaddingTop, G_PADDING),
    (LonghandId::PaddingInlineEnd, Prop::PaddingRight, G_PADDING),
    (LonghandId::PaddingBlockEnd, Prop::PaddingBottom, G_PADDING),
    (LonghandId::PaddingInlineStart, Prop::PaddingLeft, G_PADDING),
    // border
    (LonghandId::BorderTopStyle, Prop::BorderTopStyle, G_BORDER),
    (LonghandId::BorderRightStyle, Prop::BorderRightStyle, G_BORDER),
    (LonghandId::BorderBottomStyle, Prop::BorderBottomStyle, G_BORDER),
    (LonghandId::BorderLeftStyle, Prop::BorderLeftStyle, G_BORDER),
    (LonghandId::BorderTopWidth, Prop::BorderTopWidth, G_BORDER),
    (LonghandId::BorderRightWidth, Prop::BorderRightWidth, G_BORDER),
    (LonghandId::BorderBottomWidth, Prop::BorderBottomWidth, G_BORDER),
    (LonghandId::BorderLeftWidth, Prop::BorderLeftWidth, G_BORDER),
    (LonghandId::BorderTopColor, Prop::BorderTopColor, G_BORDER),
    (LonghandId::BorderRightColor, Prop::BorderRightColor, G_BORDER),
    (LonghandId::BorderBottomColor, Prop::BorderBottomColor, G_BORDER),
    (LonghandId::BorderLeftColor, Prop::BorderLeftColor, G_BORDER),
    (LonghandId::BorderTopLeftRadius, Prop::BorderTopLeftRadius, G_BORDER),
    (LonghandId::BorderTopRightRadius, Prop::BorderTopRightRadius, G_BORDER),
    (
        LonghandId::BorderBottomLeftRadius,
        Prop::BorderBottomLeftRadius,
        G_BORDER,
    ),
    (
        LonghandId::BorderBottomRightRadius,
        Prop::BorderBottomRightRadius,
        G_BORDER,
    ),
    (LonghandId::BorderBlockStartStyle, Prop::BorderTopStyle, G_BORDER),
    (LonghandId::BorderInlineEndStyle, Prop::BorderRightStyle, G_BORDER),
    (LonghandId::BorderBlockEndStyle, Prop::BorderBottomStyle, G_BORDER),
    (LonghandId::BorderInlineStartStyle, Prop::BorderLeftStyle, G_BORDER),
    (LonghandId::BorderBlockStartWidth, Prop::BorderTopWidth, G_BORDER),
    (LonghandId::BorderInlineEndWidth, Prop::BorderRightWidth, G_BORDER),
    (LonghandId::BorderBlockEndWidth, Prop::BorderBottomWidth, G_BORDER),
    (LonghandId::BorderInlineStartWidth, Prop::BorderLeftWidth, G_BORDER),
    (LonghandId::BorderBlockStartColor, Prop::BorderTopColor, G_BORDER),
    (LonghandId::BorderInlineEndColor, Prop::BorderRightColor, G_BORDER),
    (LonghandId::BorderBlockEndColor, Prop::BorderBottomColor, G_BORDER),
    (LonghandId::BorderInlineStartColor, Prop::BorderLeftColor, G_BORDER),
    (LonghandId::BorderStartStartRadius, Prop::BorderTopLeftRadius, G_BORDER),
    (LonghandId::BorderStartEndRadius, Prop::BorderTopRightRadius, G_BORDER),
    (LonghandId::BorderEndStartRadius, Prop::BorderBottomLeftRadius, G_BORDER),
    (LonghandId::BorderEndEndRadius, Prop::BorderBottomRightRadius, G_BORDER),
    // outline
    (LonghandId::OutlineStyle, Prop::OutlineStyle, G_OUTLINE),
    (LonghandId::OutlineWidth, Prop::OutlineWidth, G_OUTLINE),
    (LonghandId::OutlineColor, Prop::OutlineColor, G_OUTLINE),
    (LonghandId::OutlineOffset, Prop::OutlineOffset, G_OUTLINE),
    // background
    (LonghandId::BackgroundColor, Prop::BackgroundColor, G_BACKGROUND),
    (LonghandId::BackgroundImage, Prop::BackgroundImage, G_BACKGROUND),
    (LonghandId::BackgroundSize, Prop::BackgroundImage, G_BACKGROUND),
    (LonghandId::BackgroundPositionX, Prop::BackgroundImage, G_BACKGROUND),
    (LonghandId::BackgroundPositionY, Prop::BackgroundImage, G_BACKGROUND),
    (LonghandId::BackgroundRepeat, Prop::BackgroundImage, G_BACKGROUND),
    (LonghandId::BackgroundOrigin, Prop::BackgroundImage, G_BACKGROUND),
    (LonghandId::BackgroundClip, Prop::BackgroundImage, G_BACKGROUND),
    (LonghandId::BoxShadow, Prop::BoxShadow, G_BACKGROUND),
    // inset
    (LonghandId::InsetBlockStart, Prop::InsetBlockStart, G_INSET),
    (LonghandId::Top, Prop::InsetBlockStart, G_INSET),
    (LonghandId::InsetBlockEnd, Prop::InsetBlockEnd, G_INSET),
    (LonghandId::Bottom, Prop::InsetBlockEnd, G_INSET),
    (LonghandId::InsetInlineStart, Prop::InsetInlineStart, G_INSET),
    (LonghandId::Left, Prop::InsetInlineStart, G_INSET),
    (LonghandId::InsetInlineEnd, Prop::InsetInlineEnd, G_INSET),
    (LonghandId::Right, Prop::InsetInlineEnd, G_INSET),
    // flex
    (LonghandId::FlexBasis, Prop::FlexBasis, G_FLEX),
    (LonghandId::FlexDirection, Prop::FlexDirection, G_FLEX),
    (LonghandId::FlexGrow, Prop::FlexGrow, G_FLEX),
    (LonghandId::FlexShrink, Prop::FlexShrink, G_FLEX),
    (LonghandId::FlexWrap, Prop::FlexWrap, G_FLEX),
    (LonghandId::Order, Prop::Order, G_FLEX),
    (LonghandId::RowGap, Prop::RowGap, G_FLEX),
    (LonghandId::ColumnGap, Prop::ColumnGap, G_FLEX),
    (LonghandId::AlignItems, Prop::AlignItems, G_FLEX),
    (LonghandId::AlignSelf, Prop::AlignSelf, G_FLEX),
    (LonghandId::AlignContent, Prop::AlignContent, G_FLEX),
    (LonghandId::JustifyItems, Prop::JustifyItems, G_FLEX),
    (LonghandId::JustifySelf, Prop::JustifySelf, G_FLEX),
    (LonghandId::JustifyContent, Prop::JustifyContent, G_FLEX),
    // grid
    (LonghandId::GridTemplateRows, Prop::GridTemplateRows, G_GRID),
    (LonghandId::GridTemplateColumns, Prop::GridTemplateColumns, G_GRID),
    (LonghandId::GridAutoRows, Prop::GridAutoRows, G_GRID),
    (LonghandId::GridAutoColumns, Prop::GridAutoColumns, G_GRID),
    (LonghandId::GridRowStart, Prop::GridRowStart, G_GRID),
    (LonghandId::GridRowEnd, Prop::GridRowEnd, G_GRID),
    (LonghandId::GridColumnStart, Prop::GridColumnStart, G_GRID),
    (LonghandId::GridColumnEnd, Prop::GridColumnEnd, G_GRID),
    (LonghandId::GridTemplateAreas, Prop::GridTemplateAreas, G_GRID),
    (LonghandId::GridAutoFlow, Prop::GridAutoFlow, G_GRID),
];

/// One group bitmask per [`PropertyId::index`], so asking which group a declaration can reach
/// is an array index.
fn group_table() -> &'static [u16; PROPERTY_COUNT] {
    static TABLE: LazyLock<[u16; PROPERTY_COUNT]> = LazyLock::new(|| {
        let mut table = [0u16; PROPERTY_COUNT];
        for (id, _, group) in ENGINE_LONGHANDS {
            if let Some(slot) = table.get_mut(PropertyId::Longhand(*id).index()) {
                *slot |= *group;
            }
        }
        table
    });
    &TABLE
}

/// The property a longhand answers for: the first row [`ENGINE_LONGHANDS`] gives it, or `None`
/// for a longhand the table does not list.
fn prop_of(id: LonghandId) -> Option<Prop> {
    static TABLE: LazyLock<[Option<Prop>; LONGHAND_COUNT]> = LazyLock::new(|| {
        let mut table = [None; LONGHAND_COUNT];
        for (longhand, prop, _) in ENGINE_LONGHANDS {
            if let Some(slot) = table.get_mut(PropertyId::Longhand(*longhand).index()) {
                slot.get_or_insert(*prop);
            }
        }
        table
    });
    TABLE.get(PropertyId::Longhand(id).index()).copied().flatten()
}

/// The groups this element's own cascade can have changed.
///
/// A group nothing declared is exactly the group the parent already has, or the initial one,
/// so it is not built at all. Read off the map's entries rather than by comparing values, so
/// the answer costs one pass over what the element actually declared.
///
/// An entry that carries no declaration is skipped where the property inherits: what an
/// element inherits is not something it said, and the inherited group of an element that said
/// nothing is its parent's.
fn touched_groups(map: &CssProperties) -> u16 {
    let table = group_table();
    let mut touched = 0;
    for (id, property) in map.iter_ids() {
        if property.declared.is_empty() && id.inherited() {
            continue;
        }
        touched |= table.get(id.index()).copied().unwrap_or(0);
    }
    touched
}

/// This element's [`ComputedStyle`], given its cascaded map and its parent's struct.
///
/// The parent is what every inherited property falls back to and what `currentColor` and the
/// relative `font-size` keywords are measured against, so styles resolve top-down - which is
/// the order the cascade itself runs in.
#[must_use]
pub fn computed_style(map: &CssProperties, parent: Option<&ComputedStyle>) -> ComputedStyle {
    // A text node has no map of its own, and nothing else can reach one: it takes exactly what
    // it inherits. Worth its own answer because half the nodes on a page are text.
    if map.is_empty() {
        return ComputedStyle::inherit_from(parent);
    }

    let touched = touched_groups(map);
    let mut style = ComputedStyle::inherit_from(parent);

    if touched & G_INHERITED != 0 {
        resolve_font(map, &mut style, parent);
        let font_size = style.inherited.font_size;
        resolve_inherited(map, &mut style, font_size);
        // The border colours name `currentColor`, and the colour they name only just became
        // known. Where the borders are built below they are resolved there instead.
        if touched & G_BORDER == 0 {
            style.default_border_colors();
        }
    }
    let font_size = style.inherited.font_size;

    if touched & G_BOX != 0 {
        resolve_box(map, &mut style, font_size);
    }
    if touched & G_SIZE != 0 {
        resolve_sizes(map, &mut style, font_size);
    }
    if touched & G_MARGIN != 0 {
        resolve_margin(map, &mut style, font_size);
    }
    if touched & G_PADDING != 0 {
        resolve_padding(map, &mut style, font_size);
    }
    if touched & G_BORDER != 0 {
        resolve_borders(map, &mut style, font_size);
    }
    if touched & G_OUTLINE != 0 {
        resolve_outline(map, &mut style, font_size);
    }
    if touched & G_BACKGROUND != 0 {
        resolve_background(map, &mut style, font_size);
    }
    if touched & G_INSET != 0 {
        resolve_insets(map, &mut style, font_size);
    }
    if touched & G_FLEX != 0 {
        resolve_flex(map, &mut style, font_size);
    }
    if touched & G_GRID != 0 {
        resolve_grid(map, &mut style);
    }

    style
}

/// `font-family` and `font-size`, which everything else is measured against.
fn resolve_font(map: &CssProperties, style: &mut ComputedStyle, parent: Option<&ComputedStyle>) {
    read!(map, style, FontFamily, inherited_mut, font_family, font_family);

    let parent_font_size = parent.map_or(16.0, |parent| parent.inherited.font_size);

    let Some(declared) = value_or_inherited(map, longhand(LonghandId::FontSize)) else {
        // Nothing anywhere up the chain declared a size, so the default is the family's: a bare
        // generic `monospace` gets the smaller one browsers give it, anything else 16px.
        if !style.inherited.font_size_declared_in_chain {
            let monospace = family_is_monospace(&style.inherited.font_family);
            style.inherited_mut().font_size = undeclared_font_size(monospace);
        }
        return;
    };
    style.inherited_mut().font_size_declared_in_chain = true;
    style.declared.set(Prop::FontSize);

    // The cascade has already made the keywords, the percentages and every `em` px, against
    // the parent's size. A percentage is read again on the off chance the computed stage did not
    // settle it.
    style.inherited_mut().font_size = if as_unit(declared).is_some() {
        declared.unit_to_px()
    } else if let Some(pct) = as_percentage(declared) {
        parent_font_size * pct / 100.0
    } else {
        as_number(declared).unwrap_or(16.0)
    };
}

/// The family names in order, so the font system can walk them. A list arrives flat - `DejaVu
/// Sans` is two identifier tokens - so adjacent tokens are rejoined with a space and only a
/// comma separates one family from the next. A quoted name is given without its quotes, the
/// same as an unquoted one: the font system does not tell them apart.
fn font_family(value: &CssValue) -> Option<Arc<str>> {
    let family = |value| as_string(value).or_else(|| as_quoted_string(value));
    if let Some(single) = family(value) {
        return Some(Arc::from(single));
    }
    let list = as_list(value)?;
    let mut names = String::new();
    let mut need_space = false;
    for item in list {
        if matches!(item, CssValue::Comma) {
            names.push_str(", ");
            need_space = false;
            continue;
        }
        let Some(name) = family(item) else { continue };
        if need_space {
            names.push(' ');
        }
        names.push_str(name);
        need_space = true;
    }
    (!names.is_empty()).then(|| Arc::from(names.as_str()))
}

/// Whether a computed `font-family` value names the bare generic `monospace` first.
pub(crate) fn names_monospace_first(value: &CssValue) -> bool {
    font_family(value).is_some_and(|family| family_is_monospace(&family))
}

/// The `font-size` of an element when nothing up its chain declared one.
pub(crate) fn undeclared_font_size(monospace: bool) -> f32 {
    if monospace {
        MONOSPACE_DEFAULT_FONT_SIZE
    } else {
        16.0
    }
}

/// Whether the first family named is the bare generic `monospace`.
fn family_is_monospace(family: &str) -> bool {
    family
        .split(',')
        .next()
        .is_some_and(|first| first.trim().eq_ignore_ascii_case("monospace"))
}

fn resolve_inherited(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    read!(map, style, Color, inherited_mut, color, color);

    // `oblique` can carry its angle (`oblique 10deg`), which the typed style has no room for.
    read!(map, style, FontStyle, inherited_mut, font_style, |value| match value {
        CssValue::List(items) => items.first().and_then(as_string),
        single => as_string(single),
    }
    .map(|keyword| match keyword {
        "italic" => FontStyle::Italic,
        "oblique" => FontStyle::Oblique,
        _ => FontStyle::Normal,
    }));

    read!(map, style, FontWeight, inherited_mut, font_weight, |value| {
        if let Some(number) = as_number(value) {
            return Some(FontWeight::Number(number));
        }
        as_string(value).map(|keyword| match keyword {
            "bold" => FontWeight::Bold,
            "bolder" => FontWeight::Bolder,
            "lighter" => FontWeight::Lighter,
            _ => FontWeight::Normal,
        })
    });

    // A percentage `line-height` is a fraction of the element's own font-size, which is exactly
    // what an `em` means here, so both land as pixels. A unitless number stays a number: it
    // inherits as a multiplier rather than as the length it happens to be worth here.
    read!(map, style, LineHeight, inherited_mut, line_height, |value| {
        if as_unit(value).is_some() {
            return Some(LineHeight::Px(value.unit_to_px()));
        }
        if let Some(pct) = as_percentage(value) {
            return Some(LineHeight::Px(font_size * pct / 100.0));
        }
        if let Some(number) = as_number(value) {
            return Some(LineHeight::Number(number));
        }
        // `normal`, and anything else that is not a length: the font metrics decide.
        as_string(value).map(|_| LineHeight::Normal)
    });

    // The two keywords that are defined by the parent's value read it here, while the style still
    // holds what it inherited. `match-parent` computes to the parent's value (CSS Text 3 §6.1),
    // and `-internal-center` is the HTML rendering section's `<th>` rule: centre, but only where
    // the parent left `text-align` at its initial value.
    let parent_align = style.inherited.text_align;
    read!(map, style, TextAlign, inherited_mut, text_align, |value| as_string(
        value
    )
    .and_then(TextAlignKeyword::from_ident)
    .map(|keyword| match keyword {
        TextAlignKeyword::Left => TextAlign::Left,
        TextAlignKeyword::Right => TextAlign::Right,
        TextAlignKeyword::Center => TextAlign::Center,
        TextAlignKeyword::Justify => TextAlign::Justify,
        // `justify-all` also justifies the last line (css-text-3 §7.1); the line boxes know only
        // one justification, and `justify` is the nearer of the two.
        TextAlignKeyword::JustifyAll => TextAlign::Justify,
        TextAlignKeyword::Start => TextAlign::Start,
        TextAlignKeyword::End => TextAlign::End,
        TextAlignKeyword::MatchParent | TextAlignKeyword::WebkitMatchParent => parent_align,
        TextAlignKeyword::InternalCenter if parent_align == TextAlign::Start => TextAlign::Center,
        TextAlignKeyword::InternalCenter => parent_align,
        TextAlignKeyword::WebkitLeft => TextAlign::WebkitLeft,
        TextAlignKeyword::WebkitRight => TextAlign::WebkitRight,
        TextAlignKeyword::WebkitCenter => TextAlign::WebkitCenter,
    }));

    // `none | [ capitalize | uppercase | lowercase ] || full-width || full-size-kana`: the case
    // keyword decides, wherever it is written. The other two do nothing here.
    read!(map, style, TextTransform, inherited_mut, text_transform, |value| {
        let tokens = keyword_tokens(value)?;
        Some(
            tokens
                .iter()
                .find_map(|token| match as_string(token)?.cow_to_ascii_lowercase().as_ref() {
                    "uppercase" => Some(TextTransform::Uppercase),
                    "lowercase" => Some(TextTransform::Lowercase),
                    "capitalize" => Some(TextTransform::Capitalize),
                    _ => None,
                })
                .unwrap_or(TextTransform::None),
        )
    });

    resolve_text_decoration(map, style, font_size);

    read!(map, style, WhiteSpace, inherited_mut, white_space, |value| as_string(
        value
    )
    .and_then(WhiteSpaceKeyword::from_ident)
    .map(|keyword| match keyword {
        WhiteSpaceKeyword::Normal => WhiteSpace::Normal,
        WhiteSpaceKeyword::Pre => WhiteSpace::Pre,
        WhiteSpaceKeyword::Nowrap => WhiteSpace::NoWrap,
        WhiteSpaceKeyword::PreWrap => WhiteSpace::PreWrap,
        WhiteSpaceKeyword::PreLine => WhiteSpace::PreLine,
        WhiteSpaceKeyword::BreakSpaces => WhiteSpace::BreakSpaces,
    }));

    resolve_overflow_wrap(map, style);

    read!(map, style, WordBreak, inherited_mut, word_break, |value| keyword(value)
        .map(|keyword| match keyword {
            WordBreakKeyword::Normal => WordBreak::Normal,
            WordBreakKeyword::KeepAll => WordBreak::KeepAll,
            WordBreakKeyword::BreakAll => WordBreak::BreakAll,
            WordBreakKeyword::BreakWord => WordBreak::BreakWord,
        }));

    read!(map, style, LetterSpacing, inherited_mut, letter_spacing, |value| Some(
        match length_percentage(value, font_size) {
            Some(length) => LetterSpacing::Length(length),
            None => LetterSpacing::Normal,
        }
    ));

    read!(
        map,
        style,
        TabSize,
        inherited_mut,
        tab_size,
        |value| match as_unit(value) {
            Some(_) => Some(TabSize::Length(value.unit_to_px())),
            None => as_number(value).map(TabSize::Spaces),
        }
    );

    read!(map, style, TextIndent, inherited_mut, text_indent, |value| text_indent(
        value, font_size
    ));

    read!(map, style, CaptionSide, inherited_mut, caption_side, |value| as_string(
        value
    )
    .and_then(CaptionSideKeyword::from_ident)
    .map(|keyword| match keyword {
        CaptionSideKeyword::Top => CaptionSide::Top,
        CaptionSideKeyword::Bottom => CaptionSide::Bottom,
    }));

    read!(map, style, EmptyCells, inherited_mut, empty_cells, |value| as_string(
        value
    )
    .and_then(EmptyCellsKeyword::from_ident)
    .map(|keyword| match keyword {
        EmptyCellsKeyword::Show => EmptyCells::Show,
        EmptyCellsKeyword::Hide => EmptyCells::Hide,
    }));

    read!(map, style, ListStyleType, inherited_mut, list_style_type, |value| {
        list_style_type(value)
    });

    read!(
        map,
        style,
        ListStylePosition,
        inherited_mut,
        list_style_position,
        |value| {
            keyword(value).map(|keyword| match keyword {
                ListStylePositionKeyword::Inside => ListStylePosition::Inside,
                ListStylePositionKeyword::Outside => ListStylePosition::Outside,
            })
        }
    );

    // `none`, a gradient and an empty `url()` all leave the item without a marker image.
    read!(map, style, ListStyleImage, inherited_mut, list_style_image, |value| {
        Some(first_url(value).filter(|url| !url.is_empty()).map(Arc::from))
    });

    let current = style.inherited.color;
    read!(
        map,
        style,
        TextShadow,
        inherited_mut,
        text_shadows,
        move |value: &CssValue| { text_shadows(value, current, font_size) }
    );

    read!(map, style, BorderCollapse, inherited_mut, border_collapse, |value| {
        keyword(value).map(|keyword| match keyword {
            BorderCollapseKeyword::Collapse => BorderCollapse::Collapse,
            BorderCollapseKeyword::Separate => BorderCollapse::Separate,
        })
    });

    read!(map, style, Visibility, inherited_mut, visibility, |value| {
        keyword(value).map(|keyword| match keyword {
            VisibilityKeyword::Visible => Visibility::Visible,
            VisibilityKeyword::Hidden => Visibility::Hidden,
            VisibilityKeyword::ForceHidden => Visibility::ForceHidden,
            VisibilityKeyword::Collapse => Visibility::Collapse,
        })
    });
    read!(map, style, Fill, inherited_mut, fill, paint);
    read!(map, style, Stroke, inherited_mut, stroke, paint);
    // Inside a `force-hidden` box a descendant that says `visible` computes to `visible` but
    // still does not render; the flag carries that down, since the value cannot.
    if style.inherited.visibility == Visibility::ForceHidden && !style.inherited.force_hidden_in_chain {
        style.inherited_mut().force_hidden_in_chain = true;
    }

    resolve_border_spacing(map, style, font_size);
}

/// `text-decoration-line`, from the longhand the `text-decoration` shorthand expands to.
///
/// A `text-decoration` that names no line resets the longhand to its initial `none`, which is a
/// declaration like any other: it takes the underline away (`a { text-decoration: red }` is not
/// underlined).
///
/// The element that sets the lines is the decorating box, and its colour, thickness and underline
/// offset are the ones the lines are drawn with, in its descendants too (css-text-decor-4 §2.3,
/// §2.4, §2.8). So they are read here, against its own `color` and font size, and inherited with
/// the lines.
fn resolve_text_decoration(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    let Some(property) = map.get_id(longhand(LonghandId::TextDecorationLine)) else {
        return;
    };
    let mut line = TextDecorationLine::NONE;
    let mut read = |keyword: &str| match keyword {
        "underline" => line.underline = true,
        "line-through" => line.line_through = true,
        _ => {}
    };
    match &property.computed {
        CssValue::String(keyword) => read(keyword),
        CssValue::List(values) => values.iter().filter_map(as_string).for_each(read),
        _ => {}
    }
    let current = style.inherited.color;
    let color = value(map, longhand(LonghandId::TextDecorationColor))
        .and_then(|value| used_color(value, current))
        .unwrap_or(current);
    // A line is never thinner than nothing; a negative length (or `calc()`) would otherwise
    // move a line-through, which grows from its centre.
    let thickness = value(map, longhand(LonghandId::TextDecorationThickness))
        .and_then(|value| decoration_length(value, font_size))
        .map(|thickness| thickness.max(0.0));
    let offset = value_or_inherited(map, longhand(LonghandId::TextUnderlineOffset))
        .and_then(|value| decoration_length(value, font_size));

    let inherited = style.inherited_mut();
    inherited.text_decoration_line = line;
    inherited.text_decoration_color = color;
    inherited.text_decoration_thickness = thickness;
    inherited.text_underline_offset = offset;
    style.declared.set(Prop::TextDecorationLine);
}

/// A `text-decoration-thickness` or `text-underline-offset` in px, a percentage being of the font
/// size. `None` for the keywords (`auto`, `from-font`), which leave it to the font.
///
/// A length past [`MAX_DECORATION_PX`] either way is clamped to it (css-values-4 §10.12).
#[expect(clippy::cast_possible_truncation, reason = "style values are carried at f32")]
fn decoration_length(value: &CssValue, font_size: f32) -> Option<f32> {
    if as_string(value).is_some() {
        return None;
    }
    length_percentage(value, font_size)
        .map(|length| gosub_interface::used::length(length, f64::from(font_size)) as f32)
        .filter(|px| !px.is_nan())
        .map(|px| px.clamp(-MAX_DECORATION_PX, MAX_DECORATION_PX))
}

/// The largest decoration thickness or underline offset, in px. The painters and the tiler add
/// these to page positions and take them away again; up to here an f32 holds every whole px, so
/// a line, its shadow and the text keep their places. Far past it a box built around a line came
/// out empty or infinite, and took the text or its shadow with it.
const MAX_DECORATION_PX: f32 = 16_777_216.0;

/// `border-spacing` is one declaration feeding two axes: one length applies to both, two are
/// horizontal then vertical (CSS 2 §17.6.1).
fn resolve_border_spacing(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    let Some(declared) = value_or_inherited(map, longhand(LonghandId::BorderSpacing)) else {
        return;
    };
    let (x, y) = if let Some(list) = as_list(declared) {
        let lengths: Vec<f32> = list.iter().filter_map(|item| length_px(item, font_size)).collect();
        match lengths.as_slice() {
            [x, y, ..] => (Some(*x), Some(*y)),
            [both] => (Some(*both), None),
            [] => (None, None),
        }
    } else {
        (length_px(declared, font_size), None)
    };
    if let Some(x) = x {
        style.inherited_mut().border_spacing_x = x;
        style.declared.set(Prop::BorderSpacingX);
    }
    // A single length applies to both axes; with two, the second is the vertical one.
    if let Some(y) = y.or(x) {
        style.inherited_mut().border_spacing_y = y;
        style.declared.set(Prop::BorderSpacingY);
    }
}

fn resolve_box(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    read!(map, style, Display, box_mut, display, display);
    // `list-item` is one more keyword of the same value, which `display` reads past; a box can
    // only lose it to a later `display`, so it is written only where it differs.
    if let Some(value) = value(map, longhand(LonghandId::Display)) {
        let list_item = names_list_item(value);
        if style.box_group.list_item != list_item {
            style.box_mut().list_item = list_item;
        }
    }

    read!(map, style, Position, box_mut, position, |value| as_string(value).map(
        |keyword| match keyword {
            "relative" => Position::Relative,
            "absolute" => Position::Absolute,
            "fixed" => Position::Fixed,
            "sticky" => Position::Sticky,
            _ => Position::Static,
        }
    ));

    read!(map, style, Float, box_mut, float, |value| {
        as_string(value).map(|keyword| match keyword {
            "left" => Float::Left,
            "right" => Float::Right,
            _ => Float::None,
        })
    });

    read!(map, style, Clear, box_mut, clear, |value| {
        keyword(value).map(|keyword| match keyword {
            // The logical sides are the physical ones in the horizontal, left-to-right writing
            // mode the engine lays out in (css-logical-1 §2.2).
            ClearKeyword::Left | ClearKeyword::InlineStart => Clear::Left,
            ClearKeyword::Right | ClearKeyword::InlineEnd => Clear::Right,
            ClearKeyword::Both | ClearKeyword::BothInline => Clear::Both,
            // The block-axis values clear page floats (css-page-floats-3), which the engine does
            // not lay out, so there is nothing for them to clear.
            ClearKeyword::None
            | ClearKeyword::BlockStart
            | ClearKeyword::BlockEnd
            | ClearKeyword::Top
            | ClearKeyword::Bottom
            | ClearKeyword::BothBlock => Clear::None,
        })
    });

    read!(map, style, BoxSizing, box_mut, box_sizing, |value| keyword(value).map(
        |keyword| match keyword {
            BoxSizingKeyword::BorderBox => BoxSizing::BorderBox,
            BoxSizingKeyword::ContentBox => BoxSizing::ContentBox,
        }
    ));

    // `overflow-x` and `overflow-y` share one grammar, so one enum reads both.
    read!(map, style, OverflowX, box_mut, overflow_x, |value| keyword(value)
        .map(overflow_of));
    read!(map, style, OverflowY, box_mut, overflow_y, |value| keyword(value)
        .map(overflow_of));

    read!(map, style, TextOverflow, box_mut, text_overflow, |value| keyword(value)
        .map(|keyword| match keyword {
            TextOverflowKeyword::Clip => TextOverflow::Clip,
            TextOverflowKeyword::Ellipsis => TextOverflow::Ellipsis,
        }));

    read!(map, style, ZIndex, box_mut, z_index, |value| {
        if let Some(number) = as_number(value) {
            return Some(ZIndex::Index(number));
        }
        as_string(value).map(|_| ZIndex::Auto)
    });

    read!(map, style, Opacity, box_mut, opacity, as_number);

    read!(map, style, MixBlendMode, box_mut, mix_blend_mode, |value| as_string(
        value
    )
    .map(Arc::from));

    read!(map, style, Resize, box_mut, resize, |value| {
        as_string(value).map(Arc::from)
    });

    read!(map, style, ScrollbarWidth, box_mut, scrollbar_width, |value| as_number(
        value
    )
    .map(Some));

    read!(map, style, AspectRatio, box_mut, aspect_ratio, aspect_ratio);

    // `text-wrap` is a shorthand for these two (css-text-4 §5.1); one field holds both, since a
    // line that does not wrap has no style of wrapping.
    let mode = value(map, longhand(LonghandId::TextWrapMode)).and_then(keyword::<TextWrapModeKeyword>);
    let wrap_style = value(map, longhand(LonghandId::TextWrapStyle)).and_then(keyword::<TextWrapStyleKeyword>);
    if mode.is_some() || wrap_style.is_some() {
        style.box_mut().text_wrap = match (mode, wrap_style) {
            (Some(TextWrapModeKeyword::Nowrap), _) => TextWrap::NoWrap,
            (_, Some(TextWrapStyleKeyword::Balance)) => TextWrap::Balance,
            (_, Some(TextWrapStyleKeyword::Pretty)) => TextWrap::Pretty,
            (_, Some(TextWrapStyleKeyword::Stable)) => TextWrap::Stable,
            (Some(TextWrapModeKeyword::Wrap) | None, Some(TextWrapStyleKeyword::Auto) | None) => TextWrap::Wrap,
        };
        style.declared.set(Prop::TextWrap);
    }

    read!(map, style, TableLayout, box_mut, table_layout, |value| keyword(value)
        .map(|keyword| match keyword {
            TableLayoutKeyword::Fixed => TableLayout::Fixed,
            TableLayoutKeyword::Auto => TableLayout::Auto,
        }));

    read!(map, style, ObjectFit, box_mut, object_fit, |value| keyword(value).map(
        |keyword| match keyword {
            ObjectFitKeyword::Fill => ObjectFit::Fill,
            ObjectFitKeyword::Contain => ObjectFit::Contain,
            ObjectFitKeyword::Cover => ObjectFit::Cover,
            ObjectFitKeyword::None => ObjectFit::None,
            ObjectFitKeyword::ScaleDown => ObjectFit::ScaleDown,
        }
    ));

    read!(map, style, ObjectPosition, box_mut, object_position, |value| position(
        value, font_size
    ));

    read!(map, style, Transform, box_mut, transform, |value| transform_list(
        value, font_size
    ));
    read!(map, style, Translate, box_mut, translate, |value| translate_property(
        value, font_size
    ));
    read!(map, style, Rotate, box_mut, rotate, rotate_property);
    read!(map, style, Scale, box_mut, scale, scale_property);
    read!(map, style, TransformOrigin, box_mut, transform_origin, |value| {
        transform_origin(value, font_size)
    });

    read!(map, style, Clip, box_mut, clip, |value| Some(clip_rect(
        value, font_size
    )));
    read!(map, style, ClipPath, box_mut, clip_path, |value| Some(clip_inset(
        value, font_size
    )));

    // `[ first | last ] || <'alignment-baseline'> || <'baseline-shift'>`: which baseline set to
    // use is nothing this engine distinguishes, so the keyword beside it decides. The style holds
    // one keyword, and a shift (`baseline top`) moves the box further than the baseline it shifts
    // from, so a shift wins over an alignment baseline in either order.
    read!(map, style, VerticalAlign, box_mut, vertical_align, |value| {
        let tokens = keyword_tokens(value)?;
        let shift = |token: &&CssValue| ["sub", "super", "top", "bottom"].iter().any(|k| is_keyword(token, k));
        tokens
            .iter()
            .find(shift)
            .or_else(|| {
                tokens
                    .iter()
                    .find(|token| !is_keyword(token, "first") && !is_keyword(token, "last"))
            })
            .or(tokens.first())
            .and_then(as_string)
    }
    .map(|keyword| match keyword {
        "baseline" => VerticalAlign::Baseline,
        "sub" => VerticalAlign::Sub,
        "super" => VerticalAlign::Super,
        "text-top" => VerticalAlign::TextTop,
        "text-bottom" => VerticalAlign::TextBottom,
        "middle" => VerticalAlign::Middle,
        "top" => VerticalAlign::Top,
        "bottom" => VerticalAlign::Bottom,
        // A keyword this engine does not act on.
        _ => VerticalAlign::Other,
    }));
}

fn overflow_of(keyword: OverflowXKeyword) -> Overflow {
    match keyword {
        OverflowXKeyword::Visible => Overflow::Visible,
        OverflowXKeyword::Hidden => Overflow::Hidden,
        OverflowXKeyword::Clip => Overflow::Clip,
        OverflowXKeyword::Scroll => Overflow::Scroll,
        OverflowXKeyword::Auto => Overflow::Auto,
    }
}

fn resolve_sizes(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    let lpa = |value: &CssValue| Some(length_percentage_auto(value, font_size));

    read!(map, style, Width, size_mut, width, lpa);
    read!(map, style, Height, size_mut, height, lpa);
    read!(map, style, MinWidth, size_mut, min_width, lpa);
    read!(map, style, MinHeight, size_mut, min_height, lpa);
    read!(map, style, MaxWidth, size_mut, max_width, lpa);
    read!(map, style, MaxHeight, size_mut, max_height, lpa);
}

fn resolve_margin(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    let lpa = |value: &CssValue| Some(length_percentage_auto(value, font_size));

    read!(map, style, MarginTop | MarginBlockStart, margin_mut, top, lpa);
    read!(map, style, MarginRight | MarginInlineEnd, margin_mut, right, lpa);
    read!(map, style, MarginBottom | MarginBlockEnd, margin_mut, bottom, lpa);
    read!(map, style, MarginLeft | MarginInlineStart, margin_mut, left, lpa);
}

fn resolve_padding(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    let lp = |value: &CssValue| length_percentage(value, font_size);

    read!(map, style, PaddingTop | PaddingBlockStart, padding_mut, top, lp);
    read!(map, style, PaddingRight | PaddingInlineEnd, padding_mut, right, lp);
    read!(map, style, PaddingBottom | PaddingBlockEnd, padding_mut, bottom, lp);
    read!(map, style, PaddingLeft | PaddingInlineStart, padding_mut, left, lp);
}

fn resolve_borders(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    let bstyle = |value: &CssValue| keyword(value).map(border_style_of);
    read!(
        map,
        style,
        BorderTopStyle | BorderBlockStartStyle,
        border_mut,
        top_style,
        bstyle
    );
    read!(
        map,
        style,
        BorderRightStyle | BorderInlineEndStyle,
        border_mut,
        right_style,
        bstyle
    );
    read!(
        map,
        style,
        BorderBottomStyle | BorderBlockEndStyle,
        border_mut,
        bottom_style,
        bstyle
    );
    read!(
        map,
        style,
        BorderLeftStyle | BorderInlineStartStyle,
        border_mut,
        left_style,
        bstyle
    );

    // The declared width, before the style has its say. `medium` is the initial value, and it
    // is what an element with a style but no width of its own gets.
    let [top, right, bottom, left] = [
        (
            LonghandId::BorderTopWidth,
            LonghandId::BorderBlockStartWidth,
            Prop::BorderTopWidth,
        ),
        (
            LonghandId::BorderRightWidth,
            LonghandId::BorderInlineEndWidth,
            Prop::BorderRightWidth,
        ),
        (
            LonghandId::BorderBottomWidth,
            LonghandId::BorderBlockEndWidth,
            Prop::BorderBottomWidth,
        ),
        (
            LonghandId::BorderLeftWidth,
            LonghandId::BorderInlineStartWidth,
            Prop::BorderLeftWidth,
        ),
    ]
    .map(|(physical, logical, prop)| {
        let declared = side_value(map, physical, logical);
        if declared.is_some() {
            style.declared.set(prop);
        }
        declared
            .and_then(|value| length_px(value, font_size))
            .unwrap_or(MEDIUM_BORDER_WIDTH)
    });
    // A border whose style is `none` or `hidden` is zero wide whatever was declared
    // (css-backgrounds-3 §4.3), so layout and paint cannot disagree about the box.
    let width_or_zero = |visible: bool, width: f32| if visible { width } else { 0.0 };
    style.border_mut().top_width = width_or_zero(style.border.top_style.is_visible(), top);
    style.border_mut().right_width = width_or_zero(style.border.right_style.is_visible(), right);
    style.border_mut().bottom_width = width_or_zero(style.border.bottom_style.is_visible(), bottom);
    style.border_mut().left_width = width_or_zero(style.border.left_style.is_visible(), left);

    // `currentColor` is the initial value of every border colour, so an undeclared one renders
    // in the element's own text colour: `td { border: solid; color: blue }` draws blue borders.
    let current = style.inherited.color;
    style.border_mut().top_color = current;
    style.border_mut().right_color = current;
    style.border_mut().bottom_color = current;
    style.border_mut().left_color = current;
    let border_color = move |value: &CssValue| used_color(value, current);
    read!(
        map,
        style,
        BorderTopColor | BorderBlockStartColor,
        border_mut,
        top_color,
        border_color
    );
    read!(
        map,
        style,
        BorderRightColor | BorderInlineEndColor,
        border_mut,
        right_color,
        border_color
    );
    read!(
        map,
        style,
        BorderBottomColor | BorderBlockEndColor,
        border_mut,
        bottom_color,
        border_color
    );
    read!(
        map,
        style,
        BorderLeftColor | BorderInlineStartColor,
        border_mut,
        left_color,
        border_color
    );

    let lp = |value: &CssValue| length_percentage(value, font_size);
    read!(
        map,
        style,
        BorderTopLeftRadius | BorderStartStartRadius,
        border_mut,
        top_left_radius,
        lp
    );
    read!(
        map,
        style,
        BorderTopRightRadius | BorderStartEndRadius,
        border_mut,
        top_right_radius,
        lp
    );
    read!(
        map,
        style,
        BorderBottomLeftRadius | BorderEndStartRadius,
        border_mut,
        bottom_left_radius,
        lp
    );
    read!(
        map,
        style,
        BorderBottomRightRadius | BorderEndEndRadius,
        border_mut,
        bottom_right_radius,
        lp
    );
}

fn resolve_outline(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    read!(map, style, OutlineStyle, outline_mut, style, |value| keyword(value)
        .map(|keyword| match keyword {
            // `auto`, the user-agent focus ring, paints as a solid line.
            OutlineStyleKeyword::Auto | OutlineStyleKeyword::Solid => BorderStyle::Solid,
            OutlineStyleKeyword::None => BorderStyle::None,
            OutlineStyleKeyword::Dotted => BorderStyle::Dotted,
            OutlineStyleKeyword::Dashed => BorderStyle::Dashed,
            OutlineStyleKeyword::Double => BorderStyle::Double,
            OutlineStyleKeyword::Groove => BorderStyle::Groove,
            OutlineStyleKeyword::Ridge => BorderStyle::Ridge,
            OutlineStyleKeyword::Inset => BorderStyle::Inset,
            OutlineStyleKeyword::Outset => BorderStyle::Outset,
        }));

    let declared_width = value(map, longhand(LonghandId::OutlineWidth));
    if declared_width.is_some() {
        style.declared.set(Prop::OutlineWidth);
    }
    let width = declared_width
        .and_then(|value| length_px(value, font_size))
        .unwrap_or(MEDIUM_BORDER_WIDTH);
    style.outline_mut().width = if style.outline.style.is_visible() { width } else { 0.0 };

    // Unlike the border colours, an undeclared `outline-color` has always been plain black
    // here. Only the keywords follow the text colour: `currentColor`, and the `auto` that is
    // the property's real initial value.
    let current = style.inherited.color;
    read!(map, style, OutlineColor, outline_mut, color, move |value: &CssValue| {
        if as_string(value).is_some_and(|k| k.eq_ignore_ascii_case("auto")) {
            return Some(current);
        }
        used_color(value, current)
    });

    read!(map, style, OutlineOffset, outline_mut, offset, |value| length_px(
        value, font_size
    ));
}

fn resolve_background(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    let current = style.inherited.color;
    read!(
        map,
        style,
        BackgroundColor,
        background_mut,
        color,
        move |value: &CssValue| used_color(value, current)
    );
    // Seven longhands make one list of layers, so they are read together. A size or a position
    // with no image to apply to sets nothing, but it is still something the element declared.
    // The colour's clip comes from the same lists.
    let layer_longhands = [
        LonghandId::BackgroundImage,
        LonghandId::BackgroundSize,
        LonghandId::BackgroundPositionX,
        LonghandId::BackgroundPositionY,
        LonghandId::BackgroundRepeat,
        LonghandId::BackgroundOrigin,
        LonghandId::BackgroundClip,
    ];
    if layer_longhands.iter().any(|id| value(map, longhand(*id)).is_some()) {
        if let Some(layers) = background_layers(map, current, font_size) {
            style.background_mut().layers = layers;
        }
        let clip = background_color_clip(map);
        if style.background.clip != clip {
            style.background_mut().clip = clip;
        }
        style.declared.set(Prop::BackgroundImage);
    }
    read!(
        map,
        style,
        BoxShadow,
        background_mut,
        shadows,
        move |value: &CssValue| { box_shadows(value, current, font_size) }
    );
}

/// `text-indent`: one `<length-percentage>` with `hanging` and `each-line` in any order around it.
fn text_indent(value: &CssValue, font_size: f32) -> Option<TextIndent> {
    let mut indent = TextIndent::ZERO;
    let mut length = None;
    for token in as_list(value).unwrap_or(std::slice::from_ref(value)) {
        if is_keyword(token, "hanging") {
            indent.hanging = true;
        } else if is_keyword(token, "each-line") {
            indent.each_line = true;
        } else {
            length = Some(length_percentage(token, font_size)?);
        }
    }
    indent.length = length?;
    Some(indent)
}

/// A `box-shadow` list, or `None` when it is not one. `none` is the empty list.
///
/// The grammar has already checked each shadow, so this only sorts its parts: `inset`, two to
/// four lengths in order, and at most one colour, which is `currentColor` when left out
/// (css-backgrounds-3 §7.1). A shadow that is fully transparent is dropped: Tailwind sets
/// `0 0 #0000` in the slots of the shadows an element does not use, on every element that uses
/// any.
fn box_shadows(value: &CssValue, current: Color, font_size: f32) -> Option<Arc<[BoxShadow]>> {
    if as_string(value).is_some_and(|keyword| keyword.eq_ignore_ascii_case("none")) {
        return Some(Arc::new([]));
    }
    let tokens = as_list(value)?;
    let mut shadows = Vec::new();
    for shadow in tokens.split(|token| matches!(token, CssValue::Comma)) {
        let mut inset = false;
        let mut lengths = Vec::with_capacity(4);
        let mut color = None;
        for token in shadow {
            if as_string(token).is_some_and(|keyword| keyword.eq_ignore_ascii_case("inset")) {
                inset = true;
            } else if let Some(px) = length_px(token, font_size) {
                lengths.push(px);
            } else {
                color = Some(used_color(token, current)?);
            }
        }
        let [offset_x, offset_y, rest @ ..] = lengths.as_slice() else {
            return None;
        };
        let shadow = BoxShadow {
            inset,
            offset_x: *offset_x,
            offset_y: *offset_y,
            blur: rest.first().copied().unwrap_or(0.0).max(0.0),
            spread: rest.get(1).copied().unwrap_or(0.0),
            color: color.unwrap_or(current),
        };
        if shadow.color.a > 0 {
            shadows.push(shadow);
        }
    }
    Some(shadows.into())
}

/// A `text-shadow` list (css-text-decor-3 §4), or `None` when it is not one. `none` is the empty
/// list.
///
/// Each shadow is two or three lengths and at most one colour, `currentColor` when left out. A
/// bare `currentcolor` stays unresolved, as the property inherits; a colour function built on it
/// is settled against this element's `color`. A shadow that is fully transparent is dropped.
fn text_shadows(value: &CssValue, current: Color, font_size: f32) -> Option<Arc<[TextShadow]>> {
    if is_keyword(value, "none") {
        return Some(Arc::new([]));
    }
    let tokens = as_list(value)?;
    let mut shadows = Vec::new();
    for shadow in tokens.split(|token| matches!(token, CssValue::Comma)) {
        let mut lengths = Vec::with_capacity(3);
        let mut color = None;
        for token in shadow {
            if let Some(px) = length_px(token, font_size) {
                lengths.push(px);
            } else if is_keyword(token, "currentcolor") {
                color = None;
            } else {
                color = Some(used_color(token, current)?);
            }
        }
        let [offset_x, offset_y, rest @ ..] = lengths.as_slice() else {
            return None;
        };
        if rest.len() > 1 {
            return None;
        }
        let shadow = TextShadow {
            offset_x: *offset_x,
            offset_y: *offset_y,
            blur: rest.first().copied().unwrap_or(0.0).max(0.0),
            color,
        };
        if shadow.color.is_none_or(|color| color.a > 0) {
            shadows.push(shadow);
        }
    }
    Some(shadows.into())
}

/// `overflow-wrap`, from whichever of it and its legacy name `word-wrap` was declared the stronger
/// (css-text-3 §5.5: the two are one property). An element that declares neither keeps what it
/// inherited, which the style already holds, so neither name's inherited value is read here.
fn resolve_overflow_wrap(map: &CssProperties, style: &mut ComputedStyle) {
    let strongest = |id| {
        map.get_id(longhand(id))
            .and_then(|property| property.declared.iter().max())
    };
    let winner = match (strongest(LonghandId::OverflowWrap), strongest(LonghandId::WordWrap)) {
        (Some(modern), Some(legacy)) if legacy > modern => LonghandId::WordWrap,
        (None, Some(_)) => LonghandId::WordWrap,
        (Some(_), _) => LonghandId::OverflowWrap,
        (None, None) => return,
    };
    // The two names share one grammar, so one enum reads both.
    let Some(wrap) = value(map, longhand(winner)).and_then(keyword) else {
        return;
    };
    style.inherited_mut().overflow_wrap = match wrap {
        OverflowWrapKeyword::Normal => OverflowWrap::Normal,
        OverflowWrapKeyword::BreakWord => OverflowWrap::BreakWord,
        OverflowWrapKeyword::Anywhere => OverflowWrap::Anywhere,
    };
    style.declared.set(Prop::OverflowWrap);
}

/// The insets, from whichever of the logical and the physical name won the cascade.
///
/// Pages write `top`/`right`/`bottom`/`left`; the pipeline models the insets logically. The
/// aliasing is exact in the horizontal-tb, ltr writing mode this engine assumes.
fn resolve_insets(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    let sides = [
        (
            LonghandId::InsetBlockStart,
            LonghandId::Top,
            Prop::InsetBlockStart,
            0usize,
        ),
        (LonghandId::InsetBlockEnd, LonghandId::Bottom, Prop::InsetBlockEnd, 1),
        (
            LonghandId::InsetInlineStart,
            LonghandId::Left,
            Prop::InsetInlineStart,
            2,
        ),
        (LonghandId::InsetInlineEnd, LonghandId::Right, Prop::InsetInlineEnd, 3),
    ];
    for (logical, physical, prop, slot) in sides {
        let Some(declared) = side_value(map, physical, logical) else {
            continue;
        };
        let resolved = length_percentage_auto(declared, font_size);
        match slot {
            0 => style.inset_mut().block_start = resolved,
            1 => style.inset_mut().block_end = resolved,
            2 => style.inset_mut().inline_start = resolved,
            _ => style.inset_mut().inline_end = resolved,
        }
        style.declared.set(prop);
    }
}

fn resolve_flex(map: &CssProperties, style: &mut ComputedStyle, font_size: f32) {
    read!(map, style, FlexBasis, flex_mut, basis, |value| Some(
        length_percentage_auto(value, font_size)
    ));

    read!(map, style, FlexDirection, flex_mut, direction, |value| keyword(value)
        .map(|keyword| match keyword {
            FlexDirectionKeyword::Row => FlexDirection::Row,
            FlexDirectionKeyword::RowReverse => FlexDirection::RowReverse,
            FlexDirectionKeyword::Column => FlexDirection::Column,
            FlexDirectionKeyword::ColumnReverse => FlexDirection::ColumnReverse,
        }));

    read!(map, style, FlexGrow, flex_mut, grow, as_number);
    read!(map, style, FlexShrink, flex_mut, shrink, as_number);
    read!(map, style, Order, flex_mut, order, as_integer);

    // `nowrap | [ wrap | wrap-reverse ] || balance`. `balance` (css-flexbox-2) evens out the lines
    // of a container that wraps, which layout does not do, but it only means anything on one that
    // wraps: on its own it is `wrap`.
    read!(map, style, FlexWrap, flex_mut, wrap, |value| {
        let tokens = keyword_tokens(value)?;
        if tokens.iter().any(|token| is_keyword(token, "wrap-reverse")) {
            Some(FlexWrap::WrapReverse)
        } else if tokens
            .iter()
            .any(|token| is_keyword(token, "wrap") || is_keyword(token, "balance"))
        {
            Some(FlexWrap::Wrap)
        } else {
            Some(FlexWrap::NoWrap)
        }
    });

    // `normal` is 0 in flex and grid layout, which is all that reads these, so it is left to the
    // initial value rather than mapped.
    read!(map, style, RowGap, flex_mut, row_gap, |value| {
        length_percentage(value, font_size)
    });
    read!(map, style, ColumnGap, flex_mut, column_gap, |value| length_percentage(
        value, font_size
    ));

    read!(map, style, AlignItems, flex_mut, align_items, align);
    read!(map, style, AlignSelf, flex_mut, align_self, align);
    read!(map, style, AlignContent, flex_mut, align_content, align);
    read!(map, style, JustifyItems, flex_mut, justify_items, align);
    read!(map, style, JustifySelf, flex_mut, justify_self, align);
    read!(map, style, JustifyContent, flex_mut, justify_content, align);
}

fn resolve_grid(map: &CssProperties, style: &mut ComputedStyle) {
    read!(map, style, GridTemplateRows, grid_mut, template_rows, track_list);
    read!(map, style, GridTemplateColumns, grid_mut, template_columns, track_list);
    read!(map, style, GridAutoRows, grid_mut, auto_rows, auto_track_list);
    read!(map, style, GridAutoColumns, grid_mut, auto_columns, auto_track_list);

    let line = |value: &CssValue| Some(grid_line(value));
    read!(map, style, GridRowStart, grid_mut, row_start, line);
    read!(map, style, GridRowEnd, grid_mut, row_end, line);
    read!(map, style, GridColumnStart, grid_mut, column_start, line);
    read!(map, style, GridColumnEnd, grid_mut, column_end, line);

    read!(map, style, GridTemplateAreas, grid_mut, template_areas, grid_areas);

    // `[ row | column ] || dense`, with `row` where the direction is left out.
    read!(map, style, GridAutoFlow, grid_mut, auto_flow, |value| {
        let tokens = keyword_tokens(value)?;
        let column = tokens.iter().any(|token| is_keyword(token, "column"));
        let dense = tokens.iter().any(|token| is_keyword(token, "dense"));
        Some(match (column, dense) {
            (false, false) => GridAutoFlow::Row,
            (true, false) => GridAutoFlow::Column,
            (false, true) => GridAutoFlow::RowDense,
            (true, true) => GridAutoFlow::ColumnDense,
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matcher::styling::{no_location, CssProperty, DeclarationProperty};
    use crate::stylesheet::Specificity;
    use gosub_interface::css3::CssOrigin;

    /// A property map holding exactly these declarations, computed the way the cascade computes
    /// one. `font_size_basis` is what an `em` in them resolves against, as the cascade sets it.
    fn map_with(declarations: &[(&str, CssValue)], font_size_basis: f32) -> CssProperties {
        let mut map = CssProperties::new();
        for (name, value) in declarations {
            let id = PropertyId::from_name(name).expect("a property the tests name");
            let mut property = CssProperty::new(id);
            property.declared.push(DeclarationProperty {
                value: std::sync::Arc::new(value.clone()),
                origin: CssOrigin::Author,
                important: false,
                location: no_location(),
                url_base: false,
                specificity: Specificity::new(0, 0, 1),
                shadow_depth: 0,
                order: 0,
                layer: None,
                attached: false,
            });
            map.insert_id(id, property);
        }
        map.font_size_px = font_size_basis;
        for (_, property) in map.iter_ids_mut() {
            property.font_size_basis = font_size_basis;
            property.root_font_size_basis = font_size_basis;
            property.mark_dirty();
            property.compute_value();
        }
        map
    }

    fn map(declarations: &[(&str, CssValue)]) -> CssProperties {
        map_with(declarations, 16.0)
    }

    /// The cascaded map for a declaration block written as CSS, the way a stylesheet produces
    /// one: parsed, validated and expanded, with later declarations winning. This is the helper
    /// for anything a shorthand's expansion decides.
    fn map_of(css: &str) -> CssProperties {
        let config = gosub_shared::config::ParserConfig {
            ignore_errors: true,
            ..Default::default()
        };
        let sheet = crate::Css3::parse_str(&format!("a {{ {css} }}"), config, CssOrigin::Author, "test")
            .expect("the test stylesheet parses");
        let mut map = CssProperties::new();
        let mut order = 0;
        for expanded in sheet.rules[0].expanded() {
            let crate::matcher::expansion::ExpandedDeclaration::Resolved { entries, important } = expanded else {
                continue;
            };
            for (id, value) in entries {
                order += 1;
                if map.get_id(*id).is_none() {
                    map.insert_id(*id, CssProperty::new(*id));
                }
                let property = map.get_id_mut(*id).expect("just inserted");
                property.declared.push(DeclarationProperty {
                    value: std::sync::Arc::clone(value),
                    origin: CssOrigin::Author,
                    important: *important,
                    location: no_location(),
                    url_base: false,
                    specificity: Specificity::new(0, 0, 1),
                    shadow_depth: 0,
                    order,
                    layer: None,
                    attached: false,
                });
            }
        }
        for (_, property) in map.iter_ids_mut() {
            property.font_size_basis = 16.0;
            property.root_font_size_basis = 16.0;
            property.mark_dirty();
            property.compute_value();
        }
        map
    }

    fn style_of(css: &str) -> ComputedStyle {
        computed_style(&map_of(css), None)
    }

    /// `aspect-ratio` keeps whether a natural ratio wins, and a degenerate ratio is `auto`.
    #[test]
    fn aspect_ratio_reads_auto_and_the_ratio() {
        let ratio = |css: &str| style_of(&format!("aspect-ratio: {css}")).box_group.aspect_ratio;
        assert_eq!(ratio("2"), AspectRatio::Ratio(2.0));
        assert_eq!(ratio("16 / 8"), AspectRatio::Ratio(2.0));
        assert_eq!(ratio("auto 80 / 40"), AspectRatio::AutoRatio(2.0));
        assert_eq!(ratio("80 / 40 auto"), AspectRatio::AutoRatio(2.0));
        assert_eq!(ratio("auto"), AspectRatio::Auto);
        assert_eq!(ratio("0 / 1"), AspectRatio::Auto);
        assert_eq!(ratio("auto 1 / 0"), AspectRatio::Auto);
    }

    /// `text-indent` keeps a percentage for layout, turns `em` into px, and reads the two keywords
    /// on either side of the length.
    #[test]
    fn text_indent_reads_the_length_and_its_keywords() {
        let indent = |css: &str| style_of(&format!("text-indent: {css}")).inherited.text_indent;
        let of = |length, hanging, each_line| TextIndent {
            length,
            hanging,
            each_line,
        };
        assert_eq!(indent("30px"), of(LengthPercentage::Px(30.0), false, false));
        assert_eq!(indent("2em"), of(LengthPercentage::Px(32.0), false, false));
        assert_eq!(indent("-1.5em"), of(LengthPercentage::Px(-24.0), false, false));
        assert_eq!(indent("10%"), of(LengthPercentage::Percent(10.0), false, false));
        assert_eq!(indent("0"), TextIndent::ZERO);
        assert_eq!(indent("5px hanging"), of(LengthPercentage::Px(5.0), true, false));
        assert_eq!(indent("each-line 5px"), of(LengthPercentage::Px(5.0), false, true));
        assert_eq!(
            indent("hanging 5px each-line"),
            of(LengthPercentage::Px(5.0), true, true)
        );
        assert_eq!(style_of("color: red").inherited.text_indent, TextIndent::ZERO);
    }

    /// `list-item` gives the box a marker on top of the box the rest of `display` names.
    #[test]
    fn list_item_is_read_beside_the_box_type() {
        let of = |css| {
            let style = style_of(css);
            (style.box_group.display, style.box_group.list_item)
        };
        assert_eq!(of("display: list-item"), (Display::Block, true));
        assert_eq!(of("display: inline list-item"), (Display::Inline, true));
        assert_eq!(of("display: list-item flow-root"), (Display::FlowRoot, true));
        assert_eq!(of("display: block"), (Display::Block, false));
        assert_eq!(of("display: list-item; display: flex"), (Display::Flex, false));
    }

    /// `word-wrap` is the legacy name of `overflow-wrap`: whichever of the two is declared later
    /// wins, and an element that declares neither keeps what it inherits.
    #[test]
    fn overflow_wrap_and_word_wrap_are_one_property() {
        let wrap = |css| style_of(css).inherited.overflow_wrap;
        assert_eq!(wrap(""), OverflowWrap::Normal);
        assert_eq!(wrap("overflow-wrap: break-word"), OverflowWrap::BreakWord);
        assert_eq!(wrap("word-wrap: break-word"), OverflowWrap::BreakWord);
        assert_eq!(wrap("overflow-wrap: anywhere"), OverflowWrap::Anywhere);
        assert_eq!(wrap("overflow-wrap: anywhere; word-wrap: normal"), OverflowWrap::Normal);
        assert_eq!(
            wrap("word-wrap: normal; overflow-wrap: anywhere"),
            OverflowWrap::Anywhere
        );

        let parent = style_of("word-wrap: break-word");
        let child = computed_style(&map_of("color: red"), Some(&parent));
        assert_eq!(child.inherited.overflow_wrap, OverflowWrap::BreakWord);
        let child = computed_style(&map_of("overflow-wrap: normal"), Some(&parent));
        assert_eq!(child.inherited.overflow_wrap, OverflowWrap::Normal);
    }

    #[test]
    fn word_break_and_text_overflow_are_read() {
        let word_break = |css| style_of(css).inherited.word_break;
        assert_eq!(word_break(""), WordBreak::Normal);
        assert_eq!(word_break("word-break: break-all"), WordBreak::BreakAll);
        assert_eq!(word_break("word-break: keep-all"), WordBreak::KeepAll);
        assert_eq!(word_break("word-break: break-word"), WordBreak::BreakWord);

        let overflow = |css| style_of(css).box_group.text_overflow;
        assert_eq!(overflow(""), TextOverflow::Clip);
        assert_eq!(overflow("text-overflow: ellipsis"), TextOverflow::Ellipsis);
        // The two-value form is css-overflow-4's; the grammar here is level 3's, which drops it.
        assert_eq!(overflow("text-overflow: clip ellipsis"), TextOverflow::Clip);
        // `text-overflow` does not inherit.
        let parent = style_of("text-overflow: ellipsis");
        let child = computed_style(&map_of("color: red"), Some(&parent));
        assert_eq!(child.box_group.text_overflow, TextOverflow::Clip);
    }

    #[test]
    fn list_style_reads_type_and_position() {
        let of = |css| {
            let style = style_of(css);
            (
                style.inherited.list_style_type.clone(),
                style.inherited.list_style_position,
            )
        };
        assert_eq!(of(""), (ListStyleType::Disc, ListStylePosition::Outside));
        assert_eq!(
            of("list-style-type: upper-roman; list-style-position: inside"),
            (ListStyleType::UpperRoman, ListStylePosition::Inside)
        );
        assert_eq!(of("list-style: square inside").0, ListStyleType::Square);
        assert_eq!(of("list-style: none").0, ListStyleType::None);
        assert_eq!(of("list-style-type: lower-latin").0, ListStyleType::LowerAlpha);
        assert_eq!(
            of("list-style-type: \"-> \"").0,
            ListStyleType::String(Arc::from("-> "))
        );
        assert_eq!(
            of("list-style-type: \"\u{2605}\"").0,
            ListStyleType::String(Arc::from("\u{2605}"))
        );
        // A counter style the engine does not define counts in decimal.
        assert_eq!(of("list-style-type: hiragana").0, ListStyleType::Decimal);

        // Both inherit, so a nested list keeps the outer list's marker until it says otherwise.
        let parent = style_of("list-style: lower-alpha inside");
        let child = computed_style(&map_of("color: red"), Some(&parent));
        assert_eq!(child.inherited.list_style_type, ListStyleType::LowerAlpha);
        assert_eq!(child.inherited.list_style_position, ListStylePosition::Inside);
    }

    /// A quoted string is the marker text whatever it spells, and a name is a counter style.
    #[test]
    fn a_list_style_string_is_text_even_when_it_spells_a_name() {
        let of = |css| style_of(css).inherited.list_style_type.clone();
        assert_eq!(
            of("list-style-type: \"disc\""),
            ListStyleType::String(Arc::from("disc"))
        );
        assert_eq!(of("list-style: \"none\""), ListStyleType::String(Arc::from("none")));
        assert_eq!(of("list-style-type: disc"), ListStyleType::Disc);
        assert_eq!(of("list-style-type: \"\""), ListStyleType::String(Arc::from("")));
    }

    /// The rows of `grid-template-areas` come from the strings, through the longhand and through
    /// both shorthands. A quote inside a row is no cell (css-grid-2 §7.3), so it is not
    /// stripped and read as the name it encloses: the declaration is invalid.
    #[test]
    fn grid_areas_are_read_from_the_strings() {
        let name = |name: &str| Some(Arc::from(name));
        let areas = |css| style_of(css).grid.template_areas.clone();
        let longhand = areas("grid-template-areas: \"a a\" '. c'");
        assert_eq!(&*longhand[0], [name("a"), name("a")]);
        assert_eq!(&*longhand[1], [None, name("c")]);
        for css in [
            "grid-template: \"a a\" 40px '. c' / 1fr 2fr",
            "grid: \"a a\" 40px '. c' / 1fr 2fr",
        ] {
            assert_eq!(areas(css), longhand, "{css}");
        }
        assert!(areas("grid-template-areas: \"'a'\"").is_empty());
    }

    /// A line name before the rows does not make `grid-template` the areas form: there is no
    /// string in it.
    #[test]
    fn grid_template_with_line_names_and_no_strings_is_the_track_form() {
        let style = style_of("grid-template: [top] 100px / 1fr");
        assert!(style.grid.template_areas.is_empty());
        assert_eq!(style.grid.template_rows.len(), 2, "{:?}", style.grid.template_rows);
        assert_eq!(style.grid.template_columns.len(), 1);
    }

    /// A quoted family name reaches the font system as the name, without its quotes, the same
    /// as an unquoted one.
    #[test]
    fn a_quoted_family_name_is_the_name() {
        let family = |css| style_of(css).inherited.font_family.clone();
        assert_eq!(&*family("font-family: \"Foo Bar\", serif"), "Foo Bar, serif");
        assert_eq!(&*family("font-family: Foo Bar, serif"), "Foo Bar, serif");
        assert_eq!(&*family("font-family: 'Foo'"), "Foo");
        assert_eq!(&*family("font: 12px \"Foo Bar\", serif"), "Foo Bar, serif");
    }

    #[test]
    fn list_style_image_reads_the_url() {
        let image = |css| style_of(css).inherited.list_style_image.clone();
        assert_eq!(image(""), None);
        assert_eq!(image("list-style-image: url(dot.png)"), Some(Arc::from("dot.png")));
        assert_eq!(image("list-style-image: url(\"dot.png\")"), Some(Arc::from("dot.png")));
        assert_eq!(image("list-style-image: none"), None);
        assert_eq!(
            image("list-style: square url(dot.png) inside"),
            Some(Arc::from("dot.png"))
        );
        assert_eq!(image("list-style-image: url(dot.png); list-style: none"), None);
        assert_eq!(image("list-style-image: url(\"\")"), None);
        assert_eq!(
            image("list-style-image: url(\"'dot.png'\")"),
            Some(Arc::from("'dot.png'"))
        );
        assert_eq!(
            image("list-style-image: url('\"dot.png\"')"),
            Some(Arc::from("\"dot.png\""))
        );
        // No marker draws a gradient yet: the item keeps its `list-style-type` marker.
        assert_eq!(image("list-style-image: linear-gradient(red, blue)"), None);

        // It inherits, and `none` on a nested list takes it away again.
        let parent = style_of("list-style-image: url(dot.png)");
        let child = computed_style(&map_of("color: red"), Some(&parent));
        assert_eq!(child.inherited.list_style_image, Some(Arc::from("dot.png")));
        let child = computed_style(&map_of("list-style-image: none"), Some(&parent));
        assert_eq!(child.inherited.list_style_image, None);
    }

    #[test]
    fn text_shadow_reads_every_shadow_in_order() {
        let shadows = |css: &str| style_of(css).inherited.text_shadows.clone();
        let shadow = |offset_x, offset_y, blur, color| TextShadow {
            offset_x,
            offset_y,
            blur,
            color,
        };
        assert!(shadows("").is_empty());
        assert!(shadows("text-shadow: none").is_empty());
        assert_eq!(
            &*shadows("text-shadow: 1px 2px red, -3px -4px 5px rgb(0 0 255 / 40%), 6px 7px"),
            &[
                shadow(1.0, 2.0, 0.0, Some(Color::rgba(255, 0, 0, 255))),
                shadow(-3.0, -4.0, 5.0, Some(Color::rgba(0, 0, 255, 102))),
                shadow(6.0, 7.0, 0.0, None),
            ]
        );
        // The colour may come first; `currentcolor` stays unresolved.
        assert_eq!(
            &*shadows("text-shadow: red 1px 2px, currentcolor 3px 4px"),
            &[
                shadow(1.0, 2.0, 0.0, Some(Color::rgba(255, 0, 0, 255))),
                shadow(3.0, 4.0, 0.0, None),
            ]
        );
        // A colour function on `currentcolor` is settled against this element's colour.
        assert_eq!(
            &*shadows("color: blue; text-shadow: 1px 1px color-mix(in srgb, currentcolor, currentcolor)"),
            &[shadow(1.0, 1.0, 0.0, Some(Color::rgba(0, 0, 255, 255)))]
        );
        // A transparent shadow paints nothing and is dropped.
        assert!(shadows("text-shadow: 1px 1px transparent").is_empty());

        // It inherits, `currentcolor` and all, and `none` takes it away again.
        let parent = style_of("color: red; text-shadow: 1px 1px");
        let child = computed_style(&map_of("color: blue"), Some(&parent));
        assert_eq!(&*child.inherited.text_shadows, &[shadow(1.0, 1.0, 0.0, None)]);
        let child = computed_style(&map_of("text-shadow: none"), Some(&parent));
        assert!(child.inherited.text_shadows.is_empty());
    }

    /// The typed style reads the longhands a shorthand expands to, so the later declaration wins
    /// whichever of the two it is written as.
    #[test]
    fn a_longhand_after_its_shorthand_wins() {
        let underline = TextDecorationLine {
            underline: true,
            line_through: false,
        };
        assert_eq!(
            style_of("text-decoration: underline").inherited.text_decoration_line,
            underline
        );
        // The user-agent `a` rule against an author override, in one block.
        assert_eq!(
            style_of("text-decoration: underline; text-decoration-line: none")
                .inherited
                .text_decoration_line,
            TextDecorationLine::NONE
        );
        // A shorthand naming no line resets it, so this is not underlined either.
        let red = style_of("text-decoration: red");
        assert_eq!(red.inherited.text_decoration_line, TextDecorationLine::NONE);
        assert!(red.has(Prop::TextDecorationLine));
        assert_eq!(
            style_of("text-decoration: underline line-through")
                .inherited
                .text_decoration_line,
            TextDecorationLine {
                underline: true,
                line_through: true,
            }
        );

        let red = Color::rgba(255, 0, 0, 255);
        let blue = Color::rgba(0, 0, 255, 255);
        assert_eq!(
            style_of("background: red; background-color: blue").background.color,
            blue
        );
        assert_eq!(
            style_of("background-color: blue; background: red").background.color,
            red
        );
        let layers = style_of("background: url(a.png), linear-gradient(red, blue) green");
        assert_eq!(layers.background.color, Color::rgba(0, 128, 0, 255));
        assert_eq!(layers.background.first_url().map(|(url, _)| url), Some("a.png"));
    }

    /// A CSS-wide keyword on a shorthand reaches every longhand (css-cascade-5 §7.3), so the
    /// cascade resolves each of them - and a later shorthand `inherit` beats an earlier longhand.
    #[test]
    fn a_css_wide_keyword_on_a_shorthand_sets_its_longhands() {
        let declared = |css: &str, name: &str| {
            let map = map_of(css);
            let id = PropertyId::from_name(name).expect("a longhand");
            map.get_id(id)
                .and_then(|property| property.declared.last().map(|d| (*d.value).clone()))
        };
        let inherit = Some(CssValue::String("inherit".to_string()));
        assert_eq!(
            declared(
                "text-decoration-line: underline; text-decoration: inherit",
                "text-decoration-line"
            ),
            inherit
        );
        for name in ["margin-top", "margin-right", "margin-bottom", "margin-left"] {
            assert_eq!(declared("margin: inherit", name), inherit, "{name}");
        }
        // Through a nested shorthand as well: `border` holds `border-top`, which holds these.
        assert_eq!(
            declared("border: initial", "border-top-width"),
            Some(CssValue::String("initial".to_string()))
        );
    }

    /// A system colour is a colour like any other: it can be the origin of a relative colour
    /// and a colour in a mix, and a deprecated one takes the value css-color-4 §6.3 maps it to.
    #[test]
    fn system_colours_resolve_everywhere_a_colour_does() {
        let face = Color::rgba(240, 240, 240, 255);
        assert_eq!(style_of("color: ButtonShadow").inherited.color, face);
        assert_eq!(
            style_of("background-color: rgb(from ButtonFace r g b)")
                .background
                .color,
            face
        );
        assert_eq!(
            style_of("background-color: color-mix(in srgb, ButtonShadow, black)")
                .background
                .color,
            Color::rgba(120, 120, 120, 255)
        );
        assert_eq!(
            style_of("color: GrayText").inherited.color,
            Color::rgba(128, 128, 128, 255)
        );
    }

    /// `initial` is the property's initial value even where that is `none` or left to the UA,
    /// so it resets an inherited property instead of keeping what the parent had.
    #[test]
    fn initial_resets_an_inherited_property() {
        let parent = style_of("text-transform: uppercase; font-family: monospace");
        let child = computed_style(&map_of("text-transform: initial; font-family: initial"), Some(&parent));
        assert_eq!(child.inherited.text_transform, TextTransform::None);
        assert_eq!(&*child.inherited.font_family, "serif");
    }

    /// Every property the typed style records has a row in [`ENGINE_LONGHANDS`], and no
    /// longhand is in two groups.
    #[test]
    fn the_property_table_covers_every_prop_once() {
        for prop in Prop::ALL {
            assert!(
                ENGINE_LONGHANDS.iter().any(|(_, row, _)| row == prop),
                "{prop:?} has no row in ENGINE_LONGHANDS"
            );
        }
        for (id, _, group) in ENGINE_LONGHANDS {
            assert!(
                ENGINE_LONGHANDS
                    .iter()
                    .all(|(other, _, other_group)| other != id || other_group == group),
                "{} is in two groups",
                id.name()
            );
        }
    }

    /// Declaring each longhand in the table records its property. A longhand listed in the
    /// wrong group fails here: the group's resolver never runs for an element that touched only
    /// that longhand, so the value is silently not read.
    #[test]
    fn every_listed_longhand_is_read() {
        // Where the initial value is one the reader deliberately leaves to the default (`normal`
        // gaps, no image), a value it does record.
        let samples = [
            ("row-gap", "1px"),
            ("column-gap", "1px"),
            ("background-image", "url(a.png)"),
            ("aspect-ratio", "2"),
        ];
        // Read, but never recorded, whatever is declared. Each is a bug in its reader.
        let known_unread = [
            // The reader takes a number, which `auto | thin | none` never is: the field is always
            // unset.
            "scrollbar-width",
        ];
        let mut unread = Vec::new();
        for (id, prop, _) in ENGINE_LONGHANDS {
            if known_unread.contains(&id.name()) {
                continue;
            }
            let value = samples
                .iter()
                .find(|(name, _)| *name == id.name())
                .map_or("initial", |(_, value)| value);
            let style = style_of(&format!("{}: {value}", id.name()));
            if !style.has(*prop) {
                unread.push(format!("{} -> {prop:?}", id.name()));
            }
        }
        assert!(unread.is_empty(), "declared but not recorded:\n{}", unread.join("\n"));
    }

    /// One generated enum reads the four `border-*-style` longhands and both `overflow-*`, which
    /// is only right while their grammars agree.
    #[test]
    fn longhands_read_through_one_enum_share_its_keywords() {
        use crate::matcher::keywords::{
            BorderBottomStyleKeyword, BorderLeftStyleKeyword, BorderRightStyleKeyword, OverflowYKeyword,
        };
        fn names<K: Keyword>() -> Vec<&'static str> {
            K::ALL.iter().map(|keyword| keyword.name()).collect()
        }
        let top = names::<BorderTopStyleKeyword>();
        assert_eq!(names::<BorderRightStyleKeyword>(), top);
        assert_eq!(names::<BorderBottomStyleKeyword>(), top);
        assert_eq!(names::<BorderLeftStyleKeyword>(), top);
        assert_eq!(names::<OverflowYKeyword>(), names::<OverflowXKeyword>());
    }

    /// The logical `clear` values are the physical sides in the left-to-right, horizontal writing
    /// mode the engine lays out in, and `justify-all` justifies.
    #[test]
    fn logical_and_newer_keywords_mean_what_they_say() {
        assert_eq!(style_of("clear: inline-start").box_group.clear, Clear::Left);
        assert_eq!(style_of("clear: inline-end").box_group.clear, Clear::Right);
        assert_eq!(style_of("clear: both-inline").box_group.clear, Clear::Both);
        assert_eq!(
            style_of("text-align: justify-all").inherited.text_align,
            TextAlign::Justify
        );
    }

    /// A linear `calc()` is carried as a length plus a percentage; anything else is left unset.
    #[test]
    fn a_linear_calc_is_a_length_and_a_percentage() {
        let calc = |px, percent| LengthPercentageAuto::Calc { px, percent };
        assert_eq!(style_of("width: calc(100% - 20px)").size.width, calc(-20.0, 100.0));
        assert_eq!(style_of("width: calc(50% - 1rem)").size.width, calc(-16.0, 50.0));
        assert_eq!(style_of("width: calc(-5vw + 50%)").size.width, calc(-64.0, 50.0));
        assert_eq!(
            style_of("padding-left: calc(10% + 4px)").padding.left,
            LengthPercentage::Calc { px: 4.0, percent: 10.0 }
        );
        // A vendor-prefixed spelling is the same function.
        assert_eq!(style_of("width: -moz-calc(50% + 10px)").size.width, calc(10.0, 50.0));
        assert_eq!(
            style_of("width: -webkit-calc(10px + 2px)").size.width,
            LengthPercentageAuto::Px(12.0)
        );
        // A calc that reduces to one term is that term.
        assert_eq!(
            style_of("width: calc(10px + 2rem)").size.width,
            LengthPercentageAuto::Px(42.0)
        );
        assert_eq!(
            style_of("width: calc(50%)").size.width,
            LengthPercentageAuto::Percent(50.0)
        );
        // Not a sum: it needs the basis before it is a length at all, and reads as `auto`, the
        // value every non-length in a size slot has always had.
        assert_eq!(
            style_of("width: min(100%, 600px)").size.width,
            LengthPercentageAuto::Auto
        );
        // Resolved against a basis, as layout resolves a percentage.
        assert_eq!(
            gosub_interface::used::length_auto(calc(-20.0, 100.0), 300.0),
            Some(280.0)
        );
    }

    #[test]
    fn text_wrap_is_read_from_its_two_longhands() {
        assert_eq!(style_of("text-wrap-mode: nowrap").box_group.text_wrap, TextWrap::NoWrap);
        assert_eq!(style_of("text-wrap: balance").box_group.text_wrap, TextWrap::Balance);
        assert_eq!(
            style_of("text-wrap: nowrap balance").box_group.text_wrap,
            TextWrap::NoWrap
        );
        assert_eq!(style_of("text-wrap: wrap").box_group.text_wrap, TextWrap::Wrap);
    }

    /// `gap` and the `place-*` shorthands copy an omitted second value from the first
    /// (css-align-3 §5.5, §6.2, §6.3, §8.3), and each axis can be set on its own.
    #[test]
    fn the_second_axis_copies_the_first_when_omitted() {
        let gaps = |css: &str| {
            let style = style_of(css);
            (style.flex.row_gap, style.flex.column_gap)
        };
        let px = LengthPercentage::Px;
        assert_eq!(gaps("gap: 5px"), (px(5.0), px(5.0)));
        assert_eq!(gaps("gap: 10px 20px"), (px(10.0), px(20.0)));
        assert_eq!(gaps("column-gap: 12px"), (px(0.0), px(12.0)));
        assert_eq!(gaps("gap: 4px; row-gap: 9px"), (px(9.0), px(4.0)));

        let items = style_of("place-items: center");
        assert_eq!(
            (items.flex.align_items, items.flex.justify_items),
            (AlignValue::Center, AlignValue::Center)
        );
        let content = style_of("place-content: space-between");
        assert_eq!(
            (content.flex.align_content, content.flex.justify_content),
            (AlignValue::SpaceBetween, AlignValue::SpaceBetween)
        );
        let baseline = style_of("place-content: baseline");
        assert_eq!(
            (baseline.flex.align_content, baseline.flex.justify_content),
            (AlignValue::Baseline, AlignValue::Start)
        );
        let own = style_of("place-self: end");
        assert_eq!(
            (own.flex.align_self, own.flex.justify_self),
            (AlignValue::End, AlignValue::End)
        );
    }

    /// A value of several keywords arrives as a list, and is read like its one-keyword spelling.
    #[test]
    fn multi_keyword_values_are_read() {
        let display = |css| style_of(css).box_group.display;
        assert_eq!(display("display: block flow"), Display::Block);
        assert_eq!(display("display: inline flow"), Display::Inline);
        assert_eq!(display("display: inline flow-root"), Display::InlineBlock);
        assert_eq!(display("display: block flex"), Display::Flex);
        assert_eq!(display("display: inline grid"), Display::InlineGrid);
        assert_eq!(display("display: inline table"), Display::InlineTable);
        assert_eq!(display("display: inline list-item"), Display::Inline);
        assert_eq!(display("display: list-item flow-root"), Display::FlowRoot);

        let flow = |css| style_of(css).grid.auto_flow;
        assert_eq!(flow("grid-auto-flow: column dense"), GridAutoFlow::ColumnDense);
        assert_eq!(flow("grid-auto-flow: dense row"), GridAutoFlow::RowDense);
        assert_eq!(flow("grid-auto-flow: dense"), GridAutoFlow::RowDense);

        assert_eq!(
            style_of("align-items: safe center").flex.align_items,
            AlignValue::Center
        );
        assert_eq!(
            style_of("align-items: last baseline").flex.align_items,
            AlignValue::Baseline
        );
        assert_eq!(
            style_of("justify-content: unsafe end").flex.justify_content,
            AlignValue::End
        );
        assert_eq!(
            style_of("justify-items: legacy center").flex.justify_items,
            AlignValue::Center
        );
        assert_eq!(style_of("justify-items: legacy").flex.justify_items, AlignValue::Legacy);

        assert_eq!(
            style_of("flex-wrap: wrap-reverse balance").flex.wrap,
            FlexWrap::WrapReverse
        );
        assert_eq!(style_of("flex-wrap: balance").flex.wrap, FlexWrap::Wrap);
        assert_eq!(
            style_of("text-transform: full-width uppercase")
                .inherited
                .text_transform,
            TextTransform::Uppercase
        );
        assert_eq!(
            style_of("font-style: oblique 10deg").inherited.font_style,
            FontStyle::Oblique
        );
        assert_eq!(
            style_of("vertical-align: first middle").box_group.vertical_align,
            VerticalAlign::Middle
        );
        assert_eq!(
            style_of("vertical-align: baseline top").box_group.vertical_align,
            VerticalAlign::Top
        );
        assert_eq!(
            style_of("vertical-align: top baseline").box_group.vertical_align,
            VerticalAlign::Top
        );
        assert_eq!(
            style_of("vertical-align: middle super").box_group.vertical_align,
            VerticalAlign::Super
        );
    }

    /// The grid shorthands arrive as their four lines, in source order: a later `grid-row` after
    /// `grid-area` now moves the item, which the layouter's own shorthand reader could not do.
    #[test]
    fn grid_placement_is_read_from_the_four_lines() {
        let lines = |css: &str| {
            let style = style_of(css);
            let grid = &style.grid;
            [
                grid.row_start.clone(),
                grid.row_end.clone(),
                grid.column_start.clone(),
                grid.column_end.clone(),
            ]
        };
        let named = |name: &str, index| GridLine::Named(Arc::from(name), index);
        let content = named("content", 1);
        assert_eq!(
            lines("grid-area: content"),
            [content.clone(), content.clone(), content.clone(), content.clone()]
        );
        assert_eq!(
            lines("grid-area: 2 / 1 / 4 / 3"),
            [
                GridLine::Line(2),
                GridLine::Line(4),
                GridLine::Line(1),
                GridLine::Line(3)
            ]
        );
        assert_eq!(
            lines("grid-row: span 2"),
            [GridLine::Span(2), GridLine::Auto, GridLine::Auto, GridLine::Auto]
        );
        assert_eq!(
            lines("grid-area: content; grid-row: 2"),
            [GridLine::Line(2), GridLine::Auto, content.clone(), content]
        );
        assert_eq!(lines("grid-row: 1 / 3; grid-area: auto"), [const { GridLine::Auto }; 4]);
        assert_eq!(
            lines("grid-row: 2 main-end / span main; grid-column: -1 / span 2 side"),
            [
                named("main-end", 2),
                GridLine::NamedSpan(Arc::from("main"), 1),
                GridLine::Line(-1),
                GridLine::NamedSpan(Arc::from("side"), 2),
            ]
        );
        // The integer and the name come in either order. (`2 3` and `a b` never get here: the
        // grammar rejects them.)
        assert_eq!(
            lines("grid-row-start: main-end 2"),
            [named("main-end", 2), GridLine::Auto, GridLine::Auto, GridLine::Auto]
        );
        // Line zero does not exist, and a span only counts forward.
        assert_eq!(
            lines("grid-row: 0 a / span -2 a"),
            [GridLine::Auto, GridLine::Auto, GridLine::Auto, GridLine::Auto]
        );
        // A quoted `"/"` is not an identifier, so the declaration is dropped and the earlier
        // placement stands.
        assert_eq!(
            lines("grid-row-start: 2; grid-row-start: \"/\""),
            [GridLine::Line(2), GridLine::Auto, GridLine::Auto, GridLine::Auto]
        );
    }

    #[test]
    fn grid_track_lists_are_typed() {
        use TrackBreadth::{Auto, Fr, Length, MinContent};
        let px = |value| Length(LengthPercentage::Px(value));
        let track = |breadth| TrackListItem::Track(TrackSize::Single(breadth));
        let names = |names: &[&str]| TrackListItem::LineNames(names.iter().map(|name| Arc::from(*name)).collect());

        let style = style_of(
            "grid-template-columns: [a] 1fr [b c] repeat(2, minmax(0, 1fr)) 10% 32px auto min-content fit-content(100px)",
        );
        assert_eq!(
            &*style.grid.template_columns,
            [
                names(&["a"]),
                track(Fr(1.0)),
                names(&["b", "c"]),
                TrackListItem::Repeat(
                    RepeatCount::Count(2),
                    Arc::from([TrackListItem::Track(TrackSize::MinMax(px(0.0), Fr(1.0)))])
                ),
                track(Length(LengthPercentage::Percent(10.0))),
                track(px(32.0)),
                track(Auto),
                track(MinContent),
                TrackListItem::Track(TrackSize::FitContent(LengthPercentage::Px(100.0))),
            ]
        );

        let style = style_of("grid-template-rows: repeat(auto-fill, minmax(100px, 1fr)); grid-auto-rows: auto");
        assert_eq!(
            &*style.grid.template_rows,
            [TrackListItem::Repeat(
                RepeatCount::AutoFill,
                Arc::from([TrackListItem::Track(TrackSize::MinMax(px(100.0), Fr(1.0)))])
            )]
        );
        assert!(style.grid.auto_rows.is_empty());
        assert!(style.declared.has(Prop::GridAutoRows));

        let style = style_of("grid-template-rows: none");
        assert!(style.grid.template_rows.is_empty());
        assert!(style.declared.has(Prop::GridTemplateRows));
    }

    /// css-grid-1 §7.2.3.1: `repeat()` cannot be nested, and repeats at least once. A declaration
    /// that breaks either is invalid, so the earlier one stands.
    #[test]
    fn an_invalid_repeat_drops_the_declaration() {
        let earlier = [TrackListItem::Track(TrackSize::Single(TrackBreadth::Length(
            LengthPercentage::Px(5.0),
        )))];
        for value in [
            "repeat(2, repeat(2, 1px))",
            "repeat(auto-fill, repeat(2, 1px))",
            "1px repeat(2, 1px repeat(2, 1px))",
            "repeat(0, 1px)",
            "repeat(-1, 1px)",
            "repeat(2.5, 1px)",
        ] {
            let style = style_of(&format!("grid-template-columns: 5px; grid-template-columns: {value}"));
            assert_eq!(&*style.grid.template_columns, earlier, "{value}");
        }
        let style = style_of("grid-template-rows: 5px; grid-template: repeat(2, repeat(2, 1px)) / auto");
        assert_eq!(&*style.grid.template_rows, earlier);
    }

    /// The typed reader does not lean on the grammar for either rule: handed a nested `repeat()`
    /// or a zero count directly, it reads nothing.
    #[test]
    fn the_track_reader_refuses_an_invalid_repeat() {
        let repeat = |count: f64, tracks: Vec<CssValue>| {
            let mut args = vec![
                CssValue::Number(count, crate::tokenizer::NumberKind::Integer),
                CssValue::Comma,
            ];
            args.extend(tracks);
            CssValue::Function("repeat".to_string(), args)
        };
        assert!(track_items(&[repeat(2.0, vec![px(1.0)])], false).is_some());
        assert!(track_items(&[repeat(2.0, vec![repeat(2.0, vec![px(1.0)])])], false).is_none());
        assert!(track_items(&[repeat(0.0, vec![px(1.0)])], false).is_none());
    }

    /// A count too large for the typed style is still a valid declaration. It used to read as
    /// nothing at all, which threw away the earlier declaration and left the grid with no
    /// template; layout clamps the track count anyway.
    #[test]
    fn a_huge_repeat_count_is_kept_at_the_largest_count() {
        let style = style_of("grid-template-columns: 5px; grid-template-columns: repeat(100000, 1px)");
        assert_eq!(
            &*style.grid.template_columns,
            [TrackListItem::Repeat(
                RepeatCount::Count(u16::MAX),
                Arc::from([TrackListItem::Track(TrackSize::Single(TrackBreadth::Length(
                    LengthPercentage::Px(1.0)
                )))])
            )]
        );
    }

    fn px(value: f64) -> CssValue {
        CssValue::Unit(value, "px".to_string())
    }

    fn keyword(value: &str) -> CssValue {
        CssValue::String(value.to_string())
    }

    #[test]
    fn fill_and_stroke_read_a_paint() {
        let fill = |css: &str| style_of(&format!("fill: {css}")).inherited.fill.clone();
        assert_eq!(fill("white"), Paint::Color(Color::rgba(255, 255, 255, 255)));
        assert_eq!(fill("none"), Paint::None);
        assert_eq!(fill("currentColor"), Paint::CurrentColor);
        assert_eq!(fill("url(#g) red"), Paint::Url(Arc::from("#g")));
        assert_eq!(style_of("color: red").inherited.fill, Paint::Color(Color::BLACK));
        assert_eq!(
            style_of("stroke: blue").inherited.stroke,
            Paint::Color(Color::rgba(0, 0, 255, 255))
        );
        assert_eq!(style_of("stroke: initial").inherited.stroke, Paint::None);
    }

    /// `currentColor` inherits as the keyword, so it follows the child's own `color`.
    #[test]
    fn current_color_fill_inherits_as_the_keyword() {
        let parent = style_of("fill: currentColor; color: red");
        let child = computed_style(&map_of("color: blue"), Some(&parent));
        assert_eq!(child.inherited.fill, Paint::CurrentColor);
        assert_eq!(child.inherited.color, Color::rgba(0, 0, 255, 255));
    }

    /// Nothing declared is the parent's inherited group and the initial value of everything
    /// else - and no property reports itself as declared.
    #[test]
    fn an_empty_map_inherits_and_nothing_else() {
        let parent = computed_style(&map(&[("color", keyword("red")), ("width", px(100.0))]), None);
        let child = computed_style(&CssProperties::new(), Some(&parent));

        assert_eq!(child.inherited.color, Color::rgba(255, 0, 0, 255));
        assert_eq!(child.size.width, LengthPercentageAuto::Auto);
        assert!(!child.has(Prop::Color));
        assert!(!child.has(Prop::Width));
    }

    /// A group the element declared nothing in is not built: it is the group the parent has, or
    /// the one process-wide group holding that group's initial values. Asserted by pointer,
    /// because equal values would pass whether or not any of this works.
    #[test]
    fn an_untouched_group_is_the_one_above_it() {
        let parent = computed_style(&map(&[("color", keyword("red")), ("width", px(100.0))]), None);
        let child = computed_style(&map(&[("width", px(50.0))]), Some(&parent));

        // Nothing inherited was declared, so the inherited group is the parent's own.
        assert!(Arc::ptr_eq(&child.inherited, &parent.inherited));
        // The size group was, so it is this element's.
        assert!(!Arc::ptr_eq(&child.size, &parent.size));
        assert_eq!(child.size.width, LengthPercentageAuto::Px(50.0));
        // Neither element declared a margin, so both point at the initial one.
        assert!(Arc::ptr_eq(&child.margin, &ComputedStyle::initial().margin));
    }

    /// `transparent` is a colour with zero alpha, not "no colour". The CSS-triangle idiom
    /// (`border-color: transparent transparent green`) depends on it: an unresolved
    /// `transparent` paints a solid black box.
    #[test]
    fn transparent_is_a_colour() {
        let style = computed_style(&map(&[("background-color", keyword("transparent"))]), None);
        assert_eq!(style.background.color, Color::TRANSPARENT);
        assert!(style.has(Prop::BackgroundColor));
    }

    /// The system colours are not in the named-colour table, so without their own answer they
    /// would fall through to opaque black.
    #[test]
    fn system_colours_resolve() {
        let style = computed_style(&map(&[("background-color", keyword("buttonface"))]), None);
        assert_eq!(style.background.color, Color::rgba(240, 240, 240, 255));

        let style = computed_style(&map(&[("color", keyword("-webkit-focus-ring-color"))]), None);
        assert_eq!(style.inherited.color, Color::rgba(0x23, 0x82, 0xeb, 255));
    }

    /// `currentColor` is the element's own text colour, and it is what an undeclared border
    /// colour is: `td { border: solid; color: blue }` draws blue borders.
    #[test]
    fn current_color_follows_the_text_colour() {
        let blue = Color::rgba(0, 0, 255, 255);

        let style = computed_style(
            &map(&[("color", keyword("blue")), ("border-top-style", keyword("solid"))]),
            None,
        );
        assert_eq!(style.border.top_color, blue);
        assert!(!style.has(Prop::BorderTopColor));

        let style = computed_style(
            &map(&[
                ("color", keyword("blue")),
                ("border-left-color", keyword("currentcolor")),
                ("background-color", keyword("currentcolor")),
                ("outline-color", keyword("auto")),
            ]),
            None,
        );
        assert_eq!(style.border.left_color, blue);
        assert_eq!(style.background.color, blue);
        assert_eq!(style.outline.color, blue);
    }

    /// A colour function built on `currentcolor` stays a function in the computed value, and
    /// folds here once the element's colour is known.
    #[test]
    fn current_color_inside_a_colour_function_folds() {
        let contrast = || CssValue::Function("contrast-color".to_string(), vec![keyword("currentcolor")]);

        let style = computed_style(
            &map(&[
                ("color", keyword("white")),
                ("background-color", contrast()),
                ("border-left-color", contrast()),
                ("outline-color", contrast()),
            ]),
            None,
        );
        let black = Color::rgba(0, 0, 0, 255);
        assert_eq!(style.background.color, black);
        assert_eq!(style.border.left_color, black);
        assert_eq!(style.outline.color, black);

        // Through the `background` shorthand, on its own and among the other layer tokens.
        let white = Color::rgba(255, 255, 255, 255);
        for (css, expected) in [
            ("color: white; background: contrast-color(currentcolor)", black),
            (
                "color: white; background: url(\"x.gif\") contrast-color(currentcolor)",
                black,
            ),
            ("color: white; background: url(\"x.gif\") currentcolor", white),
        ] {
            assert_eq!(style_of(css).background.color, expected, "{css}");
        }

        // On `color` itself `currentcolor` is the inherited colour, initial black here.
        let style = computed_style(&map(&[("color", contrast())]), None);
        assert_eq!(style.inherited.color, Color::rgba(255, 255, 255, 255));
    }

    /// Each shadow's parts land in their slots: `inset` anywhere, the lengths in order with
    /// `em` already px, the colour defaulting to `currentColor`. A transparent shadow is left
    /// out, and `none` is no shadows at all.
    #[test]
    fn box_shadow_reads_every_shadow_in_order() {
        let red = Color::rgba(255, 0, 0, 255);
        let blue = Color::rgba(0, 0, 255, 255);
        let style =
            style_of("color: blue; box-shadow: inset 0 0 0 1px red, 0 0 #0000, 2em 3px 4px blue, 1px 2px inset");
        assert_eq!(
            &*style.background.shadows,
            &[
                BoxShadow {
                    inset: true,
                    offset_x: 0.0,
                    offset_y: 0.0,
                    blur: 0.0,
                    spread: 1.0,
                    color: red,
                },
                BoxShadow {
                    inset: false,
                    offset_x: 32.0,
                    offset_y: 3.0,
                    blur: 4.0,
                    spread: 0.0,
                    color: blue,
                },
                BoxShadow {
                    inset: true,
                    offset_x: 1.0,
                    offset_y: 2.0,
                    blur: 0.0,
                    spread: 0.0,
                    color: blue,
                },
            ]
        );
        assert!(style.has(Prop::BoxShadow));

        let none = style_of("box-shadow: 1px 1px red; box-shadow: none");
        assert!(none.background.shadows.is_empty());
        assert!(none.has(Prop::BoxShadow));
    }

    /// An undeclared border colour follows the *inherited* colour when the element declares no
    /// colour of its own.
    #[test]
    fn border_colour_follows_the_inherited_colour() {
        let parent = computed_style(&map(&[("color", keyword("red"))]), None);
        let child = computed_style(&map(&[("border-top-style", keyword("solid"))]), Some(&parent));
        assert_eq!(child.border.top_color, Color::rgba(255, 0, 0, 255));
    }

    /// A border whose style is `none` or `hidden` is zero wide whatever the declaration said,
    /// and one with a style but no width is `medium`.
    #[test]
    fn border_style_decides_whether_a_width_survives() {
        let style = computed_style(
            &map(&[("border-top-style", keyword("none")), ("border-top-width", px(10.0))]),
            None,
        );
        assert_eq!(style.border.top_width, 0.0);

        let style = computed_style(
            &map(&[("border-top-style", keyword("hidden")), ("border-top-width", px(10.0))]),
            None,
        );
        assert_eq!(style.border.top_width, 0.0);

        let style = computed_style(&map(&[("border-top-style", keyword("solid"))]), None);
        assert_eq!(style.border.top_width, MEDIUM_BORDER_WIDTH);

        let style = computed_style(
            &map(&[("border-top-style", keyword("solid")), ("border-top-width", px(4.0))]),
            None,
        );
        assert_eq!(style.border.top_width, 4.0);
    }

    /// The same rule governs the outline, and `outline-style: auto` - the user-agent focus ring
    /// - draws as a solid line rather than as nothing.
    #[test]
    fn outline_style_auto_is_a_visible_ring() {
        let style = computed_style(&map(&[("outline-style", keyword("auto"))]), None);
        assert_eq!(style.outline.style, BorderStyle::Solid);
        assert_eq!(style.outline.width, MEDIUM_BORDER_WIDTH);

        let style = computed_style(&map(&[("outline-width", px(2.0))]), None);
        assert_eq!(style.outline.width, 0.0, "no outline style means no ring");
    }

    /// `text-decoration` reaches the typed style through the longhand it expands to.
    #[test]
    fn text_decoration_is_read_through_its_longhand() {
        let style = style_of("text-decoration: none");
        assert_eq!(style.inherited.text_decoration_line, TextDecorationLine::NONE);
        assert!(style.has(Prop::TextDecorationLine));

        assert!(
            style_of("text-decoration: underline")
                .inherited
                .text_decoration_line
                .underline
        );
        assert!(
            style_of("text-decoration-line: line-through")
                .inherited
                .text_decoration_line
                .line_through
        );
    }

    #[test]
    fn text_decoration_color_is_read_with_the_lines() {
        let color = |css: &str| style_of(css).inherited.text_decoration_color;
        let red = Color::rgba(255, 0, 0, 255);
        let blue = Color::rgba(0, 0, 255, 255);
        let green = Color::rgba(0, 128, 0, 255);
        assert_eq!(color("text-decoration: underline red"), red);
        assert_eq!(
            color("text-decoration-line: underline; text-decoration-color: blue"),
            blue
        );
        // The initial `currentcolor` is the element's own colour, whichever is written first.
        assert_eq!(color("text-decoration-line: underline; color: green"), green);
        assert_eq!(color("color: green; text-decoration: underline currentcolor"), green);
        assert_eq!(
            color("color: blue; text-decoration: underline color-mix(in srgb, currentcolor, currentcolor)"),
            blue
        );
    }

    /// The colour, thickness and offset are those of the box that sets the lines; a descendant's
    /// own `color` or decoration properties do not change them (css-text-decor-4 §2.3, §2.4,
    /// §2.8).
    #[test]
    fn a_descendant_draws_the_lines_of_its_decorating_box() {
        let parent = style_of(
            "color: green; text-decoration-line: underline; text-decoration-thickness: 3px; \
             text-underline-offset: 2px",
        );
        let child = computed_style(
            &map_of(
                "color: blue; text-decoration-color: red; text-decoration-thickness: 9px; \
                 text-underline-offset: 7px; font-size: 32px",
            ),
            Some(&parent),
        );
        assert!(child.inherited.text_decoration_line.underline);
        assert_eq!(child.inherited.text_decoration_color, Color::rgba(0, 128, 0, 255));
        assert_eq!(child.inherited.text_decoration_thickness, Some(3.0));
        assert_eq!(child.inherited.text_underline_offset, Some(2.0));

        // A child that sets lines of its own is a decorating box itself.
        let child = computed_style(
            &map_of("color: blue; text-decoration-line: line-through"),
            Some(&parent),
        );
        assert_eq!(child.inherited.text_decoration_color, Color::rgba(0, 0, 255, 255));
        assert_eq!(child.inherited.text_decoration_thickness, None);
    }

    #[test]
    fn text_decoration_thickness_is_px_or_the_fonts() {
        let thickness = |css: &str| {
            style_of(&format!("text-decoration-line: underline; {css}"))
                .inherited
                .text_decoration_thickness
        };
        assert_eq!(thickness(""), None);
        assert_eq!(thickness("text-decoration-thickness: auto"), None);
        assert_eq!(thickness("text-decoration-thickness: from-font"), None);
        assert_eq!(thickness("text-decoration-thickness: 3px"), Some(3.0));
        assert_eq!(thickness("text-decoration-thickness: 0.25em"), Some(4.0));
        // A percentage is of the font size (css-text-decor-4 §2.4), 16px here.
        assert_eq!(thickness("text-decoration-thickness: 25%"), Some(4.0));
        assert_eq!(thickness("font-size: 40px; text-decoration-thickness: 10%"), Some(4.0));
        // Never negative, written or computed.
        assert_eq!(thickness("text-decoration-thickness: -4px"), Some(0.0));
        assert_eq!(thickness("text-decoration-thickness: calc(2px - 6px)"), Some(0.0));
        // The shorthand resets the thickness to `auto`.
        assert_eq!(
            style_of("text-decoration-thickness: 3px; text-decoration: underline")
                .inherited
                .text_decoration_thickness,
            None
        );
    }

    #[test]
    fn text_underline_offset_is_px_or_the_fonts() {
        let offset = |css: &str| {
            style_of(&format!("text-decoration-line: underline; {css}"))
                .inherited
                .text_underline_offset
        };
        assert_eq!(offset(""), None);
        assert_eq!(offset("text-underline-offset: auto"), None);
        assert_eq!(offset("text-underline-offset: 5px"), Some(5.0));
        assert_eq!(offset("text-underline-offset: -3px"), Some(-3.0));
        assert_eq!(offset("text-underline-offset: 50%"), Some(8.0));
        assert_eq!(offset("text-underline-offset: calc(50% + 1px)"), Some(9.0));
        // Clamped, not an infinity or a length too large to add a position to.
        assert_eq!(offset("text-underline-offset: 1e39px"), Some(16_777_216.0));
        assert_eq!(offset("text-underline-offset: -1e12px"), Some(-16_777_216.0));
        assert_eq!(offset("text-underline-offset: 16777215px"), Some(16_777_215.0));
    }

    /// The `background` shorthand's colour and `url()` reach the typed style through its
    /// longhands.
    #[test]
    fn the_background_shorthand_gives_up_its_colour_and_image() {
        let style = style_of("background: #ffffff url(\"grayarrow.gif\") no-repeat");
        assert_eq!(style.background.color, Color::rgba(255, 255, 255, 255));
        assert_eq!(style.background.first_url().map(|(url, _)| url), Some("grayarrow.gif"));
        assert_eq!(
            style.background.layers[0].tile.repeat,
            (BackgroundRepeat::NoRepeat, BackgroundRepeat::NoRepeat)
        );
    }

    fn px_anchor(from_end: bool, px: f32) -> Anchor {
        Anchor {
            from_end,
            offset: LengthPercentage::Px(px),
        }
    }

    fn pct_anchor(pct: f32) -> Anchor {
        Anchor {
            from_end: false,
            offset: LengthPercentage::Percent(pct),
        }
    }

    /// The position of the first background layer, for `background-position: <css>`.
    fn bg_position(css: &str) -> (Anchor, Anchor) {
        let style = style_of(&format!("background-image: url(a.png); background-position: {css}"));
        style.background.layers[0].tile.position
    }

    /// The two-keyword form may be written in either order, so `center right` has to mean the same
    /// as `right center`. Taking the first value as the horizontal one put Wikipedia's
    /// external-link icon in the middle of every link.
    #[test]
    fn position_keyword_pairs_are_read_in_either_order() {
        let right_middle = (px_anchor(true, 0.0), Anchor::CENTER);
        assert_eq!(bg_position("right center"), right_middle);
        assert_eq!(bg_position("center right"), right_middle);
        let middle_top = (Anchor::CENTER, Anchor::START);
        assert_eq!(bg_position("center top"), middle_top);
        assert_eq!(bg_position("top center"), middle_top);
    }

    #[test]
    fn one_position_value_centres_the_other_axis() {
        assert_eq!(bg_position("right"), (px_anchor(true, 0.0), Anchor::CENTER));
        assert_eq!(bg_position("center"), (Anchor::CENTER, Anchor::CENTER));
        assert_eq!(bg_position("20px"), (px_anchor(false, 20.0), Anchor::CENTER));
    }

    /// `center 4px` is the two-value form: the `center` is the horizontal value and the length the
    /// vertical one. An edge keyword takes the offset after it: `right 10px` is 10px from the
    /// right edge, and `right 10%` 10% from it.
    #[test]
    fn position_offsets_belong_to_their_axis() {
        assert_eq!(bg_position("center 4px"), (Anchor::CENTER, px_anchor(false, 4.0)));
        assert_eq!(bg_position("4px center"), (px_anchor(false, 4.0), Anchor::CENTER));
        assert_eq!(bg_position("50% 100%"), (pct_anchor(50.0), pct_anchor(100.0)));
        assert_eq!(
            bg_position("right 10px bottom 4px"),
            (px_anchor(true, 10.0), px_anchor(true, 4.0))
        );
        let right_ten_percent = Anchor {
            from_end: true,
            offset: LengthPercentage::Percent(10.0),
        };
        assert_eq!(bg_position("right 10% top").0, right_ten_percent);
    }

    /// An anchor only becomes a pixel offset once the box and what is placed in it are known.
    #[test]
    fn anchors_resolve_against_the_free_space() {
        use gosub_interface::used::anchor;
        assert_eq!(anchor(px_anchor(false, 12.0), 300.0, 20.0), 12.0);
        assert_eq!(anchor(px_anchor(true, 0.0), 300.0, 20.0), 280.0);
        assert_eq!(anchor(px_anchor(true, 10.0), 300.0, 20.0), 270.0);
        assert_eq!(anchor(Anchor::CENTER, 300.0, 20.0), 140.0);
        assert_eq!(anchor(pct_anchor(100.0), 300.0, 20.0), 280.0);
    }

    /// The longhands are what the cascade settles, so one written after the shorthand wins. The
    /// pipeline used to read the `background-position` shorthand's own entry, and ignored it.
    #[test]
    fn a_position_longhand_after_the_shorthand_wins() {
        let style =
            style_of("background-image: url(a.png); background-position: right bottom; background-position-x: left");
        assert_eq!(
            style.background.layers[0].tile.position,
            (Anchor::START, px_anchor(true, 0.0))
        );
    }

    /// Every image is a layer, `url()` or gradient or `none`, and each takes the size, position and
    /// repeat at its own index, the shorter lists repeated (css-backgrounds-3 §2.1). The pipeline
    /// used to count gradients only, so a gradient after a `url()` took the `url()`'s size.
    #[test]
    fn background_lists_cycle_over_every_image_layer() {
        let style = style_of(
            "background-image: url(a.png), linear-gradient(red, blue), none; \
             background-size: 10px 20px, cover; background-repeat: no-repeat",
        );
        let layers = &style.background.layers;
        assert_eq!(layers.len(), 3);
        assert!(matches!(layers[1].image, BackgroundImage::Linear(_)));
        assert_eq!(layers[2].image, BackgroundImage::None);
        assert_eq!(
            layers[0].tile.size,
            BackgroundSize::Explicit(LengthPercentageAuto::Px(10.0), LengthPercentageAuto::Px(20.0))
        );
        assert_eq!(layers[1].tile.size, BackgroundSize::Cover);
        assert_eq!(layers[2].tile.size, layers[0].tile.size);
        let no_repeat = (BackgroundRepeat::NoRepeat, BackgroundRepeat::NoRepeat);
        assert!(layers.iter().all(|layer| layer.tile.repeat == no_repeat));
    }

    /// `background-origin` and `background-clip` cycle over the layers like the other lists, and
    /// the colour is clipped as the bottom layer, the last one (css-backgrounds-3 §3.2).
    #[test]
    fn background_origin_and_clip_are_per_layer() {
        let style = style_of(
            "background-image: url(a.png), none, url(b.png); \
             background-origin: content-box, border-box; background-clip: padding-box, content-box",
        );
        let boxes: Vec<_> = style
            .background
            .layers
            .iter()
            .map(|layer| (layer.tile.origin, layer.tile.clip))
            .collect();
        assert_eq!(
            boxes,
            [
                (BackgroundBox::ContentBox, BackgroundBox::PaddingBox),
                (BackgroundBox::BorderBox, BackgroundBox::ContentBox),
                (BackgroundBox::ContentBox, BackgroundBox::PaddingBox),
            ]
        );
        assert_eq!(style.background.clip, BackgroundBox::PaddingBox);

        // The initial values, and the colour's clip with no image declared, from the shorthand.
        let plain = style_of("background-image: url(a.png)");
        let tile = plain.background.layers[0].tile;
        assert_eq!(
            (tile.origin, tile.clip),
            (BackgroundBox::PaddingBox, BackgroundBox::BorderBox)
        );
        assert_eq!(plain.background.clip, BackgroundBox::BorderBox);
        assert_eq!(
            style_of("background: red content-box").background.clip,
            BackgroundBox::ContentBox
        );
        assert_eq!(
            style_of("background: red padding-box content-box").background.clip,
            BackgroundBox::ContentBox
        );
        // `text` is not painted; it reads as the border box.
        assert_eq!(
            style_of("background-clip: text").background.clip,
            BackgroundBox::BorderBox
        );
    }

    /// Background layers do not inherit: a child that declares only a size has no image to size,
    /// and does not take its parent's.
    #[test]
    fn a_size_without_an_image_paints_nothing() {
        let parent = style_of("background-image: url(a.png)");
        let child = computed_style(&map_of("background-size: cover"), Some(&parent));
        assert!(child.background.layers.is_empty());
        assert!(child.has(Prop::BackgroundImage));
    }

    /// One `background-size` value is the width; the height is `auto` (css-backgrounds-3 §3.9).
    #[test]
    fn one_background_size_leaves_the_height_auto() {
        let style = style_of("background-image: url(a.png); background-size: 30%");
        assert_eq!(
            style.background.layers[0].tile.size,
            BackgroundSize::Explicit(LengthPercentageAuto::Percent(30.0), LengthPercentageAuto::Auto)
        );
    }

    #[test]
    fn gradient_direction_and_stops() {
        let style = style_of("background-image: linear-gradient(to right, red 10%, blue)");
        let BackgroundImage::Linear(gradient) = &style.background.layers[0].image else {
            panic!("a linear gradient");
        };
        assert_eq!(gradient.angle_deg, 90.0);
        assert_eq!(gradient.stops.len(), 2);
        assert_eq!(gradient.stops[0].color, Color::rgba(255, 0, 0, 255));
        assert_eq!(gradient.stops[0].position, Some(0.1));
        assert_eq!(gradient.stops[1].position, None);
    }

    #[test]
    fn object_position_is_typed() {
        assert_eq!(style_of("").box_group.object_position, (Anchor::CENTER, Anchor::CENTER));
        assert_eq!(
            style_of("object-position: right 5px top 0px").box_group.object_position,
            (px_anchor(true, 5.0), Anchor::START)
        );
    }

    /// `transform` keeps every function in order; one with a z part keeps it.
    #[test]
    fn transform_lists_keep_every_function() {
        use TransformFunction as F;
        let list = |css: &str| style_of(&format!("transform: {css}")).box_group.transform.clone();
        assert_eq!(list("none"), None);
        assert_eq!(
            list("translate(10px, 5%) rotate(0.25turn) scale(2) skewX(10deg) matrix(1, 2, 3, 4, 5, 6)").as_deref(),
            Some(
                &[
                    F::Translate(LengthPercentage::Px(10.0), LengthPercentage::Percent(5.0)),
                    F::Rotate(90.0),
                    F::Scale(2.0, 2.0),
                    F::Skew(10.0, 0.0),
                    F::Matrix([1.0, 2.0, 3.0, 4.0, 5.0, 6.0]),
                ][..]
            )
        );
        assert_eq!(
            list("translate3d(1px, 2px, 3px) translateZ(4px) scaleY(50%)").as_deref(),
            Some(
                &[
                    F::Translate3d(LengthPercentage::Px(1.0), LengthPercentage::Px(2.0), 3.0),
                    F::Translate3d(LengthPercentage::ZERO, LengthPercentage::ZERO, 4.0),
                    F::Scale(1.0, 0.5),
                ][..]
            )
        );
        // `rotateX(60deg)` turns y half into z: y keeps cos 60 = 0.5 and gains z sin 60.
        let rotated = list("rotateX(60deg)");
        let Some([F::Matrix3d(m)]) = rotated.as_deref() else {
            panic!("a 3D matrix");
        };
        let sin = 60f32.to_radians().sin();
        let expected = [
            1.0, 0.0, 0.0, 0.0, 0.0, 0.5, sin, 0.0, 0.0, -sin, 0.5, 0.0, 0.0, 0.0, 0.0, 1.0,
        ];
        assert!(m.iter().zip(expected).all(|(m, e)| (m - e).abs() < 1e-6), "{m:?}");
        assert_eq!(
            list("scale3d(2, 3, 1)").as_deref(),
            Some(&[F::Scale(2.0, 3.0)][..]),
            "no z part, no 3D matrix"
        );
        // One function that is not one makes the whole value invalid: it is not set.
        assert_eq!(list("rotate(10deg) bogus(1)"), None);
        assert!(!style_of("transform: rotate(10deg) bogus(1)").has(Prop::Transform));
    }

    /// An axis whose squared length underflows f32 is still an axis: `rotate3d(1e-30, 0, 0, a)`
    /// is `rotateX(a)`, not no rotation.
    #[test]
    fn a_rotate3d_with_a_tiny_axis_is_a_rotation() {
        let list = |css: &str| style_of(&format!("transform: {css}")).box_group.transform.clone();
        assert_eq!(list("rotate3d(1e-30, 0, 0, 60deg)"), list("rotateX(60deg)"));
        // Below what f32 holds, and past what f64 can square.
        assert_eq!(list("rotate3d(1e-50, 0, 0, 60deg)"), list("rotateX(60deg)"));
        assert_eq!(list("rotate3d(0, 1e-200, 0, 60deg)"), list("rotateY(60deg)"));
        assert_eq!(
            list("rotate3d(1e200, 1e200, 0, 60deg)"),
            list("rotate3d(1, 1, 0, 60deg)")
        );
        let rotate = |css: &str| style_of(&format!("rotate: {css}")).box_group.rotate;
        assert_eq!(rotate("1e-50 0 0 60deg"), rotate("x 60deg"));
        // The zero vector is no axis: no rotation.
        assert_eq!(
            list("rotate3d(0, 0, 0, 60deg)").as_deref(),
            Some(&[TransformFunction::Matrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0])][..])
        );
    }

    /// A `min()`, `max()` or `clamp()` over a percentage has no value before layout and is read as
    /// zero in a translation, as before full transforms; the rest of the list stays. Any other
    /// invalid argument still makes the whole list invalid.
    #[test]
    fn an_unresolved_comparison_in_a_translation_keeps_the_list() {
        use TransformFunction as F;
        let list = |css: &str| style_of(&format!("transform: {css}")).box_group.transform.clone();
        assert_eq!(
            list("translateX(10px) translateY(min(50%, 100px))").as_deref(),
            Some(
                &[
                    F::Translate(LengthPercentage::Px(10.0), LengthPercentage::ZERO),
                    F::Translate(LengthPercentage::ZERO, LengthPercentage::ZERO),
                ][..]
            )
        );
        assert_eq!(list("translateX(10px) translateY(bogus(1px))"), None);
        assert_eq!(list("rotate(min(50%, 10deg))"), None);
    }

    #[test]
    fn translate_rotate_and_scale_are_one_function_each() {
        use TransformFunction as F;
        let b = |css: &str| style_of(css).box_group;
        assert_eq!(
            b("translate: 10px").translate,
            Some(F::Translate(LengthPercentage::Px(10.0), LengthPercentage::ZERO))
        );
        assert_eq!(
            b("translate: 10px 50% 3px").translate,
            Some(F::Translate3d(
                LengthPercentage::Px(10.0),
                LengthPercentage::Percent(50.0),
                3.0
            ))
        );
        assert_eq!(b("translate: none").translate, None);
        assert_eq!(b("rotate: 45deg").rotate, Some(F::Rotate(45.0)));
        assert_eq!(b("rotate: z 45deg").rotate, Some(F::Rotate(45.0)));
        assert_eq!(b("rotate: 45deg z").rotate, Some(F::Rotate(45.0)));
        assert_eq!(b("rotate: 0 0 -1 45deg").rotate, Some(F::Rotate(-45.0)));
        assert!(matches!(b("rotate: x 60deg").rotate, Some(F::Matrix3d(_))));
        assert_eq!(b("scale: 2").scale, Some(F::Scale(2.0, 2.0)));
        assert_eq!(b("scale: 2 50%").scale, Some(F::Scale(2.0, 0.5)));
        assert_eq!(b("scale: 2 3 1").scale, Some(F::Scale(2.0, 3.0)));
        assert!(matches!(b("scale: 2 3 4").scale, Some(F::Matrix3d(_))));
        assert_eq!(b("scale: none").scale, None);
    }

    #[test]
    fn transform_origin_reads_keywords_in_either_order() {
        use LengthPercentage::{Percent, Px};
        let origin = |css: &str| style_of(&format!("transform-origin: {css}")).box_group.transform_origin;
        assert_eq!(
            style_of("").box_group.transform_origin,
            (Percent(50.0), Percent(50.0), 0.0)
        );
        assert_eq!(origin("left"), (Percent(0.0), Percent(50.0), 0.0));
        assert_eq!(origin("top"), (Percent(50.0), Percent(0.0), 0.0));
        assert_eq!(origin("10px 20%"), (Px(10.0), Percent(20.0), 0.0));
        assert_eq!(origin("bottom right"), (Percent(100.0), Percent(100.0), 0.0));
        // A third value is the z offset, a length.
        assert_eq!(origin("left top 5px"), (Percent(0.0), Percent(0.0), 5.0));
        assert_eq!(
            origin("left top bogus"),
            (Percent(50.0), Percent(50.0), 0.0),
            "invalid: initial"
        );
        assert_eq!(
            origin("left top 10%"),
            (Percent(50.0), Percent(50.0), 0.0),
            "z is no percentage"
        );
        assert_eq!(origin("right 10px 5px"), (Percent(100.0), Px(10.0), 5.0));
        // A length is never the x after a vertical keyword: invalid, so the initial value.
        assert_eq!(origin("top 10px"), (Percent(50.0), Percent(50.0), 0.0));
    }

    /// Pages write the physical `top`/`left`; the pipeline models the insets logically.
    #[test]
    fn physical_insets_alias_onto_the_logical_ones() {
        let style = computed_style(&map(&[("top", px(5.0)), ("left", CssValue::Percentage(50.0))]), None);
        assert_eq!(style.inset.block_start, LengthPercentageAuto::Px(5.0));
        assert_eq!(style.inset.inline_start, LengthPercentageAuto::Percent(50.0));
        assert!(style.has(Prop::InsetBlockStart));
        assert!(style.has(Prop::InsetInlineStart));
        assert_eq!(style.inset.block_end, LengthPercentageAuto::Auto);
    }

    /// The logical margin, padding and border longhands land on the physical side they name in
    /// horizontal-tb, ltr.
    #[test]
    fn logical_sides_land_on_physical_ones() {
        let style = style_of(
            "margin-inline: auto; margin-block: 4px 6px; padding-inline-start: 8px; \
             padding-block-end: 10%; border-inline-end: 2px solid red; \
             border-start-start-radius: 3px",
        );
        assert_eq!(style.margin.left, LengthPercentageAuto::Auto);
        assert_eq!(style.margin.right, LengthPercentageAuto::Auto);
        assert_eq!(style.margin.top, LengthPercentageAuto::Px(4.0));
        assert_eq!(style.margin.bottom, LengthPercentageAuto::Px(6.0));
        assert_eq!(style.padding.left, LengthPercentage::Px(8.0));
        assert_eq!(style.padding.bottom, LengthPercentage::Percent(10.0));
        assert_eq!(style.border.right_style, BorderStyle::Solid);
        assert_eq!(style.border.right_width, 2.0);
        assert_eq!(style.border.right_color, Color::rgba(255, 0, 0, 255));
        assert_eq!(style.border.left_width, 0.0);
        assert_eq!(style.border.top_left_radius, LengthPercentage::Px(3.0));
        assert!(style.has(Prop::MarginLeft));
        assert!(style.has(Prop::PaddingBottom));
        assert!(style.has(Prop::BorderRightWidth));
    }

    /// A logical longhand and the physical one for the same side cascade as one property: the
    /// later declaration wins, whichever spelling it has.
    #[test]
    fn logical_and_physical_sides_cascade_together() {
        let style = style_of("margin-inline: auto; margin-left: 16px");
        assert_eq!(style.margin.left, LengthPercentageAuto::Px(16.0));
        assert_eq!(style.margin.right, LengthPercentageAuto::Auto);

        let style = style_of("margin-left: 16px; margin-inline: auto");
        assert_eq!(style.margin.left, LengthPercentageAuto::Auto);

        let style = style_of("padding: 1px; padding-inline-end: 9px");
        assert_eq!(style.padding.right, LengthPercentage::Px(9.0));
        assert_eq!(style.padding.left, LengthPercentage::Px(1.0));

        let style = style_of("inset-inline-start: 5px; left: 7px");
        assert_eq!(style.inset.inline_start, LengthPercentageAuto::Px(7.0));
    }

    /// A percentage `line-height` is a fraction of the element's own font-size; a unitless
    /// number stays a multiplier, so it inherits as one.
    #[test]
    fn line_height_forms() {
        let style = computed_style(
            &map_with(
                &[("font-size", px(20.0)), ("line-height", CssValue::Percentage(150.0))],
                16.0,
            ),
            None,
        );
        assert_eq!(style.inherited.line_height, LineHeight::Px(30.0));

        let style = computed_style(
            &map(&[(
                "line-height",
                CssValue::Number(1.5, crate::tokenizer::NumberKind::Number),
            )]),
            None,
        );
        assert_eq!(style.inherited.line_height, LineHeight::Number(1.5));

        let style = computed_style(&map(&[("line-height", keyword("normal"))]), None);
        assert_eq!(style.inherited.line_height, LineHeight::Normal);
    }

    /// `ch`, `ex`, `lh` and `ic` have no value without font metrics, so the computed stage
    /// leaves them alone and these approximations settle them.
    #[test]
    fn font_relative_units_without_metrics() {
        let style = computed_style(
            &map_with(
                &[
                    ("font-size", px(20.0)),
                    ("max-width", CssValue::Unit(17.0, "ch".to_string())),
                    ("min-width", CssValue::Unit(2.0, "ex".to_string())),
                ],
                // The cascade measures every property but `font-size` against the element's own
                // font-size.
                20.0,
            ),
            None,
        );
        assert_eq!(style.size.max_width, LengthPercentageAuto::Px(17.0 * 0.55 * 20.0));
        assert_eq!(style.size.min_width, LengthPercentageAuto::Px(2.0 * 0.5 * 20.0));
    }

    /// Every length unit the grammar accepts has a conversion. These all used to be read as
    /// their bare number of pixels: `50cqw` was 50px.
    #[test]
    fn every_accepted_length_unit_converts() {
        crate::stylesheet::set_layout_viewport(1280.0, 800.0);
        let width = |value: f64, unit: &str| {
            let style = computed_style(
                &map_with(&[("width", CssValue::Unit(value, unit.to_string()))], 16.0),
                None,
            );
            style.size.width
        };
        let px = LengthPercentageAuto::Px;
        // No element is a query container, so container units are the small viewport's.
        assert_eq!(width(50.0, "cqw"), px(640.0));
        assert_eq!(width(10.0, "cqmin"), px(80.0));
        // The logical viewport units, in the horizontal writing mode.
        assert_eq!(width(10.0, "vi"), px(128.0));
        assert_eq!(width(10.0, "svb"), px(80.0));
        assert_eq!(width(10.0, "dvmin"), px(80.0));
        assert_eq!(width(10.0, "lvmax"), px(128.0));
        // The root font-metric units, against the root's 16px here.
        assert_eq!(width(2.0, "rlh"), px(2.0 * 1.4 * 16.0));
        assert_eq!(width(10.0, "rch"), px(10.0 * 0.55 * 16.0));
        assert_eq!(width(1.0, "cap"), px(0.7 * 16.0));
    }

    /// The absolute `font-size` keywords are the CSS scale with `medium` at 16px; the relative
    /// ones step by the spec's suggested 1.2 factor, against the parent's size, which is the
    /// basis the cascade gives `font-size`.
    #[test]
    fn font_size_keywords() {
        let style = computed_style(&map(&[("font-size", keyword("x-large"))]), None);
        assert_eq!(style.inherited.font_size, 24.0);

        let parent = computed_style(&map(&[("font-size", px(20.0))]), None);
        let child = computed_style(&map_with(&[("font-size", keyword("larger"))], 20.0), Some(&parent));
        assert_eq!(child.inherited.font_size, 24.0);

        let child = computed_style(&map_with(&[("font-size", keyword("smaller"))], 20.0), Some(&parent));
        assert!((child.inherited.font_size - 20.0 / 1.2).abs() < 0.001);
    }

    /// A bare generic `monospace` family defaults to 13px, but only where nothing anywhere up
    /// the chain said how big the text should be.
    #[test]
    fn the_monospace_default_size_quirk() {
        let style = computed_style(&map(&[("font-family", keyword("monospace"))]), None);
        assert_eq!(style.inherited.font_size, MONOSPACE_DEFAULT_FONT_SIZE);

        // A descendant of a page that set a size keeps that size, quirk or not.
        let parent = computed_style(&map(&[("font-size", px(20.0))]), None);
        let child = computed_style(&map(&[("font-family", keyword("monospace"))]), Some(&parent));
        assert_eq!(child.inherited.font_size, 20.0);

        // The family has to be the bare generic: `monospace, serif` is not it, but a second
        // family after it is.
        let style = computed_style(&map(&[("font-family", keyword("Consolas"))]), None);
        assert_eq!(style.inherited.font_size, 16.0);
    }

    /// Each row of `grid-template-areas` keeps its cells, with a run of dots as a null cell.
    #[test]
    fn grid_areas_keep_their_rows() {
        let rows = CssValue::List(vec![
            CssValue::QuotedString("a a".to_string()),
            CssValue::QuotedString(". c".to_string()),
        ]);
        let style = computed_style(&map(&[("grid-template-areas", rows)]), None);
        let name = |name: &str| Some(Arc::from(name));
        assert_eq!(style.grid.template_areas.len(), 2);
        assert_eq!(&*style.grid.template_areas[0], [name("a"), name("a")]);
        assert_eq!(&*style.grid.template_areas[1], [None, name("c")]);
    }

    /// An `em` is already pixels by the time a value gets here - the computed stage does it -
    /// so the conversion must not scale it a second time.
    #[test]
    fn em_arrives_already_resolved() {
        let style = computed_style(
            &map_with(&[("margin-top", CssValue::Unit(2.0, "em".to_string()))], 20.0),
            None,
        );
        assert_eq!(style.margin.top, LengthPercentageAuto::Px(40.0));
    }

    /// A percentage is not resolved here: it needs a containing block, which style resolution
    /// does not have.
    #[test]
    fn percentages_travel_on_to_layout() {
        let style = computed_style(&map(&[("width", CssValue::Percentage(50.0))]), None);
        assert_eq!(style.size.width, LengthPercentageAuto::Percent(50.0));
        assert_eq!(gosub_interface::used::length_auto(style.size.width, 400.0), Some(200.0));
        assert_eq!(style.size.width.to_px(), None);
    }
}
