//! An element's attribute list.
//!
//! DOM keeps attributes as an ordered list: a new attribute is appended, a changed value stays
//! where it is, and removing one keeps the order of the rest. Serialization and enumeration
//! (`element.attributes`, `getAttributeNames()`) follow that order.
//!
//! Almost every element has a handful of attributes, so the list is a plain `Vec` and a lookup
//! scans it. A tag can carry any number of attributes though, and the tokenizer looks each one
//! up as it reads it, so past `INDEX_FROM` entries the list also keeps a name index and a
//! lookup is hashed.
//!
//! Equality ignores order: "the same attributes" in DOM (`isEqualNode`) and in the parser's
//! list of active formatting elements compares them as a set.
//!
//! A name and a value are [`DomString`]s, so the ones a script set keep their lone surrogates.
//! Names are looked up by code units. The readers get the text, with a lone surrogate as
//! U+FFFD; [`Attributes::get_dom`] and [`Attributes::iter_dom`] give what was set.

use crate::dom_string::DomString;
use crate::memory::{HeapSize, Walk};
use crate::position_index::{PositionIndex, INDEX_FROM};
use std::fmt;

/// A name to look an attribute up by: text, or a [`DomString`] with its lone surrogates.
pub trait AttributeName {
    /// The name's WTF-8 bytes, see [`DomString::as_wtf8`].
    fn wtf8(&self) -> &[u8];
    /// The name's text, `None` when it holds a lone surrogate.
    fn as_text(&self) -> Option<&str>;
    fn to_dom_string(&self) -> DomString;
}

impl AttributeName for str {
    fn wtf8(&self) -> &[u8] {
        self.as_bytes()
    }

    fn as_text(&self) -> Option<&str> {
        Some(self)
    }

    fn to_dom_string(&self) -> DomString {
        DomString::from(self)
    }
}

impl AttributeName for String {
    fn wtf8(&self) -> &[u8] {
        self.as_bytes()
    }

    fn as_text(&self) -> Option<&str> {
        Some(self)
    }

    fn to_dom_string(&self) -> DomString {
        DomString::from(self.as_str())
    }
}

impl AttributeName for DomString {
    fn wtf8(&self) -> &[u8] {
        self.as_wtf8()
    }

    fn as_text(&self) -> Option<&str> {
        self.as_str()
    }

    fn to_dom_string(&self) -> DomString {
        self.clone()
    }
}

#[derive(Clone, Default)]
pub struct Attributes {
    entries: Vec<(DomString, DomString)>,
    /// Only there once the list has grown past `INDEX_FROM`.
    index: Option<Box<PositionIndex>>,
}

fn pair(entry: &(DomString, DomString)) -> (&str, &str) {
    (entry.0.lossy(), entry.1.lossy())
}

fn name_of(entry: &(DomString, DomString)) -> &[u8] {
    entry.0.as_wtf8()
}

impl Attributes {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn position<N: AttributeName + ?Sized>(&self, name: &N) -> Option<usize> {
        let name = name.wtf8();
        match &self.index {
            Some(index) => index.find(&self.entries, name, name_of),
            None => self.entries.iter().position(|(n, _)| n.as_wtf8() == name),
        }
    }

    fn rebuild_index(&mut self) {
        self.index = (self.entries.len() > INDEX_FROM).then(|| Box::new(PositionIndex::new(&self.entries, name_of)));
    }

    /// The value's text: a lone surrogate in it reads as U+FFFD.
    #[must_use]
    pub fn get<N: AttributeName + ?Sized>(&self, name: &N) -> Option<&str> {
        self.get_dom(name).map(DomString::lossy)
    }

    /// The value as it was set, lone surrogates kept.
    #[must_use]
    pub fn get_dom<N: AttributeName + ?Sized>(&self, name: &N) -> Option<&DomString> {
        self.position(name).map(|pos| &self.entries[pos].1)
    }

    pub fn get_mut<N: AttributeName + ?Sized>(&mut self, name: &N) -> Option<&mut DomString> {
        self.position(name).map(|pos| &mut self.entries[pos].1)
    }

    #[must_use]
    pub fn contains_key<N: AttributeName + ?Sized>(&self, name: &N) -> bool {
        self.position(name).is_some()
    }

    /// Appends a new attribute, or replaces the value of an existing one in place. Returns the
    /// old value.
    pub fn insert(&mut self, name: impl Into<DomString>, value: impl Into<DomString>) -> Option<DomString> {
        let (name, value) = (name.into(), value.into());
        let found = match &mut self.index {
            Some(index) => index.find_or_reserve(&self.entries, name.as_wtf8(), name_of),
            None => self.entries.iter().position(|(n, _)| *n == name),
        };
        if let Some(pos) = found {
            return Some(std::mem::replace(&mut self.entries[pos].1, value));
        }
        self.entries.push((name, value));
        if self.index.is_none() && self.entries.len() > INDEX_FROM {
            self.rebuild_index();
        }
        None
    }

    /// Removes an attribute, keeping the order of the rest. Returns its value.
    pub fn remove<N: AttributeName + ?Sized>(&mut self, name: &N) -> Option<DomString> {
        let pos = self.position(name)?;
        if let Some(index) = &mut self.index {
            index.remove(name.wtf8(), pos);
        }
        Some(self.entries.remove(pos).1)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.index = None;
    }

    /// Moves the attributes out into a list sized to fit, and leaves this one empty with its
    /// buffer kept. The tokenizer collects every tag's attributes in one such buffer, so the
    /// list an element keeps has no spare room and the buffer does not regrow for each tag.
    #[must_use]
    pub fn take_exact(&mut self) -> Self {
        let mut entries = Vec::with_capacity(self.entries.len());
        entries.append(&mut self.entries);
        Self {
            entries,
            index: self.index.take(),
        }
    }

    /// Attributes in list order, each name and value as its text.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        self.entries.iter().map(pair)
    }

    /// Attributes in list order, names and values as they were set.
    pub fn iter_dom(&self) -> impl ExactSizeIterator<Item = (&DomString, &DomString)> {
        self.entries.iter().map(|(name, value)| (name, value))
    }

    pub fn keys(&self) -> impl ExactSizeIterator<Item = &str> {
        self.entries.iter().map(|(name, _)| name.lossy())
    }

    pub fn values(&self) -> impl ExactSizeIterator<Item = &str> {
        self.entries.iter().map(|(_, value)| value.lossy())
    }

    pub fn values_mut(&mut self) -> impl ExactSizeIterator<Item = &mut DomString> {
        self.entries.iter_mut().map(|(_, value)| value)
    }

    /// Keeps the attributes for which `keep` returns true, in order.
    pub fn retain(&mut self, mut keep: impl FnMut(&DomString, &mut DomString) -> bool) {
        let before = self.entries.len();
        self.entries.retain_mut(|(name, value)| keep(name, value));
        if self.entries.len() != before && self.index.is_some() {
            self.rebuild_index();
        }
    }
}

impl PartialEq for Attributes {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .entries
                .iter()
                .all(|(name, value)| other.get_dom(name) == Some(value))
    }
}

impl Eq for Attributes {}

impl fmt::Debug for Attributes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Entries<'a>(&'a Attributes);
        impl fmt::Debug for Entries<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_map()
                    .entries(self.0.entries.iter().map(|(name, value)| (name, value)))
                    .finish()
            }
        }
        f.debug_struct("Attributes").field("entries", &Entries(self)).finish()
    }
}

impl<N: Into<DomString>, V: Into<DomString>> Extend<(N, V)> for Attributes {
    fn extend<I: IntoIterator<Item = (N, V)>>(&mut self, iter: I) {
        for (name, value) in iter {
            self.insert(name, value);
        }
    }
}

impl<N: Into<DomString>, V: Into<DomString>> FromIterator<(N, V)> for Attributes {
    fn from_iter<I: IntoIterator<Item = (N, V)>>(iter: I) -> Self {
        let iter = iter.into_iter();
        let mut attributes = Self {
            entries: Vec::with_capacity(iter.size_hint().0),
            index: None,
        };
        attributes.extend(iter);
        attributes
    }
}

impl<K: Into<DomString>, V: Into<DomString>, const N: usize> From<[(K, V); N]> for Attributes {
    fn from(entries: [(K, V); N]) -> Self {
        entries.into_iter().collect()
    }
}

impl IntoIterator for Attributes {
    type Item = (DomString, DomString);
    type IntoIter = std::vec::IntoIter<(DomString, DomString)>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl<'a> IntoIterator for &'a Attributes {
    type Item = (&'a str, &'a str);
    type IntoIter =
        std::iter::Map<std::slice::Iter<'a, (DomString, DomString)>, fn(&'a (DomString, DomString)) -> Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter().map(pair)
    }
}

impl HeapSize for Attributes {
    fn heap_size(&self, walk: &mut Walk) {
        walk.bytes(self.entries.capacity() * size_of::<(DomString, DomString)>());
        for (name, value) in &self.entries {
            name.heap_size(walk);
            value.heap_size(walk);
        }
        if let Some(index) = &self.index {
            index.heap_size(walk);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(pairs: &[(&str, &str)]) -> Attributes {
        pairs.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect()
    }

    fn names(a: &Attributes) -> Vec<&str> {
        a.keys().collect()
    }

    #[test]
    fn keeps_insertion_order() {
        let a = attrs(&[("id", "t"), ("width", "20"), ("height", "10")]);
        assert_eq!(names(&a), ["id", "width", "height"]);
    }

    #[test]
    fn a_changed_value_stays_in_place() {
        let mut a = attrs(&[("id", "t"), ("width", "20"), ("height", "10")]);
        assert_eq!(a.insert("width", "30"), Some("20".into()));
        assert_eq!(names(&a), ["id", "width", "height"]);
        assert_eq!(a.get("width"), Some("30"));
    }

    #[test]
    fn removing_keeps_the_order_of_the_rest() {
        let mut a = attrs(&[("id", "t"), ("width", "20"), ("height", "10")]);
        assert_eq!(a.remove("width"), Some("20".into()));
        assert_eq!(a.remove("width"), None);
        assert_eq!(names(&a), ["id", "height"]);
    }

    #[test]
    fn equality_ignores_order() {
        let a = attrs(&[("a", "1"), ("b", "2")]);
        assert_eq!(a, attrs(&[("b", "2"), ("a", "1")]));
        assert_ne!(a, attrs(&[("a", "1"), ("b", "3")]));
        assert_ne!(a, attrs(&[("a", "1")]));
    }

    fn many(n: usize) -> Attributes {
        (0..n).map(|i| (format!("a{i}"), i.to_string())).collect()
    }

    fn heap(a: &Attributes) -> usize {
        let mut walk = Walk::new();
        a.heap_size(&mut walk);
        walk.owned()
    }

    #[test]
    fn a_short_list_costs_one_entry_per_attribute() {
        let a = attrs(&[("id", "t")]).take_exact();
        assert_eq!(heap(&a), size_of::<(DomString, DomString)>() + "id".len() + "t".len());
    }

    #[test]
    fn a_collected_list_is_sized_to_fit() {
        let a: Attributes = [("viewBox".to_string(), "0 0 1 1".to_string())].into_iter().collect();
        assert_eq!(
            heap(&a),
            size_of::<(DomString, DomString)>() + "viewBox".len() + "0 0 1 1".len()
        );
    }

    /// The index box is counted once, by the walk of the box.
    #[test]
    fn a_long_list_counts_its_index_once() {
        let a = many(INDEX_FROM + 1);
        let index = a.index.as_deref().expect("indexed");
        let mut walk = Walk::new();
        index.heap_size(&mut walk);
        let mut strings = Walk::new();
        for (name, value) in &a.entries {
            name.heap_size(&mut strings);
            value.heap_size(&mut strings);
        }
        let strings = strings.owned();
        let expected = a.entries.capacity() * size_of::<(DomString, DomString)>()
            + strings
            + size_of::<PositionIndex>()
            + walk.owned();
        assert_eq!(heap(&a), expected);
    }

    #[test]
    fn take_exact_leaves_an_empty_list() {
        let mut a = many(20);
        let taken = a.take_exact();
        assert!(a.is_empty());
        assert!(!a.contains_key("a3"));
        a.insert("x", "1");
        assert_eq!(names(&a), ["x"]);
        assert_eq!(taken.len(), 20);
        assert_eq!(taken.get("a19"), Some("19"));
    }

    /// Past `INDEX_FROM` lookups go through the name index; it has to follow every change.
    #[test]
    fn a_long_list_finds_its_attributes() {
        let mut a = many(INDEX_FROM + 1);
        assert!(a.index.is_some());
        assert_eq!(a.insert("a3", "x"), Some("3".into()));
        assert_eq!(a.get("a3"), Some("x"));
        assert_eq!(a.remove("a0"), Some("0".into()));
        assert_eq!(a.remove("a0"), None);
        assert_eq!(names(&a)[..2], ["a1", "a2"]);
        for i in (1..=INDEX_FROM).filter(|&i| i != 3) {
            assert_eq!(a.get(&format!("a{i}")), Some(i.to_string().as_str()));
        }
        a.insert("new", "n");
        assert_eq!(a.get("new"), Some("n"));
        assert_eq!(a.keys().last(), Some("new"));

        a.retain(|name, _| name != "a5" && name != "new");
        assert!(!a.contains_key("a5"));
        assert!(!a.contains_key("new"));
        assert_eq!(a.get("a6"), Some("6"));
        assert_eq!(a.get_mut("a16").map(|v| v.lossy()), Some("16"));

        a.clear();
        assert!(a.is_empty() && !a.contains_key("a6"));
    }

    #[test]
    fn a_list_that_shrinks_below_the_threshold_still_finds_its_attributes() {
        let mut a = many(INDEX_FROM + 1);
        a.retain(|name, _| name == "a2" || name == "a9");
        assert_eq!(names(&a), ["a2", "a9"]);
        assert_eq!(a.get("a9"), Some("9"));
        assert!(!a.contains_key("a1"));
    }

    #[test]
    fn equality_ignores_order_in_a_long_list() {
        let a = many(40);
        let mut reversed: Vec<_> = a.clone().into_iter().collect();
        reversed.reverse();
        let b: Attributes = reversed.into_iter().collect();
        assert_eq!(a, b);
        let mut c = b.clone();
        c.insert("a7", "changed");
        assert_ne!(a, c);
    }

    #[test]
    fn a_value_keeps_its_lone_surrogates_and_reads_as_text() {
        let lone = DomString::from_utf16(&[0x61, 0xD800]);
        let mut a = attrs(&[("x", "1")]);
        a.insert("v", lone.clone());
        assert_eq!(a.get_dom("v"), Some(&lone));
        assert_eq!(a.get("v"), Some("a\u{fffd}"));
        assert_eq!(a.iter().last(), Some(("v", "a\u{fffd}")));
        assert_eq!(a.values().last(), Some("a\u{fffd}"));
        assert_ne!(a, attrs(&[("x", "1"), ("v", "a\u{fffd}")]));
        assert_eq!(a.remove("v"), Some(lone));
    }

    #[test]
    fn debug_shows_the_entries_in_order() {
        let a = attrs(&[("b", "2"), ("a", "1")]);
        assert_eq!(format!("{a:?}"), r#"Attributes { entries: {"b": "2", "a": "1"} }"#);
    }

    #[test]
    fn a_name_with_a_lone_surrogate_is_its_own_attribute() {
        for n in [1, INDEX_FROM + 1] {
            let lone = DomString::from_utf16(&[0x61, 0xD800]);
            let mut a = many(n);
            a.insert("a\u{fffd}", "text");
            a.insert(lone.clone(), "lone");
            assert_eq!(a.get(&lone), Some("lone"));
            assert_eq!(a.get("a\u{fffd}"), Some("text"));
            assert_eq!(a.iter_dom().last(), Some((&lone, &DomString::from("lone"))));
            assert_eq!(a.iter().last(), Some(("a\u{fffd}", "lone")));
            assert_eq!(a.insert(lone.clone(), "again"), Some("lone".into()));
            assert_eq!(a.len(), n + 2);
            assert_eq!(a.remove(&lone), Some("again".into()));
            assert!(!a.contains_key(&lone));
            assert_eq!(a.get("a\u{fffd}"), Some("text"));
        }
    }
}
