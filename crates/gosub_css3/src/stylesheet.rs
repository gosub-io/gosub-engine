use crate::matcher::property_ids::PropertyId;
use compact_str::CompactString;
use core::fmt::Debug;
use core::slice;
use cow_utils::CowUtils;
use gosub_interface::css3::{CssDropped, CssDroppedKind, CssOrigin};
use gosub_shared::byte_stream::Location;
use gosub_shared::errors::CssError;
use gosub_shared::errors::CssResult;
use gosub_shared::node::NodeId;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::{Display, Write as _};
use std::sync::Arc;
use std::sync::OnceLock;

use crate::colors::{ColorSyntax, CssColor, PredefinedSpace, RgbColor};
use crate::matcher::bloom::ancestor_keys;
use crate::matcher::expansion::{expand_declarations, ExpandedDeclaration};
use crate::matcher::index::{ElementKeys, SelectorIndex};
use crate::media_query::{media_environment, set_media_environment, MediaEnvironment, MediaQueryList};
use crate::supports::SupportsCondition;
use crate::tokenizer::NumberKind;

/// Set the viewport (CSS px) used to resolve `vw`/`vh`/`vmin`/`vmax` for subsequent style
/// computations on this thread. The render flow calls this before building and laying out the
/// render tree so viewport units (including those inside `clamp()`) track the real window size
/// instead of a fixed fallback. Non-positive dimensions are ignored.
///
/// This updates the viewport half of the thread's [`MediaEnvironment`], which media queries
/// read too - the two must never disagree. The viewport is taken to be the whole screen, so
/// `device-width`/`device-height` report it as well, as the engine's own environment does for a
/// desktop window. Callers that also care about colour scheme or resolution, or whose layout
/// viewport is not the screen, should build a whole environment and use
/// [`set_media_environment`] instead.
pub fn set_layout_viewport(width: f32, height: f32) {
    if width > 0.0 && height > 0.0 {
        let mut env = media_environment();
        env.width = width;
        env.height = height;
        env.device_width = width;
        env.device_height = height;
        set_media_environment(env);
    }
}

/// Whether scripting is enabled for the document about to be styled: what `@media (scripting)`
/// answers. The rest of the environment is kept.
pub fn set_scripting(enabled: bool) {
    let mut env = media_environment();
    env.scripting = enabled;
    set_media_environment(env);
}

/// Severity of a CSS error
#[derive(Clone, Debug, PartialEq)]
pub enum Severity {
    /// A critical error that will prevent the stylesheet from being applied
    Error,
    /// A warning that will be displayed but will not prevent the stylesheet from being applied
    Warning,
    /// An information message that can be displayed to the user
    Info,
}

impl Display for Severity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Severity::Error => write!(f, "Error"),
            Severity::Warning => write!(f, "Warning"),
            Severity::Info => write!(f, "Info"),
        }
    }
}

/// Defines a CSS log during
#[derive(Clone, PartialEq)]
pub struct CssLog {
    /// Severity of the error
    pub severity: Severity,
    /// Error message
    pub message: String,
    /// Location of the error
    pub location: Location,
}

impl CssLog {
    #[must_use]
    pub fn log(severity: Severity, message: &str, location: Location) -> Self {
        Self {
            severity,
            message: message.to_string(),
            location,
        }
    }

    #[must_use]
    pub fn error(message: &str, location: Location) -> Self {
        Self {
            severity: Severity::Error,
            message: message.to_string(),
            location,
        }
    }

    #[must_use]
    pub fn warn(message: &str, location: Location) -> Self {
        Self {
            severity: Severity::Warning,
            message: message.to_string(),
            location,
        }
    }

    #[must_use]
    pub fn info(message: &str, location: Location) -> Self {
        Self {
            severity: Severity::Info,
            message: message.to_string(),
            location,
        }
    }
}

impl Display for CssLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{}] ({}:{}): {}",
            self.severity, self.location.line, self.location.column, self.message
        )
    }
}

impl Debug for CssLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{}] ({}:{}): {}",
            self.severity, self.location.line, self.location.column, self.message
        )
    }
}

/// A parsed `@font-face` rule: a logical font family and the (unresolved) URLs that
/// provide it. URLs are relative to the stylesheet's own URL until resolved by the consumer.
#[derive(Debug, PartialEq, Clone)]
pub struct FontFace {
    /// The `font-family` name this face provides (unquoted).
    pub family: String,
    /// Candidate `src: url(...)` targets in declared order.
    pub sources: Vec<String>,
    /// The raw `unicode-range` descriptor, if any (e.g. `"U+0000-00FF, U+0131"`). Used to
    /// pick the subset that covers the content; `None` means the face covers all code points.
    pub unicode_range: Option<String>,
    /// The conditions around the rule, outermost first: `@media` blocks, an `@import`'s
    /// media list and the owning `<link>`/`<style>`'s `media` attribute. A face whose
    /// conditions fail is not part of the document's font set.
    pub media: Option<MediaConditions>,
}

/// The `@media` conditions around a rule, outermost first; all of them must match. One list is
/// shared by everything in the block that set it, so a rule's copy is a refcount bump.
pub type MediaConditions = Arc<[Arc<MediaQueryList>]>;

/// Puts one condition in front of the lists it is applied to, outermost. Rules that shared a
/// list share the new one too, rather than each getting a copy.
struct PrependMedia<'a> {
    media: &'a Arc<MediaQueryList>,
    /// What each list was replaced with, by the old list's address. The old list is held so its
    /// address is not reused while this runs.
    replaced: HashMap<*const Arc<MediaQueryList>, (MediaConditions, MediaConditions)>,
    /// What a rule without conditions gets.
    unconditional: Option<MediaConditions>,
}

impl<'a> PrependMedia<'a> {
    fn new(media: &'a Arc<MediaQueryList>) -> Self {
        Self {
            media,
            replaced: HashMap::new(),
            unconditional: None,
        }
    }

    fn apply(&mut self, conditions: &mut Option<MediaConditions>) {
        let media = self.media;
        let new = match conditions.take() {
            None => self
                .unconditional
                .get_or_insert_with(|| std::iter::once(Arc::clone(media)).collect()),
            Some(old) => {
                let (_, new) = self.replaced.entry(old.as_ptr().cast()).or_insert_with(|| {
                    let new = std::iter::once(Arc::clone(media)).chain(old.iter().cloned()).collect();
                    (old, new)
                });
                new
            }
        };
        *conditions = Some(Arc::clone(new));
    }
}

impl FontFace {
    /// Whether every condition around the face holds in `env`.
    #[must_use]
    pub fn media_matches(&self, env: &MediaEnvironment) -> bool {
        self.media
            .as_ref()
            .is_none_or(|conditions| conditions.iter().all(|list| list.matches(env)))
    }
}

/// A valid `@property` rule (css-properties-values-api-1 §3): it registers a custom property,
/// giving it an initial value and saying whether it inherits.
///
/// Only the rules that pass the descriptor checks are kept. `syntax` is recorded as written,
/// but a value is never checked against it: a registered property is matched like the
/// universal syntax `*`, whatever its type.
#[derive(Debug, PartialEq, Clone)]
pub struct PropertyRule {
    /// The custom property's name, `--` included.
    pub name: String,
    /// The `syntax` descriptor's string, unquoted (`*`, `<length>`, ...).
    pub syntax: String,
    pub inherits: bool,
    /// The `initial-value` descriptor, absent only when the syntax is `*`. It is what the
    /// property holds wherever nothing declares it, and what `initial` sets it to.
    pub initial: Option<CssValue>,
    /// The `@media` blocks around the rule, outermost first. A registration whose conditions
    /// fail does not apply.
    pub media: Option<MediaConditions>,
    /// Whether the rule came from an `@import`ed sheet, which keeps the imported rules ahead
    /// of the sheet's own when several imports are spliced in.
    pub(crate) imported: bool,
}

/// An `@import` rule: another stylesheet whose rules belong ahead of this one's own.
///
/// Recorded unresolved. Fetching is the host's job (only it has a network stack and a URL
/// resolver); see [`CssStylesheet::splice_import`] for the merge back.
#[derive(Debug, PartialEq, Clone)]
pub struct ImportRule {
    /// The requested URL exactly as written, relative to the importing sheet's own URL.
    pub url: String,
    /// `layer` (as `Some(None)`) or `layer(name)` (as `Some(Some(name))`). Cascade layers are
    /// flattened by this engine, so this is recorded for fidelity but does not affect order.
    pub layer: Option<Option<String>>,
    /// `supports(...)` condition. The import is skipped entirely when it does not hold, so
    /// a sheet guarded on a feature this engine lacks is never fetched.
    pub supports: Option<SupportsCondition>,
    /// Trailing media query list. Every imported rule inherits it, so
    /// `@import "print.css" print;` cannot leak into screen rendering.
    pub media: Option<MediaQueryList>,
}

/// Defines a complete stylesheet with all its rules and the location where it was found
#[derive(Debug)]
pub struct CssStylesheet {
    /// List of rules found in this stylesheet
    pub rules: Vec<CssRule>,
    /// `@font-face` rules found in this stylesheet (web fonts).
    pub font_faces: Vec<FontFace>,
    /// `@import` rules, in source order, still unresolved.
    pub imports: Vec<ImportRule>,
    /// Valid `@property` rules, in source order. A later one for the same name replaces an
    /// earlier one, across sheets too.
    pub property_rules: Vec<PropertyRule>,
    /// Whether any declaration in this sheet uses a viewport-relative unit (`vw`, `vh`,
    /// `vmin`, `vmax` and their `s`/`l`/`d` variants).
    ///
    /// Those resolve against the layout viewport *at style-computation time*, so a sheet
    /// that uses them has to be restyled on every resize, while one that does not can keep
    /// its cached computed values. Recorded once when the stylesheet is built.
    pub uses_viewport_units: bool,
    /// Origin of the stylesheet (user agent, author, user)
    pub origin: CssOrigin,
    /// The tree scope this sheet was parsed into: `None` for the document, or the shadow root
    /// whose shadow tree holds the `<style>` / `<link>` that produced it.
    ///
    /// A sheet only applies inside its own scope. The two exceptions are the shadow tree's
    /// deliberate reach outwards - `:host` onto the host element, and `::slotted()` onto the
    /// light-DOM nodes projected into its slots - both of which live in the tree *outside*.
    /// User-agent sheets ignore scope entirely and apply everywhere.
    pub scope: Option<NodeId>,
    /// Url or file path where the stylesheet was found.
    ///
    /// Shared rather than owned outright: every declaration the cascade records keeps the URL it
    /// came from, and on a page of a few thousand elements that was a few hundred thousand
    /// copies of the same string.
    pub url: std::sync::Arc<str>,
    /// Whether the sheet was fetched from [`Self::url`] (a `<link>`), so a relative `url()` in
    /// its own rules resolves against that URL (css-values-4 §4.5.1). A sheet written in the page,
    /// in a `<style>` or a `style` attribute, resolves against the document's base URL instead,
    /// `<base href>` included, which only the document knows. `@import`ed rules are always
    /// fetched; see [`Self::source_url`].
    pub fetched: bool,
    /// Any issues during parsing of the stylesheet
    pub parse_log: Vec<CssLog>,
    /// What the parser and the converter dropped from this sheet, and why, up to
    /// [`MAX_DROPPED`]. Values checked only when an element uses their rule are not here; see
    /// [`gosub_interface::css3::CssStylesheet::dropped`].
    pub dropped: Vec<CssDropped>,
    /// The URLs of the `@import`ed sheets spliced into this one, nested ones included; a
    /// rule's [`CssRule::source`] points in here.
    pub imported_from: Vec<std::sync::Arc<str>>,
    /// Cascade layers this sheet declares, by full dotted name, in the order they were first
    /// declared - which is the order that decides which of them wins (css-cascade-5 §6.4).
    ///
    /// A layer is named here whether it was given rules or only announced by a bare
    /// `@layer a, b;`, because announcing it is how a sheet fixes the order up front, before
    /// either block is written. A rule points into this list by index.
    pub layers: Vec<String>,
    /// Rule index by rightmost compound, built on first style computation and rebuilt when
    /// `rules` changed size since; see [`CssStylesheet::invalidate_index`] for other edits.
    pub(crate) index: parking_lot::RwLock<Option<SelectorIndex>>,
}

impl PartialEq for CssStylesheet {
    fn eq(&self, other: &Self) -> bool {
        self.rules == other.rules
            && self.font_faces == other.font_faces
            && self.imports == other.imports
            && self.property_rules == other.property_rules
            && self.uses_viewport_units == other.uses_viewport_units
            && self.origin == other.origin
            && self.url == other.url
            && self.parse_log == other.parse_log
    }
}

impl CssStylesheet {
    /// Hand back the capacity parsing claimed and never filled.
    ///
    /// A `Vec` grows by doubling, so a sheet of 18,241 rules ends up with 32,768 slots, and a
    /// rule holding the one selector nearly every rule has got four. A parsed sheet is never
    /// appended to again - the CSSOM rewrites the `style` attribute, which is parsed into a
    /// sheet of its own - so every slot past the length is dead for as long as the page is open.
    /// Only the rule list needs this. The lists inside a rule, and a selector's parts, are
    /// sized as they are built, where it costs nothing; shrinking those afterwards meant 74,000
    /// reallocations and 22 ms on that sheet, to save what sizing them saves for free.
    pub fn shrink_to_fit(&mut self) {
        self.rules.shrink_to_fit();
        self.font_faces.shrink_to_fit();
        self.imports.shrink_to_fit();
        self.property_rules.shrink_to_fit();
        self.layers.shrink_to_fit();
        self.parse_log.shrink_to_fit();
        self.dropped.shrink_to_fit();
        self.imported_from.shrink_to_fit();
    }

    /// A stylesheet with no rules, for the cases where a sheet could not be produced and the
    /// caller has to carry on without one.
    #[must_use]
    pub fn empty(origin: CssOrigin, url: &str) -> Self {
        CssStylesheet {
            rules: Vec::new(),
            font_faces: Vec::new(),
            imports: Vec::new(),
            property_rules: Vec::new(),
            uses_viewport_units: false,
            origin,
            scope: None,
            url: url.into(),
            fetched: false,
            parse_log: Vec::new(),
            dropped: Vec::new(),
            imported_from: Vec::new(),
            layers: Vec::new(),
            index: parking_lot::RwLock::new(None),
        }
    }

    #[must_use]
    pub fn new(origin: CssOrigin, url: &str) -> Self {
        Self {
            rules: vec![],
            font_faces: vec![],
            imports: vec![],
            property_rules: vec![],
            uses_viewport_units: false,
            origin,
            scope: None,
            url: url.into(),
            fetched: false,
            parse_log: vec![],
            dropped: vec![],
            imported_from: vec![],
            layers: vec![],
            index: parking_lot::RwLock::new(None),
        }
    }

    /// The URL of the sheet a rule with [`CssRule::source`] `source` was written in, and whether a
    /// relative `url()` in it resolves against that URL (see [`Self::fetched`]).
    #[must_use]
    pub fn source_url(&self, source: u32) -> (&std::sync::Arc<str>, bool) {
        match source.checked_sub(1).and_then(|i| self.imported_from.get(i as usize)) {
            Some(url) => (url, true),
            None => (&self.url, self.fetched),
        }
    }

    /// Splice an imported stylesheet into this one, ahead of the rules already present.
    ///
    /// `@import` must precede every other rule, so an imported sheet's rules always cascade
    /// below the importing sheet's own; prepending in import order reproduces that. Repeated
    /// calls therefore have to append to the imported block rather than the front, which
    /// `insert_at` tracks for the caller.
    ///
    /// `media` is the import's own media query list; it is pushed onto every incoming rule so
    /// the condition travels with the rules rather than being lost at the seam. Font faces
    /// come along unconditionally - they are not media-scoped.
    ///
    /// What the imported sheet dropped comes along too, marked with the sheet it was in, and
    /// each incoming rule remembers that sheet (see [`CssRule::source`]), so a value rejected
    /// later is reported against the file it is in.
    pub fn splice_import(
        &mut self,
        imported: CssStylesheet,
        media: Option<&Arc<MediaQueryList>>,
        insert_at: usize,
    ) -> usize {
        let CssStylesheet {
            rules,
            font_faces,
            property_rules,
            uses_viewport_units,
            url,
            dropped,
            imported_from,
            ..
        } = imported;

        // The imported sheet's own URL, then the sheets it imported in turn: its rules'
        // sources, counted from 1 in its own list, shift up past what this sheet already has.
        let base = u32::try_from(self.imported_from.len()).unwrap_or(u32::MAX);
        self.imported_from.push(Arc::clone(&url));
        self.imported_from.extend(imported_from);
        for mut entry in dropped {
            entry.stylesheet.get_or_insert_with(|| url.to_string());
            note_dropped(&mut self.dropped, entry);
        }

        // An imported sheet's viewport-unit usage becomes the importing sheet's too: its
        // rules now live here, and the resize fingerprint is computed per sheet.
        self.uses_viewport_units |= uses_viewport_units;
        let count = rules.len();
        // Outermost first: the import's condition gates everything inside it.
        let mut prepend = media.map(PrependMedia::new);
        let rules = rules.into_iter().map(|mut rule| {
            rule.source = base.saturating_add(1).saturating_add(rule.source);
            if let Some(prepend) = &mut prepend {
                prepend.apply(&mut rule.media);
            }
            rule
        });
        self.rules.splice(insert_at..insert_at, rules);
        let mut prepend = media.map(PrependMedia::new);
        self.font_faces.extend(font_faces.into_iter().map(|mut face| {
            if let Some(prepend) = &mut prepend {
                prepend.apply(&mut face.media);
            }
            face
        }));
        // Registrations go where the rules went: after the sheets imported before this one,
        // ahead of the importing sheet's own, and under the import's media condition.
        let at = self.property_rules.iter().take_while(|rule| rule.imported).count();
        let mut prepend = media.map(PrependMedia::new);
        let property_rules = property_rules.into_iter().map(|mut rule| {
            rule.imported = true;
            if let Some(prepend) = &mut prepend {
                prepend.apply(&mut rule.media);
            }
            rule
        });
        self.property_rules.splice(at..at, property_rules);
        // The index is keyed by rule position, so it has to be rebuilt.
        self.invalidate_index();
        insert_at + count
    }

    /// Put the whole sheet under the `media` attribute of the `<link>` or `<style>` it came
    /// from, so `<link rel=stylesheet media=print>` stays out of screen rendering.
    ///
    /// The condition goes onto every rule, registration and font face, outermost, the way an `@import`'s
    /// does: kept unevaluated, so a resize can still bring the sheet in or take it out. An
    /// empty attribute means `all` and changes nothing; one that does not parse means
    /// `not all`, so the sheet never applies. Empty is CSS's whitespace only: a no-break space
    /// is not blank, it is a query that does not parse.
    pub fn set_owner_media(&mut self, text: &str) {
        if text.trim_matches([' ', '\t', '\n', '\u{c}', '\r']).is_empty() {
            return;
        }
        let media = Arc::new(MediaQueryList::parse(text).unwrap_or_else(|| {
            log::debug!(
                "unreadable media attribute {text:?} on {}: the sheet never applies",
                self.url
            );
            MediaQueryList::not_all()
        }));
        let rules = self.rules.iter_mut().map(|rule| &mut rule.media);
        let registrations = self.property_rules.iter_mut().map(|rule| &mut rule.media);
        let faces = self.font_faces.iter_mut().map(|face| &mut face.media);
        let mut prepend = PrependMedia::new(&media);
        for conditions in rules.chain(registrations).chain(faces) {
            prepend.apply(conditions);
        }
    }

    /// Drop the rule index so the next lookup rebuilds it. Call after editing `rules` in a
    /// way that keeps their number (reordering, replacing a rule); pushes and removals are
    /// detected by themselves.
    pub fn invalidate_index(&mut self) {
        *self.index.get_mut() = None;
    }

    /// Write the rules that can possibly match an element with these keys into `out`, in
    /// stylesheet order. The buffer is the caller's so that a lookup costs no allocation.
    pub(crate) fn candidate_rules(&self, keys: &ElementKeys<'_>, out: &mut Vec<usize>) {
        if let Some(index) = self
            .index
            .read()
            .as_ref()
            .filter(|index| index.rule_count() == self.rules.len())
        {
            index.candidates(keys, out);
            return;
        }
        self.index
            .write()
            .insert(SelectorIndex::build(&self.rules))
            .candidates(keys, out);
    }
}

/// A copy without the selector index, which the copy builds again when it first matches.
impl Clone for CssStylesheet {
    fn clone(&self) -> Self {
        Self {
            rules: self.rules.clone(),
            font_faces: self.font_faces.clone(),
            imports: self.imports.clone(),
            property_rules: self.property_rules.clone(),
            uses_viewport_units: self.uses_viewport_units,
            origin: self.origin,
            scope: self.scope,
            url: std::sync::Arc::clone(&self.url),
            fetched: self.fetched,
            parse_log: self.parse_log.clone(),
            dropped: self.dropped.clone(),
            imported_from: self.imported_from.clone(),
            layers: self.layers.clone(),
            index: parking_lot::RwLock::new(None),
        }
    }
}

impl gosub_interface::css3::CssStylesheet for CssStylesheet {
    fn origin(&self) -> CssOrigin {
        self.origin
    }

    fn url(&self) -> &str {
        &self.url
    }

    /// Only the faces whose conditions hold in the environment installed on this thread, so a
    /// print sheet's `@font-face` does not change what screen text is set in.
    fn font_faces(&self) -> Vec<(String, Vec<String>, Option<String>)> {
        let env = media_environment();
        self.font_faces
            .iter()
            .filter(|f| f.media_matches(&env))
            .map(|f| (f.family.clone(), f.sources.clone(), f.unicode_range.clone()))
            .collect()
    }

    fn all_font_faces(&self) -> Vec<(String, Vec<String>, Option<String>)> {
        self.font_faces
            .iter()
            .map(|f| (f.family.clone(), f.sources.clone(), f.unicode_range.clone()))
            .collect()
    }

    /// What parsing dropped, then every declaration whose value its grammar rejected, for
    /// the rules an element has used so far. An unknown property is reported by the parse and
    /// skipped here.
    fn dropped(&self) -> Vec<CssDropped> {
        let mut out = self.dropped.clone();
        for rule in &self.rules {
            let Some(expanded) = rule.expanded_if_built() else {
                continue;
            };
            for (declaration, expanded) in rule.declarations().iter().zip(expanded) {
                if *expanded == ExpandedDeclaration::Invalid && declaration.property.id().is_some() {
                    note_dropped(
                        &mut out,
                        CssDropped {
                            kind: CssDroppedKind::InvalidValue,
                            subject: declaration.property.as_str().to_string(),
                            line: rule.line,
                            stylesheet: rule
                                .source
                                .checked_sub(1)
                                .and_then(|i| self.imported_from.get(i as usize))
                                .map(|url| url.to_string()),
                        },
                    );
                }
            }
        }
        out
    }
}

/// The most a stylesheet reports dropping. A minified sheet full of vendor prefixes can drop
/// thousands of declarations, and the report is for a person to read.
pub const MAX_DROPPED: usize = 512;

/// Record `dropped` unless `list` already holds [`MAX_DROPPED`].
pub(crate) fn note_dropped(list: &mut Vec<CssDropped>, dropped: CssDropped) {
    if list.len() < MAX_DROPPED {
        list.push(dropped);
    }
}

/// A CSS rule, which contains a list of selectors and a list of declarations
#[derive(Debug, Clone)]
pub struct CssRule {
    /// The selector list that must match for the declarations to apply. One per rule: `a, b`
    /// is one `CssSelector` holding two complex selectors.
    pub selector: CssSelector,
    /// Actual declarations that will be applied if the selectors match.
    ///
    /// Private, because [`CssRule::expanded`] is built from them once and kept: a caller that
    /// edited them in place would leave the cascade reading the ones it replaced. Nothing does
    /// once the rule is in a stylesheet - the parser fills them in through
    /// [`CssRule::declarations_mut`] before then, and the CSSOM rewrites the `style` attribute's
    /// text, which is parsed into a sheet of its own - and the only ways in, that method and
    /// [`CssRule::set_declarations`], drop the expansion first, so it stays true of whatever
    /// arrives later.
    declarations: Vec<CssDeclaration>,
    /// The `@media` conditions enclosing this rule, outermost first - all of them must match
    /// before the rule applies. `None` for the overwhelmingly common unconditional rule, so
    /// the check costs a null test. Each list is shared by every rule in its block.
    ///
    /// Conditions are kept unevaluated so that a viewport change is a restyle, not a re-parse.
    pub media: Option<MediaConditions>,
    /// The cascade layer this rule sits in, as an index into its sheet's
    /// [`CssStylesheet::layers`]. `None` for a rule outside every layer, which for a normal
    /// declaration is the strongest place to be.
    pub layer: Option<u32>,
    /// The line the rule starts on, from 1; 0 when it was not parsed from a sheet.
    pub line: u32,
    /// The sheet the rule was written in: 0 for the sheet that holds it, or an `@import`ed
    /// one, counted from 1 in [`CssStylesheet::imported_from`].
    pub source: u32,
    /// The declarations validated and expanded, built the first time an element needs them;
    /// see [`CssRule::expanded`].
    expanded: OnceLock<Vec<ExpandedDeclaration>>,
}

/// The expansion is a function of the declarations and nothing else, so it plays no part in
/// whether two rules are the same rule.
impl PartialEq for CssRule {
    fn eq(&self, other: &Self) -> bool {
        self.selector == other.selector
            && self.declarations == other.declarations
            && self.media == other.media
            && self.layer == other.layer
    }
}

impl CssRule {
    /// A rule as the parser builds it, with the declaration expansion still to be done.
    #[must_use]
    pub fn new(
        selector: CssSelector,
        declarations: Vec<CssDeclaration>,
        media: Option<MediaConditions>,
        layer: Option<u32>,
    ) -> Self {
        Self {
            selector,
            declarations,
            media,
            layer,
            line: 0,
            source: 0,
            expanded: OnceLock::new(),
        }
    }

    #[must_use]
    pub fn selector(&self) -> &CssSelector {
        &self.selector
    }

    /// Whether any selector in this rule's list places a condition on an ancestor of the
    /// element. A rule that does not can be matched without an ancestor filter, which is what
    /// keeps a page whose sheets are all single-compound selectors from building one at all.
    pub(crate) fn asks_about_ancestors(&self) -> bool {
        self.selector.asks_about_ancestors()
    }

    #[must_use]
    pub fn declarations(&self) -> &Vec<CssDeclaration> {
        &self.declarations
    }

    /// The rule's declarations, to change. The expansion built from the old ones is dropped
    /// here, before the caller can reach them, so the next [`CssRule::expanded`] is built from
    /// whatever the rule says by then - however the caller went about editing it.
    pub fn declarations_mut(&mut self) -> &mut Vec<CssDeclaration> {
        self.expanded = OnceLock::new();
        &mut self.declarations
    }

    /// Replace the rule's declarations, dropping the expansion built from the old ones.
    pub fn set_declarations(&mut self, declarations: Vec<CssDeclaration>) {
        self.declarations = declarations;
        self.expanded = OnceLock::new();
    }

    /// The rule's declarations, each validated against its property definition and expanded
    /// into the longhands it sets, in the same order as [`CssRule::declarations`].
    ///
    /// None of that depends on the element the rule is being applied to, so it is done once
    /// here rather than once per matched element. It is built on first use rather than when the
    /// rule is parsed, because rules arrive after parsing too: `@import` splices whole sheets
    /// in, and an element's `style` attribute is a sheet built on its own.
    #[must_use]
    pub fn expanded(&self) -> &[ExpandedDeclaration] {
        self.expanded.get_or_init(|| expand_declarations(&self.declarations))
    }

    /// The expanded declarations if some element has already made this rule matter, without
    /// building them. For a memory report: asking through [`CssRule::expanded`] would expand
    /// every rule on the page and report a cache the page never actually paid for.
    #[must_use]
    pub fn expanded_if_built(&self) -> Option<&Vec<ExpandedDeclaration>> {
        self.expanded.get()
    }

    /// Whether this rule's enclosing `@media` conditions hold in `env`. Unconditional rules
    /// always match.
    #[must_use]
    pub fn media_matches(&self, env: &MediaEnvironment) -> bool {
        self.media
            .as_ref()
            .is_none_or(|conditions| conditions.iter().all(|list| list.matches(env)))
    }
}

/// A CSS declaration, which contains a property, value and a flag for !important
/// The property a declaration sets, resolved to an id where the engine knows the name.
///
/// A name used to be stored as a `String` on every declaration: one heap allocation each, on a
/// real-world sheet nearly forty thousand of them, holding a name the engine has a generated
/// `u16` for. The id is looked up once when the declaration is parsed rather than once per rule
/// expansion and once per element for every declaration a `var()` makes pending.
///
/// The two string-carrying arms keep their spelling because it is part of their identity: a
/// custom property *is* its name, and an unknown one has to be nameable in a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropertyName {
    /// A property the engine has a definition for.
    Known(PropertyId),
    /// A custom property (`--x`).
    Custom(Arc<str>),
    /// A name no definition covers: a misspelling, a property from a spec the definitions do
    /// not carry, or one of the `-internal-` names the user-agent sheet sets.
    Unknown(Arc<str>),
}

impl PropertyName {
    /// The name as written, or the canonical spelling for a known property.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            PropertyName::Known(id) => id.name(),
            PropertyName::Custom(name) | PropertyName::Unknown(name) => name,
        }
    }

    /// The property's id, for the names the engine knows.
    #[must_use]
    pub fn id(&self) -> Option<PropertyId> {
        match self {
            PropertyName::Known(id) => Some(*id),
            PropertyName::Custom(_) | PropertyName::Unknown(_) => None,
        }
    }

    /// Whether this is a custom property, which cascades in a pass of its own.
    #[must_use]
    pub fn is_custom(&self) -> bool {
        matches!(self, PropertyName::Custom(_))
    }
}

impl From<&str> for PropertyName {
    fn from(name: &str) -> Self {
        if name.starts_with("--") {
            return PropertyName::Custom(Arc::from(name));
        }
        match PropertyId::from_name(name) {
            Some(id) => PropertyName::Known(id),
            None => PropertyName::Unknown(Arc::from(name)),
        }
    }
}

impl From<String> for PropertyName {
    fn from(name: String) -> Self {
        PropertyName::from(name.as_str())
    }
}

impl std::fmt::Display for PropertyName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl gosub_shared::memory::HeapSize for PropertyName {
    fn heap_size(&self, walk: &mut gosub_shared::memory::Walk) {
        match self {
            // A known property carries nothing: the id is the name.
            PropertyName::Known(_) => {}
            PropertyName::Custom(name) | PropertyName::Unknown(name) => name.heap_size(walk),
        }
    }
}

#[derive(Debug, PartialEq, Clone)]
pub struct CssDeclaration {
    /// Which property this sets.
    pub property: PropertyName,
    /// The value as written, neither calculated nor converted (`red`, `50px`, `1px solid black`).
    ///
    /// Shared rather than owned, because a rule's value is copied into every element the rule
    /// matches: on a real-world page that is tens of thousands of deep copies of a value the
    /// stylesheet holds one of. Behind an `Arc` the copy is a refcount bump, and the element's
    /// map points at the sheet's value instead of carrying its own.
    pub value: Arc<CssValue>,
    // ie: !important
    pub important: bool,
}

#[derive(Debug, PartialEq, Clone)]
pub struct CssSelector {
    /// Every complex selector's parts, one after another, with `entries` saying where each
    /// begins (`a, b` is two complex selectors).
    ///
    /// One allocation for the lot rather than one per complex selector plus an outer `Vec`:
    /// almost every selector in a stylesheet is a single complex selector, so the nesting spent
    /// a `Vec` header and an allocation each to express a list of one.
    parts: Vec<CssSelectorPart>,
    /// One entry per complex selector: its slice of `parts`, its specificity, and what it needs
    /// of the element's ancestors.
    entries: SelectorEntries,
    /// Whether any entry asks anything of an ancestor, so that a rule can be matched without an
    /// ancestor filter being built at all.
    asks_about_ancestors: bool,
}

/// One complex selector within a selector list.
#[derive(Debug, PartialEq, Clone)]
struct SelectorEntry {
    /// Where this selector's parts start in [`CssSelector::parts`].
    start: u32,
    /// How many parts it has.
    len: u32,
    /// Counted once when the selector is built: a selector's specificity depends on nothing but
    /// the selector, and it used to be recounted every time the selector matched an element.
    specificity: Specificity,
    /// What this selector needs of the element's ancestors, hashed here rather than per element;
    /// see [`crate::matcher::bloom`]. Nearly every one is empty, and an empty boxed slice owns
    /// nothing.
    ancestor_keys: Box<[u32]>,
}

/// A selector list's entries. Almost every list holds one complex selector, so that one is kept
/// inline rather than costing an allocation per rule.
#[derive(Debug, PartialEq, Clone)]
enum SelectorEntries {
    One(SelectorEntry),
    Many(Box<[SelectorEntry]>),
}

impl std::ops::Deref for SelectorEntries {
    type Target = [SelectorEntry];

    fn deref(&self) -> &[SelectorEntry] {
        match self {
            Self::One(entry) => std::slice::from_ref(entry),
            Self::Many(entries) => entries,
        }
    }
}

impl SelectorEntry {
    fn range(&self) -> std::ops::Range<usize> {
        self.start as usize..(self.start + self.len) as usize
    }
}

impl CssSelector {
    #[must_use]
    pub fn new(parts: Vec<Vec<CssSelectorPart>>) -> Self {
        // No complex selectors, not one empty one: an empty compound would match every element.
        if parts.is_empty() {
            return Self {
                parts: Vec::new(),
                entries: SelectorEntries::Many(Box::default()),
                asks_about_ancestors: false,
            };
        }
        // A list of one is the overwhelming case - `a, b` is rare - and its parts are already a
        // `Vec`, so take it whole rather than moving every part into a new one and freeing the
        // old.
        if parts.len() == 1 {
            return Self::from_flat(parts.into_iter().next().unwrap_or_default(), &[]);
        }
        let mut flat: Vec<CssSelectorPart> = Vec::with_capacity(parts.iter().map(Vec::len).sum());
        let mut starts = Vec::with_capacity(parts.len().saturating_sub(1));
        for (i, complex) in parts.into_iter().enumerate() {
            if i > 0 {
                starts.push(flat.len());
            }
            flat.extend(complex);
        }
        Self::from_flat(flat, &starts)
    }

    /// Build from the parts of every complex selector laid end to end, `starts` saying where
    /// each one after the first begins.
    ///
    /// `parts` is kept as it is given. Building a selector is on the per-element path: an inline
    /// `style` attribute is parsed as a one-rule sheet, and copying part by part measured as 10%
    /// on the render tree of a page that sets styles inline. Not shrunk either: the parser's
    /// vector usually has spare capacity, and shrinking it would copy every part.
    #[must_use]
    pub fn from_flat(parts: Vec<CssSelectorPart>, starts: &[usize]) -> Self {
        let mut asks_about_ancestors = false;
        let ends = starts.iter().copied().chain(std::iter::once(parts.len()));
        let mut begin = 0;
        let mut entries = ends.map(|end| {
            let complex = &parts[begin..end];
            let keys = ancestor_keys(complex);
            asks_about_ancestors |= !keys.is_empty();
            let entry = SelectorEntry {
                start: u32::try_from(begin).unwrap_or(u32::MAX),
                len: u32::try_from(end - begin).unwrap_or(u32::MAX),
                specificity: Specificity::from(complex),
                ancestor_keys: keys,
            };
            begin = end;
            entry
        });
        let entries = if starts.is_empty() {
            entries
                .next()
                .map_or_else(|| SelectorEntries::Many(Box::new([])), SelectorEntries::One)
        } else {
            SelectorEntries::Many(entries.collect())
        };
        Self {
            parts,
            entries,
            asks_about_ancestors,
        }
    }

    /// What complex selector `index` needs of the element's ancestors.
    pub(crate) fn ancestor_keys_at(&self, index: usize) -> &[u32] {
        &self.entries[index].ancestor_keys
    }

    /// Whether this selector places any condition at all on an ancestor. `false` means the
    /// ancestor filter would answer "maybe" whatever it held, so it need not exist.
    pub(crate) fn asks_about_ancestors(&self) -> bool {
        self.asks_about_ancestors
    }

    /// How many complex selectors this list holds.
    #[must_use]
    pub fn complex_count(&self) -> usize {
        self.entries.len()
    }

    /// The parts of complex selector `index`.
    #[must_use]
    pub fn complex_at(&self, index: usize) -> &[CssSelectorPart] {
        &self.parts[self.entries[index].range()]
    }

    /// The specificity of complex selector `index`.
    #[must_use]
    pub fn specificity_at(&self, index: usize) -> Specificity {
        self.entries[index].specificity
    }

    /// Each complex selector's parts.
    pub fn complexes(&self) -> impl Iterator<Item = &[CssSelectorPart]> {
        self.entries.iter().map(|entry| &self.parts[entry.range()])
    }

    /// Each complex selector paired with its specificity.
    pub fn complex(&self) -> impl Iterator<Item = (&[CssSelectorPart], Specificity)> {
        self.entries
            .iter()
            .map(|entry| (&self.parts[entry.range()], entry.specificity))
    }
}

/// A CSS selector part: a type plus its value (e.g. type=Class, class="my-class")
#[derive(PartialEq, Clone, Default)]
pub enum CssSelectorPart {
    #[default]
    Universal,
    Attribute(Box<AttributeSelector>),
    Class(CompactString),
    Id(CompactString),
    PseudoClass(CompactString),
    PseudoElement(CompactString),
    Combinator(Combinator),
    Type(CompactString),
    /// `:not(...)`, holding the selector list it negates. Matches when *none* of the inner
    /// selectors match the element.
    Not(Vec<Vec<CssSelectorPart>>),
    /// `:nth-child()`, `:nth-last-child()`, `:nth-of-type()` or `:nth-last-of-type()`.
    Nth(Box<NthSelector>),
    /// `:lang(...)`, holding its language ranges as written.
    Lang(Vec<CompactString>),
    /// `:is(...)` (and its older name `:matches()`), holding its selector list. Matches when any
    /// of the inner selectors matches the element, and is as specific as the most specific one.
    Is(Vec<Vec<CssSelectorPart>>),
    /// `:where(...)`: matches like `:is()`, but contributes no specificity at all - which is why
    /// resets wrap themselves in it, so that any author rule beats them.
    Where(Vec<Vec<CssSelectorPart>>),
    /// `:has(...)`, holding its relative selectors. Each one starts with the combinator that
    /// relates it to the element being matched (a descendant combinator where none was written):
    /// `:has(> img)` is `[Child, img]`, `:has(.x)` is `[Descendant, .x]`.
    Has(Vec<Vec<CssSelectorPart>>),
    /// `:host` (as `None`) or `:host(<selector>)` (as `Some`). Matches the element a shadow
    /// tree hangs off, and only from that tree's own stylesheets - the host itself lives in
    /// the outer tree, so this is one of the two ways a shadow sheet reaches outwards.
    Host(Option<Vec<Vec<CssSelectorPart>>>),
    /// `::slotted(<selector>)`. Matches a light-DOM node projected into one of this shadow
    /// tree's slots, and only the directly assigned node - never its descendants.
    Slotted(Vec<Vec<CssSelectorPart>>),
}

/// Which siblings an `:nth-*()` pseudo-class counts, and from which end.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum NthKind {
    Child,
    LastChild,
    OfType,
    LastOfType,
}

impl NthKind {
    /// The kind a lowercased pseudo-class function name stands for.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "nth-child" => Some(Self::Child),
            "nth-last-child" => Some(Self::LastChild),
            "nth-of-type" => Some(Self::OfType),
            "nth-last-of-type" => Some(Self::LastOfType),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Child => "nth-child",
            Self::LastChild => "nth-last-child",
            Self::OfType => "nth-of-type",
            Self::LastOfType => "nth-last-of-type",
        }
    }

    /// Whether the count runs from the last sibling backwards.
    pub fn from_end(self) -> bool {
        matches!(self, Self::LastChild | Self::LastOfType)
    }

    /// Whether only siblings with the element's own type are counted.
    pub fn of_type(self) -> bool {
        matches!(self, Self::OfType | Self::LastOfType)
    }
}

/// An `:nth-*()` pseudo-class: `An+B`, and for `:nth-child()` / `:nth-last-child()` an optional
/// `of S` that narrows which siblings are counted (Selectors L4 §14.4).
#[derive(PartialEq, Clone, Debug)]
pub struct NthSelector {
    pub kind: NthKind,
    pub a: i32,
    pub b: i32,
    pub of: Option<Vec<Vec<CssSelectorPart>>>,
}

impl NthSelector {
    /// Whether a 1-based sibling `index` is `A*n + B` for some integer `n >= 0`.
    pub fn matches_index(&self, index: i32) -> bool {
        let (a, b) = (i64::from(self.a), i64::from(self.b));
        let offset = i64::from(index) - b;
        if a == 0 {
            return offset == 0;
        }
        offset % a == 0 && offset / a >= 0
    }
}

impl Display for NthSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, ":{}(", self.kind.name())?;
        match (self.a, self.b) {
            (0, b) => write!(f, "{b}")?,
            (a, 0) => write!(f, "{a}n")?,
            (a, b) => write!(f, "{a}n{b:+}")?,
        }
        if let Some(of) = &self.of {
            write!(f, " of ")?;
            write_selector_list(f, of)?;
        }
        write!(f, ")")
    }
}

#[derive(PartialEq, Clone, Default, Debug)]
pub struct AttributeSelector {
    pub name: CompactString,
    pub matcher: MatcherType,
    pub value: CompactString,
    pub case_insensitive: bool,
}

#[derive(Debug, PartialEq, Clone)]
pub enum Combinator {
    Descendant,
    Child,
    NextSibling,
    SubsequentSibling,
    Column,
    Namespace,
}

impl Display for Combinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Combinator::Descendant => write!(f, " "),
            Combinator::Child => write!(f, ">"),
            Combinator::NextSibling => write!(f, "+"),
            Combinator::SubsequentSibling => write!(f, "~"),
            Combinator::Column => write!(f, "||"),
            Combinator::Namespace => write!(f, "|"),
        }
    }
}

/// Writes a comma-separated selector list, as the functional pseudo-classes print their argument.
fn write_selector_list(f: &mut std::fmt::Formatter<'_>, list: &[Vec<CssSelectorPart>]) -> std::fmt::Result {
    for (i, compound) in list.iter().enumerate() {
        if i > 0 {
            write!(f, ", ")?;
        }
        for part in compound {
            write!(f, "{part:?}")?;
        }
    }
    Ok(())
}

impl Debug for CssSelectorPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CssSelectorPart::Universal => {
                write!(f, "*")
            }
            CssSelectorPart::Attribute(selector) => {
                write!(
                    f,
                    "[{} {} {} {}]",
                    selector.name, selector.matcher, selector.value, selector.case_insensitive
                )
            }
            CssSelectorPart::Class(name) => {
                write!(f, ".{name}")
            }
            CssSelectorPart::Id(name) => {
                write!(f, "#{name}")
            }
            CssSelectorPart::PseudoClass(name) => {
                write!(f, ":{name}")
            }
            CssSelectorPart::PseudoElement(name) => {
                write!(f, "::{name}")
            }
            CssSelectorPart::Combinator(combinator) => {
                write!(f, "'{combinator}'")
            }
            CssSelectorPart::Type(name) => {
                write!(f, "{name}")
            }
            CssSelectorPart::Not(inner) => {
                write!(f, ":not(")?;
                write_selector_list(f, inner)?;
                write!(f, ")")
            }
            CssSelectorPart::Nth(nth) => write!(f, "{nth}"),
            CssSelectorPart::Is(inner) => {
                write!(f, ":is(")?;
                write_selector_list(f, inner)?;
                write!(f, ")")
            }
            CssSelectorPart::Where(inner) => {
                write!(f, ":where(")?;
                write_selector_list(f, inner)?;
                write!(f, ")")
            }
            CssSelectorPart::Has(inner) => {
                write!(f, ":has(")?;
                write_selector_list(f, inner)?;
                write!(f, ")")
            }
            CssSelectorPart::Lang(ranges) => {
                write!(f, ":lang(")?;
                for (i, range) in ranges.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    if !range.is_empty() && range.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                        write!(f, "{range}")?;
                    } else {
                        write!(f, "{range:?}")?;
                    }
                }
                write!(f, ")")
            }
            CssSelectorPart::Host(None) => write!(f, ":host"),
            CssSelectorPart::Host(Some(inner)) => {
                write!(f, ":host(")?;
                write_selector_list(f, inner)?;
                write!(f, ")")
            }
            CssSelectorPart::Slotted(inner) => {
                write!(f, "::slotted(")?;
                write_selector_list(f, inner)?;
                write!(f, ")")
            }
        }
    }
}

/// The type of a selector part
#[derive(Debug, PartialEq, Clone, Default)]
pub enum CssSelectorType {
    Universal, // '*'
    #[default]
    Type, //  ul, a, h1, etc
    Attribute, // [type ~= "text" i]  (name, matcher, value, flags)
    Class,     // .myclass
    Id,        // #myid
    PseudoClass, // :hover, :active
    PseudoElement, // ::first-child
    Combinator,
}

/// Represents which type of matcher is used (in case of an attribute selector type)
#[derive(Default, PartialEq, Clone, Debug)]
pub enum MatcherType {
    #[default]
    None, // No matcher
    Equals,         // Equals
    Includes,       // Must include
    DashMatch,      // Must start with
    PrefixMatch,    // Must begin with
    SuffixMatch,    // Must ends with
    SubstringMatch, // Must contain
}

impl Display for MatcherType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MatcherType::None => write!(f, ""),
            MatcherType::Equals => write!(f, "="),
            MatcherType::Includes => write!(f, "~="),
            MatcherType::DashMatch => write!(f, "|="),
            MatcherType::PrefixMatch => write!(f, "^="),
            MatcherType::SuffixMatch => write!(f, "$="),
            MatcherType::SubstringMatch => write!(f, "*="),
        }
    }
}

/// Defines the specificity for a selector
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Specificity(u32, u32, u32);

impl Specificity {
    #[must_use]
    pub const fn new(a: u32, b: u32, c: u32) -> Self {
        Self(a, b, c)
    }

    #[must_use]
    pub const fn id_count(&self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn class_count(&self) -> u32 {
        self.1
    }

    #[must_use]
    pub const fn element_count(&self) -> u32 {
        self.2
    }
}

impl From<&[CssSelectorPart]> for Specificity {
    fn from(parts: &[CssSelectorPart]) -> Self {
        let mut id_count = 0;
        let mut class_count = 0;
        let mut element_count = 0;
        for (i, part) in parts.iter().enumerate() {
            match part {
                CssSelectorPart::Id(_) => {
                    id_count += 1;
                }
                CssSelectorPart::Class(_) => {
                    class_count += 1;
                }
                // The namespace of `|p` is kept as a type before the namespace combinator, and is
                // no type selector itself.
                CssSelectorPart::Type(_)
                    if parts.get(i + 1) != Some(&CssSelectorPart::Combinator(Combinator::Namespace)) =>
                {
                    element_count += 1;
                }
                // An attribute selector counts as a class, same as `.foo` (Selectors L4 §17).
                CssSelectorPart::Attribute(_) => {
                    class_count += 1;
                }
                // Every pseudo-class kept by name counts as a class.
                CssSelectorPart::PseudoClass(_) | CssSelectorPart::Lang(_) => {
                    class_count += 1;
                }
                // Legacy single-colon `:before`/`:after` are re-classified as pseudo-elements
                // during AST conversion, so they land here and count as elements too.
                CssSelectorPart::PseudoElement(_) => {
                    element_count += 1;
                }
                // An `:nth-*()` is a pseudo-class, plus the most specific selector of its
                // `of S` (Selectors L4 §17).
                CssSelectorPart::Nth(nth) => {
                    class_count += 1;
                    if let Some(most) = nth
                        .of
                        .iter()
                        .flatten()
                        .map(|parts| Specificity::from(parts.as_slice()))
                        .max()
                    {
                        id_count += most.id_count();
                        class_count += most.class_count();
                        element_count += most.element_count();
                    }
                }
                // Selectors L4 §17: `:not()` contributes nothing itself, but its most specific
                // argument counts as if it were written in place of the `:not()`.
                // `:has()` counts like `:is()`: its most specific argument (Selectors L4 §17).
                CssSelectorPart::Not(inner) | CssSelectorPart::Is(inner) | CssSelectorPart::Has(inner) => {
                    if let Some(most) = inner.iter().map(|parts| Specificity::from(parts.as_slice())).max() {
                        id_count += most.id_count();
                        class_count += most.class_count();
                        element_count += most.element_count();
                    }
                }
                // `:host` counts as a pseudo-class, plus the specificity of its argument
                // (Scoping §6.1); `:host` alone is (0,1,0) and `:host(.a)` is (0,2,0).
                CssSelectorPart::Host(inner) => {
                    class_count += 1;
                    if let Some(most) = inner
                        .iter()
                        .flatten()
                        .map(|parts| Specificity::from(parts.as_slice()))
                        .max()
                    {
                        id_count += most.id_count();
                        class_count += most.class_count();
                        element_count += most.element_count();
                    }
                }
                // `::slotted()` is a pseudo-element, and its argument counts too.
                CssSelectorPart::Slotted(inner) => {
                    element_count += 1;
                    if let Some(most) = inner.iter().map(|parts| Specificity::from(parts.as_slice())).max() {
                        id_count += most.id_count();
                        class_count += most.class_count();
                        element_count += most.element_count();
                    }
                }
                _ => {}
            }
        }
        Specificity::new(id_count, class_count, element_count)
    }
}

impl PartialOrd for Specificity {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Specificity {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.0.cmp(&other.0) {
            Ordering::Greater => Ordering::Greater,
            Ordering::Less => Ordering::Less,
            Ordering::Equal => match self.1.cmp(&other.1) {
                Ordering::Greater => Ordering::Greater,
                Ordering::Less => Ordering::Less,
                Ordering::Equal => match self.2.cmp(&other.2) {
                    Ordering::Greater => Ordering::Greater,
                    Ordering::Less => Ordering::Less,
                    Ordering::Equal => Ordering::Equal,
                },
            },
        }
    }
}

/// Actual CSS value, can be a color, length, percentage, string or unit. Some relative values will be computed
/// from other values (ie: Percent(50) will convert to Length(100) when the parent width is 200)
#[derive(Debug, Clone, PartialEq)]
pub enum CssValue {
    None,
    Color(CssColor),
    Zero,
    /// A number, with the type flag css-syntax gave it. `<integer>` reads the flag rather than
    /// asking whether the value happens to be whole, so `1e1` is a `<number>` and not an
    /// `<integer>` even though it is ten.
    Number(f64, NumberKind),
    Percentage(f64),
    /// An identifier: a keyword (`none`, `red`) or a name (`serif`, an animation's name). Also
    /// the target of a `url()`, which keeps it here whichever way it was written.
    String(String),
    /// A `<string>`: the value of a quoted string token, without its quotes and escapes. Kept
    /// apart from [`CssValue::String`] so `"normal"` is never read as the keyword `normal`, and
    /// so it serializes quoted again.
    QuotedString(String),
    /// A delimiter that is structure in a value, not text: the `/` of `16 / 9`, the `[` and
    /// `]` of a grid line-name list, the `+ - *` of a math expression. Kept apart from
    /// [`CssValue::String`] so a quoted `"["` or `"/"` is never taken for one.
    Delim(String),
    Unit(f64, String),
    Function(String, Vec<CssValue>),
    Initial,
    Inherit,
    Comma,
    List(Vec<CssValue>),
}

/// The heap buffer of a `CompactString`; an inline one has none.
fn compact_heap_size(string: &CompactString, walk: &mut gosub_shared::memory::Walk) {
    if string.is_heap_allocated() {
        walk.bytes(string.capacity());
    }
}

impl gosub_shared::memory::HeapSize for AttributeSelector {
    fn heap_size(&self, walk: &mut gosub_shared::memory::Walk) {
        compact_heap_size(&self.name, walk);
        compact_heap_size(&self.value, walk);
    }
}

impl gosub_shared::memory::HeapSize for CssSelectorPart {
    fn heap_size(&self, walk: &mut gosub_shared::memory::Walk) {
        fn parts_list(list: &[Vec<CssSelectorPart>], walk: &mut gosub_shared::memory::Walk) {
            walk.bytes(size_of_val(list));
            for parts in list {
                parts.heap_size(walk);
            }
        }
        match self {
            CssSelectorPart::Attribute(selector) => selector.heap_size(walk),
            CssSelectorPart::Class(name)
            | CssSelectorPart::Id(name)
            | CssSelectorPart::PseudoClass(name)
            | CssSelectorPart::PseudoElement(name)
            | CssSelectorPart::Type(name) => compact_heap_size(name, walk),
            CssSelectorPart::Not(list)
            | CssSelectorPart::Is(list)
            | CssSelectorPart::Where(list)
            | CssSelectorPart::Has(list)
            | CssSelectorPart::Slotted(list) => parts_list(list, walk),
            CssSelectorPart::Host(Some(list)) => parts_list(list, walk),
            CssSelectorPart::Nth(nth) => {
                walk.bytes(size_of::<NthSelector>());
                if let Some(list) = &nth.of {
                    parts_list(list, walk);
                }
            }
            CssSelectorPart::Lang(ranges) => {
                walk.bytes(ranges.capacity() * size_of::<CompactString>());
                for range in ranges {
                    compact_heap_size(range, walk);
                }
            }
            CssSelectorPart::Universal | CssSelectorPart::Combinator(_) | CssSelectorPart::Host(None) => {}
        }
    }
}

impl gosub_shared::memory::HeapSize for CssSelector {
    fn heap_size(&self, walk: &mut gosub_shared::memory::Walk) {
        walk.bytes(self.parts.capacity() * size_of::<CssSelectorPart>());
        for part in &self.parts {
            part.heap_size(walk);
        }
        if let SelectorEntries::Many(entries) = &self.entries {
            walk.bytes(size_of_val(&**entries));
        }
        for entry in self.entries.iter() {
            walk.bytes(size_of_val(&*entry.ancestor_keys));
        }
    }
}

impl gosub_shared::memory::HeapSize for CssDeclaration {
    fn heap_size(&self, walk: &mut gosub_shared::memory::Walk) {
        self.property.heap_size(walk);
        self.value.heap_size(walk);
    }
}

impl gosub_shared::memory::HeapSize for CssRule {
    fn heap_size(&self, walk: &mut gosub_shared::memory::Walk) {
        self.selector.heap_size(walk);
        self.declarations.heap_size(walk);
        // `media` is one shared list per `@media` block, not one per rule.
        if let Some(media) = &self.media {
            walk.shared_once(Arc::as_ptr(media).cast::<u8>() as usize, |walk| {
                walk.bytes(size_of_val(&**media) + 2 * size_of::<usize>());
                for query in media.iter() {
                    walk.shared_once(Arc::as_ptr(query).cast::<u8>() as usize, |walk| {
                        walk.bytes(size_of::<MediaQueryList>() + 2 * size_of::<usize>());
                    });
                }
            });
        }
    }
}

impl gosub_shared::memory::HeapSize for CssValue {
    fn heap_size(&self, walk: &mut gosub_shared::memory::Walk) {
        match self {
            CssValue::String(text) | CssValue::QuotedString(text) | CssValue::Delim(text) => text.heap_size(walk),
            CssValue::Unit(_, unit) => unit.heap_size(walk),
            CssValue::Function(name, args) => {
                name.heap_size(walk);
                args.heap_size(walk);
            }
            CssValue::List(values) => values.heap_size(walk),
            // The rest are numbers, keywords and a parsed colour: nothing on the heap.
            CssValue::None
            | CssValue::Color(_)
            | CssValue::Zero
            | CssValue::Number(_, _)
            | CssValue::Percentage(_)
            | CssValue::Initial
            | CssValue::Inherit
            | CssValue::Comma => {}
        }
    }
}

impl CssValue {
    /// Whether this value (or anything nested inside it) is expressed in a viewport-relative
    /// unit, and so has to be recomputed when the viewport resizes.
    #[must_use]
    pub fn uses_viewport_units(&self) -> bool {
        match self {
            // Viewport-relative units resolve against the layout viewport when a declaration is
            // computed, not when it is used; the conversion table decides which units those are.
            CssValue::Unit(_, unit) => crate::functions::calc::is_viewport_unit(unit),
            // A `calc()` body arrives parsed, so its units are `Unit` values and the recursion
            // below sees them. The text arm covers a `calc()` built by hand with a raw body,
            // which only tests do, and is scanned rather than ignored so such a value still
            // reports its units.
            //
            // Only `calc()` is scanned, deliberately: a blanket string scan would also match
            // `url(https://example.org/100vw.png)` or `content: "100vw"`, and every one of those
            // false positives costs a full style recompute on each resize.
            CssValue::Function(name, args) if name.eq_ignore_ascii_case("calc") => args.iter().any(|arg| match arg {
                CssValue::String(body) => text_uses_viewport_units(body),
                other => other.uses_viewport_units(),
            }),
            CssValue::Function(_, args) => args.iter().any(CssValue::uses_viewport_units),
            CssValue::List(values) => values.iter().any(CssValue::uses_viewport_units),
            _ => false,
        }
    }
}

/// Whether raw value text contains a viewport-relative unit token, for the `calc()` body that
/// never gets parsed into [`CssValue::Unit`].
///
/// Splits on anything that cannot appear in a unit token, then strips the numeric part, so
/// `100vw` yields `vw` while `overview` (no leading digits) is left whole and matches nothing.
fn text_uses_viewport_units(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
        .any(|word| {
            let unit = word.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
            // A bare identifier is not a unit: it has to follow a number.
            unit.len() != word.len() && crate::functions::calc::is_viewport_unit(unit)
        })
}

/// Write `text` as a quoted CSS string (cssom-1 §2.1, "serialize a string"): the quote and the
/// backslash escaped, a control character as its code point, a NUL as U+FFFD.
fn write_string(f: &mut std::fmt::Formatter<'_>, text: &str) -> std::fmt::Result {
    f.write_char('"')?;
    for c in text.chars() {
        match c {
            '\0' => f.write_char('\u{FFFD}')?,
            '\u{1}'..='\u{1f}' | '\u{7f}' => write!(f, "\\{:x} ", u32::from(c))?,
            '"' | '\\' => {
                f.write_char('\\')?;
                f.write_char(c)?;
            }
            _ => f.write_char(c)?,
        }
    }
    f.write_char('"')
}

/// Write `num` as [`CssValue`]'s `Display` does: a whole number as it is, a fraction at f32
/// width. `-0` is written `0`, as CSSOM serializes it.
fn write_number(f: &mut std::fmt::Formatter<'_>, num: f64) -> std::fmt::Result {
    // 2^53: past it an f64 no longer holds every whole number, so it is no more exact than f32
    if num.fract() == 0.0 && num.abs() < 9_007_199_254_740_992.0 {
        write!(f, "{}", num as i64)
    } else {
        write!(f, "{}", num as f32)
    }
}

impl Display for CssValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CssValue::None => write!(f, "none"),
            // `rgb()` / `rgba()`, not `#rrggbbaa` - see the `Display` on `RgbColor`. The hex
            // form is not a serialization any CSS consumer expects; it was a debug rendering.
            CssValue::Color(col) => write!(f, "{col}"),
            CssValue::Zero => write!(f, "0"),
            // Values are carried at f64 so a sum does not accumulate error on the way, but a
            // fraction is *printed* at f32 width, which is the precision the value actually has
            // by the time anything reads it. Printing at f64 width reports digits that are an
            // artifact of binary fractions rather than of the value: `calc(0.1 + 0.2)` would
            // serialize as `0.30000000000000004`. A whole number has no such digits and prints
            // as it is: `z-index: 2147483647` is not `2147483600`.
            CssValue::Number(num, _) => write_number(f, *num),
            CssValue::Percentage(p) => {
                write_number(f, *p)?;
                f.write_char('%')
            }
            CssValue::String(s) | CssValue::Delim(s) => write!(f, "{s}"),
            CssValue::QuotedString(s) => write_string(f, s),
            CssValue::Unit(val, unit) => {
                write_number(f, *val)?;
                f.write_str(unit)
            }
            // A `url()` always serializes with its argument quoted, whatever the author wrote.
            // The unquoted `url(x)` form is a token the CSS syntax defines, not a string, and
            // writing it back out unquoted loses the distinction for anything containing a
            // character the unquoted form cannot carry.
            CssValue::Function(name, args) if name.eq_ignore_ascii_case("url") => match args.as_slice() {
                [CssValue::String(url)] => {
                    write!(f, "url(")?;
                    write_string(f, url)?;
                    write!(f, ")")
                }
                _ => write!(f, "url()"),
            },
            // A parenthesized group inside a math expression is held as a call with no name,
            // so it writes back out as the `( ... )` the author wrote rather than as a
            // `calc( ... )` that means the same thing but is not what the serialization rules
            // ask for.
            CssValue::Function(name, args) => {
                write!(f, "{name}(")?;
                // The argument list carries its own separators: the parser keeps each `,` as a
                // `CssValue::Comma` among the arguments. Joining with ", " as well emitted both,
                // so `min(50%, 100px)` came back as `min(50%, ,, 100px)`. Write a space only
                // where one belongs - after a comma, or between two arguments written side by
                // side as in `translate(1px 2px)` - and never before a comma.
                for (i, arg) in args.iter().enumerate() {
                    let bracket = |value: &CssValue, which: &str| matches!(value, CssValue::Delim(s) if s == which);
                    let after_open = i > 0 && bracket(&args[i - 1], "[");
                    if i > 0 && !matches!(arg, CssValue::Comma) && !after_open && !bracket(arg, "]") {
                        write!(f, " ")?;
                    }
                    write!(f, "{arg}")?;
                }
                write!(f, ")")
            }
            CssValue::Initial => write!(f, "initial"),
            CssValue::Inherit => write!(f, "inherit"),
            CssValue::Comma => write!(f, ","),
            // A list is how several values for one property are held - `margin: 1px 2px`, or the
            // single-element list `resolve_functions` wraps its result in. `List(1px, 2px)` was a
            // debug rendering that reached anything reading a computed value as text; the CSS is
            // the values themselves, separated the way they were written.
            CssValue::List(v) => {
                let bracket = |value: &CssValue, which: &str| matches!(value, CssValue::Delim(s) if s == which);
                for (i, value) in v.iter().enumerate() {
                    // No space inside a line-name list: `[a b]`, `[]`.
                    let after_open = i > 0 && bracket(&v[i - 1], "[");
                    if i > 0 && !matches!(value, CssValue::Comma) && !after_open && !bracket(value, "]") {
                        write!(f, " ")?;
                    }
                    write!(f, "{value}")?;
                }
                Ok(())
            }
        }
    }
}

impl CssValue {
    #[must_use]
    pub fn to_color(&self) -> Option<RgbColor> {
        match self {
            CssValue::Color(col) => Some(col.to_rgb()),
            // Fallible on purpose: a string that is not a colour (`none`, `no-repeat`, any
            // keyword that lands in a colour slot) must leave the property unset rather than
            // resolve to `RgbColor`'s opaque-black default and paint over the element.
            CssValue::String(s) => RgbColor::try_from_str(s.as_str()),
            CssValue::Function(name, args) => parse_css_color_function(name, args).map(|color| color.to_rgb()),
            _ => None,
        }
    }

    /// The length in px, narrowed to `f32` because that is the width the layout and paint
    /// side works in - see `gosub_interface::css3::CssProperty`. Values are carried at `f64`
    /// up to here, which is where css-values says the arithmetic happens.
    #[must_use]
    pub fn unit_to_px(&self) -> f32 {
        self.unit_to_px_f64() as f32
    }

    pub(crate) fn unit_to_px_f64(&self) -> f64 {
        match self {
            // Every conversion is in the one unit table the computed stage uses. What reaches here
            // unresolved is read as it would be with no element to hand: 16px to an `em` and a
            // `rem`, the current layout viewport for the viewport units.
            CssValue::Unit(val, unit) => {
                let units = crate::functions::calc::Units {
                    em_px: Some(16.0),
                    rem_px: Some(16.0),
                    viewport: true,
                    ..Default::default()
                };
                match crate::functions::calc::to_canonical(*val, &unit.cow_to_ascii_lowercase(), &units) {
                    Some((canonical, px)) if canonical == "px" => px,
                    // An angle or a time has no length; the number is all there is to give.
                    _ => *val,
                }
            }
            CssValue::String(value) => {
                if value.ends_with("px") {
                    value.trim_end_matches("px").parse::<f64>().unwrap_or(0.0)
                } else if value.ends_with("rem") {
                    value.trim_end_matches("rem").parse::<f64>().unwrap_or(0.0) * 16.0
                } else if value.ends_with("em") {
                    value.trim_end_matches("em").parse::<f64>().unwrap_or(0.0) * 16.0
                } else if value.ends_with("__qem") {
                    value.trim_end_matches("__qem").parse::<f64>().unwrap_or(0.0) * 16.0
                } else {
                    0.0
                }
            }
            _ => 0.0,
        }
    }

    #[must_use]
    pub fn from_vec(mut value: Vec<Self>) -> Self {
        match value.len() {
            0 => Self::None,
            1 => value.swap_remove(0),
            _ => Self::List(value),
        }
    }

    #[must_use]
    pub fn to_slice(&self) -> &[Self] {
        match self {
            Self::List(l) => l,
            this => slice::from_ref(this),
        }
    }

    #[must_use]
    pub fn into_vec(self) -> Vec<Self> {
        match self {
            Self::List(l) => l,
            this => vec![this],
        }
    }

    /// Converts a CSS AST node to a CSS value
    /// A number token's value.
    pub(crate) fn number(value: f64, kind: NumberKind) -> CssValue {
        if value == 0.0 {
            // Zero is a special case since we need to do some pattern matching once in a while, and
            // this is not possible (anymore) with floating point 0.0 it seems.
            //
            // It keeps no type flag, so `z-index: 0.0` is accepted where the spelling says
            // it should not be. Every `<length>`, `<time>` and `<angle>` arm recognises a
            // bare zero through this variant, so giving it a flag is a wider change than
            // the one case it would fix.
            CssValue::Zero
        } else {
            CssValue::Number(value, kind)
        }
    }

    /// A hash token's value, `value` without its `#`.
    pub(crate) fn hash_color(value: &str) -> CssValue {
        let mut hex = CompactString::with_capacity(value.len() + 1);
        hex.push('#');
        hex.push_str(value);
        CssValue::Color(RgbColor::from(hex.as_str()).into())
    }

    pub fn parse_ast_node(node: crate::node::Node) -> CssResult<CssValue> {
        match node.node_type {
            crate::node::NodeType::Ident { value } => Ok(CssValue::String(value.into())),
            crate::node::NodeType::Number { value, kind } => Ok(CssValue::number(value, kind)),
            crate::node::NodeType::Percentage { value } => Ok(CssValue::Percentage(value)),
            // A unit identifier is ASCII case-insensitive, so it is folded here rather than at
            // every point that reads one. Both the syntax matcher (which looks a unit up in a
            // lowercase table) and `unit_to_px` (which matches it literally) took the author's
            // spelling as written, so `width: 1PX` was rejected as an unknown unit.
            crate::node::NodeType::Dimension { value, mut unit } => {
                unit.make_ascii_lowercase();
                Ok(CssValue::Unit(value, unit.into()))
            }
            crate::node::NodeType::String { value } => Ok(CssValue::QuotedString(value.into())),
            // Bare, as written; the `unicode-range` descriptor reads it as text.
            crate::node::NodeType::UnicodeRange { value } => Ok(CssValue::String(value.into())),
            crate::node::NodeType::Hash { value } => Ok(CssValue::hash_color(&value)),
            // Keep the operator character (e.g. `/` in `16 / 9` or `font: 14px/1.5`)
            // as a string so it can match a `/` literal in a value grammar. Discarding
            // it (as `None`) makes `<ratio>` and other slash-delimited grammars unmatchable.
            crate::node::NodeType::Operator { value, .. } => Ok(CssValue::Delim(value.into())),
            // A `calc()` body is its arguments, and is simplified as far as it can be without
            // knowing the element: the arithmetic and the absolute lengths, which is why
            // `calc(1in + 1px)` is stored as `calc(97px)`. `em`, the viewport units and
            // percentages all need something only the cascade or layout has, so they survive to
            // be finished in `resolve_computed`. A body this cannot make sense of (an
            // unsubstituted `var()`, say) is kept as the values it was written with.
            crate::node::NodeType::Calc { tokens } => {
                let mut body = Vec::with_capacity(tokens.len());
                for token in tokens {
                    body.push(CssValue::parse_ast_node(token)?);
                }
                Ok(reduce_function("calc".to_string(), body))
            }
            crate::node::NodeType::Url { url } => Ok(CssValue::Function(
                "url".to_string(),
                vec![CssValue::String(url.into())],
            )),
            crate::node::NodeType::Function { name, arguments } => {
                let mut list = Vec::with_capacity(arguments.len());
                for node in arguments {
                    list.push(CssValue::parse_ast_node(node)?);
                }
                Ok(reduce_function(name.into(), list))
            }

            crate::node::NodeType::Comma => Ok(CssValue::Comma),

            _ => Err(CssError::new(
                format!("Cannot convert node to CssValue: {node:?}").as_str(),
            )),
        }
    }

    /// Parses a string into a CSS value or list of css values
    pub fn parse_str(value: &str) -> CssResult<CssValue> {
        match value {
            "initial" => return Ok(CssValue::Initial),
            "inherit" => return Ok(CssValue::Inherit),
            // The keyword, as the stylesheet parser produces it. `CssValue::None` is "no value";
            // reading an initial value of `none` as that made `initial` resolve to nothing, and
            // an inherited property then kept its parent's value.
            "none" => return Ok(CssValue::String("none".to_string())),
            "" => return Ok(CssValue::String(String::new())),
            _ => {}
        }

        if let Ok(num) = value.parse::<f64>() {
            // This reads text, so it can see the spelling css-syntax keys the type flag on.
            let kind = if value.contains(['.', 'e', 'E']) {
                NumberKind::Number
            } else {
                NumberKind::Integer
            };
            return Ok(CssValue::Number(num, kind));
        }

        // Percentages
        if value.ends_with('%') {
            if let Ok(num) = value[0..value.len() - 1].parse::<f64>() {
                return Ok(CssValue::Percentage(num));
            }
        }

        // units. If the value starts with a number and ends with some non-numerical
        let mut split_index = None;
        for (index, char) in value.chars().enumerate() {
            if char.is_alphabetic() {
                split_index = Some(index);
                break;
            }
        }
        if let Some(index) = split_index {
            let (number_part, unit_part) = value.split_at(index);
            if let Ok(number) = number_part.parse::<f64>() {
                return Ok(CssValue::Unit(number, unit_part.to_string()));
            }
        }

        Ok(CssValue::String(value.to_string()))
    }
}

/// A function call reduced as far as the parse can take it.
///
/// Colour functions (`rgb`/`hsl`/`oklch`/…) collapse to a concrete `Color`, which is what lets
/// `<color>` syntax matching (it only recognises `Color`/hex) accept one inside a shorthand like
/// `border` or `background`, and saves re-parsing the function on every style lookup. A math
/// function is simplified as far as knowing no element allows: what reduces serializes as
/// `calc()` - `min(1px, 2px)` is `calc(1px)` - and what does not (`min(1em, 2px)`, before there
/// is a font-size) stays exactly as written. Anything else is the call it was.
///
/// It is shared with `var()` substitution, which happens after the value was parsed and so
/// leaves behind a call that never went past this point: `rgb(var(--r) 0 0)` would stay a
/// function where `rgb(1 0 0)` is a `Color`. css-variables-1 §3 says the substituted value is
/// read as if the author had written it, so it is reduced here the same way.
pub(crate) fn reduce_function(name: String, args: Vec<CssValue>) -> CssValue {
    // `-webkit-calc()` and `-moz-calc()` are older spellings of `calc()`, and browsers read and
    // serialize them as the unprefixed function. Renaming one here, where every function is built,
    // is what lets the rest of the engine - the evaluator, the typed style - see one name.
    let name = match crate::matcher::syntax_matcher::strip_vendor_prefix(&name) {
        Some(unprefixed) if crate::functions::registry::is_math(unprefixed) => {
            unprefixed.cow_to_ascii_lowercase().into_owned()
        }
        _ => name,
    };
    if crate::functions::registry::is_color_notation(&name) {
        if let Some(color) = parse_css_color_function(&name, &args) {
            return CssValue::Color(color);
        }
    }
    if let Some(reduced) =
        crate::functions::calc::evaluate_call(&name, &args, &crate::functions::calc::Units::none(), false)
    {
        return reduced;
    }
    CssValue::Function(name, args)
}

/// A `calc()` component of a colour function, reduced to the number it came down to. Anything
/// else is returned as it was, so the caller can see what is still unresolved.
fn reduce_color_component(value: &CssValue) -> CssValue {
    let CssValue::Function(name, args) = value else {
        return value.clone();
    };
    if !name.eq_ignore_ascii_case("calc") {
        return value.clone();
    }
    crate::functions::calc::evaluate(args, &crate::functions::calc::Units::none(), true)
        .unwrap_or_else(|| value.clone())
}

/// One component of a colour, in the units its notation uses.
///
/// `None` is a component written `none`, which css-color-4 §12.2 calls *missing* and which is
/// not the same as zero. `scale` is what a percentage means here: 255 for an sRGB channel, 100
/// for a percentage that stays a percentage, 1 for a `color()` component.
pub(crate) fn color_component(value: &CssValue, scale: f64) -> Option<Option<f64>> {
    match value {
        // css-values-4 §10.9: NaN becomes zero and an infinity clamps to the end of the range.
        CssValue::Number(number, _) => Some(Some(finite(*number, scale))),
        CssValue::Zero => Some(Some(0.0)),
        // Scaled by one factor rather than divided and multiplied: `30%` of an axis that is
        // itself a percentage has to come out exactly 30, not 30.00000191.
        CssValue::Percentage(percentage) => Some(Some(*percentage * (scale / 100.0))),
        CssValue::String(word) if word.eq_ignore_ascii_case("none") => Some(None),
        _ => None,
    }
}

/// A hue, which may be written as a plain number or as any angle unit (css-color-4 §7).
pub(crate) fn color_hue(value: &CssValue) -> Option<Option<f64>> {
    match value {
        CssValue::Unit(angle, unit) => {
            let degrees = match unit.as_str() {
                "deg" => *angle,
                "grad" => *angle * 0.9,
                "rad" => angle.to_degrees(),
                "turn" => *angle * 360.0,
                _ => return None,
            };
            Some(Some(finite(degrees, 0.0)))
        }
        _ => color_component(value, 360.0),
    }
}

/// Bring a component that is not a number back into the range it belongs to: NaN is zero, and
/// an infinity is as far as the component goes (css-values-4 §10.9).
fn finite(value: f64, scale: f64) -> f64 {
    if value.is_nan() {
        0.0
    } else if value.is_infinite() {
        if value.is_sign_positive() {
            scale
        } else {
            0.0
        }
    } else {
        value
    }
}

/// Alpha is a fraction, and a value outside it is brought back in rather than rejected
/// (css-color-4 §4.1): `lab(0 0 0 / 300%)` is opaque, not invalid.
pub(crate) fn clamp_alpha(alpha: f64) -> f64 {
    alpha.clamp(0.0, 1.0)
}

/// Alpha, which is a number from 0 to 1 or a percentage of it.
fn color_alpha(value: &CssValue) -> Option<Option<f64>> {
    color_component(value, 1.0)
}

/// Split a colour function's arguments into its components and its alpha.
///
/// Both notations are accepted: the legacy comma form, where the alpha is simply the fourth
/// item, and the modern form, where it follows a solidus. Mixing them is not a colour, and
/// neither is a comma form for a function that never had one.
fn split_color_args<'a>(name: &str, args: &'a [CssValue]) -> Option<(Vec<&'a CssValue>, Option<&'a CssValue>)> {
    let commas = args.iter().any(|value| matches!(value, CssValue::Comma));
    let solidus = args
        .iter()
        .position(|value| matches!(value, CssValue::Delim(word) if word == "/"));

    if commas {
        // `hwb()`, `lab()` and everything newer postdate the comma form and never had one.
        if !matches!(name, "rgb" | "rgba" | "hsl" | "hsla") || solidus.is_some() {
            return None;
        }
        // `none` postdates the comma form too, so `hsl(none, none, none)` is not a colour.
        if args
            .iter()
            .any(|value| matches!(value, CssValue::String(word) if word.eq_ignore_ascii_case("none")))
        {
            return None;
        }
        let mut items: Vec<&CssValue> = Vec::with_capacity(4);
        for value in args {
            if !matches!(value, CssValue::Comma) {
                items.push(value);
            }
        }
        // A comma form gives every component or none of them; `rgb(1, 2)` is not a colour.
        let alpha = if items.len() == 4 { items.pop() } else { None };
        if items.len() != 3 {
            return None;
        }
        return Some((items, alpha));
    }

    match solidus {
        Some(at) => {
            let alpha = args.get(at + 1)?;
            if args.len() != at + 2 {
                return None;
            }
            Some((args[..at].iter().collect(), Some(alpha)))
        }
        None => Some((args.iter().collect(), None)),
    }
}

/// Build a colour from one of the colour functions, keeping its components in that function's
/// own units. Returns `None` when the arguments are not a colour, which leaves the function
/// alone for a stage that knows more - or drops the declaration, if none does.
fn parse_css_color_function(name: &str, args: &[CssValue]) -> Option<CssColor> {
    fold_color_function(name, args, ColorStage::Specified)
}

/// Which stage is folding a colour function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColorStage {
    /// The specified value, read back from `element.style`: a `calc()` inside a component stays
    /// a `calc()`, and a colour built from other colours keeps its own notation.
    Specified,
    /// The computed value, where the arithmetic is done and every colour that can be worked out
    /// is.
    Computed,
}

/// Whether `name` is one of the colour functions and `args` make a colour of it.
///
/// `stage` says which stage is asking. A `calc()` inside a colour component stays a
/// `calc()` in the *specified* value - `lab(calc(50 * 3) 0 0)` reads back from `element.style`
/// as `lab(calc(150) 0 0)`, not as `lab(100 0 0)` - so the parse refuses to fold such a colour
/// at all and leaves the function standing. The computed value is where the arithmetic is done.
pub(crate) fn fold_color_function(name: &str, args: &[CssValue], stage: ColorStage) -> Option<CssColor> {
    // A colour built from other colours, and the relative colour syntax (including
    // `alpha(from ...)`), keep their specified form as written. Only the computed stage can
    // resolve the colour.
    let resolve_math = stage == ColorStage::Computed;
    if let Some(operation) = crate::functions::registry::color_operation(name) {
        return if resolve_math { (operation.resolve)(args) } else { None };
    }
    if crate::colors::relative::is_relative(args) {
        return if resolve_math {
            crate::colors::relative::resolve(name, args)
        } else {
            None
        };
    }
    if !crate::functions::registry::is_color_notation(name) {
        return None;
    }
    let has_calc = args
        .iter()
        .any(|value| matches!(value, CssValue::Function(inner, _) if inner.eq_ignore_ascii_case("calc")));
    // A component that is itself a function has to reduce to a number before this can fold the
    // colour, and a `calc()` that came down to one term does. Anything still a function after
    // that - `var()`, `sibling-index()`, a `calc()` over one of them - means the colour is not
    // knowable here, so refuse rather than fold.
    let reduced: Vec<CssValue> = args.iter().map(reduce_color_component).collect();
    if reduced.iter().any(|v| matches!(v, CssValue::Function(..))) {
        return None;
    }
    let name = name.cow_to_ascii_lowercase();
    let name = name.as_ref();

    // `color()` names its space first, and its components are 0 to 1 within that space. It
    // always keeps its own notation, so a `calc()` inside it stays unresolved until computed.
    if name == "color" {
        if !resolve_math && has_calc {
            return None;
        }
        let space = match reduced.first() {
            Some(CssValue::String(word)) => PredefinedSpace::from_name(word)?,
            _ => return None,
        };
        let (components, alpha) = split_color_args(name, &reduced[1..])?;
        let [first, second, third] = components.as_slice() else {
            return None;
        };
        return Some(CssColor::from_parts(
            ColorSyntax::Predefined(space),
            [
                color_component(first, 1.0)?,
                color_component(second, 1.0)?,
                color_component(third, 1.0)?,
            ],
            alpha.map_or(Some(Some(1.0)), color_alpha)?.map(clamp_alpha),
            false,
        ));
    }

    let (components, alpha) = split_color_args(name, &reduced)?;
    let [first, second, third] = components.as_slice() else {
        return None;
    };
    let alpha = alpha.map_or(Some(Some(1.0)), color_alpha)?;

    // Each notation reads its components in its own units: a percentage is a channel of 255 in
    // `rgb()`, a percentage of the axis in `lab()`, and simply itself in `hsl()`.
    let (syntax, components) = match name {
        "rgb" | "rgba" => (
            ColorSyntax::Rgb,
            [
                color_component(first, 255.0)?,
                color_component(second, 255.0)?,
                color_component(third, 255.0)?,
            ],
        ),
        "hsl" | "hsla" => (
            ColorSyntax::Hsl,
            [
                color_hue(first)?,
                color_component(second, 100.0)?,
                color_component(third, 100.0)?,
            ],
        ),
        "hwb" => (
            ColorSyntax::Hwb,
            [
                color_hue(first)?,
                color_component(second, 100.0)?,
                color_component(third, 100.0)?,
            ],
        ),
        "lab" => (
            ColorSyntax::Lab,
            [
                color_component(first, 100.0)?,
                color_component(second, 125.0)?,
                color_component(third, 125.0)?,
            ],
        ),
        "lch" => (
            ColorSyntax::Lch,
            [
                color_component(first, 100.0)?,
                color_component(second, 150.0)?,
                color_hue(third)?,
            ],
        ),
        "oklab" => (
            ColorSyntax::Oklab,
            [
                color_component(first, 1.0)?,
                color_component(second, 0.4)?,
                color_component(third, 0.4)?,
            ],
        ),
        "oklch" => (
            ColorSyntax::Oklch,
            [
                color_component(first, 1.0)?,
                color_component(second, 0.4)?,
                color_hue(third)?,
            ],
        ),
        _ => return None,
    };
    // Lightness has ends, and chroma has a floor. css-color-4 §11 brings a value outside them
    // back in rather than rejecting it, so `lab(400 0 10)` is simply the lightest lab there is.
    let mut components = components;
    match syntax {
        ColorSyntax::Lab | ColorSyntax::Lch => components[0] = components[0].map(|l| l.clamp(0.0, 100.0)),
        ColorSyntax::Oklab | ColorSyntax::Oklch => components[0] = components[0].map(|l| l.clamp(0.0, 1.0)),
        _ => {}
    }
    if matches!(syntax, ColorSyntax::Lch | ColorSyntax::Oklch) {
        components[1] = components[1].map(|chroma| chroma.max(0.0));
        // A hue is an angle, and serializes normalized to `[0, 360)`.
        components[2] = components[2].map(crate::colors::space::normalize_hue);
    }

    let color = CssColor::from_parts(syntax, components, alpha.map(clamp_alpha), false);
    // A colour that goes out through the legacy sRGB triple has nowhere to show a `calc()`, so
    // the arithmetic is done whatever stage is asking. One that keeps its own notation does have
    // somewhere, and the specified value has to show it.
    if !resolve_math && has_calc && color.keeps_its_notation() {
        return None;
    }
    Some(color)
}

impl gosub_interface::css3::CssValue for CssValue {
    fn new_string(value: &str) -> Self {
        CssValue::String(value.to_string())
    }

    fn new_percentage(value: f32) -> Self {
        CssValue::Percentage(f64::from(value))
    }

    fn new_unit(value: f32, unit: String) -> Self {
        CssValue::Unit(f64::from(value), unit)
    }

    fn new_color(r: f32, g: f32, b: f32, a: f32) -> Self {
        CssValue::Color(RgbColor::new(r, g, b, a).into())
    }

    fn new_number(value: f32) -> Self {
        CssValue::Number(f64::from(value), NumberKind::Integer)
    }

    fn new_list(value: Vec<Self>) -> Self {
        CssValue::List(value)
    }

    fn unit_to_px(&self) -> f32 {
        self.unit_to_px()
    }

    fn as_string(&self) -> Option<&str> {
        if let CssValue::String(str) = &self {
            Some(str)
        } else {
            None
        }
    }

    fn as_quoted_string(&self) -> Option<&str> {
        if let CssValue::QuotedString(str) = &self {
            Some(str)
        } else {
            None
        }
    }

    fn as_percentage(&self) -> Option<f32> {
        if let CssValue::Percentage(percent) = &self {
            Some(*percent as f32)
        } else {
            None
        }
    }

    fn as_unit(&self) -> Option<(f32, &str)> {
        if let CssValue::Unit(value, unit) = &self {
            Some((*value as f32, unit))
        } else {
            None
        }
    }

    fn as_color(&self) -> Option<(f32, f32, f32, f32)> {
        if let CssValue::Color(color) = &self {
            let color = color.to_rgb();
            Some((color.r, color.g, color.b, color.a))
        } else {
            None
        }
    }

    fn used_color(&self, current: gosub_interface::style::Color) -> Option<gosub_interface::style::Color> {
        crate::matcher::computed_style::used_color(self, current)
    }

    fn as_number(&self) -> Option<f32> {
        match self {
            CssValue::Number(num, _) => Some(*num as f32),
            // Bare `0` (no unit) is a valid zero value for any numeric property.
            CssValue::Zero => Some(0.0),
            _ => None,
        }
    }

    #[expect(clippy::cast_possible_truncation, reason = "a whole f64 is saturated into an i64")]
    fn as_integer(&self) -> Option<i64> {
        match self {
            CssValue::Number(num, _) if num.fract() == 0.0 => Some(*num as i64),
            CssValue::Zero => Some(0),
            _ => None,
        }
    }

    fn as_list(&self) -> Option<&[Self]> {
        if let CssValue::List(list) = &self {
            Some(list)
        } else {
            None
        }
    }

    fn as_function(&self) -> Option<(&str, &[Self])> {
        if let CssValue::Function(name, args) = &self {
            Some((name.as_str(), args))
        } else {
            None
        }
    }

    fn is_comma(&self) -> bool {
        matches!(self, CssValue::Comma)
    }

    fn is_none(&self) -> bool {
        matches!(self, CssValue::None)
    }
}

#[cfg(test)]
mod test {
    use std::vec;

    use super::*;

    #[test]
    fn a_colour_serializes_as_rgb_not_as_hex() {
        // `#rrggbbaa` was a debug rendering. Every CSS consumer - `getComputedStyle`, a
        // round-trip through `element.style` - is defined to see the legacy `rgb()` form.
        assert_eq!(
            CssValue::Color(RgbColor::from("#ff0000").into()).to_string(),
            "rgb(255, 0, 0)"
        );
        assert_eq!(
            CssValue::Color(RgbColor::from("red").into()).to_string(),
            "rgb(255, 0, 0)"
        );
        assert_eq!(
            CssValue::Color(RgbColor::new(0.0, 0.0, 0.0, 127.5).into()).to_string(),
            "rgba(0, 0, 0, 0.5)"
        );
        // An alpha that came from a hex byte is not a round number; three decimals is what
        // tells two of the 256 steps apart without printing f32 noise.
        assert_eq!(
            CssValue::Color(RgbColor::new(1.0, 2.0, 3.0, 128.0).into()).to_string(),
            "rgba(1, 2, 3, 0.502)"
        );
    }

    #[test]
    fn a_whole_number_serializes_as_it_is_and_a_fraction_at_f32_width() {
        let number = |n: f64| CssValue::Number(n, NumberKind::Integer);
        assert_eq!(number(2147483647.0).to_string(), "2147483647");
        assert_eq!(number(16777217.0).to_string(), "16777217");
        assert_eq!(number(-999999999.0).to_string(), "-999999999");
        assert_eq!(number(-0.0).to_string(), "0");
        assert_eq!(CssValue::Unit(16777217.0, "px".to_string()).to_string(), "16777217px");
        assert_eq!(CssValue::Percentage(123456789.0).to_string(), "123456789%");
        assert_eq!(CssValue::Unit(0.1 + 0.2, "px".to_string()).to_string(), "0.3px");
        assert_eq!(CssValue::Percentage(33.333333).to_string(), "33.333332%");
    }

    #[test]
    fn a_url_serializes_with_its_argument_quoted() {
        let url = |u: &str| CssValue::Function("url".to_string(), vec![CssValue::String(u.to_string())]);
        assert_eq!(url("a/b.png").to_string(), r#"url("a/b.png")"#);
        // The quote that delimits the string, and the backslash that escapes it, cannot appear
        // raw inside it.
        assert_eq!(url(r#"a"b"#).to_string(), r#"url("a\"b")"#);
        assert_eq!(url(r"a\b").to_string(), r#"url("a\\b")"#);
    }

    #[test]
    fn a_url_escapes_a_control_character() {
        let url = |u: &str| CssValue::Function("url".to_string(), vec![CssValue::String(u.to_string())]);
        assert_eq!(url("a\nb").to_string(), r#"url("a\a b")"#);
    }

    /// The declarations of the first rule of `css`, invalid ones dropped as a page's would be.
    fn declarations(css: &str) -> Vec<CssDeclaration> {
        let config = gosub_shared::config::ParserConfig {
            ignore_errors: true,
            ..Default::default()
        };
        let sheet = crate::Css3::parse_str(css, config, CssOrigin::Author, "test.css").expect("the sheet parses");
        sheet
            .rules
            .first()
            .map(|rule| rule.declarations().to_vec())
            .unwrap_or_default()
    }

    /// Each declaration of the first rule of `css`, serialized.
    fn serialized(css: &str) -> Vec<String> {
        declarations(css)
            .iter()
            .map(|declaration| format!("{}: {}", declaration.property, declaration.value))
            .collect()
    }

    #[test]
    fn a_string_and_an_identifier_stay_apart() {
        let value = |css: &str| (*declarations(css)[0].value).clone();
        assert_eq!(
            value(r#"a { content: "normal" }"#),
            CssValue::QuotedString("normal".into())
        );
        assert_eq!(value("a { content: normal }"), CssValue::String("normal".into()));
        assert_ne!(value(r#"a { content: "none" }"#), value("a { content: none }"));
    }

    #[test]
    fn a_string_serializes_quoted() {
        assert_eq!(serialized(r#"a { content: "hello" }"#), [r#"content: "hello""#]);
        assert_eq!(serialized(r#"a { content: "" }"#), [r#"content: """#]);
        assert_eq!(serialized(r#"a { content: "it's" }"#), [r#"content: "it's""#]);
        assert_eq!(serialized(r#"a { content: 'say "hi"' }"#), [r#"content: "say \"hi\"""#]);
        assert_eq!(serialized(r#"a { content: "a\\b" }"#), [r#"content: "a\\b""#]);
        assert_eq!(
            serialized(r#"a { grid-template-areas: "a b" "c d" }"#),
            [r#"grid-template-areas: "a b" "c d""#]
        );
        assert_eq!(serialized(r#"a { quotes: "<" ">" }"#), [r#"quotes: "<" ">""#]);
        assert_eq!(
            serialized(r#"a { font-family: "Foo", serif }"#),
            [r#"font-family: "Foo", serif"#]
        );
        assert_eq!(
            serialized(r#"a { animation-name: "spin" }"#),
            [r#"animation-name: "spin""#]
        );
        assert_eq!(
            serialized(r#"a { font-feature-settings: "liga" 1 }"#),
            [r#"font-feature-settings: "liga" 1"#]
        );
        // An identifier stays bare.
        assert_eq!(serialized("a { animation-name: spin }"), ["animation-name: spin"]);
    }

    /// A unicode-range token is no `<string>` and no identifier: it serializes bare and reads
    /// back as itself, and it names no grid line.
    #[test]
    fn a_unicode_range_is_not_a_string() {
        assert!(serialized("a { grid-template-columns: [u+a] 1fr }").is_empty());
        assert!(serialized("a { grid-template-columns: [U+26] 1fr }").is_empty());
        assert_eq!(serialized("a { grid-template-columns: [a] 1fr }").len(), 1);
        assert_eq!(serialized("a { --x: U+26 }"), ["--x: U+26"]);
        assert_eq!(serialized("a { unicode-range: U+0-7F }"), ["unicode-range: U+0-7F"]);
        let value = (*declarations("a { content: U+26 }")[0].value).clone();
        assert!(!matches!(value, CssValue::QuotedString(_)), "{value:?}");
    }

    #[test]
    fn a_string_escapes_what_it_cannot_hold_raw() {
        let string = |text: &str| CssValue::QuotedString(text.to_string()).to_string();
        assert_eq!(string(r#"a"b"#), r#""a\"b""#);
        assert_eq!(string(r"a\b"), r#""a\\b""#);
        // A control character is written as its code point, then the space that ends the escape.
        assert_eq!(string("a\nb"), r#""a\a b""#);
        assert_eq!(string("\u{1}\u{1f}\u{7f}"), r#""\1 \1f \7f ""#);
        assert_eq!(string("a\0b"), "\"a\u{FFFD}b\"");
        assert_eq!(string("\u{2022} "), "\"\u{2022} \"");
    }

    /// A serialized string is read back as the one declaration it came from, whatever the string
    /// holds: a `;`, a bracket, `!important`, an escaped newline. Written bare, each of these
    /// read back as something else.
    #[test]
    fn a_serialized_string_reads_back_as_the_same_declaration() {
        for written in [
            r#""x; color: red""#,
            r#""(; color: red)""#,
            r#""x !important""#,
            r#""'\A ; color: red; x: '""#,
            r#""}a{color:red""#,
        ] {
            let first = declarations(&format!("a {{ content: {written} }}"));
            assert_eq!(first.len(), 1, "{written}");
            let again = declarations(&format!("a {{ content: {} }}", first[0].value));
            assert_eq!(again.len(), 1, "{written} -> {}", first[0].value);
            assert_eq!(again[0].value, first[0].value, "{written}");
            assert!(!again[0].important, "{written}");
        }
    }

    /// Serialized as `getPropertyValue` gives it: in the property's canonical form.
    fn canonical(name: &str, value: &str) -> Option<String> {
        let declared = declarations(&format!("a {{ {name}: {value} }}"));
        let definitions = crate::matcher::property_definitions::get_css_definitions();
        let definition = definitions.find_property(name).expect("a known property");
        definition
            .canonical(declared[0].value.to_slice())
            .map(|values| CssValue::from_vec(values).to_string())
    }

    /// A keyframes name or a family name written as a string serializes as the identifiers that
    /// name the same thing, unless unquoted it would be a keyword.
    #[test]
    fn a_string_an_identifier_spells_the_same_serializes_as_one() {
        let canonical = |name, value| canonical(name, value).expect("valid");
        assert_eq!(canonical("animation-name", r#""something""#), "something");
        assert_eq!(
            canonical("animation-name", r#""none", "INITIAL", x"#),
            r#""none", "INITIAL", x"#
        );
        assert_eq!(canonical("animation-name", r#""default""#), r#""default""#);
        assert_eq!(canonical("animation-name", r#""two words""#), r#""two words""#);
        assert_eq!(canonical("animation-name", r#""1st""#), r#""1st""#);
        assert_eq!(
            canonical("font-family", r#""New Century Schoolbook", serif"#),
            "New Century Schoolbook, serif"
        );
        assert_eq!(
            canonical("font-family", "'21st Century', fantasy"),
            r#""21st Century", fantasy"#
        );
        assert_eq!(
            canonical("font-family", r#""inherit", "serif""#),
            r#""inherit", "serif""#
        );
        assert_eq!(canonical("font-family", r#""Times Serif""#), r#""Times Serif""#);
        assert_eq!(canonical("font-family", r#""a  b""#), r#""a  b""#);
    }

    /// What the grammars of these properties do not say about their strings.
    #[test]
    fn strings_a_grammar_admits_but_the_property_does_not() {
        let valid = |name, value| canonical(name, value).is_some();
        assert!(!valid("animation-name", r#""""#));
        assert!(valid("animation-name", r#"" ""#));
        assert!(!valid("font-language-override", r#""""#));
        assert!(!valid("font-language-override", r#""turkish""#));
        assert!(!valid("font-language-override", "\"x\u{f8}x\""));
        assert!(!valid("font-language-override", r#""ENG  ""#));
        assert!(valid("font-language-override", r#""ENG ""#));
        assert!(valid("font-language-override", r#""1 %""#));
        assert!(!valid("font-language-override", r#""\1 a""#));
        assert!(!valid("grid-template-areas", r#""""#));
        assert!(!valid("grid-template-areas", r#"" ""#));
        assert!(!valid("grid-template-areas", r#""a" """#));
        assert!(!valid("grid-template-areas", r#""a b" "c""#));
        assert!(!valid("grid-template-areas", r#""a ! b""#));
        assert!(valid("grid-template-areas", r#""a b" ". c""#));
        assert!(valid("grid-template-areas", r#""a.b" "c d e""#));
        assert!(valid("grid-template-areas", r#""a...b""#));
        // The rules wait for substitution, as the grammar does.
        assert!(valid("grid-template-areas", r#"var(--rows) """#));
        assert!(valid("animation-name", r#"var(--a, "")"#));
    }

    #[test]
    fn a_string_does_not_match_a_keyword_nor_an_identifier_a_string() {
        let valid = |name: &str, value: &str| {
            let declared = declarations(&format!("a {{ {name}: {value} }}"));
            let definitions = crate::matcher::property_definitions::get_css_definitions();
            let definition = definitions.find_property(name).expect("a known property");
            definition.matches(declared[0].value.to_slice())
        };
        assert!(valid("display", "block"));
        assert!(!valid("display", r#""block""#));
        assert!(!valid("color", r#""red""#));
        assert!(!valid("width", r#""auto""#));
        assert!(valid("grid-row", "a"));
        assert!(!valid("grid-row", r#""a""#));
        assert!(valid("content", r#""hello""#));
        assert!(!valid("content", "hello"));
        assert!(valid("quotes", r#""a" "b""#));
        assert!(!valid("quotes", "a b"));
        assert!(!valid("grid-template-areas", "a"));
        assert!(!valid("font-feature-settings", "liga 1"));
    }

    #[test]
    fn a_colour_function_with_an_unresolved_component_is_not_folded() {
        // The component filter drops what it does not recognise, so a `calc()` it cannot
        // evaluate used to vanish and leave a fully opaque colour nobody wrote. The colour is
        // not knowable at parse time, so the function has to survive instead.
        let unresolved = CssValue::Function(
            "calc".to_string(),
            vec![
                CssValue::Number(0.1, NumberKind::Integer),
                CssValue::Delim("*".to_string()),
                CssValue::Function("sibling-index".to_string(), vec![]),
            ],
        );
        let args = vec![
            CssValue::Number(0.5, NumberKind::Integer),
            CssValue::Number(0.2, NumberKind::Integer),
            CssValue::Number(180.0, NumberKind::Integer),
            unresolved,
        ];
        assert_eq!(parse_css_color_function("oklch", &args), None);

        // A `calc()` that does come down to a number is folded straight away when the colour
        // serializes through the legacy sRGB triple, because that form has nowhere to show the
        // arithmetic anyway.
        let resolvable = CssValue::Function(
            "calc".to_string(),
            vec![
                CssValue::Number(100.0, NumberKind::Integer),
                CssValue::Delim("+".to_string()),
                CssValue::Number(55.0, NumberKind::Integer),
            ],
        );
        let args = vec![
            resolvable,
            CssValue::Number(0.0, NumberKind::Integer),
            CssValue::Number(0.0, NumberKind::Integer),
        ];
        assert_eq!(
            parse_css_color_function("rgb", &args).map(|color| color.to_rgb()),
            Some(RgbColor::new(155.0, 0.0, 0.0, 255.0))
        );

        // `lab()` keeps the notation it was written in, so it can show the `calc()` - and the
        // specified value has to. Only the computed stage does the sum.
        assert_eq!(parse_css_color_function("lab", &args), None);
        assert_eq!(
            fold_color_function("lab", &args, ColorStage::Computed).map(|color| color.components()[0]),
            Some(Some(100.0))
        );
    }

    #[test]
    fn a_function_does_not_double_its_comma_separators() {
        // The argument list carries its own `,` as a `CssValue::Comma`, so joining with ", "
        // as well wrote both: `min(50%, 100px)` came back as `min(50%, ,, 100px)`. Anything
        // reading a computed value as text got that.
        let value = CssValue::Function(
            "min".to_string(),
            vec![
                CssValue::Percentage(50.0),
                CssValue::Comma,
                CssValue::Unit(100.0, "px".to_string()),
            ],
        );
        assert_eq!(value.to_string(), "min(50%, 100px)");
    }

    #[test]
    fn space_separated_arguments_keep_their_space() {
        // `translate(1px 2px)` has no comma at all; the arguments must not run together.
        let value = CssValue::Function(
            "translate".to_string(),
            vec![
                CssValue::Unit(1.0, "px".to_string()),
                CssValue::Unit(2.0, "px".to_string()),
            ],
        );
        assert_eq!(value.to_string(), "translate(1px 2px)");
    }

    #[test]
    fn a_list_serializes_as_css_rather_than_as_a_debug_wrapper() {
        // `margin: 1px 2px` is held as a list. `List(1px, 2px)` was a debug rendering that
        // reached every consumer reading a computed value as text.
        let value = CssValue::List(vec![
            CssValue::Unit(1.0, "px".to_string()),
            CssValue::Unit(2.0, "px".to_string()),
        ]);
        assert_eq!(value.to_string(), "1px 2px");

        let commas = CssValue::List(vec![
            CssValue::String("a".to_string()),
            CssValue::Comma,
            CssValue::String("b".to_string()),
        ]);
        assert_eq!(commas.to_string(), "a, b");
    }

    /// A `calc()` built with a raw text body, as only a test does, has no `CssValue::Unit` in it.
    /// Missing them leaves `uses_viewport_units` false, the style fingerprint then omits the
    /// viewport, and a resize never invalidates the values resolved against the old one.
    #[test]
    fn calc_bodies_are_scanned_for_viewport_units() {
        let calc = |body: &str| {
            CssValue::Function("calc".to_string(), vec![CssValue::String(body.to_string())]).uses_viewport_units()
        };

        assert!(calc("100vw - 2rem"));
        assert!(calc("100% - 10DVH"), "unit matching is case-insensitive");
        assert!(calc("(50vmin + 1px) / 2"));
        assert!(!calc("100% - 2rem"));
    }

    /// Only `calc()` is scanned. A blanket string scan would fire on these, and each false
    /// positive costs a full style recompute on every resize.
    #[test]
    fn other_functions_do_not_scan_raw_text() {
        let url = CssValue::Function(
            "url".to_string(),
            vec![CssValue::String("https://example.org/100vw.png".to_string())],
        );
        assert!(!url.uses_viewport_units());

        assert!(!CssValue::String("100vw".to_string()).uses_viewport_units());
    }

    /// A viewport unit has to follow a number; a bare identifier that merely contains those
    /// letters is not one.
    #[test]
    fn identifiers_containing_unit_letters_are_not_units() {
        let calc = |body: &str| {
            CssValue::Function("calc".to_string(), vec![CssValue::String(body.to_string())]).uses_viewport_units()
        };
        assert!(!calc("var(--overview) + 1px"));
        assert!(!calc("vh"));
    }

    /// Every unit the conversion table resolves against the viewport has to report it, or a
    /// value in that unit is not recomputed when the viewport resizes. `cqw` and the logical and
    /// `s`/`l`/`d` extremes were converted but not reported.
    #[test]
    fn every_unit_resolved_against_the_viewport_is_reported() {
        for unit in [
            "vw", "vh", "vi", "vb", "vmin", "vmax", "svw", "svh", "svi", "svb", "svmin", "svmax", "lvw", "lvh", "lvi",
            "lvb", "lvmin", "lvmax", "dvw", "dvh", "dvi", "dvb", "dvmin", "dvmax", "cqw", "cqh", "cqi", "cqb", "cqmin",
            "cqmax",
        ] {
            assert!(CssValue::Unit(50.0, unit.to_string()).uses_viewport_units(), "{unit}");
            assert!(
                CssValue::Function("calc".to_string(), vec![CssValue::String(format!("50{unit} - 1px"))])
                    .uses_viewport_units(),
                "calc body with {unit}"
            );
        }
        for unit in ["px", "em", "rem", "lh", "ch", "cm"] {
            assert!(!CssValue::Unit(50.0, unit.to_string()).uses_viewport_units(), "{unit}");
        }
    }

    /// Functions whose arguments are parsed properly still work through the recursion.
    #[test]
    fn parsed_function_arguments_still_match() {
        let clamp = CssValue::Function(
            "clamp".to_string(),
            vec![
                CssValue::Unit(1.0, "rem".to_string()),
                CssValue::Unit(50.0, "vw".to_string()),
                CssValue::Unit(9.0, "rem".to_string()),
            ],
        );
        assert!(clamp.uses_viewport_units());
    }

    #[test]
    fn test_css_rule() {
        let rule = CssRule::new(
            CssSelector::new(vec![vec![CssSelectorPart::Type("h1".into())]]),
            vec![CssDeclaration {
                property: "color".into(),
                value: CssValue::String("red".to_string()).into(),
                important: false,
            }],
            None,
            None,
        );

        assert_eq!(rule.selector().complex_count(), 1);
        let part = rule.selector().complex_at(0).first().unwrap();

        assert_eq!(part, &CssSelectorPart::Type("h1".into()));
        assert_eq!(rule.declarations().len(), 1);
        assert_eq!(rule.declarations().first().unwrap().property.as_str(), "color");
    }

    /// Changing a rule's declarations after something has already expanded them must not leave
    /// the cascade reading the ones it replaced. Both ways in drop the expansion, so the next
    /// read rebuilds it.
    #[test]
    fn editing_declarations_drops_the_expansion() {
        let declaration = |name: &str| CssDeclaration {
            property: name.into(),
            value: CssValue::String("red".to_string()).into(),
            important: false,
        };
        let expanded_property = |rule: &CssRule| match rule.expanded().first() {
            Some(ExpandedDeclaration::Resolved { entries, .. }) => entries[0].0,
            other => panic!("expected one resolved declaration, got {other:?}"),
        };

        let mut rule = CssRule::new(
            CssSelector::new(vec![vec![CssSelectorPart::Type("h1".into())]]),
            vec![declaration("color")],
            None,
            None,
        );

        let color = expanded_property(&rule);
        assert_eq!(rule.expanded().len(), 1);

        // In place, through the mutable accessor.
        rule.declarations_mut().push(declaration("background-color"));
        assert_eq!(
            rule.expanded().len(),
            2,
            "the expansion still describes one declaration"
        );

        // Wholesale, through the setter.
        rule.set_declarations(vec![declaration("background-color")]);
        assert_eq!(rule.expanded().len(), 1);
        assert_ne!(
            expanded_property(&rule),
            color,
            "the expansion still names the property the rule no longer sets"
        );
    }

    #[test]
    fn selector_names_count_only_a_heap_buffer() {
        use gosub_shared::memory::{HeapSize, Walk};
        let size = |part: CssSelectorPart| {
            let mut walk = Walk::new();
            part.heap_size(&mut walk);
            walk.owned()
        };
        assert_eq!(size(CssSelectorPart::Class("short".into())), 0);
        let long = CompactString::from("a-class-name-longer-than-inline");
        assert!(long.is_heap_allocated());
        assert_eq!(size(CssSelectorPart::Class(long.clone())), long.capacity());
    }

    /// Everything that carries specificity, at each of the three levels.
    ///
    /// Pseudo-classes, pseudo-elements and attribute selectors were all being ignored, so
    /// `div:hover` scored the same as bare `div` and could lose a cascade it should win.
    #[test]
    fn specificity_counts_pseudos_and_attributes() {
        let spec = |parts: Vec<CssSelectorPart>| Specificity::from(parts.as_slice());

        // `div:hover` - one element, one class-level pseudo-class.
        assert_eq!(
            spec(vec![
                CssSelectorPart::Type("div".into()),
                CssSelectorPart::PseudoClass("hover".into()),
            ]),
            Specificity::new(0, 1, 1)
        );

        // `p::after` - two element-level components. Legacy `:after` converts to a
        // pseudo-element upstream, so it lands on this same arm.
        assert_eq!(
            spec(vec![
                CssSelectorPart::Type("p".into()),
                CssSelectorPart::PseudoElement("after".into()),
            ]),
            Specificity::new(0, 0, 1 + 1)
        );

        // `[type="text"]` counts as a class.
        assert_eq!(
            spec(vec![CssSelectorPart::Attribute(Box::new(AttributeSelector {
                name: "type".into(),
                matcher: MatcherType::Equals,
                value: "text".into(),
                case_insensitive: false,
            }))]),
            Specificity::new(0, 1, 0)
        );
    }

    /// `:not()` contributes the specificity of its most specific argument, and now that
    /// pseudo-classes count, that argument may itself be one.
    #[test]
    fn specificity_of_not_sees_inner_pseudo_classes() {
        let selector = vec![
            CssSelectorPart::Type("div".into()),
            CssSelectorPart::Not(vec![vec![CssSelectorPart::PseudoClass("hover".into())]]),
        ];
        assert_eq!(Specificity::from(selector.as_slice()), Specificity::new(0, 1, 1));
    }

    /// `An+B` holds for an index when some `n >= 0` reaches it, counting from 1.
    #[test]
    fn nth_index_arithmetic() {
        let nth = |a, b| NthSelector {
            kind: NthKind::Child,
            a,
            b,
            of: None,
        };
        let hits = |s: NthSelector| (1..=10).filter(|&i| s.matches_index(i)).collect::<Vec<_>>();
        assert_eq!(hits(nth(2, 1)), vec![1, 3, 5, 7, 9], "odd");
        assert_eq!(hits(nth(2, 0)), vec![2, 4, 6, 8, 10], "even");
        assert_eq!(hits(nth(0, 3)), vec![3], "a bare integer");
        assert_eq!(hits(nth(-1, 3)), vec![1, 2, 3], "the first three");
        assert_eq!(hits(nth(3, -2)), vec![1, 4, 7, 10], "a negative B wraps forward");
        assert_eq!(hits(nth(1, 4)), vec![4, 5, 6, 7, 8, 9, 10], "from the fourth on");
        assert_eq!(hits(nth(0, 0)), Vec::<i32>::new(), "nothing is at index 0");
    }

    /// `:where()` exists precisely so that it adds nothing, however specific its argument.
    #[test]
    fn where_pseudo_class_adds_no_specificity() {
        let id_and_class = vec![vec![
            CssSelectorPart::Id("id".into()),
            CssSelectorPart::Combinator(Combinator::Descendant),
            CssSelectorPart::Class("cls".into()),
        ]];
        assert_eq!(
            Specificity::from([CssSelectorPart::Where(id_and_class)].as_slice()),
            Specificity::new(0, 0, 0)
        );
        // A pseudo-class kept by name still counts as one class.
        assert_eq!(
            Specificity::from([CssSelectorPart::PseudoClass("wherever".into())].as_slice()),
            Specificity::new(0, 1, 0)
        );
    }

    /// `:is()` counts as its most specific argument, not as one class.
    #[test]
    fn is_pseudo_class_takes_its_most_specific_argument() {
        let selector = vec![
            CssSelectorPart::Type("a".into()),
            CssSelectorPart::Is(vec![
                vec![CssSelectorPart::Class("x".into())],
                vec![CssSelectorPart::Id("y".into())],
            ]),
        ];
        assert_eq!(Specificity::from(selector.as_slice()), Specificity::new(1, 0, 1));
    }

    #[test]
    fn test_specificity() {
        let selector = CssSelector::new(vec![vec![
            CssSelectorPart::Type("h1".into()),
            CssSelectorPart::Class("myclass".into()),
            CssSelectorPart::Id("myid".into()),
        ]]);

        assert_eq!(selector.specificity_at(0), Specificity::new(1, 1, 1));

        let selector = CssSelector::new(vec![vec![
            CssSelectorPart::Type("h1".into()),
            CssSelectorPart::Class("myclass".into()),
        ]]);

        assert_eq!(selector.specificity_at(0), Specificity::new(0, 1, 1));

        let selector = CssSelector::new(vec![vec![CssSelectorPart::Type("h1".into())]]);

        assert_eq!(selector.specificity_at(0), Specificity::new(0, 0, 1));

        let selector = CssSelector::new(vec![vec![
            CssSelectorPart::Class("myclass".into()),
            CssSelectorPart::Class("otherclass".into()),
        ]]);

        assert_eq!(selector.specificity_at(0), Specificity::new(0, 2, 0));
    }

    #[test]
    fn an_empty_selector_list_has_no_selectors() {
        assert_eq!(CssSelector::new(vec![]).complex().count(), 0);
        assert_eq!(CssSelector::new(vec![vec![]]).complex().count(), 1);
    }

    #[test]
    fn test_specificity_ordering() {
        let specificity1 = Specificity::new(1, 1, 1);
        let specificity2 = Specificity::new(0, 1, 1);
        let specificity3 = Specificity::new(0, 0, 1);
        let specificity4 = Specificity::new(0, 2, 0);
        let specificity5 = Specificity::new(1, 0, 0);
        let specificity6 = Specificity::new(1, 2, 1);
        let specificity7 = Specificity::new(1, 1, 2);
        let specificity8 = Specificity::new(2, 1, 1);

        assert!(specificity1 > specificity2);
        assert!(specificity2 > specificity3);
        assert!(specificity3 < specificity4);
        assert!(specificity4 < specificity5);
        assert!(specificity5 < specificity6);
        assert!(specificity6 > specificity7);
        assert!(specificity7 < specificity8);
    }

    #[test]
    fn rgb_hsl_color_functions() {
        // rgba(): channels 0-255, alpha 0-1 → 0-255.
        let c = parse_css_color_function(
            "rgba",
            &[
                CssValue::Number(14.0, NumberKind::Integer),
                CssValue::Comma,
                CssValue::Number(42.0, NumberKind::Integer),
                CssValue::Comma,
                CssValue::Number(54.0, NumberKind::Integer),
                CssValue::Comma,
                CssValue::Number(0.5, NumberKind::Integer),
            ],
        )
        .expect("rgba should parse");
        let c = c.to_rgb();
        assert_eq!((c.r, c.g, c.b), (14.0, 42.0, 54.0));
        assert!((c.a - 127.5).abs() < 0.5);

        // rgb() without alpha is fully opaque.
        let c = parse_css_color_function(
            "rgb",
            &[
                CssValue::Number(255.0, NumberKind::Integer),
                CssValue::Number(0.0, NumberKind::Integer),
                CssValue::Number(0.0, NumberKind::Integer),
            ],
        )
        .unwrap();
        let c = c.to_rgb();
        assert_eq!((c.r, c.g, c.b, c.a), (255.0, 0.0, 0.0, 255.0));

        // hsl(0 100% 50%) == red.
        let c = parse_css_color_function(
            "hsl",
            &[
                CssValue::Number(0.0, NumberKind::Integer),
                CssValue::Percentage(100.0),
                CssValue::Percentage(50.0),
            ],
        )
        .unwrap();
        let c = c.to_rgb();
        assert!((c.r - 255.0).abs() < 1.0 && c.g < 1.0 && c.b < 1.0, "hsl red got {c:?}");

        // A color function collapses to CssValue::Color at AST conversion time.
        assert!(crate::functions::registry::is_color_notation("rgba"));
        assert!(!crate::functions::registry::is_color_notation("calc"));
    }

    fn owned_sheet(media: &str) -> CssStylesheet {
        use gosub_shared::config::ParserConfig;
        let css = "a { color: red; } @media (min-width: 1px) { b { color: blue; } } \
                   @property --x { syntax: '*'; inherits: false; }";
        let mut sheet = crate::Css3::parse_str(css, ParserConfig::default(), CssOrigin::Author, "test.css")
            .expect("the sheet parses");
        sheet.set_owner_media(media);
        sheet
    }

    #[test]
    fn a_print_sheet_does_not_apply_on_screen() {
        let screen = MediaEnvironment::default();
        let print = MediaEnvironment {
            media_type: crate::media_query::MediaType::Print,
            ..MediaEnvironment::default()
        };
        let sheet = owned_sheet("print");
        assert!(sheet.rules.iter().all(|rule| !rule.media_matches(&screen)));
        assert!(sheet.rules.iter().all(|rule| rule.media_matches(&print)));
        // The sheet's own `@media` stays inside the attribute's condition, not instead of it.
        assert_eq!(sheet.rules[1].media.as_ref().map(|media| media.len()), Some(2));
        let registration = sheet.property_rules[0].media.as_ref().expect("gated too");
        assert!(!registration[0].matches(&screen));
    }

    #[test]
    fn rules_in_one_media_block_share_their_conditions() {
        use gosub_shared::config::ParserConfig;
        let css = "a { color: red; } b { color: red; } \
                   @media (min-width: 1px) { c { color: blue; } d { color: blue; } }";
        let mut sheet = crate::Css3::parse_str(css, ParserConfig::default(), CssOrigin::Author, "test.css")
            .expect("the sheet parses");
        let shared = |sheet: &CssStylesheet, i: usize, j: usize| {
            Arc::ptr_eq(
                sheet.rules[i].media.as_ref().expect("conditional"),
                sheet.rules[j].media.as_ref().expect("conditional"),
            )
        };
        assert!(shared(&sheet, 2, 3));

        sheet.set_owner_media("print");
        assert!(shared(&sheet, 0, 1), "unconditional rules share the attribute's list");
        assert!(shared(&sheet, 2, 3), "the block's rules still share theirs");
        assert!(!shared(&sheet, 1, 2));
        assert_eq!(sheet.rules[3].media.as_ref().map(|media| media.len()), Some(2));
    }

    #[test]
    fn a_block_split_by_a_nested_block_keeps_sharing_its_conditions() {
        use gosub_shared::config::ParserConfig;
        let css = "@media (min-width: 1px) { a { color: red; } \
                   @media (min-width: 2px) { b { color: red; } } c { color: red; } }";
        let mut sheet = crate::Css3::parse_str(css, ParserConfig::default(), CssOrigin::Author, "test.css")
            .expect("the sheet parses");
        let shared = |sheet: &CssStylesheet| {
            Arc::ptr_eq(
                sheet.rules[0].media.as_ref().expect("conditional"),
                sheet.rules[2].media.as_ref().expect("conditional"),
            )
        };
        assert!(shared(&sheet));
        sheet.set_owner_media("print");
        assert!(shared(&sheet), "the rule after the nested block shares its list");
        assert_eq!(sheet.rules[1].media.as_ref().map(|media| media.len()), Some(3));
    }

    #[test]
    fn an_empty_media_attribute_means_all() {
        let sheet = owned_sheet(" \t\n\u{c}\r ");
        assert!(sheet.rules[0].media.is_none());
        assert!(sheet.property_rules[0].media.is_none());

        // A no-break space is not CSS whitespace: the attribute holds a query that does not parse.
        let sheet = owned_sheet("\u{a0}");
        assert!(!sheet.rules[0].media_matches(&MediaEnvironment::default()));
    }

    #[test]
    fn an_unreadable_media_attribute_means_not_all() {
        let screen = MediaEnvironment::default();
        let sheet = owned_sheet("screen and (");
        assert!(sheet.rules.iter().all(|rule| !rule.media_matches(&screen)));
    }

    #[test]
    fn a_media_attribute_follows_the_viewport() {
        let narrow = MediaEnvironment {
            width: 500.0,
            ..MediaEnvironment::default()
        };
        let sheet = owned_sheet("screen and (max-width: 600px)");
        assert!(sheet.rules[0].media_matches(&narrow));
        assert!(!sheet.rules[0].media_matches(&MediaEnvironment::default()));
    }

    /// The families [`CssStylesheet::font_faces`] hands the webfont loader under `env`.
    fn loaded_families(sheet: &CssStylesheet, env: MediaEnvironment) -> Vec<String> {
        use gosub_interface::css3::CssStylesheet as _;
        let saved = crate::media_query::media_environment();
        crate::media_query::set_media_environment(env);
        let families = sheet.font_faces().into_iter().map(|(family, ..)| family).collect();
        crate::media_query::set_media_environment(saved);
        families
    }

    fn parsed(css: &str) -> CssStylesheet {
        use gosub_shared::config::ParserConfig;
        crate::Css3::parse_str(css, ParserConfig::default(), CssOrigin::Author, "test.css").expect("the sheet parses")
    }

    #[test]
    fn a_print_sheet_brings_no_font_faces_to_the_screen() {
        let print = MediaEnvironment {
            media_type: crate::media_query::MediaType::Print,
            ..MediaEnvironment::default()
        };
        let mut sheet = parsed("@font-face { font-family: Ink; src: url(ink.woff2); }");
        sheet.set_owner_media("print");
        assert!(loaded_families(&sheet, MediaEnvironment::default()).is_empty());
        assert_eq!(loaded_families(&sheet, print), ["Ink"]);
    }

    #[test]
    fn a_font_face_under_media_follows_its_condition() {
        let sheet = parsed(
            "@font-face { font-family: Any; src: url(any.woff2); } \
             @media (max-width: 600px) { @font-face { font-family: Narrow; src: url(n.woff2); } }",
        );
        let narrow = MediaEnvironment {
            width: 500.0,
            ..MediaEnvironment::default()
        };
        assert_eq!(loaded_families(&sheet, narrow), ["Any", "Narrow"]);
        assert_eq!(loaded_families(&sheet, MediaEnvironment::default()), ["Any"]);
    }

    #[test]
    fn an_imported_font_face_keeps_the_import_media() {
        let mut sheet = parsed("a { color: red; }");
        let imported = parsed("@font-face { font-family: Ink; src: url(ink.woff2); }");
        let print = MediaQueryList::parse("print").expect("parses");
        sheet.splice_import(imported, Some(&Arc::new(print)), 0);
        assert!(loaded_families(&sheet, MediaEnvironment::default()).is_empty());
    }

    #[test]
    fn an_attribute_selector_counts_its_box_once() {
        use gosub_shared::memory::{HeapSize, Walk};
        let part = CssSelectorPart::Attribute(Box::new(AttributeSelector {
            name: "href".into(),
            matcher: MatcherType::Equals,
            value: "x".into(),
            case_insensitive: false,
        }));
        let mut walk = Walk::new();
        part.heap_size(&mut walk);
        assert_eq!(walk.owned(), size_of::<AttributeSelector>());
    }
}
