use crate::common::document::counters::{self, CounterTable, CounterTree, Effects, Item};
use crate::common::document::list_marker;
use crate::common::document::node::{AttrMap, ElementData, Node, NodeType};
use crate::rendertree_builder::tree::INVISIBLE_ELEMENTS;
use gosub_interface::config::HasDocument;
use gosub_interface::css3::{CssProperty, CssPropertyMap, CssSystem, CssValue};
use gosub_interface::document::Document as _;
use gosub_interface::interaction::InteractionSnapshot;
use gosub_interface::node::NodeType as GosubNodeType;
use gosub_interface::style::{Color, ComputedStyle, Display, ListStyleType, Paint, Prop};
use gosub_shared::node::NodeId;
use parking_lot::Mutex;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub enum PipelineNodeKind {
    Text,
    Comment,
    Element,
}

// ── PipelineDocument trait ────────────────────────────────────────────────────

pub trait PipelineDocument: Send + Sync {
    fn root(&self) -> Option<NodeId>;
    fn children(&self, id: NodeId) -> Vec<NodeId>;
    fn node_kind(&self, id: NodeId) -> PipelineNodeKind;
    fn tag_name(&self, id: NodeId) -> Option<String>;
    fn is_display_none(&self, id: NodeId) -> bool;
    /// Whether `id` generates no box among a table's parts: white space the table fixup removes
    /// (css-tables-3 §2.2.1), a comment, a `display: none` element. The anonymous table boxes in
    /// [`Self::children`] are built around these, so any left among a table's, row group's or
    /// row's children sit between proper parts and have nothing to lay out.
    fn generates_no_table_box(&self, _id: NodeId) -> bool {
        false
    }
    fn parent(&self, id: NodeId) -> Option<NodeId>;
    fn html_node_id(&self) -> Option<NodeId>;
    fn body_node_id(&self) -> Option<NodeId>;
    fn base_url(&self) -> String;
    fn inner_html(&self, id: NodeId) -> String;
    /// Serialize an inline SVG subtree for the XML decoder. HTML-backed documents override
    /// this; documents already serializing XML can reuse their normal output.
    fn svg_xml(&self, id: NodeId) -> String {
        self.inner_html(id)
    }
    fn get_node_by_id(&self, _id: NodeId) -> Option<Node> {
        None
    }

    /// The node's computed style: one typed field per property, every one of them holding a
    /// value - the element's own, the one it inherited, or the property's initial.
    ///
    /// [`ComputedStyle::has`] answers the separate question of whether the element's own
    /// cascade said anything about a property, which a handful of readers need: an element with
    /// no `display` of its own falls back to what its tag name means, and an undeclared
    /// `z-index` stacks differently from `z-index: auto`.
    fn computed_style(&self, id: NodeId) -> Arc<ComputedStyle>;

    /// The user-interaction state this pass styles and paints with: focus, typed values,
    /// resized controls, the open dropdown.
    fn interaction(&self) -> Arc<InteractionSnapshot> {
        Arc::default()
    }

    /// Live checkedness of a checkbox or radio, the `checked` attribute until the user toggles it.
    fn is_checked(&self, _id: NodeId) -> bool {
        false
    }

    /// An element's attribute, for the few paint decisions that hang on markup rather than
    /// style: which format a date input shows its value in.
    fn attribute(&self, _id: NodeId, _name: &str) -> Option<String> {
        None
    }

    /// What the `<img>` `id` shows: its `src`, or the candidate its `srcset` or `<picture>`
    /// selects for the current viewport. `None` when it has nothing to show.
    fn image_source(&self, _id: NodeId) -> Option<crate::common::media::image_source::SelectedImage> {
        None
    }

    /// The `url()` target, unresolved, of the marker image the node `id` stands for: the
    /// anonymous image a `::marker` holds when `list-style-image` gives it one (css-lists-3 §3.2).
    /// `None` for every other node.
    fn marker_image(&self, _id: NodeId) -> Option<Arc<str>> {
        None
    }

    /// The chosen `<option>` of a `<select>`.
    fn selected_option(&self, _select: NodeId) -> Option<NodeId> {
        None
    }

    /// Forces the next `get_own_style` to re-evaluate CSS selectors (including `:hover`) from
    /// scratch. No-op for backends that do not cache styles.
    fn clear_style_cache(&self) {}

    /// Cheaper than `clear_style_cache` for hover repaints where only a few elements changed.
    fn invalidate_style_for_nodes(&self, _ids: &[NodeId]) {}
}

// ── Pseudo-element (::before / ::after / ::marker) synthetic nodes ────────────
//
// Generated content has no DOM node, but the pipeline is keyed by `NodeId` - so mint synthetic
// ids the adapter resolves on the fly, letting the rest of the pipeline treat them as normal nodes.
//
// Encoding: top bit flags a synthetic id, next three bits are the role, the rest hold the owner
// element id. Real DOM ids are small, so the high bits are free.
const PSEUDO_FLAG: u64 = 1 << 62;
// All eight roles are taken; another one needs a fourth bit.
const ROLE_BITS: u32 = 3;
const ROLE_MASK: u64 = (1 << ROLE_BITS) - 1;
pub(crate) const ROLE_BEFORE_ELEM: u64 = 0; // the ::before pseudo-element box
const ROLE_AFTER_ELEM: u64 = 1; // the ::after pseudo-element box
const ROLE_BEFORE_TEXT: u64 = 2; // generated text child of ::before
const ROLE_AFTER_TEXT: u64 = 3; // generated text child of ::after
const ROLE_MARKER_ELEM: u64 = 4; // the ::marker box of a list item
const ROLE_MARKER_TEXT: u64 = 5; // the marker's text
const ROLE_MARKER_IMAGE: u64 = 6; // the marker's image
const ROLE_MARKER_SPACE: u64 = 7; // the space after the marker's image
const ALL_ROLES: [u64; 8] = [
    ROLE_BEFORE_ELEM,
    ROLE_AFTER_ELEM,
    ROLE_BEFORE_TEXT,
    ROLE_AFTER_TEXT,
    ROLE_MARKER_ELEM,
    ROLE_MARKER_TEXT,
    ROLE_MARKER_IMAGE,
    ROLE_MARKER_SPACE,
];

/// Which generated box of its owner a pseudo node belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PseudoKind {
    Before,
    After,
    Marker,
}

impl PseudoKind {
    const ALL: [PseudoKind; 3] = [PseudoKind::Before, PseudoKind::After, PseudoKind::Marker];

    const fn of_role(role: u64) -> Self {
        match role {
            ROLE_AFTER_ELEM | ROLE_AFTER_TEXT => PseudoKind::After,
            ROLE_MARKER_ELEM | ROLE_MARKER_TEXT | ROLE_MARKER_IMAGE | ROLE_MARKER_SPACE => PseudoKind::Marker,
            _ => PseudoKind::Before,
        }
    }

    const fn element_role(self) -> u64 {
        match self {
            PseudoKind::Before => ROLE_BEFORE_ELEM,
            PseudoKind::After => ROLE_AFTER_ELEM,
            PseudoKind::Marker => ROLE_MARKER_ELEM,
        }
    }

    const fn text_role(self) -> u64 {
        match self {
            PseudoKind::Before => ROLE_BEFORE_TEXT,
            PseudoKind::After => ROLE_AFTER_TEXT,
            PseudoKind::Marker => ROLE_MARKER_TEXT,
        }
    }

    /// The pseudo-element's name in a selector, without the colons.
    const fn name(self) -> &'static str {
        match self {
            PseudoKind::Before => "before",
            PseudoKind::After => "after",
            PseudoKind::Marker => "marker",
        }
    }
}

/// The element that generated a synthetic pseudo-element node id; `None` for real nodes.
pub fn pseudo_owner(id: NodeId) -> Option<NodeId> {
    is_pseudo_id(u64::from(id)).then(|| decode_pseudo(id).0)
}

/// Whether `id` is the `::marker` box of a list item (not its text).
pub fn is_marker_box(id: NodeId) -> bool {
    is_pseudo_id(u64::from(id)) && decode_pseudo(id).1 == ROLE_MARKER_ELEM
}

/// Whether `id` is the image inside a list item's `::marker`.
pub fn is_marker_image(id: NodeId) -> bool {
    is_pseudo_id(u64::from(id)) && decode_pseudo(id).1 == ROLE_MARKER_IMAGE
}

/// Whether `id` is the text inside a list item's `::marker`.
pub fn is_marker_text(id: NodeId) -> bool {
    is_pseudo_id(u64::from(id)) && decode_pseudo(id).1 == ROLE_MARKER_TEXT
}

/// Whether `id` is the space after the image inside a list item's `::marker`.
pub fn is_marker_space(id: NodeId) -> bool {
    is_pseudo_id(u64::from(id)) && decode_pseudo(id).1 == ROLE_MARKER_SPACE
}

/// The image node of the `::marker` that `id` (the marker or one of its parts) belongs to.
pub fn marker_image_of(id: NodeId) -> NodeId {
    encode_pseudo(decode_pseudo(id).0, ROLE_MARKER_IMAGE)
}

/// An anonymous table box whose run starts with a pseudo-element carries the pseudo flag too; it
/// is not a pseudo-element.
const fn is_pseudo_id(id_val: u64) -> bool {
    id_val & PSEUDO_FLAG != 0 && id_val & ANON_FLAGS == 0
}

pub(crate) fn encode_pseudo(owner: NodeId, role: u64) -> NodeId {
    NodeId::from(PSEUDO_FLAG | (u64::from(owner) << ROLE_BITS) | role)
}

fn decode_pseudo(id: NodeId) -> (NodeId, u64) {
    let v = u64::from(id) & !PSEUDO_FLAG;
    (NodeId::from(v >> ROLE_BITS), v & ROLE_MASK)
}

// ── Anonymous table boxes (CSS 2.1 §17.2.1, "generate missing parents") ───────
//
// A run of consecutive table-internal children (display: table-cell / table-row /
// row groups / ...) whose parent provides no table context must be wrapped in an
// anonymous table box. The wrapper is minted like a pseudo-element id: bit 61 flags
// the id and the payload is the run's FIRST member. Downstream (render tree, taffy,
// lattice, painter) then sees a regular `display: table` element; lattice's own
// fixup generates the missing rows/row-groups inside it. The first member can be a
// pseudo-element, whose own flag the wrapper id then keeps.
const ANON_TABLE_FLAG: u64 = 1 << 61;
/// Anonymous table-ROW wrapper around a run of children that are not proper table/row-group
/// children. Needed not just for CSS structure: the taffy FIRST pass approximates a row as a
/// flex row, so without the wrapper bare cells stack vertically and a fit-content ancestor
/// (e.g. an abs-positioned overlay div) collapses to one cell's width.
const ANON_ROW_FLAG: u64 = 1 << 60;
/// Anonymous table-CELL wrapper around a run of non-cell children inside a row.
const ANON_CELL_FLAG: u64 = 1 << 59;

const ANON_FLAGS: u64 = ANON_TABLE_FLAG | ANON_ROW_FLAG | ANON_CELL_FLAG;

const fn is_anon_table_id(id_val: u64) -> bool {
    id_val & ANON_FLAGS == ANON_TABLE_FLAG
}

const fn is_anon_row_id(id_val: u64) -> bool {
    id_val & ANON_FLAGS == ANON_ROW_FLAG
}

const fn is_anon_cell_id(id_val: u64) -> bool {
    id_val & ANON_FLAGS == ANON_CELL_FLAG
}

/// Any flavour of synthetic anonymous table box.
const fn is_anon_box_id(id_val: u64) -> bool {
    is_anon_table_id(id_val) || is_anon_row_id(id_val) || is_anon_cell_id(id_val)
}

/// The display a synthetic anonymous box carries.
fn anon_box_display(id_val: u64) -> Option<Display> {
    if is_anon_table_id(id_val) {
        Some(Display::Table)
    } else if is_anon_row_id(id_val) {
        Some(Display::TableRow)
    } else if is_anon_cell_id(id_val) {
        Some(Display::TableCell)
    } else {
        None
    }
}

fn encode_anon_table(first_member: NodeId) -> NodeId {
    NodeId::from(ANON_TABLE_FLAG | u64::from(first_member))
}

fn encode_anon_row(first_member: NodeId) -> NodeId {
    NodeId::from(ANON_ROW_FLAG | u64::from(first_member))
}

fn encode_anon_cell(first_member: NodeId) -> NodeId {
    NodeId::from(ANON_CELL_FLAG | u64::from(first_member))
}

fn decode_anon_box(id: NodeId) -> NodeId {
    NodeId::from(u64::from(id) & !ANON_FLAGS)
}

/// Is `child` a proper child of a table box (CSS 2.1 §17.2)? Everything else inside a table
/// gets wrapped in an anonymous row.
fn proper_table_child(d: Option<&Display>) -> bool {
    matches!(
        d,
        Some(
            Display::TableRow
                | Display::TableRowGroup
                | Display::TableHeaderGroup
                | Display::TableFooterGroup
                | Display::TableCaption
                | Display::TableColumn
                | Display::TableColumnGroup
        )
    )
}

/// Does a child with display `child` require a table ancestor that a parent with
/// display `parent` does not provide?
fn needs_table_parent(child: &Display, parent: Option<&Display>) -> bool {
    use Display::*;
    match child {
        TableCell => !matches!(
            parent,
            Some(Table | TableRow | TableRowGroup | TableHeaderGroup | TableFooterGroup)
        ),
        TableRow => !matches!(
            parent,
            Some(Table | TableRowGroup | TableHeaderGroup | TableFooterGroup)
        ),
        TableRowGroup | TableHeaderGroup | TableFooterGroup | TableCaption | TableColumnGroup => {
            !matches!(parent, Some(Table))
        }
        TableColumn => !matches!(parent, Some(Table | TableColumnGroup)),
        _ => false,
    }
}

/// Whether an element with this tag is replaced, for css-display-3 §2.4: its box is drawn by
/// the element itself, not built from child boxes, so it cannot be a table part. Not `<object>`,
/// which renders its own children when it has nothing to show, and not `<button>`, which is a
/// container. Wider than `layouter::abspos::is_replaced`, which only lists the elements whose
/// size comes from their content when placed between insets.
pub(crate) fn is_replaced_tag(tag: &str) -> bool {
    ["img", "video", "audio", "canvas", "iframe", "embed", "input", "svg"]
        .iter()
        .any(|replaced| replaced.eq_ignore_ascii_case(tag))
}

const fn role_is_text(role: u64) -> bool {
    matches!(
        role,
        ROLE_BEFORE_TEXT | ROLE_AFTER_TEXT | ROLE_MARKER_TEXT | ROLE_MARKER_SPACE
    )
}

/// Whether `role` is an anonymous box inside a pseudo-element (its text, a marker's image) rather
/// than the pseudo-element itself.
const fn role_is_content(role: u64) -> bool {
    role_is_text(role) || role == ROLE_MARKER_IMAGE
}

/// A materialized pseudo-element: its computed style map plus the generated text (if the
/// resolved `content` produced any). `text == None` means an empty box (e.g. `content: ""`).
struct PseudoBox<P> {
    styles: Arc<P>,
    text: Option<String>,
    /// A marker's image, from `list-style-image`. The text is what shows instead until the image
    /// has loaded, or when it fails to; the layouter picks one (see `children`).
    image: Option<Arc<str>>,
}

/// A paint as an SVG attribute value.
fn svg_paint(paint: &Paint) -> String {
    match paint {
        Paint::None => "none".to_string(),
        Paint::Color(color) => svg_color(*color),
        Paint::CurrentColor => "currentColor".to_string(),
        Paint::Url(target) => format!("url({target})"),
    }
}

fn svg_color(color: Color) -> String {
    let Color { r, g, b, a } = color;
    if a == 255 {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        format!("rgba({r}, {g}, {b}, {:.3})", f32::from(a) / 255.0)
    }
}

/// The SVG presentation properties an element's own CSS can set inside an inline SVG. Geometry
/// and `transform` stay out: as CSS they take another syntax and reference box than the
/// attributes the decoder knows.
const SVG_PROPERTIES: &[&str] = &[
    "alignment-baseline",
    "baseline-shift",
    "clip-path",
    "clip-rule",
    "color",
    "display",
    "dominant-baseline",
    "fill",
    "fill-opacity",
    "fill-rule",
    "filter",
    "flood-color",
    "flood-opacity",
    "font-family",
    "font-size",
    "font-stretch",
    "font-style",
    "font-variant",
    "font-weight",
    "image-rendering",
    "isolation",
    "letter-spacing",
    "lighting-color",
    "marker-end",
    "marker-mid",
    "marker-start",
    "mask",
    "mask-type",
    "mix-blend-mode",
    "opacity",
    "paint-order",
    "shape-rendering",
    "stop-color",
    "stop-opacity",
    "stroke",
    "stroke-dasharray",
    "stroke-dashoffset",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-opacity",
    "stroke-width",
    "text-anchor",
    "text-rendering",
    "visibility",
    "word-spacing",
    "writing-mode",
];

/// The properties of [`SVG_PROPERTIES`] that take a colour or a paint.
const SVG_COLOR_PROPERTIES: &[&str] = &["color", "fill", "flood-color", "lighting-color", "stop-color", "stroke"];

/// A computed value as the SVG decoder reads it. A colour is written as hex or `rgba()`: the
/// decoder knows neither `oklch()` nor the space-separated `rgb()`, and takes `currentcolor` for
/// black unless it is spelled `currentColor`.
fn svg_value<S: CssSystem>(name: &str, value: &S::Property, current: Color) -> Option<String> {
    let text = value.to_string();
    if !SVG_COLOR_PROPERTIES.contains(&name) {
        return Some(text);
    }
    let is_url = text.get(..4).is_some_and(|start| start.eq_ignore_ascii_case("url("));
    if is_url || text.eq_ignore_ascii_case("none") {
        return Some(text);
    }
    if text.eq_ignore_ascii_case("currentcolor") {
        return Some("currentColor".to_string());
    }
    value.used_color(current).map(svg_color)
}

/// `style` with each comment outside a string or an unquoted `url()` replaced by a space.
fn strip_comments(style: &str) -> String {
    let bytes = style.as_bytes();
    let mut out = String::with_capacity(style.len());
    let (mut i, mut copied, mut quote) = (0, 0, None);
    while i < bytes.len() {
        match (quote, bytes[i]) {
            (Some(_), b'\\') => i += 1,
            (Some(q), b) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b @ (b'"' | b'\'')) => quote = Some(b),
            (None, b'/') if bytes.get(i + 1) == Some(&b'*') => {
                out.push_str(&style[copied..i]);
                out.push(' ');
                i = style[i + 2..].find("*/").map_or(bytes.len(), |end| i + 2 + end + 2);
                copied = i;
                continue;
            }
            (None, _) => i = unquoted_url_end(bytes, i).unwrap_or(i),
        }
        i += 1;
    }
    out.push_str(&style[copied..]);
    out
}

/// When an unquoted `url(` starts at `i`, the index of its closing `)` (or the last byte): a
/// `/*` inside it is part of the URL (css-syntax-3 "consume a url token").
fn unquoted_url_end(bytes: &[u8], i: usize) -> Option<usize> {
    let is_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'\\') || b >= 0x80;
    if !bytes.get(i..i + 4)?.eq_ignore_ascii_case(b"url(") || i > 0 && is_name(bytes[i - 1]) {
        return None;
    }
    let mut j = i + 4;
    while bytes.get(j).is_some_and(u8::is_ascii_whitespace) {
        j += 1;
    }
    if matches!(bytes.get(j), Some(b'"' | b'\'')) {
        return None;
    }
    while j < bytes.len() && bytes[j] != b')' {
        j += if bytes[j] == b'\\' { 2 } else { 1 };
    }
    Some(j.min(bytes.len() - 1))
}

/// The declarations of a `style` attribute, split on the `;` outside strings and brackets.
fn split_declarations(style: &str) -> Vec<String> {
    let style = &strip_comments(style);
    let mut out = Vec::new();
    let (mut start, mut depth, mut quote) = (0, 0usize, None);
    let mut chars = style.char_indices();
    while let Some((i, c)) = chars.next() {
        match (quote, c) {
            (Some(_), '\\') => {
                chars.next();
            }
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth = depth.saturating_sub(1),
            (None, ';') if depth == 0 => {
                out.push(&style[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&style[start..]);
    out.into_iter()
        .map(str::trim)
        .filter(|decl| !decl.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether a declaration of `name` sets `property`, itself or through `font` or `marker`.
fn sets_property(name: &str, property: &str) -> bool {
    name.eq_ignore_ascii_case(property)
        || ["font", "marker"].iter().any(|short| {
            name.eq_ignore_ascii_case(short) && property.strip_prefix(short).is_some_and(|rest| rest.starts_with('-'))
        })
}

/// The text a keyword in `content` stands for. `None` only for `none`/`normal`, which suppress
/// the box entirely. A quoted string is its own text and does not come here.
fn content_token_to_string(s: &str) -> Option<String> {
    match s {
        "none" | "normal" => None,
        // We have no quote-pair stack, so use the typographic defaults.
        "open-quote" => Some("\u{201C}".to_string()),
        "close-quote" => Some("\u{201D}".to_string()),
        "no-open-quote" | "no-close-quote" => Some(String::new()),
        _ => Some(s.to_string()),
    }
}

/// The values of every counter of a name a generated box is in the scope of, outermost first.
type CounterValues<'a> = &'a dyn Fn(&str) -> Vec<i64>;

/// `counter(name, style?)` and `counters(name, string, style?)` (css-lists-3 §4.7). A counter
/// the box is not in the scope of reads as 0: the walk created it there, with that value.
fn resolve_content_function<S: CssSystem>(name: &str, args: &[S::Value], counters: CounterValues) -> String {
    let args: Vec<&S::Value> = args.iter().filter(|arg| !arg.is_comma()).collect();
    let text = |i: usize| args.get(i).and_then(|arg| arg.as_string());
    let style = |i: usize| text(i).map_or(ListStyleType::Decimal, ListStyleType::from_name);
    let Some(counter) = text(0) else {
        return String::new();
    };
    let mut values = counters(counter);
    if values.is_empty() {
        values.push(0);
    }
    // Function names are ASCII case-insensitive; the counter's own name is not.
    if name.eq_ignore_ascii_case("counter") {
        list_marker::counter_text(&style(1), values[values.len() - 1])
    } else if name.eq_ignore_ascii_case("counters") {
        let style = style(2);
        let parts: Vec<String> = values
            .iter()
            .map(|&value| list_marker::counter_text(&style, value))
            .collect();
        parts.join(args.get(1).and_then(|arg| arg.as_quoted_string()).unwrap_or(""))
    } else {
        String::new()
    }
}

fn content_value_to_string<S: CssSystem>(v: &S::Value, counters: CounterValues) -> Option<String> {
    if let Some(text) = v.as_quoted_string() {
        return Some(text.to_string());
    }
    if let Some(s) = v.as_string() {
        return content_token_to_string(s);
    }
    if let Some((name, args)) = v.as_function() {
        return Some(resolve_content_function::<S>(name, args, counters));
    }
    if let Some(list) = v.as_list() {
        let mut out = String::new();
        for item in list {
            if let Some(part) = content_value_to_string::<S>(item, counters) {
                out.push_str(&part);
            }
        }
        return Some(out);
    }
    None
}

/// `None` => generate no box (`content: none | normal`); `Some("")` => an empty box.
fn resolve_content<S: CssSystem>(p: &S::Property, counters: CounterValues) -> Option<String> {
    // A single string or keyword.
    if let Some(text) = p.as_quoted_string() {
        return Some(text.to_string());
    }
    if let Some(s) = p.as_string() {
        return content_token_to_string(s);
    }
    // A list of tokens (strings, attr()/var() already resolved upstream, counters, quotes).
    if let Some(list) = p.as_list() {
        let mut out = String::new();
        for v in list {
            if let Some(part) = content_value_to_string::<S>(v, counters) {
                out.push_str(&part);
            }
        }
        return Some(out);
    }
    // A bare function value.
    if let Some((name, args)) = p.as_function() {
        return Some(resolve_content_function::<S>(name, args, counters));
    }
    None
}

/// Whether a `content` value generates a box: the same answer [`resolve_content`] gives,
/// without resolving the counters it reads.
fn content_generates_box<S: CssSystem>(p: &S::Property) -> bool {
    match p.as_string() {
        Some(token) => content_token_to_string(token).is_some(),
        None => p.as_quoted_string().is_some() || p.as_list().is_some() || p.as_function().is_some(),
    }
}

/// The counters `counter()` and `counters()` in a `content` value name.
fn content_counter_names<S: CssSystem>(p: &S::Property) -> Vec<Arc<str>> {
    fn named<S: CssSystem>(name: &str, args: &[S::Value], out: &mut Vec<Arc<str>>) {
        if name.eq_ignore_ascii_case("counter") || name.eq_ignore_ascii_case("counters") {
            if let Some(counter) = args.first().and_then(|arg| arg.as_string()) {
                out.push(Arc::from(counter));
            }
        }
    }
    let mut out = Vec::new();
    if let Some((name, args)) = p.as_function() {
        named::<S>(name, args, &mut out);
    }
    for v in p.as_list().unwrap_or_default() {
        if let Some((name, args)) = v.as_function() {
            named::<S>(name, args, &mut out);
        }
    }
    out
}

/// A `counter-reset`, `counter-increment` or `counter-set` value: each counter name, whether it
/// was written `reversed(name)`, and the integer after it if there is one. `none` is empty.
fn counter_entries<S: CssSystem>(p: Option<&S::Property>) -> Vec<(Arc<str>, bool, Option<i64>)> {
    let Some(p) = p else {
        return Vec::new();
    };
    let name = |text: Option<&str>, function: Option<(&str, &[S::Value])>| match (text, function) {
        (Some(name), _) if name != "none" => Some((Arc::from(name), false)),
        (_, Some((function, [inner]))) if function.eq_ignore_ascii_case("reversed") => {
            inner.as_string().map(|name| (Arc::from(name), true))
        }
        _ => None,
    };
    let Some(list) = p.as_list() else {
        return name(p.as_string(), p.as_function())
            .map(|(name, reversed)| vec![(name, reversed, None)])
            .unwrap_or_default();
    };
    let mut out: Vec<(Arc<str>, bool, Option<i64>)> = Vec::new();
    for v in list {
        if let Some(integer) = v.as_integer() {
            if let Some(last) = out.last_mut() {
                last.2 = Some(integer);
            }
        } else if let Some((name, reversed)) = name(v.as_string(), v.as_function()) {
            out.push((name, reversed, None));
        }
    }
    out
}

/// What a computed property map does to counters; `generates_box` and the rest are the
/// caller's to fill in.
fn counter_effects<S: CssSystem>(map: &S::PropertyMap) -> Effects {
    let get = |name| <_ as CssPropertyMap<S>>::get(map, name);
    let pairs = |name, default| {
        counter_entries::<S>(get(name))
            .into_iter()
            .map(|(name, _, value)| (name, value.unwrap_or(default)))
            .collect()
    };
    Effects {
        reset: counter_entries::<S>(get("counter-reset"))
            .into_iter()
            // A counter that is not reversed starts at 0 when no value is given (§4.1).
            .map(|(name, reversed, value)| (name, reversed, value.or((!reversed).then_some(0))))
            .collect(),
        increment: pairs("counter-increment", 1),
        set: pairs("counter-set", 0),
        ..Effects::default()
    }
}

// ── GosubDocumentAdapter ──────────────────────────────────────────────────────

/// A node's computed property map as held by the style cache.
type CachedStyles<C> = Arc<<<C as gosub_interface::config::HasCssSystem>::CssSystem as CssSystem>::PropertyMap>;

/// The pseudo-boxes built so far, by owner and kind; `None` means "no generated box".
type PseudoBoxes<C> = HashMap<
    (NodeId, PseudoKind),
    Option<Arc<PseudoBox<<<C as gosub_interface::config::HasCssSystem>::CssSystem as CssSystem>::PropertyMap>>>,
>;

/// Adapts any `gosub_interface::document::Document<C>` into a `PipelineDocument`.
/// Which slottables ended up in which `<slot>`, for every shadow tree in the document.
///
/// Computed once, when the adapter is built. Without scripting neither the light DOM nor the
/// shadow trees change after parsing, so an assignment can never go stale - there is no
/// invalidation to run and no `slotchange` to fire.
#[derive(Default)]
struct SlotAssignment {
    /// The slottables projected into each slot, in tree order. A slot that is absent here, or
    /// present with an empty list, renders its own children as fallback content instead.
    assigned: HashMap<NodeId, Vec<NodeId>>,
    /// The slot each projected node landed in: the inverse of `assigned`, and the flat-tree
    /// parent that style inheritance follows.
    slot_of: HashMap<NodeId, NodeId>,
}

/// Assigns each shadow host's light children to the slots of its shadow tree.
fn compute_slot_assignment<C: HasDocument>(doc: &C::Document) -> SlotAssignment {
    let mut out = SlotAssignment::default();

    let mut stack = vec![doc.root()];
    while let Some(id) = stack.pop() {
        stack.extend(doc.children(id).iter().copied());

        let Some(shadow_root) = doc.shadow_root(id) else {
            continue;
        };
        // A shadow tree can contain hosts of its own, so it joins the walk. It is not reached
        // through `children`, which is exactly what keeps shadow trees out of everything that
        // has not opted in.
        stack.push(shadow_root);
        assign_to_slots::<C>(doc, id, shadow_root, &mut out);
    }

    out
}

/// The slot-assignment algorithm for one host: find the shadow tree's slots, then hand each of
/// the host's light children to the slot that claims it.
fn assign_to_slots<C: HasDocument>(doc: &C::Document, host: NodeId, shadow_root: NodeId, out: &mut SlotAssignment) {
    // Collect slots in tree order, first of a given name winning. The walk deliberately runs
    // over the whole shadow tree: a `<slot>` sitting in a *nested* host's light DOM is still a
    // descendant of this tree, and so is still one of this tree's slots.
    let mut default_slot: Option<NodeId> = None;
    let mut named_slots: HashMap<&str, NodeId> = HashMap::new();

    let mut stack: Vec<NodeId> = doc.children(shadow_root).iter().rev().copied().collect();
    while let Some(node) = stack.pop() {
        stack.extend(doc.children(node).iter().rev().copied());

        if doc.tag_name(node) != Some("slot") {
            continue;
        }
        match doc.attribute(node, "name").unwrap_or("") {
            "" => {
                default_slot.get_or_insert(node);
            }
            name => {
                named_slots.entry(name).or_insert(node);
            }
        }
    }

    for &child in doc.children(host) {
        let slot = match doc.node_type(child) {
            // Only elements and text are slottables. An element goes to the slot named by its
            // `slot` attribute; text has no such attribute and always goes to the default
            // slot - whitespace-only runs included, which is why an unslotted-looking gap can
            // still push content around.
            GosubNodeType::ElementNode => match doc.attribute(child, "slot").unwrap_or("") {
                "" => default_slot,
                name => named_slots.get(name).copied(),
            },
            GosubNodeType::TextNode => default_slot,
            _ => None,
        };

        // No slot claimed it: the node stays in the light DOM and renders nowhere.
        let Some(slot) = slot else {
            continue;
        };
        out.assigned.entry(slot).or_default().push(child);
        out.slot_of.insert(child, slot);
    }
}

/// The nodes whose computed style was dropped since it was last asked: what may paint
/// differently now, so what a reader that keeps a fact per node (whether it is visible, say) has
/// to read again. `all` when the whole cache went, or the list grew past what is cheaper than
/// reading everything again.
#[derive(Debug, Default)]
pub struct Restyled {
    pub all: bool,
    pub nodes: Vec<NodeId>,
}

impl Restyled {
    /// Past this many, reading every node again is no dearer than looking each one up.
    const MAX_NODES: usize = 4096;

    fn note(&mut self, id: NodeId) {
        if self.all {
            return;
        }
        if self.nodes.len() == Self::MAX_NODES {
            self.everything();
        } else {
            self.nodes.push(id);
        }
    }

    fn everything(&mut self) {
        self.all = true;
        self.nodes = Vec::new();
    }
}

/// The typed style per node, and which ones were dropped since [`GosubDocumentAdapter::take_restyled`].
#[derive(Default)]
struct ComputedCache {
    styles: HashMap<NodeId, Arc<ComputedStyle>>,
    restyled: Restyled,
}

impl ComputedCache {
    fn get(&self, id: &NodeId) -> Option<&Arc<ComputedStyle>> {
        self.styles.get(id)
    }

    fn contains_key(&self, id: &NodeId) -> bool {
        self.styles.contains_key(id)
    }

    fn insert(&mut self, id: NodeId, style: Arc<ComputedStyle>) {
        self.styles.insert(id, style);
    }

    fn remove(&mut self, id: &NodeId) {
        if self.styles.remove(id).is_some() {
            self.restyled.note(*id);
        }
    }

    fn clear(&mut self) {
        self.styles.clear();
        self.restyled.everything();
    }

    fn retain(&mut self, mut keep: impl FnMut(&NodeId) -> bool) {
        let restyled = &mut self.restyled;
        self.styles.retain(|id, _| {
            let kept = keep(id);
            if !kept {
                restyled.note(*id);
            }
            kept
        });
    }
}

pub struct GosubDocumentAdapter<C>
where
    C: HasDocument,
    <C::CssSystem as CssSystem>::PropertyMap: Send + Sync,
{
    pub doc: Arc<C::Document>,
    /// What `:hover`, `:focus` and `:checked` match and the painter shows; see
    /// [`Self::set_interaction`].
    interaction: Mutex<Arc<InteractionSnapshot>>,
    /// Per-node computed-style cache (from CSS selector matching). Populated lazily.
    style_cache: Mutex<HashMap<NodeId, CachedStyles<C>>>,
    /// The typed style each node resolved to, built from `style_cache` and the parent's struct.
    /// This is what the pipeline reads; the map behind it stays for the cascade's own questions
    /// (custom-property scope, which origin won a declaration) and for `getComputedStyle`.
    computed_cache: Mutex<ComputedCache>,
    /// Materialized `::before` / `::after` / `::marker` pseudo-boxes, keyed by owner and kind.
    /// `None` means "no generated box". Populated lazily.
    #[allow(clippy::type_complexity)]
    pseudo_cache:
        Mutex<HashMap<(NodeId, PseudoKind), Option<Arc<PseudoBox<<C::CssSystem as CssSystem>::PropertyMap>>>>>,
    /// The cascaded map of each `::before` / `::after` / `::marker`, apart from the box built
    /// from it: the counter walk reads every pseudo-element's counter properties, and building
    /// the box needs the counters.
    #[allow(clippy::type_complexity)]
    pseudo_style_cache: Mutex<HashMap<(NodeId, PseudoKind), Option<CachedStyles<C>>>>,
    /// Every counter of the document, resolved in one walk the first time a box reads one.
    counters: Mutex<Option<Arc<CounterTable>>>,
    /// The pseudo-boxes whose text read a counter. Any restyle can renumber them, wherever it is.
    counter_readers: Mutex<HashSet<(NodeId, PseudoKind)>>,
    /// `parent()` resolves anonymous-wrapper parents by scanning the real parent's child
    /// list; `get_style` calls it per inherited property, which made style resolution
    /// quadratic in table size. Keyed on the (possibly synthetic) id.
    parent_cache: Mutex<HashMap<NodeId, Option<NodeId>>>,
    /// [`Self::box_siblings`]: each parent's box children, before anonymous table boxes. Dropped
    /// with `parent_cache`, for the same reason.
    box_children_cache: Mutex<HashMap<NodeId, Arc<[NodeId]>>>,
    /// [`Self::decide_white_space`] per text node: every run walk asks it for every gap.
    white_space_cache: Mutex<HashMap<NodeId, bool>>,
    /// Flat-tree slot assignment, computed up front and then never touched again.
    slots: SlotAssignment,
}

impl<C> GosubDocumentAdapter<C>
where
    C: HasDocument + Send + Sync + 'static,
    C::Document: Send + Sync,
    <C::CssSystem as CssSystem>::PropertyMap: Send + Sync,
{
    /// The nodes whose computed style was dropped since the last call (see [`Restyled`]).
    pub fn take_restyled(&self) -> Restyled {
        std::mem::take(&mut self.computed_cache.lock().restyled)
    }

    fn parent_uncached(&self, id: NodeId) -> Option<NodeId> {
        // Synthetic anonymous boxes: parent is the members' real parent when it provides the
        // right context, else the next synthetic wrapper up - located by finding the enclosing
        // run's start among the real parent's children.
        if is_anon_cell_id(u64::from(id)) {
            let first = decode_anon_box(id);
            let real_parent = self.box_parent(first)?;
            if matches!(self.display_of(real_parent), Some(Display::TableRow)) {
                return Some(real_parent);
            }
            // The enclosing anonymous row wraps the row-level run containing this cell run.
            let rmembers = self.row_run_members_for(first);
            return Some(encode_anon_row(rmembers[0]));
        }
        if is_anon_row_id(u64::from(id)) {
            let first = decode_anon_box(id);
            let real_parent = self.box_parent(first)?;
            let parent_display = self.display_of(real_parent);
            if matches!(
                parent_display,
                Some(Display::Table | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup)
            ) {
                return Some(real_parent);
            }
            // The enclosing anonymous table wraps the table-level run containing this row run.
            let start = self
                .run_start_containing(real_parent, first, |c| {
                    self.display_of(c)
                        .is_some_and(|d| needs_table_parent(&d, parent_display.as_ref()))
                })
                .unwrap_or(first);
            return Some(encode_anon_table(start));
        }
        if is_anon_table_id(u64::from(id)) {
            return self.box_parent(decode_anon_box(id));
        }
        // Members of a synthesized run report the wrapper as their parent, so the parent
        // chain matches the child lists children() hands out.
        if let Some(wrapper) = self.synthetic_parent_of(id) {
            return Some(wrapper);
        }
        self.box_parent(id)
    }

    /// The box parent of a node, before anonymous table boxes are wrapped around it.
    ///
    /// A slot or `display: contents` element spliced out of the box tree is still the style
    /// parent (`flat_parent`), but the box parent is wherever it was spliced into. The same goes
    /// for its pseudo-elements. Generated text sits in its pseudo-element.
    fn box_parent(&self, id: NodeId) -> Option<NodeId> {
        if is_pseudo_id(u64::from(id)) {
            let (owner, role) = decode_pseudo(id);
            if role_is_content(role) {
                return Some(encode_pseudo(owner, PseudoKind::of_role(role).element_role()));
            }
            if !self.is_spliced_away(owner) {
                return Some(owner);
            }
            return self.box_parent(owner);
        }
        let mut parent = self.flat_parent(id)?;
        while self.is_spliced_away(parent) {
            parent = self.flat_parent(parent)?;
        }
        Some(parent)
    }

    /// The flat-tree parent of a real node: the slot it was projected into, or the host
    /// standing in for a shadow root, or plainly its DOM parent.
    ///
    /// This is what inherited properties resolve through (`get_style` walks `parent`, not
    /// `children`), and `compute_styles` asks for it directly rather than via `parent`: the
    /// anonymous-table lookup in `parent_uncached` needs the node's own `display`, which needs
    /// its styles, which need its parent's - a cycle. An anonymous wrapper carries no styles of
    /// its own, so inheriting straight from the real parent gives the same answer.
    fn flat_parent(&self, id: NodeId) -> Option<NodeId> {
        if let Some(&slot) = self.slots.slot_of.get(&id) {
            // A projected node inherits from the slot it landed in - so it picks up the shadow
            // tree's chain, not the light DOM's, even though the DOM parent is still the host.
            return Some(slot);
        }
        let parent = self.doc.parent(id)?;
        if self.doc.node_type(parent) == GosubNodeType::ShadowRootNode {
            // The shadow root generates no box and has no styles of its own; the host stands
            // in for it, which is also where inheritance into a shadow tree comes from.
            return self.doc.shadow_host(parent);
        }
        Some(parent)
    }

    pub fn new(doc: Arc<C::Document>) -> Self {
        let slots = compute_slot_assignment::<C>(&doc);
        Self {
            doc,
            interaction: Mutex::default(),
            style_cache: Mutex::new(HashMap::new()),
            computed_cache: Mutex::default(),
            pseudo_cache: Mutex::new(HashMap::new()),
            pseudo_style_cache: Mutex::new(HashMap::new()),
            counters: Mutex::new(None),
            counter_readers: Mutex::new(HashSet::new()),
            parent_cache: Mutex::new(HashMap::new()),
            box_children_cache: Mutex::new(HashMap::new()),
            white_space_cache: Mutex::new(HashMap::new()),
            slots,
        }
    }

    /// The interaction state to style and paint with from here on. Styles already cached stay
    /// as they are: the caller invalidates the nodes whose answer changed, as for any damage.
    pub fn set_interaction(&self, interaction: InteractionSnapshot) {
        *self.interaction.lock() = Arc::new(interaction);
    }

    /// Whether `id` is a `<slot>`. There is no `slot` element in any other namespace, so the
    /// tag name settles it - as it does everywhere else in this adapter.
    fn is_slot(&self, id: NodeId) -> bool {
        self.doc.tag_name(id) == Some("slot")
    }

    /// The children of `id` in the flat tree - what actually generates boxes beneath it.
    ///
    /// Three rewrites, each of them purely local:
    ///
    ///  - a **shadow host** renders its shadow tree, so it yields the shadow root's children.
    ///    The shadow root itself is spliced out: it generates no box and carries no styles.
    ///  - a **`<slot>`** is replaced by the nodes projected into it, or by its own children as
    ///    fallback when nothing was. The user-agent sheet makes it `display: contents`, so it
    ///    generates no box - but it stays the *style* parent of what it projects, which
    ///    [`flat_parent`](Self::flat_parent) is what makes true.
    ///  - a **`display: contents`** element is replaced by its own `::before`, children and
    ///    `::after` (css-display-3 §2.5), and likewise stays their style parent.
    ///  - a **light child no slot claimed** is dropped, which is what makes unassigned content
    ///    invisible rather than merely unstyled.
    fn flat_children(&self, id: NodeId) -> Vec<NodeId> {
        // A slot the author gave a box of its own is an ordinary parent: its children are the
        // nodes projected into it.
        if self.is_slot(id) && self.slot_generates_a_box(id) {
            let mut out = Vec::new();
            self.push_slot_content(id, &mut out);
            return out;
        }

        let source = self.doc.shadow_root(id).unwrap_or(id);

        let children = self.doc.children(source);
        // The overwhelmingly common case: nothing among them to splice away, so nothing to
        // rewrite.
        if !children
            .iter()
            .any(|&child| self.is_slot(child) || self.is_spliced_contents(child))
        {
            return children.to_vec();
        }

        let mut out = Vec::with_capacity(children.len());
        for &child in children {
            self.push_flattened(child, &mut out);
        }
        out
    }

    /// The children of `id` in the flattened element tree: a host's shadow tree, a slot's
    /// assigned nodes (or its fallback content). Nothing is spliced away and no pseudo-box is
    /// built, so the counter walk can call it while a pseudo-box is waiting on the counters.
    fn element_tree_children(&self, id: NodeId) -> &[NodeId] {
        if self.is_slot(id) {
            if let Some(assigned) = self.slots.assigned.get(&id).filter(|assigned| !assigned.is_empty()) {
                return assigned;
            }
        }
        self.doc.children(self.doc.shadow_root(id).unwrap_or(id))
    }

    /// Appends `node` to the counter walk's items, or - when the box tree splices it away -
    /// what takes its place there: a `display: contents` element's `::before`, children and
    /// `::after`, a slot's content. Counters follow the boxes here, as every engine does (WPT
    /// css-lists/counter-order-display-contents). Unlike [`Self::push_flattened`] it builds no
    /// pseudo-box.
    fn push_counted(&self, node: NodeId, out: &mut Vec<Item>) {
        // A stack, not recursion: a script can nest `display: contents` elements deeper than the
        // thread's stack allows. `None` stands for a node to expand, `Some` for an item whose
        // turn has come.
        let mut work = vec![(node, None)];
        while let Some((node, item)) = work.pop() {
            if let Some(item) = item {
                out.push(item);
                continue;
            }
            if self.doc.node_type(node) != GosubNodeType::ElementNode {
                continue;
            }
            if !self.is_spliced_away(node) {
                out.push(Item::Element(node));
                continue;
            }
            let contents = self.is_spliced_contents(node);
            if contents {
                out.push(Item::Pseudo(node, PseudoKind::Before));
                work.push((node, Some(Item::Pseudo(node, PseudoKind::After))));
            }
            work.extend(
                self.element_tree_children(node)
                    .iter()
                    .rev()
                    .map(|&child| (child, None)),
            );
        }
    }

    /// Whether a `<slot>` keeps a box of its own instead of being spliced away.
    ///
    /// The user-agent sheet gives every slot `display: contents`; an author can give it a box
    /// back. With no `display` at all (no user-agent sheet) it stays transparent too.
    fn slot_generates_a_box(&self, slot: NodeId) -> bool {
        !matches!(self.display_of(slot), None | Some(Display::Contents))
    }

    /// Whether `id` is an element whose `display: contents` this adapter splices away: it
    /// generates no box, and its `::before`, children and `::after` take its place.
    ///
    /// A slot is answered by [`slot_generates_a_box`](Self::slot_generates_a_box) instead.
    fn is_spliced_contents(&self, id: NodeId) -> bool {
        let raw = u64::from(id);
        if is_pseudo_id(raw) || is_anon_box_id(raw) || self.doc.node_type(id) != GosubNodeType::ElementNode {
            return false;
        }
        !self.is_slot(id) && self.display_of(id) == Some(Display::Contents)
    }

    /// Whether `id` was spliced out of the box tree: a slot without a box of its own, or a
    /// `display: contents` element.
    fn is_spliced_away(&self, id: NodeId) -> bool {
        (self.is_slot(id) && !self.slot_generates_a_box(id)) || self.is_spliced_contents(id)
    }

    /// The box children of a real element, before any anonymous table box is wrapped around
    /// them: `::marker`, `::before`, the flat-tree children, `::after`.
    fn box_children(&self, id: NodeId) -> Vec<NodeId> {
        if is_pseudo_id(u64::from(id)) {
            return self.generated_children(id);
        }
        let mut out = Vec::new();
        // The marker comes before `::before` (css-pseudo-4 §3.1), `::after` is the last child.
        for kind in [PseudoKind::Marker, PseudoKind::Before] {
            if self.pseudo_box(id, kind).is_some() {
                out.push(encode_pseudo(id, kind.element_role()));
            }
        }
        out.extend(self.flat_children(id));
        if self.pseudo_box(id, PseudoKind::After).is_some() {
            out.push(encode_pseudo(id, ROLE_AFTER_ELEM));
        }
        out
    }

    /// The children of a pseudo-element: its generated text, if any. Generated text is a leaf.
    /// A marker with an image holds both what it shows with the image - the image and a space
    /// (css-lists-3 §3.2) - and the text it shows without; only the layouter knows whether the
    /// image has loaded, so it keeps one of the two.
    fn generated_children(&self, id: NodeId) -> Vec<NodeId> {
        let (owner, role) = decode_pseudo(id);
        if role_is_content(role) {
            return Vec::new();
        }
        let kind = PseudoKind::of_role(role);
        let Some(pb) = self.pseudo_box(owner, kind) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if pb.image.is_some() {
            out.push(encode_pseudo(owner, ROLE_MARKER_IMAGE));
            out.push(encode_pseudo(owner, ROLE_MARKER_SPACE));
        }
        if pb.text.is_some() {
            out.push(encode_pseudo(owner, kind.text_role()));
        }
        out
    }

    /// Appends `node` to `out`, or - when it is a slot that generates no box, or a
    /// `display: contents` element - whatever stands in its place.
    ///
    /// The expansion goes on through what a slot projects, which can be another slot: a `<slot>` in
    /// the light DOM of a nested host is a slottable of the inner tree *and* a slot of the
    /// outer one, so content flows through both. It always terminates - projection steps move
    /// strictly outwards through the host nesting, fallback steps strictly down the tree.
    fn push_flattened(&self, node: NodeId, out: &mut Vec<NodeId>) {
        // A stack, not recursion: a script can nest `display: contents` elements and slots
        // deeper than the thread's stack allows. `None` stands for a node to expand, `Some` for
        // a box whose turn has come.
        let mut work = vec![(node, None)];
        while let Some((node, boxed)) = work.pop() {
            if let Some(boxed) = boxed {
                out.push(boxed);
                continue;
            }
            if self.is_spliced_contents(node) {
                // Its box children, as `box_children` has them, a `contents` among them spliced
                // in turn. It is no slot, so `flat_children` would take its children as they are.
                for kind in [PseudoKind::Marker, PseudoKind::Before] {
                    if self.pseudo_box(node, kind).is_some() {
                        out.push(encode_pseudo(node, kind.element_role()));
                    }
                }
                if self.pseudo_box(node, PseudoKind::After).is_some() {
                    work.push((node, Some(encode_pseudo(node, ROLE_AFTER_ELEM))));
                }
                let source = self.doc.shadow_root(node).unwrap_or(node);
                work.extend(self.doc.children(source).iter().rev().map(|&child| (child, None)));
                continue;
            }
            if !self.is_slot(node) || self.slot_generates_a_box(node) {
                out.push(node);
                continue;
            }
            work.extend(self.slot_content(node).iter().rev().map(|&n| (n, None)));
        }
    }

    /// Appends what a slot projects: the nodes assigned to it, or - when nothing was assigned -
    /// its own children, which are the slot's fallback content.
    fn push_slot_content(&self, slot: NodeId, out: &mut Vec<NodeId>) {
        for &n in self.slot_content(slot) {
            self.push_flattened(n, out);
        }
    }

    /// What a slot projects, before any of it is flattened.
    fn slot_content(&self, slot: NodeId) -> &[NodeId] {
        match self.slots.assigned.get(&slot) {
            Some(assigned) if !assigned.is_empty() => assigned,
            _ => self.doc.children(slot),
        }
    }

    /// `None` if no rule generates one. Computed and cached on first access.
    fn pseudo_box(
        &self,
        owner: NodeId,
        kind: PseudoKind,
    ) -> Option<Arc<PseudoBox<<C::CssSystem as CssSystem>::PropertyMap>>> {
        if let Some(cached) = self.pseudo_cache.lock().get(&(owner, kind)) {
            return cached.clone();
        }

        let result = self.compute_pseudo_box(owner, kind);
        self.pseudo_cache.lock().insert((owner, kind), result.clone());
        result
    }

    fn compute_pseudo_box(
        &self,
        owner: NodeId,
        kind: PseudoKind,
    ) -> Option<Arc<PseudoBox<<C::CssSystem as CssSystem>::PropertyMap>>> {
        let styles = self.pseudo_styles(owner, kind)?;
        let content_prop = <_ as CssPropertyMap<C::CssSystem>>::get(&*styles, "content");

        let read = Cell::new(false);
        let table = std::cell::OnceCell::new();
        let counters = |name: &str| {
            read.set(true);
            table.get_or_init(|| self.counter_table()).values(owner, kind, name)
        };
        let text = if kind == PseudoKind::Marker {
            self.marker_content::<C::CssSystem>(owner, content_prop, &counters)
        } else {
            // Resolve `content` into generated text. `none`/`normal` means no box at all.
            content_prop.and_then(|content| resolve_content::<C::CssSystem>(content, &counters))
        };
        if read.get() {
            self.counter_readers.lock().insert((owner, kind));
        }
        let image = if kind == PseudoKind::Marker {
            self.marker_image_url::<C::CssSystem>(owner, content_prop)
        } else {
            None
        };
        if text.is_none() && image.is_none() {
            return None;
        }

        // `content: ""` (and any all-empty result) generates a box but no text child.
        let text = text.filter(|text| !text.is_empty());

        Some(Arc::new(PseudoBox { styles, text, image }))
    }

    /// The cascaded properties of a pseudo-element, computed; `None` when it has none, which
    /// for `::before` and `::after` means no rule targets it. Cached.
    fn pseudo_styles(&self, owner: NodeId, kind: PseudoKind) -> Option<CachedStyles<C>> {
        if let Some(cached) = self.pseudo_style_cache.lock().get(&(owner, kind)) {
            return cached.clone();
        }
        let result = self.compute_pseudo_styles(owner, kind);
        self.pseudo_style_cache.lock().insert((owner, kind), result.clone());
        result
    }

    fn compute_pseudo_styles(&self, owner: NodeId, kind: PseudoKind) -> Option<CachedStyles<C>> {
        // Pseudo-elements only hang off real elements.
        if self.doc.node_type(owner) != GosubNodeType::ElementNode {
            return None;
        }
        // Only a list item has a marker; asking first keeps every other element from matching
        // `::marker` rules at all.
        if kind == PseudoKind::Marker && !self.cached_computed_style(owner).box_group.list_item {
            return None;
        }
        let sheets = self.doc.stylesheets();
        let owner_styles = self.cached_styles(owner);
        let ix = Arc::clone(&self.interaction.lock());
        let mut prop_map = C::CssSystem::pseudo_properties_from_node::<C>(
            &*self.doc,
            &ix,
            owner,
            sheets,
            kind.name(),
            Some(&owner_styles),
        )?;
        for (_, prop) in prop_map.iter_mut() {
            prop.compute_value();
        }
        Some(Arc::new(prop_map))
    }

    /// What a list item's marker says: the `::marker`'s own `content` when it has one, else its
    /// `list-style-type` applied to the item's `list-item` counter. `None` when there is no
    /// marker to show.
    fn marker_content<S: CssSystem>(
        &self,
        owner: NodeId,
        content: Option<&S::Property>,
        counters: CounterValues,
    ) -> Option<String> {
        if let Some(content) = content {
            match content.as_string() {
                Some("none") => return None,
                Some("normal") => {}
                _ => return resolve_content::<S>(content, counters),
            }
        }
        let style = self.cached_computed_style(owner);
        let list_style_type = &style.inherited.list_style_type;
        // A bullet needs no number; asking for one would resolve every counter in the document
        // and make the marker one more box any restyle throws away.
        let value = if list_marker::reads_value(list_style_type) {
            counters(counters::LIST_ITEM).last().copied().unwrap_or(0)
        } else {
            0
        };
        list_marker::marker_text(list_style_type, value)
    }

    /// The marker image of a list item's marker: its `list-style-image`, which only a marker
    /// whose `content` is `normal` shows (css-lists-3 §3.3).
    fn marker_image_url<S: CssSystem>(&self, owner: NodeId, content: Option<&S::Property>) -> Option<Arc<str>> {
        if content.is_some_and(|content| content.as_string() != Some("normal")) {
            return None;
        }
        self.cached_computed_style(owner).inherited.list_style_image.clone()
    }

    /// Whether the document's counters have been resolved since the last restyle.
    #[cfg(test)]
    pub(crate) fn counters_resolved(&self) -> bool {
        self.counters.lock().is_some()
    }

    /// The document's counters, resolved on first use.
    fn counter_table(&self) -> Arc<CounterTable> {
        if let Some(table) = self.counters.lock().as_ref() {
            return table.clone();
        }
        // Not held during the walk: it reads styles, which take their own locks.
        let table = Arc::new(counters::resolve(self, self.doc.root()));
        self.counters.lock().get_or_insert(table).clone()
    }

    /// Forget the counters, and every pseudo-box whose text was made from them.
    fn drop_counters(&self, pseudo_cache: &mut PseudoBoxes<C>) {
        *self.counters.lock() = None;
        for key in self.counter_readers.lock().drain() {
            pseudo_cache.remove(&key);
        }
    }

    /// Drop every cached style below `id` (not `id` itself), pseudo-boxes included.
    fn invalidate_subtree(&self, id: NodeId) {
        let mut cache = self.style_cache.lock();
        let mut computed_cache = self.computed_cache.lock();
        let mut pseudo_cache = self.pseudo_cache.lock();
        let mut pseudo_style_cache = self.pseudo_style_cache.lock();
        // A restyled element can change any counter after it in the document.
        self.drop_counters(&mut pseudo_cache);
        let mut stack: Vec<NodeId> = self.doc.children(id).to_vec();
        while let Some(node) = stack.pop() {
            cache.remove(&node);
            computed_cache.remove(&node);
            for role in ALL_ROLES {
                computed_cache.remove(&encode_pseudo(node, role));
            }
            for kind in PseudoKind::ALL {
                pseudo_cache.remove(&(node, kind));
                pseudo_style_cache.remove(&(node, kind));
            }
            stack.extend_from_slice(self.doc.children(node));
        }
    }

    fn cached_styles(&self, id: NodeId) -> Arc<<C::CssSystem as CssSystem>::PropertyMap> {
        {
            if let Some(arc) = self.style_cache.lock().get(&id) {
                return arc.clone();
            }
        }
        self.warm_ancestors(id);
        let arc = Arc::new(self.compute_styles(id));
        self.style_cache.lock().insert(id, arc.clone());
        arc
    }

    /// Resolve the uncached element ancestors of `id` outermost first, so resolving `id` itself
    /// only reaches one level up. Both caches are filled from the parent's entry, and on a cold
    /// cache that recursed once per ancestor: a page nesting thousands of elements deep
    /// overflowed the stack.
    fn warm_ancestors(&self, id: NodeId) {
        let raw = u64::from(id);
        if is_pseudo_id(raw) || is_anon_box_id(raw) {
            return;
        }
        let mut chain = Vec::new();
        let mut cur = self.flat_parent(id);
        while let Some(parent) = cur.filter(|&p| self.doc.node_type(p) == GosubNodeType::ElementNode) {
            if self.style_cache.lock().contains_key(&parent) && self.computed_cache.lock().contains_key(&parent) {
                break;
            }
            chain.push(parent);
            cur = self.flat_parent(parent);
        }
        for parent in chain.into_iter().rev() {
            self.cached_computed_style(parent);
        }
    }

    /// The typed style of `id`, computed on first use and kept.
    fn cached_computed_style(&self, id: NodeId) -> Arc<ComputedStyle> {
        {
            if let Some(style) = self.computed_cache.lock().get(&id) {
                return style.clone();
            }
        }
        self.warm_ancestors(id);
        let style = Arc::new(self.build_computed_style(id));
        self.computed_cache.lock().insert(id, style.clone());
        style
    }

    /// The [`SVG_PROPERTIES`] `id`'s own cascade declared, after its `style` attribute. Only what
    /// it declared: an inherited value written out would stop a `<use>` from passing down its own.
    /// `skip` stays out, also from the `style` attribute. `None` when nothing changes.
    fn svg_style(&self, id: NodeId, skip: &[&'static str]) -> Option<String> {
        let map = self.cached_styles(id);
        let mut current = None;
        let mut names = skip.to_vec();
        let mut declared = Vec::new();
        for &name in SVG_PROPERTIES {
            let Some(value) = map.get(name).filter(|_| !skip.contains(&name)) else {
                continue;
            };
            let current = *current.get_or_insert_with(|| self.cached_computed_style(id).inherited.color);
            if let Some(value) = svg_value::<C::CssSystem>(name, value, current) {
                names.push(name);
                declared.push(format!("{name}: {value}"));
            }
        }
        // The cascade has already weighed the element's own `style`; it stays for what the list
        // leaves out. What the list covers goes, as the decoder keeps an `!important` over a later
        // copy, and so do custom properties: the decoder stops at the first name it cannot parse.
        let own = split_declarations(self.doc.attribute(id, "style").unwrap_or_default());
        let kept: Vec<&String> = own
            .iter()
            .filter(|decl| {
                let name = decl.split(':').next().unwrap_or_default().trim();
                !name.starts_with("--") && !names.iter().any(|property| sets_property(name, property))
            })
            .collect();
        if declared.is_empty() && kept.len() == own.len() {
            return None;
        }
        declared.extend(kept.into_iter().cloned());
        Some(declared.join("; "))
    }

    /// The typed style of the node the inherited values come from: the flat-tree parent when it
    /// is an element, and nothing above the root.
    fn inherited_from(&self, id: NodeId) -> Option<Arc<ComputedStyle>> {
        self.flat_parent(id)
            .filter(|&parent| self.doc.node_type(parent) == GosubNodeType::ElementNode)
            .map(|parent| self.cached_computed_style(parent))
    }

    fn build_computed_style(&self, id: NodeId) -> ComputedStyle {
        let raw = u64::from(id);

        // An anonymous table box IS its display and has nothing else of its own; everything
        // that inherits comes from its box parent (css-display-3 §1), which is not a
        // `display: contents` element it was generated inside.
        if let Some(display) = anon_box_display(raw) {
            let parent = self
                .box_parent(decode_anon_box(id))
                .map(|parent| self.cached_computed_style(parent));
            let mut style = ComputedStyle::inherit_from(parent.as_deref());
            style.box_mut().display = display;
            style.declared.set(Prop::Display);
            return style;
        }

        if is_pseudo_id(raw) {
            let (owner, role) = decode_pseudo(id);
            let kind = PseudoKind::of_role(role);
            if role_is_content(role) {
                // Generated text has no style of its own; it inherits from the pseudo-element
                // that generated it, exactly as a real text node does from its element. So does
                // a marker's image, which is an anonymous box.
                let parent = self.cached_computed_style(encode_pseudo(owner, kind.element_role()));
                return ComputedStyle::inherit_from(Some(&parent));
            }
            let owner_style = self.cached_computed_style(owner);
            let mut style = match self.pseudo_box(owner, kind) {
                Some(pseudo) => pseudo.styles.computed_style(Some(&owner_style)),
                None => ComputedStyle::inherit_from(Some(&owner_style)),
            };
            // A marker is an inline box whatever `display` says: css-pseudo-4 §3.1.1 leaves
            // `::marker` only the font, colour, text and `content` properties.
            if kind == PseudoKind::Marker && style.box_group.display != Display::Inline {
                style.box_mut().display = Display::Inline;
            }
            return style;
        }

        let parent = self.inherited_from(id);
        let map = self.cached_styles(id);
        let mut style = map.computed_style(parent.as_deref());
        if style.box_group.display == Display::Contents {
            if let Some(display) = self.contents_computes_to(id) {
                style.box_mut().display = display;
            }
        }
        // A replaced element cannot be a table part: a layout-internal display has a used value
        // of `inline`, and the anonymous table boxes are built around it as such (css-display-3
        // §2.4). getComputedStyle reads the cascaded map and still reports the declared value.
        if needs_table_parent(&style.box_group.display, Some(&Display::Block))
            && self.doc.tag_name(id).is_some_and(is_replaced_tag)
        {
            style.box_mut().display = Display::Inline;
        }
        style
    }

    /// What `display: contents` computes to on this element, where it cannot mean "no box"; the
    /// rule is [`Display::contents_computes_to`].
    fn contents_computes_to(&self, id: NodeId) -> Option<Display> {
        let is_root = self
            .doc
            .parent(id)
            .is_none_or(|parent| self.doc.node_type(parent) == GosubNodeType::DocumentNode);
        let tag = self.doc.tag_name(id).unwrap_or("");
        Display::contents_computes_to(tag, is_root)
    }

    /// The cascaded property map of `id`.
    ///
    /// The `style` attribute is not read here: the cascade already ranks it at inline
    /// specificity, through the real CSS parser, so a second hand-written parser on top of it
    /// could only disagree with the first.
    fn compute_styles(&self, id: NodeId) -> <C::CssSystem as CssSystem>::PropertyMap {
        // CSS selectors cannot target text nodes - only elements.
        if self.doc.node_type(id) == GosubNodeType::TextNode {
            return Default::default();
        }
        let sheets = self.doc.stylesheets();
        // Styles resolve top-down: the parent's map carries the inherited custom properties.
        // The *flat*-tree parent, so a slotted node picks them up from the slot it was
        // projected into rather than from its light-DOM host. Not `parent`: that one also
        // resolves anonymous table wrappers, which needs this node's styles first.
        let parent_styles = self
            .flat_parent(id)
            .filter(|&p| self.doc.node_type(p) == GosubNodeType::ElementNode)
            .map(|p| self.cached_styles(p));
        let ix = Arc::clone(&self.interaction.lock());
        let mut prop_map =
            C::CssSystem::properties_from_node::<C>(&*self.doc, &ix, id, sheets, parent_styles.as_deref())
                .unwrap_or_default();
        for (_, prop) in prop_map.iter_mut() {
            prop.compute_value();
        }
        prop_map
    }

    // ── Anonymous table synthesis ─────────────────────────────────────────────

    /// The node's computed `display`, if the cascade assigned one.
    fn display_of(&self, id: NodeId) -> Option<Display> {
        let style = self.cached_computed_style(id);
        if !style.has(Prop::Display) {
            return None;
        }
        // Inline-table differs from table only in OUTER display (how it participates in
        // its parent's formatting context); every display_of consumer asks about table
        // structure, so normalize here and keep the inline-ness at the Node level.
        Some(match style.box_group.display {
            Display::InlineTable => Display::Table,
            display => display,
        })
    }

    /// Children skipped silently when collecting anonymous runs: white space the table fixup
    /// removes (see [`Self::decide_white_space`]), comments/doctypes, and `display: none`
    /// children (none of them generate a box).
    fn run_skippable(&self, id: NodeId) -> bool {
        if self.generates_no_box(id) {
            return true;
        }
        if !self.is_white_space(id) {
            return false;
        }
        if let Some(&removed) = self.white_space_cache.lock().get(&id) {
            return removed;
        }
        // Not cached yet: decide all white space among the same siblings at once.
        if let Some(parent) = self.box_parent(id) {
            self.decide_white_space(parent);
        }
        self.white_space_cache.lock().get(&id).copied().unwrap_or(true)
    }

    /// Comments, doctypes and `display: none` elements and pseudo-elements: they generate no box
    /// anywhere.
    fn generates_no_box(&self, id: NodeId) -> bool {
        let raw = u64::from(id);
        if is_anon_box_id(raw) {
            return false;
        }
        if is_pseudo_id(raw) {
            return !role_is_content(decode_pseudo(id).1) && matches!(self.display_of(id), Some(Display::None));
        }
        match self.doc.node_type(id) {
            GosubNodeType::CommentNode | GosubNodeType::DocTypeNode => true,
            GosubNodeType::ElementNode => matches!(self.display_of(id), Some(Display::None)),
            _ => false,
        }
    }

    /// Whether `id` is a text node with nothing but white space in it. Not `trim`: an `&nbsp;`
    /// is content, not white space.
    fn is_white_space(&self, id: NodeId) -> bool {
        let raw = u64::from(id);
        let all_white = |t: &str| t.chars().all(|c| c.is_ascii_whitespace());
        if is_anon_box_id(raw) {
            return false;
        }
        if is_pseudo_id(raw) {
            // Generated text, as a pseudo-element with a table display holds it.
            let (owner, role) = decode_pseudo(id);
            let kind = PseudoKind::of_role(role);
            return role == kind.text_role()
                && self
                    .pseudo_box(owner, kind)
                    .is_some_and(|pb| pb.text.as_deref().is_some_and(all_white));
        }
        self.doc.node_type(id) == GosubNodeType::TextNode && self.doc.text_value(id).is_some_and(all_white)
    }

    /// Decides, for every white space text among the box children of `parent`, whether the table
    /// fixup removes it (css-tables-3 §2.2.1, "remove irrelevant boxes"), and caches the answer.
    /// It goes when it sits between two table-internal boxes or captions, or is the first or last
    /// child of a table, row group or row and its one neighbour is one. Elsewhere it is inline
    /// content, and in a table part it goes into the anonymous cell with the content next to it.
    ///
    /// That holds for `white-space: pre` too (WPT CSS2 table-anonymous-objects-211). Outside a
    /// table part, white space that collapses is no run member either way: an anonymous table only
    /// takes table-internal boxes, and a cell's own content is not its business.
    fn decide_white_space(&self, parent: NodeId) {
        let siblings = self.box_siblings(parent);
        let tabular = matches!(
            self.display_of(parent),
            Some(
                Display::Table
                    | Display::TableRow
                    | Display::TableRowGroup
                    | Display::TableHeaderGroup
                    | Display::TableFooterGroup
            )
        );
        let table_part = |s: NodeId| {
            self.display_of(s)
                .is_some_and(|d| needs_table_parent(&d, Some(&Display::Block)))
        };
        // The nearest box on either side of each child; other white space and boxless nodes in
        // between do not count, they are removed or merged into this one.
        let is_box: Vec<bool> = siblings
            .iter()
            .map(|&s| !self.generates_no_box(s) && !self.is_white_space(s))
            .collect();
        let mut after = vec![None; siblings.len()];
        let mut next = None;
        for i in (0..siblings.len()).rev() {
            after[i] = next;
            if is_box[i] {
                next = Some(siblings[i]);
            }
        }

        let mut decided = Vec::new();
        let mut before = None;
        for (i, &s) in siblings.iter().enumerate() {
            if is_box[i] {
                before = Some(s);
                continue;
            }
            if !self.is_white_space(s) {
                continue;
            }
            let removed = if tabular || self.preserves_white_space(s) {
                before.is_none_or(table_part)
                    && after[i].is_none_or(table_part)
                    && (tabular || (before.is_some() && after[i].is_some()))
            } else {
                true
            };
            decided.push((s, removed));
        }
        self.white_space_cache.lock().extend(decided);
    }

    /// Whether `white-space` keeps the spaces of this text. Resolved over the RAW DOM parent
    /// chain: `get_style` routes through `parent()`, whose synthetic-wrapper resolution calls
    /// back into `run_skippable` - a cycle.
    fn preserves_white_space(&self, id: NodeId) -> bool {
        // Generated text takes its style from its pseudo-element, with no `parent()` involved.
        if is_pseudo_id(u64::from(id)) {
            return self.cached_computed_style(id).inherited.white_space.preserves_spaces();
        }
        let mut cur = self.doc.parent(id);
        while let Some(p) = cur {
            let style = self.cached_computed_style(p);
            if style.has(Prop::WhiteSpace) {
                return style.inherited.white_space.preserves_spaces();
            }
            cur = self.doc.parent(p);
        }
        false
    }

    /// [`Self::box_children`] of `parent`, kept until the next restyle: the run code asks for the
    /// same list once per child.
    fn box_siblings(&self, parent: NodeId) -> Arc<[NodeId]> {
        if let Some(cached) = self.box_children_cache.lock().get(&parent) {
            return Arc::clone(cached);
        }
        let siblings: Arc<[NodeId]> = self.box_children(parent).into();
        self.box_children_cache.lock().insert(parent, Arc::clone(&siblings));
        siblings
    }

    /// Is `id` an improper child of a row container with display `parent_display`
    /// (a table or row group), i.e. must it be wrapped in an anonymous row?
    fn needy_for_row(&self, id: NodeId, parent_display: &Display) -> bool {
        if self.run_skippable(id) {
            return false;
        }
        let d = self.display_of(id);
        match parent_display {
            Display::Table => !proper_table_child(d.as_ref()),
            // Row groups: only rows are proper.
            _ => !matches!(d, Some(Display::TableRow)),
        }
    }

    /// Is `id` an improper (non-cell) child of a row, i.e. must it be wrapped in an
    /// anonymous cell?
    fn needy_for_cell(&self, id: NodeId) -> bool {
        !self.run_skippable(id) && !matches!(self.display_of(id), Some(Display::TableCell))
    }

    /// Generic run-collapser: replace each run of consecutive `needy` children with one
    /// synthetic id (`encode` of the first member). Skippable children (whitespace text,
    /// comments, display:none) BETWEEN run members are absorbed into the run and dropped.
    fn collapse_runs(
        &self,
        kids: Vec<NodeId>,
        needy: impl Fn(NodeId) -> bool,
        encode: fn(NodeId) -> NodeId,
    ) -> Vec<NodeId> {
        if !kids.iter().any(|&k| needy(k)) {
            return kids;
        }
        let mut out = Vec::with_capacity(kids.len());
        let mut i = 0;
        while i < kids.len() {
            if !needy(kids[i]) {
                out.push(kids[i]);
                i += 1;
                continue;
            }
            out.push(encode(kids[i]));
            i += 1;
            loop {
                let mut j = i;
                while j < kids.len() && self.run_skippable(kids[j]) {
                    j += 1;
                }
                if j < kids.len() && needy(kids[j]) {
                    i = j + 1;
                } else {
                    break;
                }
            }
        }
        out
    }

    /// The real members of a synthetic run: the needy box siblings starting at `first`
    /// (interior skippable children are dropped).
    fn run_members(&self, first: NodeId, needy: impl Fn(NodeId) -> bool) -> Vec<NodeId> {
        let mut members = vec![first];
        let Some(parent) = self.box_parent(first) else {
            return members;
        };
        let kids = self.box_siblings(parent);
        let Some(pos) = kids.iter().position(|&k| k == first) else {
            return members;
        };
        let mut i = pos + 1;
        loop {
            let mut j = i;
            while j < kids.len() && self.run_skippable(kids[j]) {
                j += 1;
            }
            if j < kids.len() && needy(kids[j]) {
                members.push(kids[j]);
                i = j + 1;
            } else {
                break;
            }
        }
        members
    }

    /// First member of the run (per `needy`) among `parent`'s box children that contains
    /// `member`, mirroring `collapse_runs`' grouping.
    fn run_start_containing(&self, parent: NodeId, member: NodeId, needy: impl Fn(NodeId) -> bool) -> Option<NodeId> {
        let kids = self.box_siblings(parent);
        let mut i = 0;
        while i < kids.len() {
            if !needy(kids[i]) {
                i += 1;
                continue;
            }
            let start = kids[i];
            let mut hit = kids[i] == member;
            i += 1;
            loop {
                let mut j = i;
                while j < kids.len() && self.run_skippable(kids[j]) {
                    j += 1;
                }
                if j < kids.len() && needy(kids[j]) {
                    hit |= kids[j] == member;
                    i = j + 1;
                } else {
                    break;
                }
            }
            if hit {
                return Some(start);
            }
        }
        None
    }

    /// Collapse each run of table-internal children lacking a table parent into one
    /// anonymous-table id (CSS 2.1 §17.2.1 "generate missing parents").
    fn wrap_anon_table_runs(&self, parent_display: Option<&Display>, kids: Vec<NodeId>) -> Vec<NodeId> {
        // A parent that itself provides table context never wraps a table: the anonymous
        // row/cell wrappers below own the interior of a table.
        if matches!(
            parent_display,
            Some(
                Display::Table
                    | Display::TableRow
                    | Display::TableRowGroup
                    | Display::TableHeaderGroup
                    | Display::TableFooterGroup
                    | Display::TableColumnGroup
            )
        ) {
            return kids;
        }
        self.collapse_runs(
            kids,
            |id| {
                self.display_of(id)
                    .is_some_and(|d| needs_table_parent(&d, parent_display))
            },
            encode_anon_table,
        )
    }

    /// Collapse each run of improper children of a table / row group into one
    /// anonymous-row id.
    fn wrap_anon_row_runs(&self, parent_display: Option<&Display>, kids: Vec<NodeId>) -> Vec<NodeId> {
        let Some(pd) = parent_display else { return kids };
        if !matches!(
            pd,
            Display::Table | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup
        ) {
            return kids;
        }
        self.collapse_runs(kids, |id| self.needy_for_row(id, pd), encode_anon_row)
    }

    /// Collapse each run of non-cell children of a (real or anonymous) row into one
    /// anonymous-cell id.
    fn wrap_anon_cell_runs(&self, parent_display: Option<&Display>, kids: Vec<NodeId>) -> Vec<NodeId> {
        if !matches!(parent_display, Some(Display::TableRow)) {
            return kids;
        }
        self.collapse_runs(kids, |id| self.needy_for_cell(id), encode_anon_cell)
    }

    /// Start of the maximal sub-run of consecutive `pred` members containing `id`.
    fn sub_run_start(&self, members: &[NodeId], id: NodeId, pred: impl Fn(NodeId) -> bool) -> NodeId {
        let Some(mut i) = members.iter().position(|&m| m == id) else {
            return id;
        };
        while i > 0 && pred(members[i - 1]) {
            i -= 1;
        }
        members[i]
    }

    /// The synthetic wrapper `children()` places `id` under, if any. Run members' parent
    /// chain must route through the anonymous boxes, or sibling walks (whitespace
    /// collapsing, vertical-align resolution) diverge from the tree children() produces.
    fn synthetic_parent_of(&self, id: NodeId) -> Option<NodeId> {
        let raw = u64::from(id);
        if is_anon_box_id(raw) || (!is_pseudo_id(raw) && self.is_spliced_away(id)) {
            return None;
        }
        let parent = self.box_parent(id)?;
        let parent_display = self.display_of(parent);
        let d = self.display_of(id);

        // Inside a real row: non-cell children live in an anonymous cell.
        if matches!(parent_display, Some(Display::TableRow)) {
            if matches!(d, Some(Display::TableCell)) || self.run_skippable(id) {
                return None;
            }
            let start = self.run_start_containing(parent, id, |c| self.needy_for_cell(c))?;
            return Some(encode_anon_cell(start));
        }

        // Inside a real table / row group: improper children live in an anonymous row,
        // and non-cells among them one level deeper in an anonymous cell.
        if matches!(
            parent_display,
            Some(Display::Table | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup)
        ) {
            let pd = parent_display.unwrap_or(Display::Table);
            if !self.needy_for_row(id, &pd) {
                return None;
            }
            let rstart = self.run_start_containing(parent, id, |c| self.needy_for_row(c, &pd))?;
            if matches!(d, Some(Display::TableCell)) {
                return Some(encode_anon_row(rstart));
            }
            let rmembers = self.anon_box_members(encode_anon_row(rstart));
            let cstart = self.sub_run_start(&rmembers, id, |c| self.needy_for_cell(c));
            return Some(encode_anon_cell(cstart));
        }

        // No table context at all: table-internal children live inside an anonymous table.
        let table_needy = |c: NodeId| {
            self.display_of(c)
                .is_some_and(|dd| needs_table_parent(&dd, parent_display.as_ref()))
        };
        if !table_needy(id) {
            return None;
        }
        let tstart = self.run_start_containing(parent, id, table_needy)?;
        if proper_table_child(d.as_ref()) {
            return Some(encode_anon_table(tstart));
        }
        let tmembers = self.anon_box_members(encode_anon_table(tstart));
        let rstart = self.sub_run_start(&tmembers, id, |c| self.needy_for_row(c, &Display::Table));
        if matches!(d, Some(Display::TableCell)) {
            return Some(encode_anon_row(rstart));
        }
        let rmembers = self.anon_box_members(encode_anon_row(rstart));
        let cstart = self.sub_run_start(&rmembers, id, |c| self.needy_for_cell(c));
        Some(encode_anon_cell(cstart))
    }

    /// The prefix of `members` starting at `first` for which `pred` holds contiguously.
    fn members_sub_run(&self, members: &[NodeId], first: NodeId, pred: impl Fn(NodeId) -> bool) -> Vec<NodeId> {
        let Some(i) = members.iter().position(|&m| m == first) else {
            return vec![first];
        };
        let mut out = vec![first];
        for &m in &members[i + 1..] {
            if pred(m) {
                out.push(m);
            } else {
                break;
            }
        }
        out
    }

    /// Members of the row-level run containing `id`. In a real table/row-group the run is
    /// collected over the raw siblings; inside an anonymous table it is BOUNDED by the
    /// table's own member run - the broad "improper child" predicate must never leak past
    /// the anonymous table and absorb ordinary siblings (`a <cell/><cell/> d`).
    fn row_run_members_for(&self, id: NodeId) -> Vec<NodeId> {
        let Some(parent) = self.box_parent(id) else {
            return vec![id];
        };
        let parent_display = self.display_of(parent);
        if matches!(
            parent_display,
            Some(Display::Table | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup)
        ) {
            let pd = parent_display.unwrap_or(Display::Table);
            let rstart = self
                .run_start_containing(parent, id, |c| self.needy_for_row(c, &pd))
                .unwrap_or(id);
            return self.run_members(rstart, |c| self.needy_for_row(c, &pd));
        }
        let table_needy = |c: NodeId| {
            self.display_of(c)
                .is_some_and(|d| needs_table_parent(&d, parent_display.as_ref()))
        };
        let tstart = self.run_start_containing(parent, id, table_needy).unwrap_or(id);
        let tmembers = self.run_members(tstart, table_needy);
        let rstart = self.sub_run_start(&tmembers, id, |c| self.needy_for_row(c, &Display::Table));
        self.members_sub_run(&tmembers, rstart, |c| self.needy_for_row(c, &Display::Table))
    }

    /// The real members of a synthetic anonymous box's run (the wrapper's flavour decides
    /// the run predicate).
    fn anon_box_members(&self, anon: NodeId) -> Vec<NodeId> {
        let raw = u64::from(anon);
        let first = decode_anon_box(anon);
        let Some(parent) = self.box_parent(first) else {
            return vec![first];
        };
        let parent_display = self.display_of(parent);

        if is_anon_table_id(raw) {
            return self.run_members(first, |id| {
                self.display_of(id)
                    .is_some_and(|d| needs_table_parent(&d, parent_display.as_ref()))
            });
        }

        if is_anon_row_id(raw) {
            return self.row_run_members_for(first);
        }

        // Anonymous cell: bounded by the enclosing row's members unless the parent is a
        // real row (then the raw sibling run is the row's interior).
        if matches!(parent_display, Some(Display::TableRow)) {
            return self.run_members(first, |id| self.needy_for_cell(id));
        }
        let rmembers = self.row_run_members_for(first);
        self.members_sub_run(&rmembers, first, |c| self.needy_for_cell(c))
    }

    fn find_child_by_tag(&self, parent: NodeId, tag: &str) -> Option<NodeId> {
        self.doc
            .children(parent)
            .iter()
            .find(|&&child| self.doc.tag_name(child).is_some_and(|t| t.eq_ignore_ascii_case(tag)))
            .copied()
    }
}

impl<C> CounterTree for GosubDocumentAdapter<C>
where
    C: HasDocument + Send + Sync + 'static,
    C::Document: Send + Sync,
    <C::CssSystem as CssSystem>::PropertyMap: Send + Sync,
{
    fn items(&self, element: NodeId) -> Vec<Item> {
        let mut out = Vec::new();
        let is_element = self.doc.node_type(element) == GosubNodeType::ElementNode;
        if is_element {
            // The marker comes before `::before` (css-pseudo-4 §3.1), `::after` is the last child.
            if self.cached_computed_style(element).box_group.list_item {
                out.push(Item::Pseudo(element, PseudoKind::Marker));
            }
            out.push(Item::Pseudo(element, PseudoKind::Before));
        }
        for &child in self.element_tree_children(element) {
            self.push_counted(child, &mut out);
        }
        if is_element {
            out.push(Item::Pseudo(element, PseudoKind::After));
        }
        out
    }

    fn effects(&self, item: Item) -> Effects {
        match item {
            Item::Element(id) => {
                // The render tree drops these by name, whatever their style says, and with them
                // their pseudo-elements.
                let none = self.is_display_none(id)
                    || self
                        .doc
                        .tag_name(id)
                        .is_some_and(|tag| INVISIBLE_ELEMENTS.contains(&tag));
                let generates_box = !none && !self.is_spliced_away(id);
                if !generates_box {
                    return Effects {
                        descend: !none,
                        ..Effects::default()
                    };
                }
                Effects {
                    generates_box,
                    descend: true,
                    list_item: self.cached_computed_style(id).box_group.list_item,
                    ..counter_effects::<C::CssSystem>(&self.cached_styles(id))
                }
            }
            Item::Pseudo(owner, kind) => {
                let Some(styles) = self.pseudo_styles(owner, kind) else {
                    return Effects::default();
                };
                let content = <_ as CssPropertyMap<C::CssSystem>>::get(&*styles, "content");
                let owner_style = self.cached_computed_style(owner);
                let marker_default =
                    kind == PseudoKind::Marker && content.is_none_or(|content| content.as_string() == Some("normal"));
                let generates_box = if marker_default {
                    owner_style.inherited.list_style_type != ListStyleType::None
                        || owner_style.inherited.list_style_image.is_some()
                } else {
                    content.is_some_and(content_generates_box::<C::CssSystem>)
                };
                let pseudo_style = styles.computed_style(Some(&owner_style));
                // A marker is inline whatever its `display` says (see `build_computed_style`), so only
                // `content` takes its box away.
                let display_none = kind != PseudoKind::Marker && pseudo_style.box_group.display == Display::None;
                if !generates_box || display_none {
                    return Effects::default();
                }
                // The counter properties are not among those that apply to `::marker`
                // (css-pseudo-4 §3.1.1); what its `content` reads still counts.
                let declared = if kind == PseudoKind::Marker {
                    Effects::default()
                } else {
                    counter_effects::<C::CssSystem>(&styles)
                };
                Effects {
                    generates_box: true,
                    // A `::before` or `::after` can be a list item too; a marker is never one.
                    list_item: kind != PseudoKind::Marker && pseudo_style.box_group.list_item,
                    uses: content.map(content_counter_names::<C::CssSystem>).unwrap_or_default(),
                    ..declared
                }
            }
        }
    }
}

impl<C> PipelineDocument for GosubDocumentAdapter<C>
where
    C: HasDocument + Send + Sync + 'static,
    C::Document: Send + Sync,
    <C::CssSystem as CssSystem>::PropertyMap: Send + Sync,
{
    fn root(&self) -> Option<NodeId> {
        self.html_node_id().or_else(|| Some(self.doc.root()))
    }

    fn generates_no_table_box(&self, id: NodeId) -> bool {
        self.run_skippable(id)
    }

    fn children(&self, id: NodeId) -> Vec<NodeId> {
        if is_anon_table_id(u64::from(id)) {
            // The anonymous table's members may need row wrappers of their own.
            let members = self.anon_box_members(id);
            return self.wrap_anon_row_runs(Some(&Display::Table), members);
        }
        if is_anon_row_id(u64::from(id)) {
            // ...and an anonymous row's members may need cell wrappers.
            let members = self.anon_box_members(id);
            return self.wrap_anon_cell_runs(Some(&Display::TableRow), members);
        }
        if is_anon_cell_id(u64::from(id)) {
            return self.anon_box_members(id);
        }
        // A pseudo-element with a table display gets its anonymous boxes like an element does.
        let out = self.box_children(id);
        let display = self.display_of(id);
        let out = self.wrap_anon_table_runs(display.as_ref(), out);
        let out = self.wrap_anon_row_runs(display.as_ref(), out);
        self.wrap_anon_cell_runs(display.as_ref(), out)
    }

    fn node_kind(&self, id: NodeId) -> PipelineNodeKind {
        if is_anon_box_id(u64::from(id)) {
            return PipelineNodeKind::Element;
        }
        if is_pseudo_id(u64::from(id)) {
            let (_, role) = decode_pseudo(id);
            return if role_is_text(role) {
                PipelineNodeKind::Text
            } else {
                PipelineNodeKind::Element
            };
        }
        match self.doc.node_type(id) {
            GosubNodeType::TextNode => PipelineNodeKind::Text,
            GosubNodeType::CommentNode | GosubNodeType::DocTypeNode => PipelineNodeKind::Comment,
            GosubNodeType::ElementNode => PipelineNodeKind::Element,
            GosubNodeType::DocumentNode => PipelineNodeKind::Element,
            // A shadow root generates no box of its own; the flattened traversal yields its
            // children in the host's place, so this is only a belt-and-braces answer.
            GosubNodeType::ShadowRootNode => PipelineNodeKind::Comment,
            // Template contents, never in the rendered tree.
            GosubNodeType::DocumentFragmentNode => PipelineNodeKind::Comment,
        }
    }

    fn tag_name(&self, id: NodeId) -> Option<String> {
        // Pseudo-elements and anonymous table boxes have no tag name.
        if is_pseudo_id(u64::from(id)) || is_anon_box_id(u64::from(id)) {
            return None;
        }
        self.doc.tag_name(id).map(|s| s.to_string())
    }

    fn interaction(&self) -> Arc<InteractionSnapshot> {
        Arc::clone(&self.interaction.lock())
    }

    fn is_checked(&self, id: NodeId) -> bool {
        self.interaction().is_checked::<C>(&self.doc, id)
    }

    fn attribute(&self, id: NodeId, name: &str) -> Option<String> {
        self.doc.attribute(id, name).map(str::to_string)
    }

    fn image_source(&self, id: NodeId) -> Option<crate::common::media::image_source::SelectedImage> {
        crate::common::media::image_source::select_in_document::<C>(&self.doc, id)
    }

    fn marker_image(&self, id: NodeId) -> Option<Arc<str>> {
        if !is_marker_image(id) {
            return None;
        }
        self.pseudo_box(decode_pseudo(id).0, PseudoKind::Marker)?.image.clone()
    }

    fn selected_option(&self, select: NodeId) -> Option<NodeId> {
        self.interaction().selected_option::<C>(&self.doc, select)
    }

    fn is_display_none(&self, id: NodeId) -> bool {
        let style = self.cached_computed_style(id);
        style.has(Prop::Display) && style.box_group.display == Display::None
    }

    fn parent(&self, id: NodeId) -> Option<NodeId> {
        if let Some(&cached) = self.parent_cache.lock().get(&id) {
            return cached;
        }
        let parent = self.parent_uncached(id);
        self.parent_cache.lock().insert(id, parent);
        parent
    }

    fn computed_style(&self, id: NodeId) -> Arc<ComputedStyle> {
        self.cached_computed_style(id)
    }

    fn clear_style_cache(&self) {
        self.style_cache.lock().clear();
        self.computed_cache.lock().clear();
        self.pseudo_cache.lock().clear();
        self.pseudo_style_cache.lock().clear();
        *self.counters.lock() = None;
        self.counter_readers.lock().clear();
        self.parent_cache.lock().clear();
        self.box_children_cache.lock().clear();
        self.white_space_cache.lock().clear();
    }

    fn invalidate_style_for_nodes(&self, ids: &[NodeId]) {
        let previous: Vec<(NodeId, Option<CachedStyles<C>>)> = {
            let mut cache = self.style_cache.lock();
            let mut computed_cache = self.computed_cache.lock();
            let mut pseudo_cache = self.pseudo_cache.lock();
            let mut pseudo_style_cache = self.pseudo_style_cache.lock();
            // A restyled element can change any counter after it in the document.
            self.drop_counters(&mut pseudo_cache);
            ids.iter()
                .map(|id| {
                    computed_cache.remove(id);
                    // The pseudo-elements' own structs hang off the owner's id too.
                    for role in ALL_ROLES {
                        computed_cache.remove(&encode_pseudo(*id, role));
                    }
                    // Drop every pseudo-box belonging to this owner.
                    for kind in PseudoKind::ALL {
                        pseudo_cache.remove(&(*id, kind));
                        pseudo_style_cache.remove(&(*id, kind));
                    }
                    (*id, cache.remove(id))
                })
                .collect()
        };

        // Descendants were computed against these nodes' maps. Recompute now and, where the
        // inherited scope actually changed (a custom property set from `:hover`, say), drop
        // the subtree too; the common case - only the node's own properties moved - keeps
        // every descendant entry.
        for (id, old) in previous {
            let Some(old) = old else { continue };
            let fresh = self.cached_styles(id);
            if !fresh.inherited_scope_eq(&old) {
                self.invalidate_subtree(id);
            }
        }
        // A display change on any node can reshape the anonymous-wrapper runs around its
        // siblings, so the parent memo is dropped wholesale (it is cheap to rebuild).
        self.parent_cache.lock().clear();
        // An anonymous box inherits from its box parent, which is not its DOM parent and can be
        // another element after the change (one that became `display: contents`), so none of
        // their styles is kept. They are few and have nothing of their own to compute.
        self.computed_cache.lock().retain(|id| !is_anon_box_id(u64::from(*id)));
        self.box_children_cache.lock().clear();
        self.white_space_cache.lock().clear();
    }

    fn html_node_id(&self) -> Option<NodeId> {
        let root = self.doc.root();
        self.find_child_by_tag(root, "html")
    }

    fn body_node_id(&self) -> Option<NodeId> {
        let html = self.html_node_id().or_else(|| Some(self.doc.root()))?;
        self.find_child_by_tag(html, "body")
    }

    fn base_url(&self) -> String {
        self.doc.url().map(|u| u.to_string()).unwrap_or_default()
    }

    fn inner_html(&self, id: NodeId) -> String {
        if is_pseudo_id(u64::from(id)) || is_anon_box_id(u64::from(id)) {
            return String::new();
        }
        self.doc.write_from_node(id)
    }

    /// Serialize a real DOM subtree for the SVG XML decoder; synthetic layout nodes emit nothing.
    ///
    /// The decoder never sees the page's CSS, so the root takes its computed `fill`, `stroke` and
    /// `color` as attributes, and the SVG inherits them from there. Every element also takes the
    /// SVG properties its own rules declared, as a `style` attribute.
    fn svg_xml(&self, id: NodeId) -> String {
        if is_pseudo_id(u64::from(id)) || is_anon_box_id(u64::from(id)) {
            return String::new();
        }
        let style = self.cached_computed_style(id);
        let inherited = &style.inherited;
        let root_attrs = [
            ("fill", svg_paint(&inherited.fill)),
            ("stroke", svg_paint(&inherited.stroke)),
            ("color", svg_color(inherited.color)),
        ];
        let attrs = |node: NodeId| {
            let (mut attrs, skip) = if node == id {
                // The root's box is already faded as a layer.
                (root_attrs.to_vec(), &["opacity"][..])
            } else {
                (Vec::new(), &[][..])
            };
            if let Some(style) = self.svg_style(node, skip) {
                attrs.push(("style", style));
            }
            attrs
        };
        self.doc.write_svg_from_node(id, &attrs)
    }

    fn get_node_by_id(&self, id: NodeId) -> Option<Node> {
        // Synthetic anonymous-table wrapper: a tagless `display: table` / `table-row` element.
        if let Some(d) = anon_box_display(u64::from(id)) {
            // An anonymous table generated in INLINE context is an inline-table (CSS 2.1
            // §17.2.1). We have no inline-table display; marking the synthetic NODE
            // inline-block makes the layouter's line grouping keep it (and the whitespace
            // around it) in the line box, while the computed style still reports
            // `table` to the converter, lattice, and painter.
            let node_display = if matches!(d, Display::Table) {
                let parent_inline = self.parent(id).is_some_and(|p| {
                    matches!(
                        self.display_of(p),
                        None | Some(Display::Inline | Display::InlineBlock | Display::InlineFlex | Display::InlineGrid)
                    ) && !matches!(self.doc.node_type(p), GosubNodeType::DocumentNode)
                });
                if parent_inline {
                    Display::InlineBlock
                } else {
                    d
                }
            } else {
                d
            };
            return Some(Node {
                node_id: id,
                parent_id: self.parent(id),
                children: self.children(id),
                node_type: NodeType::Element(ElementData::new(
                    String::new(),
                    Some(AttrMap::new()),
                    Some(node_display),
                )),
            });
        }
        // Synthetic pseudo nodes: build a transient Element (the box) or Text (its content).
        if is_pseudo_id(u64::from(id)) {
            let (owner, role) = decode_pseudo(id);
            let node_type = if role == ROLE_MARKER_SPACE {
                NodeType::Text(" ".to_string())
            } else if role_is_text(role) {
                let text = self
                    .pseudo_box(owner, PseudoKind::of_role(role))
                    .and_then(|pb| pb.text.clone());
                NodeType::Text(text.unwrap_or_default())
            } else {
                // Carry the computed `display` on the synthetic element so the layouter's
                // inline-vs-block grouping (which is tag-name based and would see an empty tag)
                // treats the pseudo-element correctly. ::before/::after default to inline.
                let display = self.cached_computed_style(id).box_group.display;
                NodeType::Element(ElementData::new(String::new(), Some(AttrMap::new()), Some(display)))
            };
            return Some(Node {
                node_id: id,
                parent_id: self.parent(id),
                children: self.children(id),
                node_type,
            });
        }

        // The flat tree, like the pseudo-element branch above and like `parent`/`children`
        // themselves. It has to be: a shadow root has no `Node` of its own (the match below ends
        // in `return None`), so reporting one as a parent makes the layouter drop the child - a
        // text node directly inside a shadow tree never got laid out.
        let parent_id = PipelineDocument::parent(self, id);
        let children = self.children(id);

        let node_type = match self.doc.node_type(id) {
            GosubNodeType::TextNode => {
                let text = self.doc.text_value(id).unwrap_or("").to_string();
                // Text nodes carry no own style; inheritance handled by get_style() chain.
                NodeType::Text(text)
            }
            GosubNodeType::CommentNode => {
                let comment = self.doc.comment_value(id).unwrap_or("").to_string();
                NodeType::Comment(comment)
            }
            GosubNodeType::ElementNode => {
                let tag_name = self.doc.tag_name(id).unwrap_or("").to_string();
                let mut attr_map = AttrMap::new();
                if let Some(attrs) = self.doc.attributes(id) {
                    for (k, v) in attrs {
                        attr_map.set(k, v);
                    }
                }
                // Style is normally read through `computed_style`, but the layouter's
                // inline-vs-block grouping reads the node alone - so carry the cascaded
                // `display` onto it for rules like `figcaption b { display: block }`.
                // Only when the cascade assigned one: `None` preserves the intrinsic tag-name
                // fallback, since the incomplete user-agent stylesheet makes the `inline`
                // initial value the wrong answer here.
                let style = self.cached_computed_style(id);
                // Same trick as anonymous inline-context tables: the Node carries
                // inline-block so line grouping keeps the element in the line box,
                // while the computed style (display_of and the explicit matches) reports
                // table structure to the converter, lattice, and painter.
                let display = style.has(Prop::Display).then(|| match style.box_group.display {
                    Display::InlineTable => Display::InlineBlock,
                    display => display,
                });
                let element_data = ElementData::new(tag_name, Some(attr_map), display);
                NodeType::Element(element_data)
            }
            _ => return None,
        };

        Some(Node {
            node_id: id,
            parent_id,
            children,
            node_type,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{sets_property, split_declarations, ComputedCache, Restyled};
    use gosub_interface::style::ComputedStyle;
    use gosub_shared::node::NodeId;
    use std::sync::Arc;

    fn node(id: u64) -> NodeId {
        NodeId::from(id)
    }

    fn cache_of(ids: impl IntoIterator<Item = u64>) -> ComputedCache {
        let mut cache = ComputedCache::default();
        let style = Arc::new(ComputedStyle::initial());
        for id in ids {
            cache.insert(node(id), Arc::clone(&style));
        }
        cache
    }

    #[test]
    fn the_computed_cache_notes_what_it_drops() {
        let mut cache = cache_of([1, 2, 3]);
        // Inserting and asking drop nothing.
        assert!(cache.get(&node(1)).is_some());
        assert!(!cache.restyled.all && cache.restyled.nodes.is_empty());

        // A node that was not cached was not painted from the cache: nothing to note.
        cache.remove(&node(9));
        assert!(cache.restyled.nodes.is_empty());
        cache.remove(&node(2));
        assert_eq!(cache.restyled.nodes, [node(2)]);
        assert!(!cache.contains_key(&node(2)));

        cache.retain(|id| *id != node(3));
        assert_eq!(cache.restyled.nodes, [node(2), node(3)]);
        assert!(cache.contains_key(&node(1)));

        // Taking it leaves nothing noted.
        let taken = std::mem::take(&mut cache.restyled);
        assert_eq!(taken.nodes.len(), 2);
        assert!(!cache.restyled.all && cache.restyled.nodes.is_empty());

        cache.clear();
        assert!(cache.restyled.all && cache.restyled.nodes.is_empty());
        assert!(!cache.contains_key(&node(1)));
    }

    #[test]
    fn restyled_gives_up_on_the_list_past_its_cap() {
        let mut restyled = Restyled::default();
        for id in 0..Restyled::MAX_NODES as u64 {
            restyled.note(node(id));
        }
        assert!(!restyled.all);
        assert_eq!(restyled.nodes.len(), Restyled::MAX_NODES);
        restyled.note(NodeId::from(1_000_000u64));
        assert!(restyled.all && restyled.nodes.is_empty());
        // Once everything, more notes change nothing.
        restyled.note(node(1));
        assert!(restyled.all && restyled.nodes.is_empty());
    }

    #[test]
    fn style_attribute_declarations() {
        assert_eq!(
            split_declarations(r#" a: 1;; font: 9px "x;y", 'z\';w'; b: url(data:a;b) ;"#),
            [r#"a: 1"#, r#"font: 9px "x;y", 'z\';w'"#, "b: url(data:a;b)"]
        );
        // A comment is not part of a declaration, nor does a bracket or `;` in it count.
        assert_eq!(
            split_declarations("--note: /* ( */ 0; /* a;b */ transform: matrix(1,0,0,1,10,0); c: '/*'"),
            ["--note:   0", "transform: matrix(1,0,0,1,10,0)", "c: '/*'"]
        );
        // In an unquoted `url()` a `/*` is part of the URL; in a quoted one the string holds it.
        assert_eq!(
            split_declarations(r#"--a: URL( https://x.org/*); --b: url("/*") /**/; e: myurl(/**/)"#),
            ["--a: URL( https://x.org/*)", r#"--b: url("/*")"#, "e: myurl( )"]
        );
        assert!(sets_property("FONT", "font-size"));
        assert!(sets_property("marker", "marker-end"));
        assert!(!sets_property("fill", "fill-opacity"));
        assert!(!sets_property("font", "fontsize"));
    }
}
