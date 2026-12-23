use crate::config::HasDocument;
use crate::interaction::InteractionSnapshot;
use crate::style::{Color, ComputedStyle};
use gosub_shared::async_executor::{WasmNotSend, WasmNotSendSync};
use gosub_shared::config::ParserConfig;
use gosub_shared::errors::CssResult;
use gosub_shared::node::NodeId;
use std::fmt::{Debug, Display};

/// Defines the origin of the stylesheet (or declaration)
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum CssOrigin {
    /// Browser/user agent defined stylesheets
    UserAgent,
    /// Author defined stylesheets that are linked or embedded in the HTML files
    Author,
    /// User defined stylesheets that will override the author and user agent stylesheets (for instance, custom user styles or extensions)
    User,
}

/// Hover-sensitivity fingerprints for a set of stylesheets.
///
/// Records which element types/classes/ids appear in a `:hover` compound selector, so the
/// engine can skip style recalculation when the pointer moves between elements that no `:hover`
/// rule targets. Computed by the [`CssSystem`] (via [`CssSystem::hover_fingerprints`]) because
/// only the CSS implementation understands its own selector structure - the engine stays
/// agnostic of how selectors are represented.
#[derive(Default, Debug, Clone)]
pub struct HoverFingerprints {
    /// A bare `:hover` / `*:hover` rule exists - every node is hover-sensitive.
    pub has_universal: bool,
    /// Element type names that appear in a `:hover` compound.
    pub types: std::collections::HashSet<String>,
    /// Class names that appear in a `:hover` compound.
    pub classes: std::collections::HashSet<String>,
    /// Element ids that appear in a `:hover` compound.
    pub ids: std::collections::HashSet<String>,
}

/// Fetches an imported stylesheet for [`CssSystem::resolve_imports`].
///
/// Called with `(base_url, requested_url)` and returns the absolute URL actually loaded plus
/// its text, or `None` when it could not be fetched.
pub type ImportFetcher<'a> = dyn FnMut(&str, &str) -> Option<(String, String)> + 'a;

/// The `CssSystem` trait is a trait that defines all things CSS3 that are used by other non-css3 crates. This is the main trait that
/// is used to parse CSS3 files. It contains sub elements like the Stylesheet trait that is used in for instance the Document trait.
pub trait CssSystem: Clone + Debug + 'static {
    type Stylesheet: CssStylesheet + Clone + WasmNotSendSync;

    type PropertyMap: CssPropertyMap<Self> + WasmNotSendSync;

    type Property: CssProperty<Self> + WasmNotSendSync;
    type Value: CssValue + WasmNotSendSync;

    /// Parses a string into a CSS3 stylesheet
    fn parse_str(str: &str, config: ParserConfig, origin: CssOrigin, source_url: &str) -> CssResult<Self::Stylesheet>;

    /// Returns the properties of a node
    /// If `None` is returned, the node is not renderable.
    ///
    /// `parent` is the parent element's computed map (`None` at the root): custom properties
    /// (`--*`) inherit through it, so callers must compute styles top-down. `ix` answers the
    /// user-interaction pseudo-classes (`:hover`, `:focus`, `:checked`, ...).
    fn properties_from_node<C: HasDocument<CssSystem = Self>>(
        doc: &C::Document,
        ix: &InteractionSnapshot,
        id: NodeId,
        sheets: &[Self::Stylesheet],
        parent: Option<&Self::PropertyMap>,
    ) -> Option<Self::PropertyMap>;

    /// The computed value of property `name` for `map`, a map [`Self::properties_from_node`]
    /// gave with each value computed, as `getComputedStyle` reports it; `""` for a property it
    /// does not know. With `own` false, `map` is the parent's, for an element the cascade has
    /// nothing for (`<script>`, `<head>`): it takes only inherited values from it, and does not
    /// display.
    fn computed_value_text(_map: Option<&Self::PropertyMap>, _name: &str, _own: bool) -> String {
        String::new()
    }

    /// The properties a computed style lists, in order.
    fn computed_property_names() -> Vec<String> {
        Vec::new()
    }

    /// Returns the properties that apply to the `::before` / `::after` / `::marker`
    /// pseudo-element of `id`. `pseudo` is the pseudo-element name without colons (`"before"`,
    /// `"after"` or `"marker"`). Returns `None` when no rule targets a `::before` / `::after`
    /// (so no generated box should be created); a `::marker` gets its map whether or not a rule
    /// targets it, since a list item has one regardless.
    /// `owner` is the originating element's computed map (custom properties inherit from it).
    /// The default implementation reports no pseudo-element styling.
    fn pseudo_properties_from_node<C: HasDocument<CssSystem = Self>>(
        _doc: &C::Document,
        _ix: &InteractionSnapshot,
        _id: NodeId,
        _sheets: &[Self::Stylesheet],
        _pseudo: &str,
        _owner: Option<&Self::PropertyMap>,
    ) -> Option<Self::PropertyMap> {
        None
    }

    /// Resolve the `@import` rules in `sheet`, splicing what they pull in ahead of the
    /// sheet's own rules.
    ///
    /// `fetch` is called with `(base_url, requested_url)` - the importing sheet's own URL and
    /// the target exactly as written - and returns the absolute URL actually loaded plus its
    /// text, or `None` when it could not be fetched. Only the host has a network stack and a
    /// URL resolver, which is why it supplies this; cascade order, media and `supports()`
    /// gating, cycle detection and recursion limits belong to the CSS implementation.
    ///
    /// The default implementation does nothing, leaving `@import` unresolved.
    fn resolve_imports(_sheet: &mut Self::Stylesheet, _fetch: &mut ImportFetcher<'_>) {}

    /// Records which tree scope a stylesheet belongs to: `None` for the document, or the shadow
    /// root whose shadow tree holds the `<style>` or `<link>` it came from.
    ///
    /// A scoped sheet applies only inside that shadow tree, apart from its `:host` and
    /// `::slotted()` rules, which deliberately reach one step outwards. The default does
    /// nothing, which means no scoping - every sheet applies to the whole document.
    fn set_stylesheet_scope(_sheet: &mut Self::Stylesheet, _scope: Option<NodeId>) {}

    /// Puts a whole stylesheet under the `media` attribute of the `<link>` or `<style>` it
    /// came from, so a `media=print` sheet does not apply on screen. The default does nothing,
    /// which means every sheet applies whatever its attribute says.
    fn set_stylesheet_media(_sheet: &mut Self::Stylesheet, _media: &str) {}

    /// Marks a stylesheet as fetched from the URL it was parsed with (a `<link>`), so a relative
    /// `url()` in it resolves against that URL rather than the document's. The default does
    /// nothing, which leaves every `url()` to the document's base URL.
    fn set_stylesheet_fetched(_sheet: &mut Self::Stylesheet) {}

    /// A hash of everything *outside* the DOM that the cascade reads, under the environment
    /// currently in force: which `@media` conditions hold, and the viewport when any sheet
    /// uses viewport-relative units.
    ///
    /// Two frames whose fingerprints are equal compute identical styles for an unchanged DOM,
    /// so a caller can keep every cached computed value across a viewport change instead of
    /// restyling the document. `None` means the implementation cannot tell, and the caller
    /// must assume styles went stale - which is the safe answer and the default.
    fn style_environment_fingerprint(_sheets: &[Self::Stylesheet]) -> Option<u64> {
        None
    }

    fn load_default_useragent_stylesheet() -> Self::Stylesheet;

    /// The extra user-agent rules for a document in quirks mode (HTML spec, Rendering:
    /// tables do not inherit font and alignment there). Attached after the default sheet;
    /// `None` when this system has no quirks rules.
    fn load_quirks_useragent_stylesheet() -> Option<Self::Stylesheet> {
        None
    }

    /// Scan `sheets` and collect the [`HoverFingerprints`] - the element types/classes/ids that
    /// are the subject of a `:hover` rule. Lets the engine cheaply decide whether a hover change
    /// can affect styling without re-running selector matching.
    fn hover_fingerprints(sheets: &[Self::Stylesheet]) -> HoverFingerprints;

    /// Whether a media query list written in an HTML attribute (`<source media>`) matches the
    /// media environment in force on this thread. `None` when the text is not a media query list.
    fn media_list_matches(text: &str) -> Option<bool>;

    /// Whether a `<media-condition>` from an HTML attribute (in front of a `sizes` entry)
    /// matches the media environment in force. `None` when the text is not one condition.
    fn media_condition_matches(text: &str) -> Option<bool>;

    /// A length from an HTML attribute (a `sizes` entry's source size) in px, resolved without
    /// an element: `em` is the initial font size, the viewport units the environment's viewport.
    /// `None` when the text is not one non-negative length.
    fn length_px(text: &str) -> Option<f32>;

    /// The media environment's layout viewport width in CSS px, and its device pixel ratio.
    fn media_viewport() -> (f32, f32);
}

pub trait CssStylesheet: PartialEq + Debug {
    /// Returns the origin of the stylesheet
    fn origin(&self) -> CssOrigin;

    /// Returns the source URL of the stylesheet
    fn url(&self) -> &str;

    /// `@font-face` web fonts declared in this stylesheet, as
    /// `(family, source_urls, unicode_range)` tuples. The source URLs are unresolved
    /// (relative to the stylesheet's own URL); `unicode_range` is the raw descriptor or
    /// `None` when the face covers all code points.
    fn font_faces(&self) -> Vec<(String, Vec<String>, Option<String>)> {
        Vec::new()
    }

    /// Every `@font-face` in this stylesheet, in the shape of [`CssStylesheet::font_faces`],
    /// whether or not its media conditions hold now: what a host fetches ahead, so a resize
    /// that brings a face in has its bytes at hand. The default is the faces that apply now.
    fn all_font_faces(&self) -> Vec<(String, Vec<String>, Option<String>)> {
        self.font_faces()
    }

    /// What in this stylesheet the engine did not apply, and why, in source order of discovery.
    /// A declaration whose value is checked only when an element first uses its rule appears
    /// once some element has: the rest are found when the sheet is parsed.
    fn dropped(&self) -> Vec<CssDropped> {
        Vec::new()
    }
}

/// Something a stylesheet said that the engine did not apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CssDropped {
    pub kind: CssDroppedKind,
    /// What was dropped, as the author wrote it: a property name, an at-rule's name, or the
    /// parser's account of what it could not read.
    pub subject: String,
    /// The line in the stylesheet, from 1. For a `<style>` element, counted from its first line.
    /// For a value rejected when an element first used its rule, the line the rule starts on.
    pub line: u32,
    /// The `@import`ed stylesheet it was in, by URL; `None` when it was in the reporting sheet
    /// itself. An imported sheet's rules are merged into the sheet that imports it, and
    /// `line` is a line of the imported one.
    pub stylesheet: Option<String>,
}

/// Why a [`CssDropped`] was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CssDroppedKind {
    /// A property the engine has no definition for: a misspelling, or one it does not support.
    UnknownProperty,
    /// A value its property's grammar rejects, or that the engine cannot read.
    InvalidValue,
    /// A declaration the parser could not read at all.
    InvalidDeclaration,
    /// A rule whose selector list is invalid or uses a selector the engine does not support.
    InvalidSelector,
    /// An at-rule the engine does not implement, or one in a place it is not allowed.
    UnsupportedAtRule,
}

pub trait CssPropertyMap<S: CssSystem>: Default + Debug + WasmNotSend {
    /// This element's computed style as a typed struct, given the parent element's.
    ///
    /// The map is keyed by property and holds CSS values; a consumer wants fields. This is the
    /// one conversion between the two, so everything that used to be decided per reader - what
    /// `currentColor` means, what a `font-size` keyword is worth in pixels, whether a border
    /// has any width - is decided once, here.
    ///
    /// `parent` is what every inherited property falls back to, so styles resolve top-down.
    /// `None` is the root, which inherits the initial values.
    fn computed_style(&self, parent: Option<&ComputedStyle>) -> ComputedStyle;

    fn insert_inherited(&mut self, name: &str, value: S::Property);

    fn insert(&mut self, name: &str, value: S::Property);

    fn get(&self, name: &str) -> Option<&S::Property>;

    fn get_mut(&mut self, name: &str) -> Option<&mut S::Property>;

    fn make_dirty(&mut self);

    fn iter(&self) -> impl Iterator<Item = (&str, &S::Property)> + '_;

    fn iter_mut(&mut self) -> impl Iterator<Item = (&str, &mut S::Property)> + '_;

    fn make_clean(&mut self);
    fn is_dirty(&self) -> bool;

    /// Whether descendants computed against `other` would compute the same against `self`:
    /// everything that flows down through the map (custom properties) is equal. Lets a
    /// style cache tell a local change from one that invalidates the subtree.
    fn inherited_scope_eq(&self, _other: &Self) -> bool {
        true
    }
}

pub trait CssProperty<S: CssSystem>: Debug + Display + Sized + From<S::Value> {
    fn compute_value(&mut self); // this should probably be removed

    fn unit_to_px(&self) -> f32;

    /// The identifier the value is: a keyword or a name. `None` for a quoted string.
    fn as_string(&self) -> Option<&str>;
    /// The text of a quoted string (`<string>`). `None` for an identifier.
    fn as_quoted_string(&self) -> Option<&str>;
    fn as_percentage(&self) -> Option<f32>;
    fn as_unit(&self) -> Option<(f32, &str)>;
    fn as_color(&self) -> Option<(f32, f32, f32, f32)>;

    fn parse_color(&self) -> Option<(f32, f32, f32, f32)>;
    /// The colour of the computed value; see [`CssValue::used_color`].
    fn used_color(&self, current: Color) -> Option<Color>;

    fn as_number(&self) -> Option<f32>;
    fn as_list(&self) -> Option<&[S::Value]>;

    fn as_function(&self) -> Option<(&str, &[S::Value])>;

    fn is_none(&self) -> bool;
}

pub trait CssValue: Sized {
    fn new_string(value: &str) -> Self;
    fn new_percentage(value: f32) -> Self;
    fn new_unit(value: f32, unit: String) -> Self;
    fn new_color(r: f32, g: f32, b: f32, a: f32) -> Self;
    fn new_number(value: f32) -> Self;
    fn new_list(value: Vec<Self>) -> Self;

    fn unit_to_px(&self) -> f32;

    /// The identifier the value is: a keyword or a name. `None` for a quoted string.
    fn as_string(&self) -> Option<&str>;
    /// The text of a quoted string (`<string>`). `None` for an identifier.
    fn as_quoted_string(&self) -> Option<&str>;
    fn as_percentage(&self) -> Option<f32>;
    fn as_unit(&self) -> Option<(f32, &str)>;
    fn as_color(&self) -> Option<(f32, f32, f32, f32)>;
    /// The colour this value names, with `currentcolor` - on its own or inside a colour function
    /// such as `color-mix(in srgb, currentcolor, white)` - standing for `current`, the element's
    /// own `color`. `None` when the value is not a colour. This is the used value; see
    /// [`crate::used`].
    fn used_color(&self, current: Color) -> Option<Color>;
    fn as_number(&self) -> Option<f32>;
    /// The value as an `<integer>`, exactly: `as_number` goes through an `f32`, which cannot
    /// hold every integer a counter can (`counter-reset: x 16777217`). `None` for anything that
    /// is not a whole number.
    fn as_integer(&self) -> Option<i64>;
    fn as_list(&self) -> Option<&[Self]>;

    fn as_function(&self) -> Option<(&str, &[Self])>;

    fn is_comma(&self) -> bool;

    fn is_none(&self) -> bool;
}
