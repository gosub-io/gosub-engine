#[derive(PartialEq, Debug, Copy, Clone)]
pub enum QuirksMode {
    Quirks,
    LimitedQuirks,
    NoQuirks,
}

#[derive(Debug, PartialEq, Copy, Clone)]
pub enum NodeType {
    DocumentNode,
    DocTypeNode,
    TextNode,
    CommentNode,
    ElementNode,
    /// Root of a shadow tree. A `DocumentFragment` in the spec, but a kind of its own here
    /// because it hangs off its host by a side pointer rather than by appearing in the host's
    /// `children`.
    ShadowRootNode,
    /// A `DocumentFragment` (DOM 4.7) that is no shadow root, such as a template's contents.
    DocumentFragmentNode,
}

/// Encapsulation mode of a shadow root. Stored but not enforced: `Closed` differs from `Open`
/// only in what script may reach, and there is no scripting yet.
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub enum ShadowRootMode {
    Open,
    Closed,
}

impl ShadowRootMode {
    /// Parses the `shadowrootmode` content attribute. `None` is the attribute's "none" state:
    /// absent, or any value that is not an ASCII case-insensitive `open` or `closed`.
    #[must_use]
    pub fn from_attribute(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("open") {
            Some(Self::Open)
        } else if value.eq_ignore_ascii_case("closed") {
            Some(Self::Closed)
        } else {
            None
        }
    }

    #[must_use]
    pub fn as_attribute(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

/// How slottables are assigned to slots. Declarative shadow roots are always `Named`; `Manual`
/// is only reachable through `attachShadow()`, which does not exist yet.
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub enum SlotAssignmentMode {
    Named,
    Manual,
}

/// Everything a shadow root carries besides its host and its children - the arguments to the
/// spec's "attach a shadow root".
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub struct ShadowRootInit {
    pub mode: ShadowRootMode,
    pub delegates_focus: bool,
    pub clonable: bool,
    pub serializable: bool,
    pub slot_assignment: SlotAssignmentMode,
}

impl ShadowRootInit {
    /// `mode` with the default every other flag takes when its attribute is absent.
    #[must_use]
    pub fn new(mode: ShadowRootMode) -> Self {
        Self {
            mode,
            delegates_focus: false,
            clonable: false,
            serializable: false,
            slot_assignment: SlotAssignmentMode::Named,
        }
    }
}

/// Elements that may host a shadow tree, besides valid custom element names.
/// <https://dom.spec.whatwg.org/#valid-shadow-host-name>
const VALID_SHADOW_HOST_NAMES: [&str; 18] = [
    "article",
    "aside",
    "blockquote",
    "body",
    "div",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "main",
    "nav",
    "p",
    "section",
    "span",
];

/// Hyphenated names that look like custom elements but are reserved by
/// `PotentialCustomElementName` for legacy SVG and MathML elements.
///
/// These *are* reachable in the HTML namespace: the HTML parser only puts `<font-face>` in the
/// SVG namespace inside an `<svg>` subtree, so the same tag in ordinary markup produces an
/// HTML-namespace element with this local name. Accepting one would let `attachShadow` succeed
/// on an element that is not a valid custom element.
const RESERVED_HYPHENATED_NAMES: [&str; 8] = [
    "annotation-xml",
    "color-profile",
    "font-face",
    "font-face-format",
    "font-face-name",
    "font-face-src",
    "font-face-uri",
    "missing-glyph",
];

/// Whether `name` (an HTML-namespace local name) may host a shadow tree.
///
/// Either one of the built-in elements the spec allows, or a valid custom element name: led by
/// a lowercase ASCII letter, containing a hyphen, carrying no ASCII uppercase, and not one of
/// the reserved names above.
#[must_use]
pub fn is_valid_shadow_host_name(name: &str) -> bool {
    if VALID_SHADOW_HOST_NAMES.contains(&name) {
        return true;
    }
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.contains('-')
        // `my-Widget` is not a custom element name. HTML parsing lowercases tag names, so this
        // is unreachable from markup, but the check is cheap and the function is public.
        && !name.contains(|c: char| c.is_ascii_uppercase())
        && !RESERVED_HYPHENATED_NAMES.contains(&name)
}

/// Whether `name` is a valid custom element name (HTML 4.13.3): a lowercase ASCII letter, then
/// name characters (PCENChar) with at least one hyphen and no ASCII uppercase, and not one of the
/// reserved names above.
#[must_use]
pub fn is_valid_custom_element_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.contains('-')
        && chars.all(is_custom_element_name_char)
        && !RESERVED_HYPHENATED_NAMES.contains(&name)
}

/// PCENChar (HTML 4.13.3).
fn is_custom_element_name_char(c: char) -> bool {
    matches!(c,
        '-' | '.' | '0'..='9' | '_' | 'a'..='z'
        | '\u{B7}'
        | '\u{C0}'..='\u{D6}'
        | '\u{D8}'..='\u{F6}'
        | '\u{F8}'..='\u{37D}'
        | '\u{37F}'..='\u{1FFF}'
        | '\u{200C}'..='\u{200D}'
        | '\u{203F}'..='\u{2040}'
        | '\u{2070}'..='\u{218F}'
        | '\u{2C00}'..='\u{2FEF}'
        | '\u{3001}'..='\u{D7FF}'
        | '\u{F900}'..='\u{FDCF}'
        | '\u{FDF0}'..='\u{FFFD}'
        | '\u{10000}'..='\u{EFFFF}')
}

#[cfg(test)]
mod custom_element_name_tests {
    use super::is_valid_custom_element_name;

    #[test]
    fn custom_element_names_follow_the_html_grammar() {
        for name in ["x-y", "shreddit-post", "a-", "my-el.2", "x-\u{e9}", "math-\u{10000}"] {
            assert!(is_valid_custom_element_name(name), "{name}");
        }
        for name in [
            "xy",
            "X-y",
            "x-Y",
            "-x",
            "1-x",
            "x y-z",
            "font-face",
            "annotation-xml",
            "",
        ] {
            assert!(!is_valid_custom_element_name(name), "{name}");
        }
    }
}

#[cfg(test)]
mod shadow_host_name_tests {
    use super::is_valid_shadow_host_name;

    #[test]
    fn accepts_built_ins_and_custom_element_names() {
        assert!(is_valid_shadow_host_name("div"));
        assert!(is_valid_shadow_host_name("span"));
        assert!(is_valid_shadow_host_name("my-widget"));
        assert!(is_valid_shadow_host_name("x-"));
    }

    #[test]
    fn rejects_names_that_are_not_custom_elements() {
        assert!(!is_valid_shadow_host_name("table"), "not a permitted built-in host");
        assert!(!is_valid_shadow_host_name("widget"), "no hyphen");
        assert!(!is_valid_shadow_host_name("-widget"), "does not start with a letter");
        assert!(!is_valid_shadow_host_name("1-widget"), "does not start with a letter");
    }

    #[test]
    fn rejects_uppercase_and_reserved_names() {
        assert!(!is_valid_shadow_host_name("my-Widget"));
        assert!(!is_valid_shadow_host_name("My-widget"));
        for reserved in ["font-face", "annotation-xml", "missing-glyph", "color-profile"] {
            assert!(!is_valid_shadow_host_name(reserved), "{reserved} is reserved");
        }
    }
}
