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
//!
//! The DOM keeps attribute values and character data as `DomString`, so a script reads back
//! what it wrote. Everything else that reads them (selectors, layout, painting) wants text,
//! and [`DomString::lossy`] gives it, with a lone surrogate as U+FFFD.

use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::hash::{Hash, Hasher};

use crate::memory::{HeapSize, Walk};

/// WebIDL's `DOMString`: text whose lone surrogates are kept.
///
/// Two `DomString`s are equal when their code units are.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct DomString(Repr);

// One representation per value, so the derived `Eq` and `Hash` compare code units:
// `Wtf8` holds at least one lone surrogate, everything else is `Text`. Boxed, so a
// `DomString` is the size of a `String`.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Repr {
    Text(String),
    Wtf8(Box<Wtf8>),
}

impl Default for Repr {
    fn default() -> Self {
        Repr::Text(String::new())
    }
}

/// The WTF-8 bytes, and the text they read as with each lone surrogate as U+FFFD, so the
/// text view is free.
#[derive(Clone)]
struct Wtf8 {
    bytes: Vec<u8>,
    lossy: String,
}

impl Wtf8 {
    fn new(bytes: Vec<u8>) -> Self {
        let lossy = code_points(&bytes)
            .map(|cp| char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        Self { bytes, lossy }
    }
}

// `lossy` follows from `bytes`
impl PartialEq for Wtf8 {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl Eq for Wtf8 {}

impl Hash for Wtf8 {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.bytes.hash(state);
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
        DomString(Repr::Wtf8(Box::new(Wtf8::new(bytes))))
    }

    /// The UTF-16 code units, as a JS engine holds them.
    pub fn to_utf16(&self) -> Vec<u16> {
        match &self.0 {
            Repr::Text(text) => text.encode_utf16().collect(),
            Repr::Wtf8(wtf8) => {
                let mut units = Vec::with_capacity(wtf8.bytes.len());
                for cp in code_points(&wtf8.bytes) {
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

    /// Whether it holds no code units.
    pub fn is_empty(&self) -> bool {
        self.lossy().is_empty()
    }

    /// The text with each lone surrogate replaced by U+FFFD: WebIDL's `USVString`
    /// conversion, and what a `String` would have held. No copy.
    pub fn lossy(&self) -> &str {
        match &self.0 {
            Repr::Text(text) => text,
            Repr::Wtf8(wtf8) => &wtf8.lossy,
        }
    }

    /// [`DomString::lossy`], as a `Cow`.
    pub fn to_string_lossy(&self) -> Cow<'_, str> {
        Cow::Borrowed(self.lossy())
    }

    /// Appends `text`. Text has no surrogates, so a lone one before it stays lone.
    pub fn push_str(&mut self, text: &str) {
        match &mut self.0 {
            Repr::Text(own) => own.push_str(text),
            Repr::Wtf8(wtf8) => {
                wtf8.bytes.extend_from_slice(text.as_bytes());
                wtf8.lossy.push_str(text);
            }
        }
    }

    /// The strings one after the other. A high surrogate at the end of one and a low one at
    /// the start of the next make a pair, as they do when a JS engine joins the code units.
    pub fn concat<'a>(parts: impl IntoIterator<Item = &'a DomString>) -> DomString {
        let parts: Vec<&DomString> = parts.into_iter().collect();
        if parts.iter().all(|part| part.as_str().is_some()) {
            return DomString(Repr::Text(parts.iter().map(|part| part.lossy()).collect()));
        }
        let units: Vec<u16> = parts.iter().flat_map(|part| part.to_utf16()).collect();
        DomString::from_utf16(&units)
    }

    /// The parts with `separator` between each two.
    pub fn join(parts: &[DomString], separator: &str) -> DomString {
        let separator = DomString::from(separator);
        let mut all = Vec::with_capacity(parts.len() * 2);
        for (at, part) in parts.iter().enumerate() {
            if at > 0 {
                all.push(&separator);
            }
            all.push(part);
        }
        DomString::concat(all)
    }

    /// The pieces between runs of ASCII whitespace, none of them empty. ASCII never occurs
    /// inside a WTF-8 sequence, so splitting the bytes keeps every lone surrogate whole.
    pub fn split_ascii_whitespace(&self) -> impl Iterator<Item = DomString> + '_ {
        self.as_wtf8()
            .split(u8::is_ascii_whitespace)
            .filter(|piece| !piece.is_empty())
            .map(|piece| DomString::from_wtf8(piece.to_vec()))
    }

    /// The WTF-8 bytes. Each code unit sequence has one encoding, so two strings have the
    /// same bytes exactly when they have the same code units, and text without a lone
    /// surrogate has its UTF-8 bytes: a key to hash and compare by code units.
    pub fn as_wtf8(&self) -> &[u8] {
        match &self.0 {
            Repr::Text(text) => text.as_bytes(),
            Repr::Wtf8(wtf8) => &wtf8.bytes,
        }
    }

    /// The string with its ASCII upper case letters in lower case; lone surrogates are kept.
    #[must_use]
    pub fn to_ascii_lowercase(&self) -> DomString {
        DomString::from_wtf8(self.as_wtf8().to_ascii_lowercase())
    }

    /// The string these WTF-8 bytes encode.
    fn from_wtf8(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(text) => DomString(Repr::Text(text)),
            Err(error) => DomString(Repr::Wtf8(Box::new(Wtf8::new(error.into_bytes())))),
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
            Repr::Wtf8(wtf8) => {
                f.write_str("\"")?;
                for cp in code_points(&wtf8.bytes) {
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

impl HeapSize for DomString {
    fn heap_size(&self, walk: &mut Walk) {
        match &self.0 {
            Repr::Text(text) => text.heap_size(walk),
            Repr::Wtf8(wtf8) => {
                walk.bytes(size_of::<Wtf8>() + wtf8.bytes.capacity());
                wtf8.lossy.heap_size(walk);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn dom_string_code_units_survive_a_round_trip() {
        let cases: &[&[u16]] = &[
            &[],
            &[0x61],
            &[0xD800],
            &[0xDC00],
            &[0xDBFF],
            &[0xDFFF],
            // a reversed pair is two lone surrogates
            &[0xDC00, 0xD800],
            &[0x61, 0xD800, 0x62],
            &[0xD800, 0xD800],
            // a pair, then a lone high one at the end
            &[0xD83D, 0xDE00, 0xD83D],
            &[0x7F, 0x80, 0x7FF, 0x800, 0xFFFF, 0xD800],
        ];
        for &units in cases {
            assert_eq!(DomString::from_utf16(units).to_utf16(), units, "{units:x?}");
        }
    }

    #[test]
    fn dom_string_without_a_lone_surrogate_is_a_str() {
        let pair = DomString::from_utf16(&[0x61, 0xD83D, 0xDE00]);
        assert_eq!(pair.as_str(), Some("a\u{1F600}"));
        assert_eq!(DomString::from_utf16(&[]).as_str(), Some(""));
        assert_eq!(DomString::from_utf16(&[0x61, 0xD800]).as_str(), None);
        assert_eq!(DomString::from("abc").to_utf16(), [0x61, 0x62, 0x63]);
    }

    #[test]
    fn dom_string_lossy_text_is_the_usvstring_conversion() {
        let cases: &[&[u16]] = &[
            &[0x61, 0xD800, 0x62],
            &[0xDC00, 0xD800],
            &[0xD83D, 0xDE00, 0xDFFF],
            &[0x20AC],
        ];
        for &units in cases {
            let usv = String::from_utf16_lossy(units);
            assert_eq!(DomString::from_utf16(units).to_string_lossy(), usv, "{units:x?}");
        }
    }

    #[test]
    fn dom_strings_are_equal_by_code_units() {
        let lone = DomString::from_utf16(&[0xD800]);
        let replaced = DomString::from_utf16(&[0xFFFD]);
        assert_ne!(lone, replaced);
        assert_eq!(lone, DomString::from_utf16(&[0xD800]));
        assert_eq!(replaced, DomString::from("\u{FFFD}"));
        assert_eq!(DomString::from_utf16(&[0x61]), DomString::from(String::from("a")));
        assert!(replaced == "\u{FFFD}" && lone != "\u{FFFD}");
        let set: HashSet<DomString> = [lone.clone(), replaced, DomString::from_utf16(&[0xD800])].into();
        assert_eq!(set.len(), 2);
        assert!(set.contains(&lone));
    }

    #[test]
    fn dom_string_debug_shows_lone_surrogates() {
        assert_eq!(
            format!("{:?}", DomString::from_utf16(&[0x61, 0xD800, 0x22])),
            "\"a\\u{d800}\\\"\""
        );
        assert_eq!(format!("{:?}", DomString::from("a\"")), "\"a\\\"\"");
        // escaped as `str` escapes it, with or without a lone surrogate
        let text = DomString::from_utf16(&[0x27, 0x0A, 0x5C]);
        assert_eq!(format!("{text:?}"), format!("{:?}", "'\n\\"));
        let lone = DomString::from_utf16(&[0x27, 0x0A, 0x5C, 0xD800]);
        assert_eq!(format!("{lone:?}"), r#""'\n\\\u{d800}""#);
    }

    #[test]
    fn lower_casing_keeps_lone_surrogates() {
        let mixed = DomString::from_utf16(&[0x41, 0xD800, 0x62, 0xC9]);
        assert_eq!(mixed.to_ascii_lowercase().to_utf16(), [0x61, 0xD800, 0x62, 0xC9]);
        assert_eq!(DomString::from("AbC").to_ascii_lowercase(), "abc");
    }

    #[test]
    fn the_wtf8_bytes_tell_code_units_apart() {
        let lone = DomString::from_utf16(&[0xD800]);
        let replaced = DomString::from("\u{fffd}");
        assert_ne!(lone.as_wtf8(), replaced.as_wtf8());
        assert_eq!(replaced.as_wtf8(), "\u{fffd}".as_bytes());
        assert_eq!(lone.as_wtf8(), DomString::from_utf16(&[0xD800]).as_wtf8());
    }

    #[test]
    fn a_dom_string_is_the_size_of_a_string() {
        assert_eq!(size_of::<DomString>(), size_of::<String>());
    }

    #[test]
    fn the_lossy_text_of_a_lone_surrogate_is_kept_beside_it() {
        let lone = DomString::from_utf16(&[0x61, 0xD800, 0x62]);
        assert_eq!(lone.lossy(), "a\u{FFFD}b");
        assert_eq!(DomString::from("ab").lossy(), "ab");
    }

    #[test]
    fn pushed_text_keeps_a_lone_surrogate_lone() {
        let mut lone = DomString::from_utf16(&[0xD83D]);
        lone.push_str("x");
        assert_eq!(lone.to_utf16(), [0xD83D, 0x78]);
        assert_eq!(lone.lossy(), "\u{FFFD}x");
        let mut text = DomString::from("a");
        text.push_str("b");
        assert_eq!(text.as_str(), Some("ab"));
    }

    #[test]
    fn concatenated_halves_make_a_pair() {
        let high = DomString::from_utf16(&[0xD83D]);
        let low = DomString::from_utf16(&[0xDE00]);
        let joined = DomString::concat([&DomString::from("a"), &high, &low]);
        assert_eq!(joined.as_str(), Some("a\u{1F600}"));
        let reversed = DomString::concat([&low, &high]);
        assert_eq!(reversed.to_utf16(), [0xDE00, 0xD83D]);
        assert_eq!(DomString::concat([&DomString::from("a"), &DomString::from("b")]), "ab");
        assert_eq!(DomString::concat([]), "");
    }

    #[test]
    fn splitting_on_ascii_whitespace_keeps_lone_surrogates() {
        let value = DomString::from_utf16(&[0x20, 0xD800, 0x61, 0x09, 0x62, 0x0C, 0x0C, 0xDC00, 0x20]);
        let pieces: Vec<DomString> = value.split_ascii_whitespace().collect();
        assert_eq!(
            pieces,
            [
                DomString::from_utf16(&[0xD800, 0x61]),
                DomString::from("b"),
                DomString::from_utf16(&[0xDC00]),
            ]
        );
        // a piece without a lone surrogate is text again
        assert_eq!(pieces[1].as_str(), Some("b"));
        let text: Vec<DomString> = DomString::from(" a  b ").split_ascii_whitespace().collect();
        assert_eq!(text, [DomString::from("a"), DomString::from("b")]);
        assert_eq!(DomString::from(" \t").split_ascii_whitespace().count(), 0);
    }

    #[test]
    fn joined_parts_keep_their_lone_surrogates() {
        let parts = [DomString::from_utf16(&[0xD83D]), DomString::from("b")];
        assert_eq!(DomString::join(&parts, " ").to_utf16(), [0xD83D, 0x20, 0x62]);
        assert_eq!(DomString::join(&[], " "), "");
        // with no separator, halves pair up as in `concat`
        let halves = [DomString::from_utf16(&[0xD83D]), DomString::from_utf16(&[0xDE00])];
        assert_eq!(DomString::join(&halves, ""), "\u{1F600}");
    }

    #[test]
    fn a_lone_surrogate_counts_its_box_and_both_buffers() {
        let lone = DomString::from_utf16(&[0xD800]);
        let Repr::Wtf8(wtf8) = &lone.0 else {
            panic!("a lone surrogate is WTF-8");
        };
        let mut walk = Walk::new();
        lone.heap_size(&mut walk);
        assert_eq!(
            walk.owned(),
            size_of::<Wtf8>() + wtf8.bytes.capacity() + wtf8.lossy.capacity()
        );
    }
}
