//! [`DomString`]: WebIDL's `DOMString`, which keeps lone surrogates.
//!
//! A JS string is a sequence of UTF-16 code units, and nothing stops a script from making
//! one with a lone surrogate (`'\uD800'`). WebIDL's `DOMString` keeps those code units; its
//! `USVString` replaces each lone surrogate with U+FFFD. A Rust `String` can only be the
//! latter, so `DOMString` gets its own type.
//!
//! A `DomString` is held as WTF-8: UTF-8 that also encodes a lone surrogate, as the
//! three bytes UTF-8 would give it if it were a code point. Text without a lone surrogate
//! is plain UTF-8, and [`DomString::as_str`] gives it as a `&str` without a copy or a scan.

use std::borrow::Cow;
use std::fmt::{self, Write as _};

/// WebIDL's `DOMString`: text whose lone surrogates are kept.
///
/// Two `DomString`s are equal when their code units are.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct DomString(Repr);

// One representation per value, so the derived `Eq` and `Hash` compare code units:
// `Wtf8` holds at least one lone surrogate, everything else is `Text`.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Repr {
    Text(String),
    Wtf8(Vec<u8>),
}

impl Default for Repr {
    fn default() -> Self {
        Repr::Text(String::new())
    }
}

impl DomString {
    /// The string of these UTF-16 code units.
    pub fn from_utf16(units: &[u16]) -> Self {
        if let Ok(text) = String::from_utf16(units) {
            return DomString(Repr::Text(text));
        }
        let mut bytes = Vec::with_capacity(units.len() * 3);
        for unit in char::decode_utf16(units.iter().copied()) {
            match unit {
                Ok(c) => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
                Err(lone) => {
                    let u = lone.unpaired_surrogate();
                    bytes.extend_from_slice(&[
                        0xE0 | (u >> 12) as u8,
                        0x80 | ((u >> 6) & 0x3F) as u8,
                        0x80 | (u & 0x3F) as u8,
                    ]);
                }
            }
        }
        DomString(Repr::Wtf8(bytes))
    }

    /// The UTF-16 code units, as a JS engine holds them.
    pub fn to_utf16(&self) -> Vec<u16> {
        match &self.0 {
            Repr::Text(text) => text.encode_utf16().collect(),
            Repr::Wtf8(bytes) => {
                let mut units = Vec::with_capacity(bytes.len());
                for cp in code_points(bytes) {
                    match char::from_u32(cp) {
                        Some(c) => units.extend_from_slice(c.encode_utf16(&mut [0; 2])),
                        // a lone surrogate, which fits a unit
                        None => units.push(cp as u16),
                    }
                }
                units
            }
        }
    }

    /// The text, `None` when it holds a lone surrogate.
    pub fn as_str(&self) -> Option<&str> {
        match &self.0 {
            Repr::Text(text) => Some(text),
            Repr::Wtf8(_) => None,
        }
    }

    /// The text with each lone surrogate replaced by U+FFFD: WebIDL's `USVString`
    /// conversion, and what a `String` would have held.
    pub fn to_string_lossy(&self) -> Cow<'_, str> {
        match &self.0 {
            Repr::Text(text) => Cow::Borrowed(text),
            Repr::Wtf8(bytes) => Cow::Owned(
                code_points(bytes)
                    .map(|cp| char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect(),
            ),
        }
    }
}

/// The code points of WTF-8 made by `from_utf16`, lone surrogates included.
fn code_points(bytes: &[u8]) -> impl Iterator<Item = u32> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        let lead = *bytes.get(at)?;
        let (len, bits) = match lead {
            0x00..=0x7F => (1, u32::from(lead)),
            0xC0..=0xDF => (2, u32::from(lead & 0x1F)),
            0xE0..=0xEF => (3, u32::from(lead & 0x0F)),
            _ => (4, u32::from(lead & 0x07)),
        };
        let cp = bytes
            .get(at + 1..at + len)?
            .iter()
            .fold(bits, |cp, &byte| cp << 6 | u32::from(byte & 0x3F));
        at += len;
        Some(cp)
    })
}

impl From<&str> for DomString {
    fn from(text: &str) -> Self {
        DomString(Repr::Text(text.to_owned()))
    }
}

impl From<String> for DomString {
    fn from(text: String) -> Self {
        DomString(Repr::Text(text))
    }
}

impl PartialEq<str> for DomString {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == Some(other)
    }
}

impl PartialEq<&str> for DomString {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == Some(*other)
    }
}

/// As a string literal, with a lone surrogate as `\u{d800}`.
impl fmt::Debug for DomString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Repr::Text(text) => fmt::Debug::fmt(text, f),
            Repr::Wtf8(bytes) => {
                f.write_str("\"")?;
                for cp in code_points(bytes) {
                    match char::from_u32(cp) {
                        // as `str` writes it: a quote is escaped only in a char literal
                        Some('\'') => f.write_char('\'')?,
                        Some(c) => write!(f, "{}", c.escape_debug())?,
                        None => write!(f, "\\u{{{cp:x}}}")?,
                    }
                }
                f.write_str("\"")
            }
        }
    }
}
