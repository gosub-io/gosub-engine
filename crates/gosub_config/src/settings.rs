use crate::errors::Error;
use core::fmt::Display;
use cow_utils::CowUtils;
use log::warn;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::str::FromStr;

/// A setting can be either a signed integer, unsigned integer, float, string, map or boolean.
/// Maps could be created by using comma separated strings maybe
#[derive(Clone, PartialEq, Debug)]
pub enum Setting {
    SInt(isize),
    UInt(usize),
    Float(f64),
    String(String),
    Bool(bool),
    Map(Vec<String>),
}

impl Setting {
    #[must_use]
    pub fn to_bool(&self) -> bool {
        if !matches!(self, Setting::Bool(_)) {
            warn!("setting is not a boolean");
        }

        match self {
            Setting::Bool(value) => *value,
            Setting::SInt(value) => *value != 0,
            Setting::UInt(value) => *value != 0,
            Setting::Float(value) => *value != 0.0,
            Setting::String(value) => is_bool_value(value),
            Setting::Map(values) => !values.is_empty(),
        }
    }

    #[must_use]
    pub fn to_sint(&self) -> isize {
        if !matches!(self, Setting::SInt(_)) {
            warn!("setting is not an signed integer");
        }

        match self {
            Setting::SInt(value) => *value,
            Setting::UInt(value) => *value as isize,
            Setting::Float(value) => *value as isize,
            Setting::Bool(value) => isize::from(*value),
            Setting::String(value) => isize::from(is_bool_value(value)),
            Setting::Map(values) => values.len() as isize,
        }
    }

    #[must_use]
    pub fn to_uint(&self) -> usize {
        if !matches!(self, Setting::UInt(_)) {
            warn!("setting is not an unsigned integer");
        }

        match self {
            Setting::UInt(value) => *value,
            Setting::SInt(value) => *value as usize,
            Setting::Float(value) => *value as usize,
            Setting::Bool(value) => usize::from(*value),
            Setting::String(value) => usize::from(is_bool_value(value)),
            Setting::Map(values) => values.len(),
        }
    }

    #[must_use]
    pub fn to_float(&self) -> f64 {
        if !matches!(self, Setting::Float(_)) {
            warn!("setting is not a float");
        }

        match self {
            Setting::Float(value) => *value,
            Setting::SInt(value) => *value as f64,
            Setting::UInt(value) => *value as f64,
            Setting::Bool(value) => f64::from(u8::from(*value)),
            Setting::String(value) => f64::from(u8::from(is_bool_value(value))),
            Setting::Map(values) => values.len() as f64,
        }
    }

    #[allow(clippy::inherent_to_string_shadow_display)]
    #[must_use]
    pub fn to_string(&self) -> String {
        if !matches!(self, Setting::String(_)) {
            warn!("setting is not a string");
        }

        match self {
            Setting::SInt(value) => value.to_string(),
            Setting::UInt(value) => value.to_string(),
            Setting::Float(value) => value.to_string(),
            Setting::String(value) => value.clone(),
            Setting::Bool(value) => value.to_string(),
            Setting::Map(values) => {
                let mut result = String::new();
                for value in values {
                    result.push_str(value);
                    result.push(',');
                }
                result.pop();
                result
            }
        }
    }

    #[must_use]
    pub fn to_map(&self) -> Vec<String> {
        if !matches!(self, Setting::Map(_)) {
            warn!("setting is not a map");
        }

        match self {
            Setting::Map(values) => values.clone(),
            other => vec![other.to_string()],
        }
    }

    /// Returns a human-readable name for this setting's type (e.g. `unsigned`, `float`).
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Setting::SInt(_) => "signed",
            Setting::UInt(_) => "unsigned",
            Setting::Float(_) => "float",
            Setting::String(_) => "string",
            Setting::Bool(_) => "boolean",
            Setting::Map(_) => "map",
        }
    }

    /// Returns the bare value of this setting as a string, without the type prefix used by
    /// [`Display`] and without emitting a type-mismatch warning (unlike [`Setting::to_string`]).
    #[must_use]
    pub fn value_string(&self) -> String {
        match self {
            Setting::SInt(v) => v.to_string(),
            Setting::UInt(v) => v.to_string(),
            Setting::Float(v) => v.to_string(),
            Setting::String(v) => v.clone(),
            Setting::Bool(v) => v.to_string(),
            Setting::Map(v) => v.join(","),
        }
    }
}

fn is_bool_value(s: &str) -> bool {
    let us = s.cow_to_uppercase();
    ["YES", "ON", "TRUE", "1"].contains(&us.as_ref())
}

impl Serialize for Setting {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Setting {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Setting::from_str(&value).map_err(|err| serde::de::Error::custom(format!("cannot deserialize: {err}")))
    }
}

impl Display for Setting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Setting::SInt(value) => write!(f, "i:{value}"),
            Setting::UInt(value) => write!(f, "u:{value}"),
            Setting::Float(value) => write!(f, "f:{value}"),
            Setting::String(value) => write!(f, "s:{value}"),
            Setting::Bool(value) => write!(f, "b:{value}"),
            Setting::Map(values) => write!(f, "m:{}", values.join(",")),
        }
    }
}

impl FromStr for Setting {
    type Err = Error;

    // first element is the type:
    //   b:true
    //   i:-123
    //   u:234
    //   f:1.5
    //   s:hello world
    //   m:foo,bar,baz

    /// Parses a prefixed string into a `Setting`. The format is `<type>:<value>`,
    /// e.g. `b:true`, `i:-1`, `u:42`, `f:1.5`, `s:hello`, `m:foo,bar`. Returns an error
    /// when the prefix is missing or the value cannot be parsed.
    fn from_str(key: &str) -> Result<Setting, crate::errors::Error> {
        let (key_type, key_value) = key
            .split_once(':')
            .ok_or_else(|| Error::Config(format!("invalid setting format, missing ':' in {key:?}")))?;

        let setting = match key_type {
            "b" => Setting::Bool(
                key_value
                    .parse::<bool>()
                    .map_err(|err| Error::Config(format!("error parsing {key_value}: {err}")))?,
            ),
            "i" => Setting::SInt(
                key_value
                    .parse::<isize>()
                    .map_err(|err| Error::Config(format!("error parsing {key_value}: {err}")))?,
            ),
            "u" => Setting::UInt(
                key_value
                    .parse::<usize>()
                    .map_err(|err| Error::Config(format!("error parsing {key_value}: {err}")))?,
            ),
            "f" => Setting::Float(
                key_value
                    .parse::<f64>()
                    .map_err(|err| Error::Config(format!("error parsing {key_value}: {err}")))?,
            ),
            "s" => Setting::String(key_value.to_string()),

            "m" => {
                if key_value.is_empty() {
                    Setting::Map(vec![])
                } else {
                    Setting::Map(key_value.split(',').map(str::to_string).collect())
                }
            }
            _ => return Err(Error::Config(format!("unknown setting: {key_value}"))),
        };

        Ok(setting)
    }
}

/// Restricts the values a setting may be set to. Built from the optional `values` field in
/// `settings.json`.
#[derive(Clone, PartialEq, Debug)]
pub enum Constraint {
    /// The setting's string form must equal one of these literals (e.g. `left,right`, or
    /// `1,2,4,8` for a number that takes only those values).
    Enum(Vec<String>),
    /// The setting's integer value must fall within one of these inclusive ranges (e.g.
    /// `-1,0-9999` -> `[(-1, -1), (0, 9999)]`).
    Range(Vec<(i64, i64)>),
    /// The setting's float value must fall within one of these inclusive ranges (e.g.
    /// `0.25-10` -> `[(0.25, 10.0)]`).
    FloatRange(Vec<(f64, f64)>),
}

impl Constraint {
    /// Parses the `values` field from `settings.json` into a `Constraint`. Returns `None` when the
    /// field is empty.
    ///
    /// Integer tokens with at least one `lo-hi` range among them make a [`Constraint::Range`]
    /// (`-1,0-9999`). Without a range they are a list of choices, so a [`Constraint::Enum`]
    /// (`1,2,4,8`): a range there would admit the numbers in between. Anything else is an enum
    /// of the raw tokens. Use [`Constraint::parse_for`] for a float setting.
    #[must_use]
    pub fn parse(values: &str) -> Option<Constraint> {
        let tokens = constraint_tokens(values);
        if tokens.is_empty() {
            return None;
        }

        let ranges: Option<Vec<(i64, i64)>> = tokens.iter().map(|t| parse_range_token(t)).collect();
        match ranges {
            Some(ranges) if tokens.iter().any(|t| t.parse::<i64>().is_err()) => Some(Constraint::Range(ranges)),
            _ => Some(Constraint::Enum(tokens.into_iter().map(str::to_string).collect())),
        }
    }

    /// [`Constraint::parse`] for a setting whose default is `default`: the ranges of a float
    /// setting are float ranges (`0.25-10`), and a list of float values is still an enum.
    #[must_use]
    pub fn parse_for(values: &str, default: &Setting) -> Option<Constraint> {
        if !matches!(default, Setting::Float(_)) {
            return Self::parse(values);
        }
        let tokens = constraint_tokens(values);
        if tokens.is_empty() {
            return None;
        }

        let ranges: Option<Vec<(f64, f64)>> = tokens.iter().map(|t| parse_float_range_token(t)).collect();
        match ranges {
            Some(ranges) if tokens.iter().any(|t| t.parse::<f64>().is_err()) => Some(Constraint::FloatRange(ranges)),
            _ => Some(Constraint::Enum(tokens.into_iter().map(str::to_string).collect())),
        }
    }

    /// Returns the constraint's allowed values as individual tokens, e.g. `["left", "right"]` or
    /// `["-1", "0-9999"]`.
    #[must_use]
    pub fn tokens(&self) -> Vec<String> {
        match self {
            Constraint::Enum(values) => values.clone(),
            Constraint::Range(ranges) => ranges
                .iter()
                .map(|(lo, hi)| if lo == hi { lo.to_string() } else { format!("{lo}-{hi}") })
                .collect(),
            Constraint::FloatRange(ranges) => ranges
                .iter()
                .map(|(lo, hi)| if lo == hi { lo.to_string() } else { format!("{lo}-{hi}") })
                .collect(),
        }
    }

    /// Compact one-line form for tables, e.g. `left | right` or `-1 | 0-9999`.
    #[must_use]
    pub fn compact(&self) -> String {
        self.tokens().join(" | ")
    }

    /// Returns true when the given value satisfies the constraint.
    #[must_use]
    pub fn allows(&self, value: &Setting) -> bool {
        match self {
            Constraint::Enum(allowed) => {
                let v = value.value_string();
                allowed.iter().any(|a| a == &v)
            }
            Constraint::Range(ranges) => {
                // Compared in i128: a `UInt` past `i64::MAX` must not wrap into a range.
                let n = match value {
                    Setting::SInt(v) => *v as i128,
                    Setting::UInt(v) => *v as i128,
                    other => other.to_sint() as i128,
                };
                ranges
                    .iter()
                    .any(|(lo, hi)| n >= i128::from(*lo) && n <= i128::from(*hi))
            }
            Constraint::FloatRange(ranges) => {
                let n = value.to_float();
                ranges.iter().any(|(lo, hi)| n >= *lo && n <= *hi)
            }
        }
    }
}

impl Display for Constraint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "one of: {}", self.tokens().join(", "))
    }
}

/// The comma-separated tokens of a `values` field, trimmed, empty ones dropped.
fn constraint_tokens(values: &str) -> Vec<&str> {
    values.split(',').map(str::trim).filter(|s| !s.is_empty()).collect()
}

/// Splits `lo-hi` at the `-` that is not the leading sign of `lo`.
fn split_range(token: &str) -> Option<(&str, &str)> {
    let (pos, _) = token.char_indices().skip(1).find(|(_, c)| *c == '-')?;
    Some((&token[..pos], &token[pos + 1..]))
}

/// Parses a single token as either an integer literal (`-1` -> `(-1, -1)`) or an inclusive
/// `lo-hi` range (`0-9999` -> `(0, 9999)`, negatives allowed on either side). Returns `None`
/// when the token is not numeric.
fn parse_range_token(token: &str) -> Option<(i64, i64)> {
    if let Ok(n) = token.parse::<i64>() {
        return Some((n, n));
    }
    let (lo, hi) = split_range(token)?;
    Some((lo.parse().ok()?, hi.parse().ok()?))
}

/// [`parse_range_token`] for floats: `0.5` or `0.25-10`. Not-a-number bounds are refused.
fn parse_float_range_token(token: &str) -> Option<(f64, f64)> {
    let finite = |s: &str| s.parse::<f64>().ok().filter(|n| n.is_finite());
    if let Some(n) = finite(token) {
        return Some((n, n));
    }
    let (lo, hi) = split_range(token)?;
    Some((finite(lo)?, finite(hi)?))
}

/// What a setting's value means beyond its storage type, so a shell can show a fitting
/// control. Written as `kind` in `settings.json`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SettingKind {
    /// A string `#rrggbb` or `#rrggbbaa`.
    Color,
    /// An unsigned number of bytes. See [`parse_size`] and [`format_size`].
    Size,
}

impl SettingKind {
    /// The kind written as `name` in `settings.json`, `None` for an unknown name.
    #[must_use]
    pub fn parse(name: &str) -> Option<SettingKind> {
        match name {
            "color" => Some(SettingKind::Color),
            "size" => Some(SettingKind::Size),
            _ => None,
        }
    }

    /// The name of this kind in `settings.json`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            SettingKind::Color => "color",
            SettingKind::Size => "size",
        }
    }

    /// Whether a setting with this default may have this kind: a color is a string, a size
    /// is unsigned.
    #[must_use]
    pub fn fits(self, default: &Setting) -> bool {
        match self {
            SettingKind::Color => matches!(default, Setting::String(_)),
            SettingKind::Size => matches!(default, Setting::UInt(_)),
        }
    }

    /// Whether `value` is a valid value of this kind.
    #[must_use]
    pub fn allows(self, value: &Setting) -> bool {
        match (self, value) {
            (SettingKind::Color, Setting::String(s)) => parse_color(s).is_some(),
            (SettingKind::Size, Setting::UInt(_)) => true,
            _ => false,
        }
    }
}

/// Parses `#rrggbb` or `#rrggbbaa` (hex digits in either case) into `[r, g, b, a]`; alpha is
/// 255 when left out.
#[must_use]
pub fn parse_color(value: &str) -> Option<[u8; 4]> {
    let hex = value.strip_prefix('#')?;
    if !(hex.len() == 6 || hex.len() == 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    let alpha = if hex.len() == 8 { byte(6)? } else { 255 };
    Some([byte(0)?, byte(2)?, byte(4)?, alpha])
}

/// Byte units, largest first: for each step the decimal unit and the binary one.
const SIZE_UNITS: [(&str, u64); 8] = [
    ("TiB", 1 << 40),
    ("TB", 1_000_000_000_000),
    ("GiB", 1 << 30),
    ("GB", 1_000_000_000),
    ("MiB", 1 << 20),
    ("MB", 1_000_000),
    ("KiB", 1 << 10),
    ("KB", 1_000),
];

/// Parses a byte size: a plain number of bytes (`1024`), or a number and a unit (`10MB`,
/// `1.5 GiB`). Units are case-insensitive; `KB`/`MB`/`GB`/`TB` are powers of 1000,
/// `KiB`/`MiB`/`GiB`/`TiB` powers of 1024, and `B` (or `b`) is bytes, never bits. A fraction
/// is rounded to the nearest byte. `None` for anything else, a negative number, or a size
/// past `u64::MAX`.
#[must_use]
pub fn parse_size(value: &str) -> Option<u64> {
    let value = value.trim();
    let split = value
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let unit = unit.trim();

    let multiplier = if unit.is_empty() || unit.eq_ignore_ascii_case("b") {
        1
    } else {
        SIZE_UNITS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(unit))
            .map(|(_, multiplier)| *multiplier)?
    };

    if let Ok(whole) = number.parse::<u64>() {
        return whole.checked_mul(multiplier);
    }
    let fraction = number.parse::<f64>().ok().filter(|n| n.is_finite())?;
    let bytes = (fraction * multiplier as f64).round();
    // `u64::MAX as f64` rounds up to 2^64, which does not fit; stay below it.
    (bytes < u64::MAX as f64).then_some(bytes as u64)
}

/// Formats a byte count in the largest unit it is a whole multiple of: `10485760` -> `10 MiB`,
/// `1000000` -> `1 MB`, `1500` -> `1500 B`. [`parse_size`] reads it back to the same number.
#[must_use]
pub fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    SIZE_UNITS
        .iter()
        .find(|(_, multiplier)| bytes.is_multiple_of(*multiplier))
        .map_or_else(
            || format!("{bytes} B"),
            |(name, multiplier)| format!("{} {name}", bytes / multiplier),
        )
}

/// A key this setting took over from: a stored value under `key` moves to the new key once,
/// an unsigned value multiplied by `scale` (e.g. MiB to bytes).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Replaces {
    /// The old key, in the same key space as the setting's own (namespaced alike on merge).
    pub key: String,
    /// What an unsigned old value is multiplied by; 1 keeps it.
    pub scale: usize,
}

/// What one value of an enum setting means.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Choice {
    /// The value as stored (`nocss`).
    pub value: String,
    /// What a person reads instead (`No CSS list`).
    pub label: Option<String>,
    /// What choosing it does.
    pub description: Option<String>,
}

/// `SettingInfo` returns information about a given setting
#[derive(Clone, PartialEq, Debug)]
pub struct SettingInfo {
    /// Name of the key (dot notation, e.g. `dns.resolver.enabled`)
    pub key: String,
    /// Description of the setting
    pub description: String,
    /// Default setting if none has been specified
    pub default: Setting,
    /// Optional constraint restricting the values this setting may take.
    pub constraint: Option<Constraint>,
    /// What the value means beyond its type (a color, a byte size), if anything.
    pub kind: Option<SettingKind>,
    /// Labels and descriptions for the values of an enum setting, in the order of the
    /// constraint. Values with neither are left out.
    pub choices: Vec<Choice>,
    /// The old key this setting replaces, if it was renamed.
    pub replaces: Option<Replaces>,
    /// A short title for the setting ("Default size"); shells show the key without one.
    pub label: Option<String>,
    /// The unit of a number (`px`, `ms`, `s`), shown next to its value.
    pub unit: Option<String>,
    /// Names for values with a special meaning, e.g. `0` -> `off`.
    pub special: Vec<Special>,
    /// The value is read once (at startup, or when a zone starts), so a change shows only
    /// after a restart.
    pub restart: bool,
}

/// A value of a setting with a special meaning, and its name (`0` -> `off`).
#[derive(Clone, PartialEq, Debug)]
pub struct Special {
    pub value: Setting,
    pub name: String,
}

impl SettingInfo {
    /// A setting with only a key, description and default; every other field empty.
    #[must_use]
    pub fn new(key: impl Into<String>, description: impl Into<String>, default: Setting) -> Self {
        SettingInfo {
            key: key.into(),
            description: description.into(),
            default,
            constraint: None,
            kind: None,
            choices: Vec::new(),
            replaces: None,
            label: None,
            unit: None,
            special: Vec::new(),
            restart: false,
        }
    }

    /// The name of `value` when it has a special meaning (`off` for `0`).
    #[must_use]
    pub fn special_name(&self, value: &Setting) -> Option<&str> {
        self.special.iter().find(|s| &s.value == value).map(|s| s.name.as_str())
    }

    /// The label and description of enum value `value`, if it has either.
    #[must_use]
    pub fn choice(&self, value: &str) -> Option<&Choice> {
        self.choices.iter().find(|c| c.value == value)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn setting() {
        let s = Setting::from_str("b:true").unwrap();
        assert_eq!(s, Setting::Bool(true));
        assert!(s.to_bool());
        assert_eq!(1, s.to_sint());
        assert_eq!(1, s.to_uint());
        assert_eq!("true", s.to_string());
        assert_eq!(vec!("true"), s.to_map());

        let s = Setting::from_str("i:-1").unwrap();
        assert_eq!(s, Setting::SInt(-1));
        assert!(s.to_bool());
        assert_eq!(-1, s.to_sint());
        assert_eq!(18446744073709551615, s.to_uint());
        assert_eq!("-1", s.to_string());
        assert_eq!(vec!("-1"), s.to_map());

        let s = Setting::from_str("i:1").unwrap();
        assert_eq!(s, Setting::SInt(1));
        assert!(s.to_bool());
        assert_eq!(1, s.to_sint());
        assert_eq!(1, s.to_uint());
        assert_eq!("1", s.to_string());
        assert_eq!(vec!("1"), s.to_map());

        let s = Setting::from_str("s:hello world").unwrap();
        assert_eq!(s, Setting::String("hello world".into()));
        assert!(!s.to_bool());
        assert_eq!(0, s.to_sint());
        assert_eq!(0, s.to_uint());
        assert_eq!("hello world", s.to_string());
        assert_eq!(vec!("hello world"), s.to_map());

        let s = Setting::from_str("m:foo,bar,baz").unwrap();
        assert_eq!(s, Setting::Map(vec!["foo".into(), "bar".into(), "baz".into()]));
        assert!(s.to_bool());
        assert_eq!(3, s.to_sint());
        assert_eq!(3, s.to_uint());
        assert_eq!("foo,bar,baz", s.to_string());
        assert_eq!(vec!["foo", "bar", "baz"], s.to_map());

        let s = Setting::from_str("notexist:true");
        assert!(matches!(s, Err(Error::Config(_))));

        let s = Setting::from_str("b:foobar");
        assert!(matches!(s, Err(Error::Config(_))));

        let s = Setting::from_str("i:foobar");
        assert!(matches!(s, Err(Error::Config(_))));

        let s = Setting::from_str("u:-1");
        assert!(matches!(s, Err(Error::Config(_))));

        let s = Setting::from_str("s:true").unwrap();
        assert!(s.to_bool());
        assert_eq!(1, s.to_sint());
        assert_eq!(1, s.to_uint());

        let s = Setting::from_str("s:false").unwrap();
        assert!(!s.to_bool());
        assert_eq!(0, s.to_sint());
        assert_eq!(0, s.to_uint());

        let s = Setting::from_str("s:1").unwrap();
        assert!(s.to_bool());
        assert_eq!(1, s.to_sint());
        assert_eq!(1, s.to_uint());

        let s = Setting::from_str("s:0").unwrap();
        assert!(!s.to_bool());
        assert_eq!(0, s.to_sint());
        assert_eq!(0, s.to_uint());

        let s = Setting::from_str("s:on").unwrap();
        assert!(s.to_bool());
        assert_eq!(1, s.to_sint());
        assert_eq!(1, s.to_uint());

        let s = Setting::from_str("s:yes").unwrap();
        assert!(s.to_bool());
        assert_eq!(1, s.to_sint());
        assert_eq!(1, s.to_uint());

        let s = Setting::from_str("s:off").unwrap();
        assert!(!s.to_bool());
        assert_eq!(0, s.to_sint());
        assert_eq!(0, s.to_uint());
    }

    #[test]
    fn float_setting() {
        let s = Setting::from_str("f:1.5").unwrap();
        assert_eq!(s, Setting::Float(1.5));
        assert!(s.to_bool());
        assert_eq!(1.5, s.to_float());
        assert_eq!(1, s.to_sint());
        assert_eq!(1, s.to_uint());
        assert_eq!("1.5", s.to_string());

        let s = Setting::from_str("f:0").unwrap();
        assert_eq!(s, Setting::Float(0.0));
        assert!(!s.to_bool());
        assert_eq!(0.0, s.to_float());

        let s = Setting::from_str("f:-2.25").unwrap();
        assert_eq!(s, Setting::Float(-2.25));
        assert_eq!(-2.25, s.to_float());

        // cross-type coercions
        assert_eq!(3.0, Setting::UInt(3).to_float());
        assert_eq!(-7.0, Setting::SInt(-7).to_float());
        assert_eq!(1.0, Setting::Bool(true).to_float());

        assert!(Setting::from_str("f:notafloat").is_err());
    }

    #[test]
    fn constraint_enum() {
        let c = Constraint::parse("left,right").unwrap();
        assert_eq!(c, Constraint::Enum(vec!["left".into(), "right".into()]));
        assert!(c.allows(&Setting::Map(vec!["left".into()])));
        assert!(c.allows(&Setting::String("right".into())));
        assert!(!c.allows(&Setting::Map(vec!["middle".into()])));
    }

    #[test]
    fn constraint_range() {
        let c = Constraint::parse("-1,0-9999").unwrap();
        assert_eq!(c, Constraint::Range(vec![(-1, -1), (0, 9999)]));
        assert!(c.allows(&Setting::SInt(-1)));
        assert!(c.allows(&Setting::SInt(0)));
        assert!(c.allows(&Setting::SInt(9999)));
        assert!(!c.allows(&Setting::SInt(-2)));
        assert!(!c.allows(&Setting::SInt(10000)));
    }

    #[test]
    fn constraint_parse_edge_cases() {
        assert_eq!(Constraint::parse(""), None);
        // negative range bounds on both sides
        assert_eq!(Constraint::parse("-5--1"), Some(Constraint::Range(vec![(-5, -1)])));
    }
}

#[cfg(test)]
mod round_trip_tests {
    use super::*;

    #[test]
    fn display_round_trip() {
        for wire in [
            "b:true",
            "b:false",
            "i:-1",
            "i:42",
            "u:0",
            "u:9999",
            "f:1.5",
            "f:-2.25",
            "f:0",
            "s:hello world",
            "m:foo,bar,baz",
            "m:",
        ] {
            let s = Setting::from_str(wire).unwrap();
            assert_eq!(format!("{s}"), wire, "Display round-trip failed for {wire}");
            let s2 = Setting::from_str(&format!("{s}")).unwrap();
            assert_eq!(s, s2, "from_str(Display(s)) != s for {wire}");
        }
    }

    #[test]
    fn serde_round_trip() {
        for wire in ["b:true", "i:-42", "u:100", "f:3.14", "s:hello", "m:x,y,z", "m:"] {
            let s = Setting::from_str(wire).unwrap();
            let serialized = serde_json::to_string(&s).unwrap();
            let deserialized: Setting = serde_json::from_str(&serialized).unwrap();
            assert_eq!(s, deserialized, "serde round-trip failed for {wire}");
        }
    }
}

#[cfg(test)]
mod constraint_kind_tests {
    use super::*;

    #[test]
    fn a_list_of_numbers_is_a_choice() {
        // A range here would make a spin button that offers 3, which the store refuses.
        let c = Constraint::parse("1,2,4,8").unwrap();
        assert_eq!(
            c,
            Constraint::Enum(vec!["1".into(), "2".into(), "4".into(), "8".into()])
        );
        assert!(c.allows(&Setting::UInt(4)));
        assert!(!c.allows(&Setting::UInt(3)));
    }

    #[test]
    fn a_number_list_with_a_range_is_a_range() {
        let c = Constraint::parse("-1,0-9999").unwrap();
        assert_eq!(c, Constraint::Range(vec![(-1, -1), (0, 9999)]));
    }

    #[test]
    fn a_range_past_isize_on_32_bit_still_parses() {
        let c = Constraint::parse("0-4294967295").unwrap();
        assert_eq!(c, Constraint::Range(vec![(0, 4_294_967_295)]));
        assert!(c.allows(&Setting::UInt(4_294_967_295)));
    }

    #[test]
    fn a_huge_unsigned_value_does_not_wrap_into_a_range() {
        // `usize::MAX` through `to_sint` is -1, which `-1,0-9999` would let through.
        let c = Constraint::parse("-1,0-9999").unwrap();
        assert!(!c.allows(&Setting::UInt(usize::MAX)));
    }

    #[test]
    fn a_float_setting_gets_float_ranges() {
        let c = Constraint::parse_for("0.25-10", &Setting::Float(1.0)).unwrap();
        assert_eq!(c, Constraint::FloatRange(vec![(0.25, 10.0)]));
        assert!(c.allows(&Setting::Float(0.25)));
        assert!(c.allows(&Setting::Float(10.0)));
        assert!(!c.allows(&Setting::Float(10.5)));
        assert!(!c.allows(&Setting::Float(0.2)));
        assert_eq!(c.compact(), "0.25-10");
    }

    #[test]
    fn a_whole_number_float_range_stays_a_float_range() {
        // `1-10` on a float must not truncate 10.5 to 10 and let it through.
        let c = Constraint::parse_for("1-10", &Setting::Float(2.0)).unwrap();
        assert_eq!(c, Constraint::FloatRange(vec![(1.0, 10.0)]));
        assert!(!c.allows(&Setting::Float(10.5)));
    }

    #[test]
    fn float_range_edge_cases() {
        let f = Setting::Float(0.0);
        assert_eq!(
            Constraint::parse_for("-2.5--0.5", &f),
            Some(Constraint::FloatRange(vec![(-2.5, -0.5)]))
        );
        assert_eq!(
            Constraint::parse_for("0-NaN", &f),
            Some(Constraint::Enum(vec!["0-NaN".into()]))
        );
        assert_eq!(Constraint::parse_for("", &f), None);
    }

    #[test]
    fn a_non_ascii_token_does_not_panic() {
        assert_eq!(Constraint::parse("é-1"), Some(Constraint::Enum(vec!["é-1".into()])));
        assert_eq!(
            Constraint::parse_for("é-1", &Setting::Float(0.0)),
            Some(Constraint::Enum(vec!["é-1".into()]))
        );
    }

    #[test]
    fn sizes_parse_in_decimal_and_binary_units() {
        assert_eq!(parse_size("1024"), Some(1024));
        assert_eq!(parse_size("1MB"), Some(1_000_000));
        assert_eq!(parse_size("1MiB"), Some(1_048_576));
        assert_eq!(parse_size("1 mib"), Some(1_048_576));
        assert_eq!(parse_size("1Kb"), Some(1000), "b is bytes, not bits");
        assert_eq!(parse_size("2kib"), Some(2048));
        assert_eq!(parse_size("1Gb"), Some(1_000_000_000));
        assert_eq!(parse_size("1GiB"), Some(1 << 30));
        assert_eq!(parse_size("1.5 KiB"), Some(1536));
        assert_eq!(parse_size("0.3 KiB"), Some(307), "rounded to the nearest byte");
        assert_eq!(parse_size("512 b"), Some(512));
        assert_eq!(parse_size("  10 MB  "), Some(10_000_000));
    }

    #[test]
    fn sizes_refuse_what_is_not_a_size() {
        for bad in [
            "",
            "MB",
            "-1",
            "-1MB",
            "10 XB",
            "10 M",
            "1e3",
            "1.2.3",
            "ten",
            "18446744073709551616",
            "17179869184GiB",
        ] {
            assert_eq!(parse_size(bad), None, "{bad:?} must not parse");
        }
    }

    #[test]
    fn sizes_format_in_the_largest_exact_unit() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1500), "1500 B");
        assert_eq!(format_size(1000), "1 KB");
        assert_eq!(format_size(1024), "1 KiB");
        assert_eq!(format_size(10_485_760), "10 MiB");
        assert_eq!(format_size(10_000_000), "10 MB");
        assert_eq!(format_size(1_024_000), "1000 KiB");
        assert_eq!(format_size(4_294_967_295), "4294967295 B");
        assert_eq!(format_size(1 << 40), "1 TiB");
    }

    #[test]
    fn a_formatted_size_reads_back_the_same() {
        for bytes in [
            0,
            1,
            999,
            1000,
            1024,
            1500,
            1_024_000,
            10_485_760,
            4_294_967_295,
            u64::MAX,
        ] {
            assert_eq!(parse_size(&format_size(bytes)), Some(bytes), "{bytes}");
        }
    }

    #[test]
    fn colors_parse_with_and_without_alpha() {
        assert_eq!(parse_color("#ff8000"), Some([255, 128, 0, 255]));
        assert_eq!(parse_color("#FF800080"), Some([255, 128, 0, 128]));
        for bad in [
            "ff8000",
            "#ff800",
            "#ff80000",
            "#gg8000",
            "#ff8000ff00",
            "",
            "#",
            "#fé8000",
        ] {
            assert_eq!(parse_color(bad), None, "{bad:?} must not parse");
        }
    }

    #[test]
    fn a_kind_fits_only_its_storage_type() {
        assert!(SettingKind::Color.fits(&Setting::String(String::new())));
        assert!(!SettingKind::Color.fits(&Setting::UInt(0)));
        assert!(SettingKind::Size.fits(&Setting::UInt(0)));
        assert!(!SettingKind::Size.fits(&Setting::SInt(0)));
        assert_eq!(SettingKind::parse("size"), Some(SettingKind::Size));
        assert_eq!(SettingKind::parse("Size"), None);
    }
}
