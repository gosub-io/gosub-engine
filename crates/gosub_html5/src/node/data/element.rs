use crate::node::elements::{
    FORMATTING_HTML_ELEMENTS, SPECIAL_HTML_ELEMENTS, SPECIAL_MATHML_ELEMENTS, SPECIAL_SVG_ELEMENTS,
};
use crate::node::{HTML_NAMESPACE, MATHML_NAMESPACE, SVG_NAMESPACE};
use core::fmt::{Debug, Formatter};
use gosub_shared::attributes::{AttributeName, Attributes};
use gosub_shared::dom_string::DomString;
use gosub_shared::node::NodeId;
use gosub_shared::position_index::{PositionIndex, INDEX_FROM};
use std::borrow::Cow;
use std::fmt;

/// The classes of an element: the `class` attribute parsed as an ordered set of tokens.
///
/// The attribute is the source of truth. `ElementData` rebuilds this list on every write to
/// `class`, and its class methods write the attribute back, so the two cannot drift apart.
///
/// A class keeps the lone surrogates a script set in `class`, and classes compare by code
/// units (DOM 7.1), so a selector's `\u{FFFD}` is not a class `\u{D800}`.
///
/// Most elements have a class or two, so the set is a plain `Vec` and a lookup scans it. Past
/// `INDEX_FROM` classes it also keeps a hashed index, so parsing a long `class` attribute and
/// matching selectors against it stay linear.
#[derive(Clone, Default)]
pub struct ClassListImpl {
    classes: Vec<DomString>,
    index: Option<Box<PositionIndex>>,
}

impl gosub_shared::memory::HeapSize for ClassListImpl {
    fn heap_size(&self, walk: &mut gosub_shared::memory::Walk) {
        walk.bytes(self.classes.capacity() * size_of::<DomString>());
        for class in &self.classes {
            class.heap_size(walk);
        }
        if let Some(index) = &self.index {
            index.heap_size(walk);
        }
    }
}

impl ClassListImpl {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The classes as text, with a lone surrogate as U+FFFD.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.classes.iter().map(DomString::lossy)
    }

    pub fn len(&self) -> usize {
        self.classes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.classes.is_empty()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.position(name.as_bytes()).is_some()
    }

    /// The classes as text, with a lone surrogate as U+FFFD.
    pub fn as_vec(&self) -> Vec<String> {
        self.iter().map(str::to_owned).collect()
    }

    /// `name`'s position; `name` is WTF-8 (see `DomString::as_wtf8`), so a `str` is too.
    fn position(&self, name: &[u8]) -> Option<usize> {
        match &self.index {
            Some(index) => index.find(&self.classes, name, DomString::as_wtf8),
            None => self.classes.iter().position(|class| class.as_wtf8() == name),
        }
    }

    /// Appends `name` unless it is already there.
    fn insert(&mut self, name: DomString) {
        let found = match &mut self.index {
            Some(index) => index
                .find_or_reserve(&self.classes, name.as_wtf8(), DomString::as_wtf8)
                .is_some(),
            None => self.classes.contains(&name),
        };
        if found {
            return;
        }
        self.classes.push(name);
        if self.index.is_none() && self.classes.len() > INDEX_FROM {
            self.index = Some(Box::new(PositionIndex::new(&self.classes, DomString::as_wtf8)));
        }
    }

    fn remove_at(&mut self, pos: usize) {
        if let Some(index) = &mut self.index {
            index.remove(self.classes[pos].as_wtf8(), pos);
        }
        self.classes.remove(pos);
    }

    /// Removes `name`, keeping the order of the rest.
    fn remove(&mut self, name: &str) {
        if let Some(pos) = self.position(name.as_bytes()) {
            self.remove_at(pos);
        }
    }

    /// The ordered set replace: whichever of `old` and `new` comes first becomes `new`, and
    /// the other one goes. Returns false, and changes nothing, when `old` is not present.
    fn replace(&mut self, old: &str, new: &str) -> bool {
        let Some(old_pos) = self.position(old.as_bytes()) else {
            return false;
        };
        match self.position(new.as_bytes()) {
            Some(new_pos) if new_pos == old_pos => {}
            Some(new_pos) if new_pos < old_pos => {
                self.remove_at(old_pos);
            }
            new_pos => {
                if let Some(new_pos) = new_pos {
                    // After `old`, so removing it leaves `old_pos` where it was.
                    self.remove_at(new_pos);
                }
                if let Some(index) = &mut self.index {
                    index.forget(old.as_bytes(), old_pos);
                }
                self.classes[old_pos] = DomString::from(new);
                if let Some(index) = &mut self.index {
                    index.insert(&self.classes, old_pos, DomString::as_wtf8);
                }
            }
        }
        true
    }

    /// The ordered set serializer: the tokens joined by a single space.
    fn serialize(&self) -> DomString {
        DomString::join(&self.classes, " ")
    }
}

impl PartialEq for ClassListImpl {
    /// Set equality: the order of the classes does not count.
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|class| other.contains(class))
    }
}

impl Debug for ClassListImpl {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        struct Classes<'a>(&'a [DomString]);
        impl Debug for Classes<'_> {
            fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
                f.debug_set().entries(self.0).finish()
            }
        }
        f.debug_struct("ClassListImpl")
            .field("classes", &Classes(&self.classes))
            .finish()
    }
}

impl From<&DomString> for ClassListImpl {
    /// The ordered set parser: split on ASCII whitespace, drop duplicates, keep first order.
    fn from(class_string: &DomString) -> Self {
        let mut list = ClassListImpl {
            classes: Vec::with_capacity(class_string.split_ascii_whitespace().count()),
            index: None,
        };
        for class in class_string.split_ascii_whitespace() {
            list.insert(class);
        }
        list.classes.shrink_to_fit();
        list
    }
}

impl From<&str> for ClassListImpl {
    fn from(class_string: &str) -> Self {
        ClassListImpl::from(&DomString::from(class_string))
    }
}

/// A token `classList` accepts. The DOM throws on an empty token or one with whitespace in
/// it; here such a token is ignored.
fn is_valid_token(token: &str) -> bool {
    !token.is_empty() && !token.bytes().any(|b| b.is_ascii_whitespace())
}

/// `namespace` as a borrowed `Cow` when it is one of the namespaces the parser creates.
fn static_namespace(namespace: &str) -> Cow<'static, str> {
    match namespace {
        HTML_NAMESPACE => Cow::Borrowed(HTML_NAMESPACE),
        MATHML_NAMESPACE => Cow::Borrowed(MATHML_NAMESPACE),
        SVG_NAMESPACE => Cow::Borrowed(SVG_NAMESPACE),
        other => Cow::Owned(other.to_owned()),
    }
}

/// Data structure for element nodes
#[derive(PartialEq, Clone)]
pub struct ElementData {
    pub name: String,
    /// Borrowed for the HTML, MathML and SVG namespaces, so most elements do not allocate one.
    pub namespace: Option<Cow<'static, str>>,
    /// Written only through `add_attribute` and `remove_attribute`, which keep `class_list`
    /// in step.
    attributes: Attributes,
    /// Derived from the `class` attribute; see `ClassListImpl`.
    class_list: ClassListImpl,
    /// Template contents: NodeId of the fragment root in the same arena (template elements only)
    pub template_contents: Option<NodeId>,
    /// Shadow root: NodeId of the shadow tree root in the same arena, for a shadow host.
    /// A side pointer like `template_contents`, so the shadow tree stays out of `children`.
    pub shadow_root: Option<NodeId>,
    /// Made or upgraded as a custom element (HTML 4.13.1, custom element state "custom"),
    /// which makes an element with a custom element name `:defined`.
    pub custom: bool,
}

impl Debug for ElementData {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("ElementData");
        debug.field("name", &self.name);
        debug.field("attributes", &self.attributes);
        debug.field("classes", &self.class_list);
        debug.finish()
    }
}

impl ElementData {
    pub(crate) fn new(name: &str, namespace: Option<&str>, attributes: Attributes) -> Self {
        let class_list = attributes.get_dom("class").map(ClassListImpl::from).unwrap_or_default();
        Self {
            name: name.into(),
            namespace: Some(static_namespace(namespace.unwrap_or(HTML_NAMESPACE))),
            attributes,
            class_list,
            template_contents: None,
            shadow_root: None,
            custom: false,
        }
    }

    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    pub fn namespace(&self) -> &str {
        match self.namespace {
            Some(ref namespace) => namespace,
            None => HTML_NAMESPACE,
        }
    }

    pub fn is_namespace(&self, namespace: &str) -> bool {
        self.namespace() == namespace
    }

    pub fn classlist(&self) -> &ClassListImpl {
        &self.class_list
    }

    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes.get(name)
    }

    pub fn attributes(&self) -> &Attributes {
        &self.attributes
    }

    pub fn add_attribute(&mut self, name: impl Into<DomString>, value: impl Into<DomString>) {
        let (name, value) = (name.into(), value.into());
        if name == "class" {
            self.class_list = ClassListImpl::from(&value);
        }
        self.attributes.insert(name, value);
    }

    pub fn remove_attribute<N: AttributeName + ?Sized>(&mut self, name: &N) {
        if name.wtf8() == b"class" {
            self.class_list = ClassListImpl::new();
        }
        self.attributes.remove(name);
    }

    /// `classList.add()`.
    pub fn add_class(&mut self, class_name: &str) {
        if !is_valid_token(class_name) {
            return;
        }
        self.class_list.insert(DomString::from(class_name));
        self.update_class_attribute();
    }

    /// `classList.remove()`.
    pub fn remove_class(&mut self, class_name: &str) {
        if !is_valid_token(class_name) {
            return;
        }
        self.class_list.remove(class_name);
        self.update_class_attribute();
    }

    /// `classList.toggle()`: adds a missing class and removes a present one, unless `force`
    /// says which way to go. Returns whether the class is present afterwards.
    pub fn toggle_class(&mut self, class_name: &str, force: Option<bool>) -> bool {
        if !is_valid_token(class_name) {
            return false;
        }
        if self.class_list.contains(class_name) {
            if force == Some(true) {
                return true;
            }
            self.remove_class(class_name);
            return false;
        }
        if force == Some(false) {
            return false;
        }
        self.add_class(class_name);
        true
    }

    /// `classList.replace()`. Returns false, and changes nothing, when `old` is not present.
    pub fn replace_class(&mut self, old: &str, new: &str) -> bool {
        if !is_valid_token(old) || !is_valid_token(new) {
            return false;
        }
        if !self.class_list.replace(old, new) {
            return false;
        }
        self.update_class_attribute();
        true
    }

    /// The DOMTokenList update steps: write the set back to the `class` attribute. Nothing
    /// is written when there is no attribute and the set is empty.
    fn update_class_attribute(&mut self) {
        if !self.attributes.contains_key("class") && self.class_list.is_empty() {
            return;
        }
        self.attributes.insert("class", self.class_list.serialize());
    }

    pub fn matches_tag_and_attrs_without_order(&self, other_data: &ElementData) -> bool {
        if self.name != other_data.name || self.namespace != other_data.namespace {
            return false;
        }
        self.attributes.eq(&other_data.attributes)
    }

    pub fn is_mathml_integration_point(&self) -> bool {
        self.namespace.as_deref() == Some(MATHML_NAMESPACE)
            && ["mi", "mo", "mn", "ms", "mtext"].contains(&self.name.as_str())
    }

    pub fn is_html_integration_point(&self) -> bool {
        match self.namespace {
            Some(ref namespace) => {
                if namespace == MATHML_NAMESPACE && self.name == "annotation-xml" {
                    if let Some(value) = self.attributes.get("encoding") {
                        if value.eq_ignore_ascii_case("text/html") {
                            return true;
                        }
                        if value.eq_ignore_ascii_case("application/xhtml+xml") {
                            return true;
                        }
                    }
                    return false;
                }
                namespace == SVG_NAMESPACE && ["foreignObject", "desc", "title"].contains(&self.name.as_str())
            }
            None => false,
        }
    }

    pub fn is_special(&self) -> bool {
        if self.namespace == Some(HTML_NAMESPACE.into()) && SPECIAL_HTML_ELEMENTS.contains(&self.name()) {
            return true;
        }
        if self.namespace == Some(MATHML_NAMESPACE.into()) && SPECIAL_MATHML_ELEMENTS.contains(&self.name()) {
            return true;
        }
        if self.namespace == Some(SVG_NAMESPACE.into()) && SPECIAL_SVG_ELEMENTS.contains(&self.name()) {
            return true;
        }
        false
    }

    pub fn template_contents(&self) -> Option<NodeId> {
        self.template_contents
    }

    pub fn is_formatting(&self) -> bool {
        self.namespace == Some(HTML_NAMESPACE.into()) && FORMATTING_HTML_ELEMENTS.contains(&self.name.as_str())
    }

    pub fn set_template_contents(&mut self, template_contents: NodeId) {
        self.template_contents = Some(template_contents);
    }

    /// The shadow root attached to this element, if it is a shadow host.
    pub fn shadow_root(&self) -> Option<NodeId> {
        self.shadow_root
    }

    pub fn set_shadow_root(&mut self, shadow_root: NodeId) {
        self.shadow_root = Some(shadow_root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(class: Option<&str>) -> ElementData {
        let mut attributes = Attributes::new();
        if let Some(class) = class {
            attributes.insert("class", class);
        }
        ElementData::new("div", None, attributes)
    }

    fn classes(e: &ElementData) -> Vec<String> {
        e.classlist().as_vec()
    }

    fn class_attr(e: &ElementData) -> Option<&str> {
        e.attribute("class")
    }

    /// The parser's namespaces are borrowed, any other is kept as given; both compare by value.
    #[test]
    fn namespaces() {
        let html = ElementData::new("div", None, Attributes::new());
        let svg = ElementData::new("svg", Some(SVG_NAMESPACE), Attributes::new());
        let other = ElementData::new("x", Some("urn:other"), Attributes::new());
        assert!(matches!(html.namespace, Some(Cow::Borrowed(HTML_NAMESPACE))));
        assert!(matches!(svg.namespace, Some(Cow::Borrowed(SVG_NAMESPACE))));
        assert!(matches!(other.namespace, Some(Cow::Owned(_))));
        assert_eq!(other.namespace(), "urn:other");
        assert!(other.is_namespace("urn:other") && !other.is_namespace(HTML_NAMESPACE));
        assert!(html.is_namespace(HTML_NAMESPACE));

        let mut owned = ElementData::new("svg", Some(SVG_NAMESPACE), Attributes::new());
        owned.namespace = Some(Cow::Owned(SVG_NAMESPACE.to_owned()));
        assert!(svg.matches_tag_and_attrs_without_order(&owned));
        assert_eq!(svg, owned);
    }

    #[test]
    fn parse_keeps_order_and_drops_duplicates() {
        let list = ClassListImpl::from("  b a\tb\n c\x0ca ");
        assert_eq!(list.as_vec(), ["b", "a", "c"]);
        assert_eq!(list.len(), 3);
        assert!(!ClassListImpl::from(" \t ").contains(""));
        assert!(ClassListImpl::from(" \t ").is_empty());
    }

    #[test]
    fn parse_splits_on_ascii_whitespace_only() {
        // U+00A0 and U+3000 are not ASCII whitespace, so they are part of the token.
        let list = ClassListImpl::from("a\u{a0}b c\u{3000}d");
        assert_eq!(list.as_vec(), ["a\u{a0}b", "c\u{3000}d"]);
        assert!(!list.contains("a"));
    }

    #[test]
    fn new_derives_classes_from_the_attribute() {
        assert_eq!(classes(&element(Some("x y"))), ["x", "y"]);
        assert!(element(None).classlist().is_empty());
    }

    #[test]
    fn set_class_attribute_replaces_classes() {
        let mut e = element(Some("x y"));
        e.add_attribute("class", "z");
        assert_eq!(classes(&e), ["z"]);
        e.add_attribute("class", "");
        assert!(e.classlist().is_empty());
    }

    #[test]
    fn remove_class_attribute_clears_classes() {
        let mut e = element(Some("x y"));
        e.remove_attribute("class");
        assert!(e.classlist().is_empty());
        assert_eq!(class_attr(&e), None);
    }

    #[test]
    fn remove_other_attribute_keeps_classes() {
        let mut e = element(Some("x"));
        e.add_attribute("id", "i");
        e.remove_attribute("id");
        assert_eq!(classes(&e), ["x"]);
    }

    #[test]
    fn add_class_writes_the_attribute() {
        let mut e = element(None);
        e.add_class("z");
        assert_eq!(class_attr(&e), Some("z"));
        e.add_class("w");
        assert_eq!(class_attr(&e), Some("z w"));
        assert_eq!(classes(&e), ["z", "w"]);
    }

    #[test]
    fn add_present_class_normalizes_the_attribute() {
        let mut e = element(Some("  a  b a "));
        e.add_class("a");
        assert_eq!(class_attr(&e), Some("a b"));
        assert_eq!(classes(&e), ["a", "b"]);
    }

    #[test]
    fn add_invalid_token_changes_nothing() {
        let mut e = element(Some(" a "));
        e.add_class("");
        e.add_class("b c");
        e.add_class("b\t");
        assert_eq!(class_attr(&e), Some(" a "));
        assert_eq!(classes(&e), ["a"]);
    }

    #[test]
    fn remove_class_writes_the_attribute() {
        let mut e = element(Some("x y x"));
        e.remove_class("x");
        assert_eq!(class_attr(&e), Some("y"));
        e.remove_class("y");
        assert_eq!(class_attr(&e), Some(""));
        assert!(e.classlist().is_empty());
    }

    #[test]
    fn remove_class_without_attribute_adds_none() {
        let mut e = element(None);
        e.remove_class("x");
        assert_eq!(class_attr(&e), None);
    }

    #[test]
    fn toggle_adds_a_missing_class() {
        let mut e = element(Some("x"));
        assert!(e.toggle_class("y", None));
        assert_eq!(class_attr(&e), Some("x y"));
        assert!(!e.toggle_class("y", None));
        assert_eq!(class_attr(&e), Some("x"));
    }

    #[test]
    fn toggle_with_force() {
        let mut e = element(None);
        assert!(!e.toggle_class("x", Some(false)));
        assert_eq!(class_attr(&e), None);
        assert!(e.toggle_class("x", Some(true)));
        assert!(e.toggle_class("x", Some(true)));
        assert_eq!(class_attr(&e), Some("x"));
        assert!(!e.toggle_class("x", Some(false)));
        assert_eq!(class_attr(&e), Some(""));
    }

    #[test]
    fn replace_class() {
        let mut e = element(Some("a b c"));
        assert!(e.replace_class("b", "z"));
        assert_eq!(class_attr(&e), Some("a z c"));
        assert!(!e.replace_class("missing", "q"));
        assert_eq!(class_attr(&e), Some("a z c"));
    }

    #[test]
    fn replace_class_with_one_already_present() {
        // The first of old and new takes the new name; the other copy goes.
        let mut e = element(Some("a b c"));
        assert!(e.replace_class("c", "a"));
        assert_eq!(class_attr(&e), Some("a b"));

        let mut e = element(Some("a b c"));
        assert!(e.replace_class("a", "c"));
        assert_eq!(class_attr(&e), Some("c b"));
    }

    #[test]
    fn replace_class_with_itself_only_normalizes() {
        let mut e = element(Some(" a  b c "));
        assert!(e.replace_class("b", "b"));
        assert_eq!(class_attr(&e), Some("a b c"));
    }

    #[test]
    fn clone_keeps_attribute_and_classes_together() {
        let mut e = element(Some("x"));
        let mut copy = e.clone();
        copy.add_class("y");
        e.remove_attribute("class");
        assert_eq!(classes(&copy), ["x", "y"]);
        assert_eq!(class_attr(&copy), Some("x y"));
        assert!(e.classlist().is_empty());
    }

    #[test]
    fn a_class_list_costs_one_string_per_class() {
        use gosub_shared::memory::{HeapSize, Walk};
        let list = ClassListImpl::from("a b a");
        let mut walk = Walk::new();
        list.heap_size(&mut walk);
        assert_eq!(walk.owned(), 2 * size_of::<DomString>() + "a".len() + "b".len());
    }

    fn with_class(units: &[u16]) -> ElementData {
        let mut e = element(None);
        e.add_attribute("class", DomString::from_utf16(units));
        e
    }

    /// Classes compare by code units: a selector's U+FFFD is not a lone surrogate, in a short
    /// list and in one with an index.
    #[test]
    fn a_class_with_a_lone_surrogate_is_not_the_replacement_character() {
        let short = with_class(&[0xD800, 0x20, 0x62]);
        let mut units = vec![0xD800];
        for i in 0..INDEX_FROM {
            units.extend([0x20, 0x63, 0x30 + i as u16]);
        }
        units.extend([0x20, 0x62]);
        let long = with_class(&units);
        assert!(long.classlist().index.is_some());
        for e in [&short, &long] {
            assert!(!e.classlist().contains("\u{fffd}"));
            assert!(e.classlist().contains("b"));
        }

        let both = with_class(&[0xD800, 0x20, 0xFFFD]);
        assert_eq!(both.classlist().len(), 2);
        assert!(both.classlist().contains("\u{fffd}"));
        assert_eq!(classes(&both), ["\u{fffd}", "\u{fffd}"]);
    }

    /// The class methods write the list back to `class`; a lone surrogate in it stays, in a
    /// short list and in one with an index.
    #[test]
    fn class_methods_keep_a_lone_surrogate_in_the_attribute() {
        let units = |e: &ElementData| e.attributes().get_dom("class").map(DomString::to_utf16);
        let filler: Vec<u16> = (0..INDEX_FROM as u16).flat_map(|i| [0x20, 0x63, 0x41 + i]).collect();
        for head in [vec![0xD800], [&[0xD800][..], &filler].concat()] {
            let with = |tail: &[u16]| Some([&head[..], tail].concat());
            let mut e = with_class(&[&head[..], &[0x20, 0x61]].concat());
            assert_eq!(e.classlist().index.is_some(), head.len() > 1);
            e.add_class("c");
            assert_eq!(units(&e), with(&[0x20, 0x61, 0x20, 0x63]));
            e.remove_class("a");
            assert_eq!(units(&e), with(&[0x20, 0x63]));
            assert!(e.toggle_class("d", None));
            assert_eq!(units(&e), with(&[0x20, 0x63, 0x20, 0x64]));
            assert!(e.replace_class("c", "z"));
            assert_eq!(units(&e), with(&[0x20, 0x7A, 0x20, 0x64]));
            // U+FFFD names no class here, so nothing changes
            e.remove_class("\u{fffd}");
            assert!(!e.replace_class("\u{fffd}", "y"));
            assert!(!e.toggle_class("\u{fffd}", Some(false)));
            assert_eq!(units(&e), with(&[0x20, 0x7A, 0x20, 0x64]));
            assert!(!e.classlist().contains("\u{fffd}") && e.classlist().contains("z"));
        }
    }

    /// Past `INDEX_FROM` classes `contains` answers from the index; every change has to keep
    /// it in step with the list.
    #[test]
    fn a_long_class_list_keeps_its_index_in_step() {
        let names: Vec<String> = (0..INDEX_FROM + 4).map(|i| format!("c{i}")).collect();
        let mut e = element(Some(&format!("{} c3", names.join(" "))));
        assert!(e.classlist().index.is_some());
        let check = |e: &ElementData| {
            let list = classes(e);
            for name in names.iter().map(String::as_str).chain(["new", "x", "y"]) {
                assert_eq!(e.classlist().contains(name), list.iter().any(|c| c == name), "{name}");
            }
            assert_eq!(class_attr(e), Some(list.join(" ").as_str()));
            assert_eq!(e.classlist().index.as_ref().map(|index| index.len()), Some(list.len()));
        };
        // The attribute keeps its duplicate until the first write.
        assert_eq!(e.classlist().len(), INDEX_FROM + 4);
        assert_eq!(classes(&e).iter().filter(|c| *c == "c3").count(), 1);

        e.add_class("new");
        check(&e);
        e.remove_class("c0");
        check(&e);
        assert!(!e.toggle_class("c1", None));
        check(&e);
        // `new` absent, `new` after `old`, `new` before `old`, and `old` itself.
        assert!(e.replace_class("c2", "x"));
        assert!(e.replace_class("c4", "c9"));
        assert!(e.replace_class("c12", "x"));
        assert!(e.replace_class("c5", "c5"));
        assert!(!e.replace_class("c0", "y"));
        check(&e);
        assert_eq!(classes(&e)[..4], ["x", "c3", "c9", "c5"]);
    }
}
