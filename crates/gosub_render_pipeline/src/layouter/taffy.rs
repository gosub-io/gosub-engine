use cow_utils::CowUtils;

use crate::common::document::node::{Node, NodeId as DomNodeId, NodeType};
use crate::common::document::pipeline_doc::{
    is_marker_box, is_marker_image, is_marker_space, is_marker_text, is_replaced_tag, marker_image_of, pseudo_owner,
    PipelineDocument,
};
use crate::common::font::{FontAlignment, FontInfo};
use crate::common::geo;
use crate::common::geo::Coordinate;
use crate::common::media::MediaStore;
use crate::common::media::{Media, MediaId, MediaInitiator, MediaRequest, MediaType};
use crate::layouter::abspos::{post_process_abspos, sizes_match, RebasedInsets};
use crate::layouter::box_model::Edges;
use crate::layouter::control_icons;
use crate::layouter::css_taffy_converter::CssTaffyConverter;
use crate::layouter::float::{
    float_side, position_is_out_of_flow, post_process_floats, resolve_bands_in_document_order, FloatBand,
};
use crate::layouter::table::{moved_static_offsets, post_process_tables, table_first_baseline};
use crate::layouter::text::get_text_layout;
use crate::layouter::{
    box_model, fraction_between, BackgroundMedia, CanLayout, ElementContext, ElementContextFormControl,
    ElementContextImage, ElementContextSelectPopup, ElementContextSvg, ElementContextText, FormControl,
    LayoutElementId, LayoutElementNode, LayoutTree, MaxHeight, MeterLevel, PopupRow, Resize, SELECT_POPUP_ROW_HEIGHT,
    SELECT_POPUP_SHADOW,
};
use crate::rendertree_builder::{RenderNodeId, RenderTree};
use gosub_fontmanager::ParleyFontSystem;
use gosub_interface::font_system::FontSystem;
use gosub_interface::style::{
    AspectRatio, BackgroundImage, BackgroundSize, BorderStyle, ComputedStyle, Display as CssDisplay, Float as CssFloat,
    LengthPercentage as CssLp, LengthPercentageAuto as CssLpa, LineHeight, ListStylePosition, Overflow as CssOverflow,
    OverflowWrap, Position as CssPosition, TabSize, TextAlign, TextIndent, TextTransform as CssTextTransform,
    VerticalAlign as CssVerticalAlign, WhiteSpace, WordBreak,
};
use gosub_interface::used;
use gosub_shared::microsyntax::parse_floating_point_number;
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use taffy::prelude::*;
use taffy::NodeId as TaffyNodeId;
use taffy::ResolveOrZero;

/// Whether a text node is nothing but the whitespace CSS collapses.
///
/// Deliberately ASCII: `str::trim` and `char::is_whitespace` use the Unicode set, which counts
/// U+00A0 and the other fixed-width spaces. Those are content - they exist to be kept - so a node
/// holding only an `&nbsp;` must not be mistaken for source indentation and dropped. Parsoid wraps
/// every entity in its own element, so that mistake cost Wikipedia's infoboxes every one of their
/// non-breaking spaces: "Designedby", "Firstappeared", "May1, 1964".
fn is_collapsible_whitespace(text: &str) -> bool {
    text.trim_matches(|c: char| c.is_ascii_whitespace()).is_empty()
}

/// Split text on the whitespace CSS actually collapses.
///
/// CSS `white-space` processing operates on spaces, tabs and newlines - not on every character
/// Unicode marks as white space. `str::split_whitespace` uses the Unicode set, which includes
/// U+00A0 NO-BREAK SPACE, so a text node holding only an `&nbsp;` split into *no* words at all and
/// was dropped. Parsoid wraps every entity in its own element, so Wikipedia's
/// `Designed<span typeof="mw:Entity">&nbsp;</span>by` rendered as "Designedby", and the same for
/// "First appeared", "May 1, 1964" and "; 62 years ago".
fn split_collapsible_whitespace(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_ascii_whitespace()).filter(|s| !s.is_empty())
}

/// Whether text under this `white-space` is split into one inline box per word. Preserved text
/// keeps its spaces as content, and `nowrap` text has no wrap points for the words to give.
fn splits_into_words(white_space: WhiteSpace) -> bool {
    !white_space.preserves_spaces() && white_space != WhiteSpace::NoWrap
}

const DEFAULT_FONT_SIZE: f64 = 16.0;

/// Width an inline item is measured at to get its natural size. Large enough that nothing wraps;
/// `f64::MAX` overflows inside the text stack, as the measure callback already notes.
pub(crate) const MAX_CONTENT_WIDTH: f64 = 1_000_000_000.0;

/// Whether an inline item is a run of whitespace, which is what the word splitter emits between
/// words and what CSS drops at a line break. `authored` are the `&nbsp;`s the splitter kept as
/// words of their own.
fn is_whitespace_item(layout_tree: &LayoutTree, authored: &HashSet<LayoutElementId>, id: &LayoutElementId) -> bool {
    if authored.contains(id) {
        return false;
    }
    let Some(el) = layout_tree.arena.get(id) else {
        return false;
    };
    match &el.context {
        // `is_ascii_whitespace`, not `is_whitespace`: an `&nbsp;` is a character to render, not
        // a break opportunity, so it must not be dropped at a band boundary. The space between
        // two words is drawn as an NBSP too, and that one is dropped.
        ElementContext::Text(text) => {
            (!text.text.is_empty() && text.text.chars().all(|c: char| c.is_ascii_whitespace()))
                || is_collapsed_space(&*layout_tree.render_tree.doc, el.dom_node_id, &text.text)
        }
        _ => false,
    }
}

/// Whether a text item is a space CSS collapses: source whitespace under a `white-space` that does
/// not preserve it, which the word splitter draws as one NBSP, the same as an `&nbsp;`. The DOM
/// text behind it tells them apart: an `&nbsp;` of its own has no ASCII whitespace in it.
fn is_collapsed_space(doc: &dyn PipelineDocument, dom: DomNodeId, text: &str) -> bool {
    text == "\u{00A0}"
        && !doc.computed_style(dom).inherited.white_space.preserves_spaces()
        && doc
            .get_node_by_id(dom)
            .is_some_and(|n| matches!(&n.node_type, NodeType::Text(t) if t.contains(|c: char| c.is_ascii_whitespace())))
}

/// Length of `items` with any trailing whitespace items removed.
fn trim_trailing_whitespace(
    layout_tree: &LayoutTree,
    authored: &HashSet<LayoutElementId>,
    items: &[(LayoutElementId, TaffyNodeId)],
) -> usize {
    let mut end = items.len();
    while end > 0 && is_whitespace_item(layout_tree, authored, &items[end - 1].0) {
        end -= 1;
    }
    end
}

/// `items` with any leading whitespace items dropped.
fn skip_leading_whitespace<'a>(
    layout_tree: &LayoutTree,
    authored: &HashSet<LayoutElementId>,
    items: &'a [(LayoutElementId, TaffyNodeId)],
) -> &'a [(LayoutElementId, TaffyNodeId)] {
    let mut start = 0;
    while start < items.len() && is_whitespace_item(layout_tree, authored, &items[start].0) {
        start += 1;
    }
    &items[start..]
}

/// How a block wants its line boxes laid out, beyond where they sit.
#[derive(Debug, Clone, Copy)]
struct LineStyle {
    /// The block's `text-align`, which positions runs that do not fill the line box.
    justify: Option<taffy::JustifyContent>,
    /// The block is a table cell: a flex column, where the axis that moves a line box across the
    /// cell is the cross axis. Its `align_items` does that, and an `align_self` on the line box
    /// would override it, so inside a cell the line box sets none.
    cell_aligned: bool,
    /// Take the container's full width rather than shrinking to the content. A line box is as wide
    /// as its containing block in CSS, but inside an *inline* box - itself a shrink-to-fit flex
    /// container here - an auto width leaves a percentage on an inline-level child resolving
    /// against a width derived from that same child. See
    /// `inline_box_content_is_container_bound`, which says when taking the container's width is
    /// safe.
    full_width: bool,
    /// The block's `white-space` forbids wrapping (`nowrap`, `pre`): its inline content stays on
    /// one line, and overflows the block where it does not fit.
    no_wrap: bool,
    /// The block's `text-indent`, when it moves any line. See [`line_indent`].
    indent: Option<TextIndent>,
}

/// Where one line box goes: which band it sits in, and how far below the previous one it starts.
#[derive(Debug, Clone, Copy)]
struct LinePlacement {
    band: FloatBand,
    offset_top: f32,
    /// The block's content width: what a percentage `text-indent` is of. The last band is the
    /// block's full width.
    block_width: f32,
}

/// Walks a block's float bands as its line boxes are emitted, remembering how much of the current
/// band is already spoken for. One cursor covers a whole block, so a `<br>` in the middle of a
/// paragraph keeps its place in the band list rather than starting over.
struct BandCursor {
    bands: Vec<FloatBand>,
    index: usize,
    /// Height consumed in the band at `index`.
    used: f32,
    /// Height left unused when the previous band was left behind, to be added above the next
    /// container. A band 4.8 lines tall holds 4 whole lines; the fifth must start *below* the
    /// float rather than in the sliver left over, which is what CSS does with a line box that
    /// would otherwise intersect one.
    pending_offset: f32,
    /// How much taller than the run the line that *closes* it is - a `<br>` with a bigger
    /// line-height than the text before it. Charged with that last line rather than after it, so
    /// a run that exactly fills a band cannot push the extra into the next one.
    closing_extra: f32,
}

impl BandCursor {
    fn new(bands: &[FloatBand]) -> Self {
        Self {
            bands: bands.to_vec(),
            index: 0,
            used: 0.0,
            pending_offset: 0.0,
            closing_extra: 0.0,
        }
    }

    /// The geometry for the next line box: the current band, plus any gap owed above it.
    fn placement(&mut self) -> LinePlacement {
        LinePlacement {
            band: self.current(),
            offset_top: std::mem::take(&mut self.pending_offset),
            block_width: self.block_width(),
        }
    }

    fn current(&self) -> FloatBand {
        self.bands[self.index.min(self.bands.len() - 1)]
    }

    /// The block's content width, which the open-ended last band always spans.
    fn block_width(&self) -> f32 {
        self.bands.last().map_or(0.0, |band| band.line_width)
    }

    /// Line boxes of `line_height` still free in the current band. The last band is open-ended,
    /// so everything left goes there.
    fn lines_left(&self, line_height: f32) -> usize {
        let band = self.current();
        let Some(height) = band.height else {
            return usize::MAX;
        };
        if line_height <= 0.0 {
            return usize::MAX;
        }
        (((height - self.used) / line_height).floor().max(0.0)) as usize
    }

    /// Charge `lines` line boxes of `line_height` to the current band, moving on when it fills.
    fn take_lines(&mut self, lines: usize, line_height: f32) {
        self.take_lines_tall_last(lines, line_height, 0.0);
    }

    /// Declare that the run about to be emitted is closed by a line `extra` taller than the run's
    /// own lines - a `<br>` with a bigger line-height. Consumed by the last chunk the run is split
    /// into.
    fn set_closing_extra(&mut self, extra: f32) {
        self.closing_extra = extra.max(0.0);
    }

    /// Charge `lines` line boxes of `line_height`, the last of them `tail_extra` taller.
    ///
    /// The tail has to be part of the same charge, not a second one: a run that exactly fills its
    /// band advances the cursor the moment it is charged, and anything added afterwards lands in
    /// the *next* band - or is dropped entirely when that band is open-ended, which left the
    /// content after a tall `<br>` starting too high.
    fn take_lines_tall_last(&mut self, lines: usize, line_height: f32, tail_extra: f32) {
        let Some(height) = self.current().height else {
            return;
        };
        self.used += lines as f32 * line_height.max(0.0) + tail_extra.max(0.0);
        if self.used >= height {
            self.advance();
        }
    }

    /// Move to the next band. Returns false when this was already the last one.
    fn advance(&mut self) -> bool {
        if self.index + 1 >= self.bands.len() {
            return false;
        }
        if let Some(height) = self.current().height {
            self.pending_offset += (height - self.used).max(0.0);
        }
        self.index += 1;
        self.used = 0.0;
        true
    }

    /// Give up on band-by-band placement: everything else goes in the final, open-ended band.
    fn exhaust(&mut self) {
        while self.advance() {}
    }
}

/// Upper bound on the `size`, `cols` and `rows` attributes. Markup is untrusted, and `size`
/// drives a `"0".repeat(size)` prototype string that is then shaped - an unbounded value is a
/// denial-of-service path through the layout pass. Browsers cap the rendered size too.
const MAX_CONTROL_CHARS: usize = 1000;

/// How deep the layout tree may nest before deeper content stops being laid out.
///
/// Building the taffy tree, taffy's own `compute_layout` and the paint walk all recurse, and a
/// page controls how deep they go - a few hundred nested `<div>`s is enough. Measured, the
/// pipeline overflows between 220 and 240 levels unoptimised on the 2 MiB stack a tokio worker
/// gets, so this keeps a little under 2x margin. Wikipedia's main page, the deepest in
/// tests/data, nests 20.
///
/// Not Blink's 512: our layout frames are much larger unoptimised, and the limit has to hold on
/// the smallest stack an embedder might run us on. Raising it much further needs an iterative
/// walk here plus a layout thread of our own - taffy's recursion is not ours to change.
pub(crate) const MAX_LAYOUT_DEPTH: usize = 128;

// Cache key: (text, font_family, size_bits, line_height_bits, weight, max_width_bits,
// letter_spacing_bits). Floats are stored as their bit pattern so the tuple is Hash + Eq.
pub(crate) type MeasureKey = (String, String, u32, u32, i32, u32, u32, (WordBreak, OverflowWrap));

/// CSS `text-align` on a block, as `justify_content` for the anonymous flex containers holding its
/// line boxes. A line box *is* that container, so this is what positions a run too short to fill it
/// - a run that wraps already fills the line and is aligned by the shaper instead.
///
/// `justify` stays `None`: the shaper stretches a wrapped run itself, and flexing a single item
/// can't emulate that.
fn line_box_justify(align: TextAlign) -> Option<taffy::JustifyContent> {
    match align.for_inline_content() {
        TextAlign::Center => Some(taffy::JustifyContent::CENTER),
        TextAlign::End | TextAlign::Right => Some(taffy::JustifyContent::FLEX_END),
        _ => None,
    }
}

/// The `text-indent` of a block container whose lines it moves; `None` for any other box and for
/// a zero indent. A `calc()` that mixes px and a percentage is not applied, as with margins and
/// padding: taffy is built without calc support.
fn line_indent(style: &ComputedStyle) -> Option<TextIndent> {
    let indent = style.inherited.text_indent;
    let block_container = matches!(
        style.box_group.display,
        CssDisplay::Block
            | CssDisplay::FlowRoot
            | CssDisplay::InlineBlock
            | CssDisplay::TableCell
            | CssDisplay::TableCaption
    );
    (block_container && !indent.is_zero() && !matches!(indent.length, CssLp::Calc { .. })).then_some(indent)
}

/// Whether `block`'s width is known before its content is: a length; a percentage of a containing
/// block whose width is known; or `auto` on a block in normal flow, which fills its containing
/// block. A float, an inline-block, a table cell, an absolutely positioned box and a flex or grid
/// item with an `auto` width shrink to fit their content, and so does any block inside one.
fn width_is_definite(doc: &dyn PipelineDocument, block: DomNodeId) -> bool {
    let mut node = block;
    loop {
        let style = doc.computed_style(node);
        let display = style.box_group.display;
        let sized_by_parent = match style.size.width {
            CssLpa::Px(_) => return true,
            CssLpa::Percent(_) => matches!(
                display,
                CssDisplay::Block | CssDisplay::FlowRoot | CssDisplay::InlineBlock
            ),
            _ => matches!(display, CssDisplay::Block | CssDisplay::FlowRoot) && float_side(doc, node).is_none(),
        };
        if !sized_by_parent || matches!(style.box_group.position, CssPosition::Absolute | CssPosition::Fixed) {
            return false;
        }
        let Some(parent) = doc.parent(node).filter(|parent| {
            doc.get_node_by_id(*parent)
                .is_some_and(|n| matches!(n.node_type, NodeType::Element(_)))
        }) else {
            return true;
        };
        if matches!(
            doc.computed_style(parent).box_group.display,
            CssDisplay::Flex | CssDisplay::InlineFlex | CssDisplay::Grid | CssDisplay::InlineGrid
        ) {
            return false;
        }
        node = parent;
    }
}

/// Whether two items of a line touch: text that ends in no space before text that starts with
/// none. Only the boundary counts: a `nowrap` item holds spaces of its own.
fn items_touch(layout_tree: &LayoutTree, before: &LayoutElementId, after: &LayoutElementId) -> bool {
    let text_of = |id: &LayoutElementId| {
        layout_tree.arena.get(id).and_then(|el| match &el.context {
            ElementContext::Text(t) if !t.text.is_empty() => Some(t.text.as_str()),
            _ => None,
        })
    };
    text_of(before).is_some_and(|text| !text.ends_with(char::is_whitespace))
        && text_of(after).is_some_and(|text| !text.starts_with(char::is_whitespace))
}

/// `text-indent` in px, a percentage being of `block_width`.
fn indent_px(indent: TextIndent, block_width: f32) -> f32 {
    used::length(indent.length, f64::from(block_width)) as f32
}

/// How far each row of a line box starts in, in px: its first row, and the rows after a soft
/// wrap. `opens` says the first row is a line the indent is for: the block's first line, or
/// under `each-line` one after a forced break (css-text-3 §8.1). `hanging` indents the others.
fn row_indents(indent: Option<TextIndent>, opens: bool, block_width: f32) -> (f32, f32) {
    let Some(indent) = indent else {
        return (0.0, 0.0);
    };
    let px = indent_px(indent, block_width);
    match (indent.hanging, opens) {
        (false, true) => (px, 0.0),
        (false, false) => (0.0, 0.0),
        (true, true) => (0.0, px),
        (true, false) => (px, px),
    }
}

/// The margins that indent a line box's rows: one on the line box, which moves all of them, and
/// one on its first item, which moves the first row only. Beside a float the block's width is
/// known (`block_width`) and both are px; otherwise a percentage is left to taffy, which takes it
/// of the line box - as wide as the block, less the line box's own margin.
fn indent_margins(
    indent: TextIndent,
    opens: bool,
    block_width: Option<f32>,
) -> (Option<LengthPercentageAuto>, Option<LengthPercentageAuto>) {
    if let Some(block_width) = block_width {
        let (first, rest) = row_indents(Some(indent), opens, block_width);
        let length = |px: f32| (px != 0.0).then(|| LengthPercentageAuto::length(px));
        return (length(rest), length(first - rest));
    }
    // `indent` forward, and what takes it back off the first row of a line box it moved.
    let (forward, back) = match indent.length {
        CssLp::Px(px) => (LengthPercentageAuto::length(px), LengthPercentageAuto::length(-px)),
        CssLp::Percent(pct) => {
            let fraction = pct / 100.0;
            // The item's percentage is of the line box, which the line box's own margin has
            // already narrowed to `1 - fraction` of the block.
            let narrowed = 1.0 - fraction;
            // At 100% or more the line box has no width left to take the first row back by a
            // percentage of; hanging is not applied then, which keeps the first line flush.
            if narrowed <= 0.0 && indent.hanging {
                return (None, None);
            }
            let back = if narrowed > 0.0 {
                LengthPercentageAuto::percent(-fraction / narrowed)
            } else {
                LengthPercentageAuto::length(0.0)
            };
            (LengthPercentageAuto::percent(fraction), back)
        }
        CssLp::Calc { .. } => return (None, None),
    };
    match (indent.hanging, opens) {
        (false, true) => (None, Some(forward)),
        (false, false) => (None, None),
        (true, true) => (Some(forward), Some(back)),
        (true, false) => (Some(forward), None),
    }
}

/// One entry in a run of inline content awaiting layout. `Item`s are normal inline boxes/text
/// laid out inside an anonymous flex container; `Break` is a `<br>` that ends the current line box
/// and, when standing alone, contributes an empty line of the carried line-height.
enum InlineEntry {
    Item(LayoutElementId, TaffyNodeId),
    Break(f64),
}

/// The block container whose line boxes a flattened inline element's content joins, so a block
/// inside that element can end the lines before it and take its place among the block's children.
struct LineFlow<'a> {
    node: &'a mut LayoutElementNode,
    leaf: TaffyNodeId,
    justify: Option<taffy::JustifyContent>,
}

/// A [`TaffyTree`] that can move between threads.
///
/// # Why this is needed
///
/// The engine keeps a layouter across frames so a resize can re-run taffy over the tree it
/// already built instead of constructing a new one - about half of layout time. That layouter
/// lives on the tab's `BrowsingContext`, whose worker is a `tokio::spawn`ed task, and such a
/// task may resume on a different thread after each await. So everything it holds must be
/// `Send`. `TaffyTree` is not.
///
/// # Safety
///
/// `TaffyTree` is `!Send` because `CompactLength` packs its value into a tagged word declared
/// `*const ()`, and Rust treats any raw pointer as non-thread-safe. That word only ever holds a
/// real address for `calc()` values, which taffy stores as an *opaque handle* it never
/// dereferences - its own docs say the value "may be a pointer, index, etc." and it is only
/// ever handed back to a caller-supplied resolver. Taffy cannot promise `Send` because it
/// cannot know what its callers put there; taffy's maintainer accordingly recommends exactly
/// this wrapper, sound "so long as you are either not using `Calc`, or your calc type
/// implements `Send + Sync`" (DioxusLabs/taffy#949, and see #823).
///
/// We are in the first case, and enforce it with the compiler rather than by convention: this
/// crate builds taffy **without the `calc` feature** (see `Cargo.toml`), so
/// `CompactLength::calc` does not exist and no code path can put an address in that word. Every
/// `CompactLength` we construct is a tag plus an `f32`. There is therefore no pointer to
/// invalidate by moving the tree, and no interior sharing: the wrapper is `Send` but
/// deliberately **not** `Sync`, matching how it is used - owned by one tab, moved with its
/// task, never shared between threads.
///
/// If taffy's `calc` feature is ever switched back on, this impl must be re-justified or
/// removed. Upstream's proper fix is DioxusLabs/taffy#855 (generic over the calc type), a draft
/// since 2025; when it lands this wrapper can go.
struct SendTaffyTree(TaffyTree<TaffyContext>);

// SAFETY: see the type's doc comment. Holds no pointer while taffy's `calc` feature is off,
// which this crate enforces in Cargo.toml.
#[allow(unsafe_code)]
unsafe impl Send for SendTaffyTree {}

/// The whole point of [`SendTaffyTree`]: the engine retains a `TaffyLayouter` on a tab worker
/// whose future must be `Send`. Asserted at compile time, in every build, because losing it
/// would silently drop the engine back to rebuilding the layout tree on every resize.
const _: fn() = || {
    fn assert_send<T: Send>() {}
    let _ = assert_send::<TaffyLayouter>;
};

impl std::ops::Deref for SendTaffyTree {
    type Target = TaffyTree<TaffyContext>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for SendTaffyTree {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Layouter structure that uses taffy as layout engine
pub struct TaffyLayouter {
    tree: SendTaffyTree,
    root_id: TaffyNodeId,
    layout_taffy_mapping: HashMap<LayoutElementId, TaffyNodeId>,
    /// Maps each layout element that lives inside an anonymous flex container to that
    /// container's taffy node id. The anonymous container exists in the taffy tree (between
    /// the real parent and its inline children) but has no corresponding LayoutElementNode.
    /// populate_boxmodel uses this to add the container's taffy-computed offset to the offset
    /// it passes down to the child, which would otherwise be missing from the calculation.
    anon_container_map: HashMap<LayoutElementId, TaffyNodeId>,
    /// The line boxes a `<br>` makes with nothing on them, which `anon_container_map` cannot
    /// hold: it is keyed by item. Line boxes all the same, with a strut.
    empty_lines: HashSet<TaffyNodeId>,
    /// Media store for loading images/SVGs during layout. Shared (Arc) so the media loaded
    /// here is visible to the rasterization stage, which looks resources up by the same id.
    media_store: Arc<MediaStore>,
    /// Locked once per measurement call rather than across the whole layout pass, so other
    /// threads (e.g. the rasterizer) can access the font collection between calls. `dyn` so the
    /// same instance can be shared with the rasterizer and swapped for a non-Parley impl.
    font_system: Arc<Mutex<dyn FontSystem>>,
    /// Taffy calls the measure function 2-4x per node (MinContent, MaxContent, actual width);
    /// memoizing eliminates the redundant Parley shaping calls.
    measure_cache: HashMap<MeasureKey, Size<f32>>,
    /// Reverse index used by the table post-processing pass.
    dom_to_layout_mapping: HashMap<DomNodeId, LayoutElementId>,
    /// Per-block `(left inset, line width)` line-box geometry that clears the floats beside that
    /// block, in CSS pixels. Empty on the first layout pass, since a float's position is not known
    /// until that pass has run; filled in from its result for the second.
    float_insets: HashMap<DomNodeId, Vec<FloatBand>>,
    /// Taffy insets for absolutely positioned boxes that stretch between opposing insets,
    /// rebased from their CSS containing block onto the parent taffy measures from. Empty on the
    /// first pass - a box's containing block is only known once the page has been laid out - and
    /// replayed on the second so taffy sizes those boxes itself. See [`RebasedInsets`].
    /// After a layout it holds what is baked into the taffy tree, which `relayout` compares against.
    abspos_insets: HashMap<DomNodeId, RebasedInsets>,
    /// Per absolutely positioned table whose `left` and `right` are both `auto`: the offset of
    /// its static position from its containing block, as the last pass settled it. The table pass
    /// runs before floats are placed, so it reads a stale static position for a table in a float
    /// that moves; the settled one is replayed. See `table::abspos_table_widths`.
    table_static_offsets: HashMap<DomNodeId, f64>,
    /// The static offsets the table pass of the current pass used.
    used_static_offsets: HashMap<DomNodeId, f64>,
    /// Whether the last pass settled a table's static offset away from the one its table pass used.
    static_offsets_moved: bool,
    /// Items pushed down to share their line's baseline: the item's own CSS `margin-top`, and
    /// the shift added to it. Kept with the taffy tree, so a relayout of the same tree starts
    /// from the CSS margin rather than stacking a second shift on the first.
    baseline_shifts: HashMap<TaffyNodeId, (f32, f32)>,
    /// Items given extra bottom margin so their row reaches the strut's descent: the item's own
    /// CSS `margin-bottom`, and what was added to it. Kept like `baseline_shifts`.
    strut_extents: HashMap<TaffyNodeId, (f32, f32)>,
    /// Outside markers that show an image, with their list item: put on the item's first
    /// baseline once the item is laid out (see [`TaffyLayouter::align_image_markers`]).
    image_markers: HashMap<TaffyNodeId, TaffyNodeId>,
    /// Space items that start a wrapped row, set to no size: the size each had, to put back should
    /// a relayout of the same tree move it off the row's start.
    collapsed_spaces: HashMap<TaffyNodeId, SpaceSize>,
    /// First-line ascent (half-leading included) and line height per font, for baselines.
    font_metrics: HashMap<FontMetricsKey, (f32, f32)>,
    /// The line boxes and DOM nodes of the whole taffy tree, for baseline alignment. Built on
    /// its first run for a tree rather than on every run: a table relays out each of its cells,
    /// and rebuilding both per cell would cost the whole document every time.
    baseline_index: Option<BaselineIndex>,
    /// Line items whose percentage height resolves against the block the line is in, with the
    /// line box they sit in and the fraction: resolved once the tree is built, since a line inside
    /// an inline box only finds its block then. See [`TaffyLayouter::resolve_line_percent_heights`].
    percent_line_items: HashMap<TaffyNodeId, (TaffyNodeId, f32)>,
    /// The anonymous line boxes and the non-replaced inline boxes: what a line item's percentage
    /// basis is looked up through, since neither is a containing block.
    inline_level: std::collections::HashSet<TaffyNodeId>,
    /// The boxes CSS positions absolutely or fixed. A float is absolutely positioned to taffy too
    /// (see `CssTaffyConverter`), but its percentages are of its containing block's content box.
    positioned: std::collections::HashSet<TaffyNodeId>,
    /// Inline elements whose content was laid out in their parent's line instead of in a box of
    /// their own (see [`TaffyLayouter::push_flattened_inline`]). Each keeps an arena entry, whose
    /// box is settled from its content once layout is done.
    flattened_inlines: Vec<LayoutElementId>,
    /// The word boxes of each text node split into words (see [`TaffyLayouter::push_text_words`]).
    /// They have no entry in `dom_to_layout_mapping`, which holds one box per DOM node, so a pass
    /// that moves boxes by DOM node finds them here.
    text_words: HashMap<DomNodeId, Vec<LayoutElementId>>,
    /// Word boxes of nothing but `&nbsp;`s. They are drawn the same as the spaces between words
    /// and come from the same DOM text, but they are content and are not dropped at a line break.
    authored_spaces: HashSet<LayoutElementId>,
    /// Blocks whose percentage `text-indent` was turned into px beside a float, with the block
    /// width it was taken of. A relayout at another width lays the tree out again from scratch.
    banded_percent_indents: HashMap<LayoutElementId, f32>,
    /// Text items that touch with no space between them, and the non-wrapping box holding them
    /// inside their line box (see [`TaffyLayouter::emit_line`]). Their taffy position is relative
    /// to that box.
    glue_map: HashMap<LayoutElementId, TaffyNodeId>,
    /// The box of each preserved tab, with its `tab-size` and the width settled for it once its
    /// line is known (see [`TaffyLayouter::settle_tabs`]).
    tab_stops: HashMap<LayoutElementId, (TabSize, f64)>,
    /// Blocks that have had a line box. A later run of their inline content is not their first
    /// line for `text-indent`, even when that line box held only a `<br>` and left no item.
    lines_started: HashSet<DomNodeId>,
    /// Lines whose indented first item holds words that may break inside, which only a layout
    /// shows to have done (see [`TaffyLayouter::unindent_broken_words`]).
    indented_words: Vec<IndentedWords>,
}

/// The size a space item had before it was collapsed (see [`TaffyLayouter::collapse_space`]):
/// its width, and its height and minimum width, `None` for `auto`.
#[derive(Clone, Copy, Debug)]
struct SpaceSize {
    width: f32,
    height: Option<f32>,
    min_width: Option<f32>,
}

/// A line box whose first row's indent went on an item holding words that may break inside: the
/// item's left margin without and with the indent, the line box's left margin and width without
/// and with it where a hanging indent moved the line box, the words, and whether the indent is
/// off now.
struct IndentedWords {
    first: TaffyNodeId,
    first_margin: (f32, Edge),
    line: TaffyNodeId,
    line_box: Option<LineBoxIndent>,
    words: Vec<(LayoutElementId, TaffyNodeId)>,
    unindented: bool,
}

/// The left margin and width (`None`: left as it is) of a line box without its indent and with.
type LineBoxIndent = ((f32, Option<f32>), (Edge, Option<f32>));

/// A margin taffy was given as a length or a percentage, kept as plain numbers.
#[derive(Clone, Copy, Debug)]
enum Edge {
    Length(f32),
    Percent(f32),
}

impl Edge {
    fn of(value: LengthPercentageAuto) -> Option<Self> {
        match value.expand() {
            taffy::ExpandedLengthPercentageAuto::Length(px) => Some(Edge::Length(px)),
            taffy::ExpandedLengthPercentageAuto::Percent(fraction) => Some(Edge::Percent(fraction)),
            _ => None,
        }
    }

    fn margin(self) -> LengthPercentageAuto {
        match self {
            Edge::Length(px) => LengthPercentageAuto::length(px),
            Edge::Percent(fraction) => LengthPercentageAuto::percent(fraction),
        }
    }
}

/// family, size, weight and line-height, the inputs that set a font's line metrics.
type FontMetricsKey = (String, u32, i32, u32);

/// An item on a line and its baseline below the line's top, `None` when it takes no part.
type ItemBaseline = (TaffyNodeId, Option<f32>);

/// The parts of [`BaselineCtx`] that depend on the tree alone, not on the run.
struct BaselineIndex {
    line_boxes: std::collections::HashSet<TaffyNodeId>,
    dom_of: HashMap<TaffyNodeId, DomNodeId>,
    authored_spaces: HashSet<TaffyNodeId>,
}

/// What baseline alignment reads besides the taffy tree.
struct BaselineCtx<'a> {
    /// The anonymous containers that are line boxes.
    line_boxes: &'a std::collections::HashSet<TaffyNodeId>,
    /// The DOM node behind each taffy node that has one, for its computed style.
    dom_of: &'a HashMap<TaffyNodeId, DomNodeId>,
    /// The `&nbsp;`s the word splitter kept as words of their own: content, never collapsed.
    authored_spaces: &'a HashSet<TaffyNodeId>,
    doc: &'a dyn PipelineDocument,
}

/// Apply the CSS `text-transform` keyword to a text run. `uppercase`/`lowercase` map the whole
/// string; `capitalize` uppercases the first letter of each whitespace-separated word. `none`
/// (and any unsupported keyword such as `full-width`) leaves the text unchanged.
fn apply_text_transform(text: String, transform: CssTextTransform) -> String {
    match transform {
        CssTextTransform::Uppercase => text.cow_to_uppercase().into_owned(),
        CssTextTransform::Lowercase => text.cow_to_lowercase().into_owned(),
        CssTextTransform::Capitalize => {
            let mut out = String::with_capacity(text.len());
            let mut at_word_start = true;
            for ch in text.chars() {
                if ch.is_whitespace() {
                    at_word_start = true;
                    out.push(ch);
                } else if at_word_start {
                    at_word_start = false;
                    out.extend(ch.to_uppercase());
                } else {
                    out.push(ch);
                }
            }
            out
        }
        CssTextTransform::None => text,
    }
}

/// Context structures to pass to taffy measure functions so we can calculate the size of the text or images.
#[derive(Clone, Debug)]
pub enum TaffyContext {
    Text(ElementContextText),
    Image(ElementContextImage),
    Svg(ElementContextSvg),
    FormControl(ElementContextFormControl),
}

impl TaffyContext {
    fn text(
        text: &str,
        font_info: FontInfo,
        node_id: DomNodeId,
        text_offset: Coordinate,
        no_wrap: bool,
    ) -> TaffyContext {
        TaffyContext::Text(ElementContextText {
            node_id,
            font_info,
            text: text.to_string(),
            text_offset,
            no_wrap,
            available_width: 0.0,
        })
    }

    fn image(
        src: &str,
        media_id: MediaId,
        dimension: geo::Dimension,
        node_id: DomNodeId,
        placeholder: bool,
        alt: Option<String>,
        max_height: MaxHeight,
    ) -> TaffyContext {
        TaffyContext::Image(ElementContextImage {
            node_id,
            src: src.to_string(),
            media_id,
            dimension,
            placeholder,
            alt,
            max_height,
        })
    }

    fn svg(
        src: &str,
        media_id: MediaId,
        dimension: geo::Dimension,
        node_id: DomNodeId,
        max_height: MaxHeight,
    ) -> TaffyContext {
        TaffyContext::Svg(ElementContextSvg {
            node_id,
            src: src.to_string(),
            media_id,
            dimension,
            max_height,
        })
    }
}

impl Default for TaffyLayouter {
    fn default() -> Self {
        Self::new()
    }
}

/// Most layout passes one layout takes: the first, the replay of floats and absolutely
/// positioned corrections, and a few more for absolutely positioned boxes nested in corrected ones.
const MAX_LAYOUT_PASSES: usize = 4;

impl TaffyLayouter {
    /// Create a layouter with its own font system.
    pub fn new() -> Self {
        Self::with_font_system(Arc::new(Mutex::new(ParleyFontSystem::new())))
    }

    /// Create a layouter that shares an existing font system.
    pub fn with_font_system(font_system: Arc<Mutex<dyn FontSystem>>) -> Self {
        Self::with_font_system_and_media_store(font_system, Arc::new(MediaStore::new()))
    }

    /// Create a layouter that shares an existing font system *and* media
    /// store, constructing neither.
    pub fn with_font_system_and_media_store(
        font_system: Arc<Mutex<dyn FontSystem>>,
        media_store: Arc<MediaStore>,
    ) -> Self {
        Self {
            tree: SendTaffyTree(TaffyTree::new()),
            root_id: TaffyNodeId::new(0),
            layout_taffy_mapping: HashMap::new(),
            anon_container_map: HashMap::new(),
            empty_lines: HashSet::new(),
            media_store,
            font_system,
            measure_cache: HashMap::new(),
            dom_to_layout_mapping: HashMap::new(),
            float_insets: HashMap::new(),
            abspos_insets: HashMap::new(),
            table_static_offsets: HashMap::new(),
            used_static_offsets: HashMap::new(),
            static_offsets_moved: false,
            baseline_shifts: HashMap::new(),
            strut_extents: HashMap::new(),
            image_markers: HashMap::new(),
            collapsed_spaces: HashMap::new(),
            font_metrics: HashMap::new(),
            baseline_index: None,
            percent_line_items: HashMap::new(),
            inline_level: std::collections::HashSet::new(),
            positioned: std::collections::HashSet::new(),
            flattened_inlines: Vec::new(),
            text_words: HashMap::new(),
            authored_spaces: HashSet::new(),
            banded_percent_indents: HashMap::new(),
            glue_map: HashMap::new(),
            tab_stops: HashMap::new(),
            lines_started: HashSet::new(),
            indented_words: Vec::new(),
        }
    }

    /// Expose the font system so callers can share it with other components.
    pub fn font_system(&self) -> Arc<Mutex<dyn FontSystem>> {
        Arc::clone(&self.font_system)
    }

    /// Share an external media store with this layouter. The rasterizer must share the same
    /// store to resolve resources by id; otherwise images render as placeholders.
    pub fn set_media_store(&mut self, media_store: Arc<MediaStore>) {
        self.media_store = media_store;
    }

    /// The media store shared by this layouter (see [`set_media_store`](Self::set_media_store)).
    pub fn media_store(&self) -> Arc<MediaStore> {
        Arc::clone(&self.media_store)
    }

    pub fn print_tree(&mut self) {
        self.tree.print_tree(self.root_id);
    }
}

impl CanLayout for TaffyLayouter {
    fn layout(
        &mut self,
        render_tree: RenderTree,
        viewport: Option<geo::Dimension>,
        // DPI scaling is applied later in the pipeline; text is measured in CSS pixels.
        _dpi_scale_factor: f32,
    ) -> LayoutTree {
        let Some(root_id) = render_tree.root_id else {
            log::error!("Render tree has no root node; was parse() called? Returning empty layout.");
            return LayoutTree {
                render_tree,
                arena: HashMap::new(),
                root_id: LayoutElementId::new(0),
                next_node_id: Arc::new(RwLock::new(LayoutElementId::new(0))),
                root_dimension: geo::Dimension::ZERO,
                popup: None,
            };
        };

        // Two things are only knowable once the page has been laid out once: where a float landed
        // (text has to be wrapped around it) and which containing block an absolutely positioned
        // box actually belongs to (a box stretching between opposing insets has to be sized
        // against it). Both are collected on the first pass and replayed on later ones. A page that
        // needs neither - most of them - pays for one pass.
        self.float_insets.clear();
        self.abspos_insets.clear();
        self.table_static_offsets.clear();
        let (mut layout_tree, mut placed, mut stretched) = self.layout_pass(render_tree, root_id, viewport);

        // Absolutely positioned boxes first. A box is measured against its containing block as the
        // pass before laid it out; when that block is itself a corrected absolutely positioned box,
        // the correction moves it, and the box inside needs measuring again: one more pass per
        // level of such nesting, until the corrections stop changing. Bounded, so a page whose
        // corrections never settle still gets a layout.
        let mut passes = 1;
        while stretched != self.abspos_insets && passes < MAX_LAYOUT_PASSES {
            self.abspos_insets = stretched;
            (layout_tree, placed, stretched) = self.layout_pass(layout_tree.render_tree, root_id, viewport);
            passes += 1;
        }

        // Then the float bands, resolved in document order from one baseline layout rather than by
        // laying the page out over and over until the answer stops moving - which it did not: see
        // `resolve_bands_in_document_order`. The baseline is the layout above, where every box has
        // its final width: bands taken before a correction narrowed a box ran text through its
        // floats.
        let insets = resolve_bands_in_document_order(&layout_tree, &placed);
        if !insets.is_empty() {
            self.float_insets = insets;
            (layout_tree, _, stretched) = self.layout_pass(layout_tree.render_tree, root_id, viewport);
            passes += 1;
            // Shortened lines can move a box written in one, so it is measured again, against the
            // same bands.
            while stretched != self.abspos_insets && passes < MAX_LAYOUT_PASSES {
                self.abspos_insets = stretched;
                (layout_tree, _, stretched) = self.layout_pass(layout_tree.render_tree, root_id, viewport);
                passes += 1;
            }
        }
        self.float_insets.clear();
        self.settle_static_tables(&mut layout_tree, viewport);
        // `abspos_insets` stays: it is what the tree was built with, for `relayout` to check.
        measure_page(&mut layout_tree);
        self.settle_flattened_inlines(&mut layout_tree);
        self.attach_select_popup(&mut layout_tree);
        dump_layout_to_json(&layout_tree);
        layout_tree
    }
}

/// Writes the settled box geometry of every element to the JSON file named by `GOSUB_DUMP_LAYOUT`,
/// the layout counterpart of `GOSUB_DUMP_CSS`. Off unless the variable is set.
///
/// Each entry carries the element's tag, `id`/`class`, tree depth and border box, in document
/// order - enough to see which boxes ended up on top of each other, which is not recoverable
/// from a screenshot.
fn dump_layout_to_json(layout_tree: &LayoutTree) {
    let Ok(path) = std::env::var("GOSUB_DUMP_LAYOUT") else {
        return;
    };

    let doc = &layout_tree.render_tree.doc;
    let mut entries: Vec<serde_json::Value> = Vec::new();
    let mut stack = vec![(layout_tree.root_id, 0usize)];
    while let Some((id, depth)) = stack.pop() {
        let Some(el) = layout_tree.arena.get(&id) else {
            continue;
        };
        // Children are pushed in reverse so the walk emits them in document order.
        stack.extend(el.children.iter().rev().map(|child| (*child, depth + 1)));

        // Text boxes are included as `#text` with their content: a box that is the wrong size
        // because its *text* went missing is invisible in an element-only dump.
        let (tag, id_attr, class_attr) = match doc.get_node_by_id(el.dom_node_id) {
            Some(Node {
                node_type: NodeType::Element(element),
                ..
            }) => (
                element.tag_name.clone(),
                element.attributes.get("id").cloned().unwrap_or_default(),
                element.attributes.get("class").cloned().unwrap_or_default(),
            ),
            _ => match &el.context {
                ElementContext::Text(text) => ("#text".to_string(), String::new(), text.text.clone()),
                _ => continue,
            },
        };

        let b = el.box_model.border_box;
        entries.push(serde_json::json!({
            "depth": depth,
            "node_id": u64::from(el.dom_node_id),
            "tag": tag,
            "id": id_attr,
            "class": class_attr,
            "x": b.x,
            "y": b.y,
            "w": b.width,
            "h": b.height,
        }));
    }

    match serde_json::to_string_pretty(&entries) {
        Ok(json) => match std::fs::write(&path, json) {
            Ok(()) => log::info!("Layout dump written to {path} ({} elements)", entries.len()),
            Err(e) => log::error!("Failed to write layout dump to {path}: {e}"),
        },
        Err(e) => log::error!("Failed to serialize layout dump: {e}"),
    }
}

impl TaffyLayouter {
    /// One full layout: build the taffy tree, compute it, convert to box models and place floats.
    /// Returns the tree and the floats that were placed.
    fn layout_pass(
        &mut self,
        render_tree: RenderTree,
        root_id: RenderNodeId,
        viewport: Option<geo::Dimension>,
    ) -> (
        LayoutTree,
        Vec<crate::layouter::float::PlacedFloat>,
        HashMap<DomNodeId, RebasedInsets>,
    ) {
        let mut layout_tree = self.generate_tree(render_tree, root_id);
        self.resolve_line_percent_heights(viewport);

        let (placed, stretched) = self.compute_and_populate(&mut layout_tree, viewport);
        (layout_tree, placed, stretched)
    }
}

impl TaffyLayouter {
    /// Recompute geometry on the taffy tree that is already built, without touching its
    /// structure or any node's style.
    ///
    /// Valid only when nothing that feeds tree construction has changed - no restyle, no new
    /// intrinsic sizes - which in practice means a viewport resize. Everything taffy needs is
    /// already in the tree, so this skips the ~half of layout that goes into building it.
    /// See `BrowsingContext`'s `DamageLevel::Geometry`.
    /// Floats and absolutely positioned boxes are re-placed against the new geometry. The float
    /// line-boxes baked into the tree on the last full layout are reused. The rebased insets and
    /// sizes of absolutely positioned boxes are checked: they are lengths taken of a containing
    /// block, so when the new viewport changes the size they give a box the tree is built again
    /// with a full layout.
    pub fn relayout(&mut self, layout_tree: &mut LayoutTree, viewport: Option<geo::Dimension>) {
        // Line items' percentage heights can rest on the viewport's height, through a chain of
        // percentage heights up to the root: resolved again for the new one.
        self.resolve_line_percent_heights(viewport);
        let (_, stretched) = self.compute_and_populate(layout_tree, viewport);
        if !sizes_match(&self.abspos_insets, &stretched) || !self.banded_indents_match(layout_tree) {
            let render_tree = layout_tree.render_tree.clone();
            *layout_tree = self.layout(render_tree, viewport, 1.0);
            return;
        }
        self.settle_static_tables(layout_tree, viewport);
        measure_page(layout_tree);
        self.settle_flattened_inlines(layout_tree);
    }

    /// Lay the tree out again, without building it again, while an absolutely positioned table's
    /// static position settled away from where its table pass read it. Only the table pass reads
    /// it, so the taffy tree stays as it is. Bounded, like the other replays.
    fn settle_static_tables(&mut self, layout_tree: &mut LayoutTree, viewport: Option<geo::Dimension>) {
        let mut passes = 0;
        while self.static_offsets_moved && passes < MAX_LAYOUT_PASSES {
            self.compute_and_populate(layout_tree, viewport);
            passes += 1;
        }
    }

    /// Whether each block's percentage indent beside a float was taken of the width the block has
    /// now (see `banded_percent_indents`).
    fn banded_indents_match(&self, layout_tree: &LayoutTree) -> bool {
        self.banded_percent_indents.iter().all(|(block, width)| {
            layout_tree
                .arena
                .get(block)
                .is_none_or(|el| (el.box_model.content_box.width as f32 - width).abs() < 0.5)
        })
    }

    /// Run taffy over the current tree and write the results back as box models, then run the
    /// post-passes that need settled positions: tables, floats, absolute positioning. The half of
    /// `layout` that does not depend on how the tree was built.
    ///
    /// Returns what a second pass would need - the floats that were placed, and the absolutely
    /// positioned boxes that have to be re-sized against their real containing block.
    fn compute_and_populate(
        &mut self,
        layout_tree: &mut LayoutTree,
        viewport: Option<geo::Dimension>,
    ) -> (
        Vec<crate::layouter::float::PlacedFloat>,
        HashMap<DomNodeId, RebasedInsets>,
    ) {
        // // Compute the layout based on the viewport
        let size = match viewport {
            Some(viewport) => Size {
                width: AvailableSpace::Definite(viewport.width as f32),
                height: AvailableSpace::Definite(viewport.height as f32),
            },
            None => Size::MAX_CONTENT,
        };

        self.reindent_words();
        if let Err(e) = self.compute_taffy(self.root_id, size) {
            log::error!("Failed to compute taffy layout: {:?}", e);
            return (Vec::new(), HashMap::new());
        }
        if self.unindent_broken_words(layout_tree) {
            if let Err(e) = self.compute_taffy(self.root_id, size) {
                log::warn!("Failed to lay out again after taking an indent off: {:?}", e);
            }
        }
        self.align_baselines(layout_tree, self.root_id, size);

        // Convert to the box-model tree so the rest of the pipeline is layout-engine agnostic.
        let root_id = layout_tree.root_id;
        let root_width = layout_tree.root_dimension.width;
        self.populate_boxmodel(layout_tree, root_id, Coordinate::ZERO, root_width);
        self.used_static_offsets.clear();
        post_process_tables(self, layout_tree, viewport);
        self.align_image_markers_on_tables(layout_tree);
        // After tables: a float inside a table cell must be placed against the cell's final
        // position, which lattice only fixes during the table pass.
        let placed = post_process_floats(layout_tree);

        // Publish the root's settled size *before* the absolute-positioning pass. That pass falls
        // back to it for the initial containing block when no viewport is given, and
        // `root_dimension` is still `ZERO` from `generate_tree` until this runs - so percentage
        // insets resolved against zero and `right`/`bottom` placement came out at negative
        // offsets. The root is not absolutely positioned, so `post_process_abspos` cannot change
        // its box; moving this up is safe.
        if let Some(root) = layout_tree.get_node_by_id(root_id) {
            let w = root.box_model.margin_box.width as f32;
            let h = root.box_model.margin_box.height as f32;
            layout_tree.root_dimension = geo::Dimension::new(w as f64, h as f64);
        }

        // Last: an absolutely positioned box is measured from its containing block's *final*
        // position, so every ancestor - tables and floats included - must have settled first.
        let icb = viewport.unwrap_or(layout_tree.root_dimension);
        let stretched = post_process_abspos(layout_tree, icb, &|tree, id| self.line_box_of(tree, id));

        let moved = moved_static_offsets(
            layout_tree,
            &self.dom_to_layout_mapping,
            &self.used_static_offsets,
            viewport.map(|v| v.width),
        );
        self.static_offsets_moved = !moved.is_empty();
        self.table_static_offsets.extend(moved);

        (placed, stretched)
    }

    /// The padding box, in page coordinates, of the line box `id` was laid out in: its taffy
    /// parent, which is the anonymous line container or a glue box inside it. `None` for a box
    /// that is not in a line. Taken from the box's own position, so it holds after the post-passes
    /// have moved the box and its ancestors.
    fn line_box_of(&self, layout_tree: &LayoutTree, id: LayoutElementId) -> Option<geo::Rect> {
        if !self.anon_container_map.contains_key(&id) {
            return None;
        }
        let node = *self.layout_taffy_mapping.get(&id)?;
        let item = self.tree.layout(node).ok()?;
        let line = self.tree.layout(self.tree.parent(node)?).ok()?;
        let border_box = layout_tree.arena.get(&id)?.box_model.border_box;
        let x = border_box.x - item.location.x as f64 + (line.border.left + line.padding.left) as f64;
        let y = border_box.y - item.location.y as f64 + (line.border.top + line.padding.top) as f64;
        let width = line.size.width - line.border.left - line.border.right - line.padding.left - line.padding.right;
        let height = line.size.height - line.border.top - line.border.bottom - line.padding.top - line.padding.bottom;
        Some(geo::Rect::new(x, y, width as f64, height as f64))
    }

    /// Run taffy over the subtree at `node`, measuring leaves through the shared font system.
    fn compute_taffy(&mut self, node: TaffyNodeId, size: Size<AvailableSpace>) -> Result<(), taffy::TaffyError> {
        // Clone the Arc and take the measure cache so the closure can capture them
        // without holding a borrow of `self` while `self.tree` is mutably borrowed.
        let font_system = Arc::clone(&self.font_system);
        let mut measure_cache: HashMap<MeasureKey, Size<f32>> = std::mem::take(&mut self.measure_cache);
        let result = self
            .tree
            .compute_layout_with_measure(node, size, |inputs, _node_id, node_context, style| {
                taffy::compute_leaf_layout(
                    inputs,
                    style,
                    |_, basis| basis,
                    |known, available| measure_node(&font_system, &mut measure_cache, known, available, node_context),
                )
            });
        self.measure_cache = measure_cache;
        result
    }

    /// Put the items of every line box under `root` on a shared baseline (CSS 2 §10.8.1).
    ///
    /// Taffy cannot do this itself: a measured leaf - all of our text - reports no baseline, and
    /// block layout reports only a first one, where an inline-block's is its *last* line's. So the
    /// baselines are read off the laid-out tree here, each item that sits too high is pushed down
    /// with extra `margin-top`, and taffy runs again; the line box grows to fit, as CSS's would.
    /// A line whose items already agree - one font, no boxes - changes nothing and costs no rerun.
    /// Nested inline-blocks settle one level per round, so the rounds are capped.
    ///
    /// `vertical-align: top | bottom | middle | text-top | text-bottom` items are left where taffy
    /// put them, at the line's top; lengths, percentages, `sub` and `super` are treated as
    /// `baseline`.
    fn align_baselines(&mut self, layout_tree: &LayoutTree, root: TaffyNodeId, size: Size<AvailableSpace>) {
        let index = self.baseline_index.take().unwrap_or_else(|| BaselineIndex {
            line_boxes: self
                .anon_container_map
                .values()
                .chain(self.glue_map.values())
                .chain(&self.empty_lines)
                .copied()
                .collect(),
            dom_of: self
                .layout_taffy_mapping
                .iter()
                .filter_map(|(layout_id, taffy_id)| Some((*taffy_id, layout_tree.arena.get(layout_id)?.dom_node_id)))
                .collect(),
            authored_spaces: self
                .authored_spaces
                .iter()
                .filter_map(|layout_id| self.layout_taffy_mapping.get(layout_id).copied())
                .collect(),
        });
        let mut lines = Vec::new();
        let mut markers = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if index.line_boxes.contains(&node) {
                lines.push(node);
            }
            if let Some(item) = self.image_markers.get(&node) {
                markers.push((node, *item));
            }
            stack.extend(self.tree.children(node).unwrap_or_default());
        }
        if !lines.is_empty() {
            self.align_lines(layout_tree, &index, &lines, root, size);
        }
        if !markers.is_empty() {
            self.align_image_markers(layout_tree, &index, &markers, root, size);
        }
        self.baseline_index = Some(index);
    }

    /// Move each outside marker in `markers` so its baseline, the bottom of its image, is on its
    /// list item's first baseline. css-lists-3 §3.5 leaves the place of an outside marker open.
    /// A text marker stays at the top of the item's content box, which puts it level with the
    /// first line when both use one font; an image shorter than the line would end above the
    /// baseline there. A marker whose item has no line stays where it is.
    fn align_image_markers(
        &mut self,
        layout_tree: &LayoutTree,
        index: &BaselineIndex,
        markers: &[(TaffyNodeId, TaffyNodeId)],
        root: TaffyNodeId,
        size: Size<AvailableSpace>,
    ) {
        let ctx = BaselineCtx {
            line_boxes: &index.line_boxes,
            dom_of: &index.dom_of,
            authored_spaces: &index.authored_spaces,
            doc: &*layout_tree.render_tree.doc,
        };
        let mut changed = false;
        for &(marker, item) in markers {
            // The marker is out of flow, so the item's first baseline leaves it out.
            let (Some(item_baseline), Some(marker_baseline)) = (
                self.node_baseline(&ctx, item, false),
                self.node_baseline(&ctx, marker, false),
            ) else {
                continue;
            };
            let Ok(location) = self.tree.layout(marker).map(|layout| layout.location) else {
                continue;
            };
            let shift = item_baseline - (location.y + marker_baseline);
            if shift.abs() < 0.25 {
                continue;
            }
            let Ok(style) = self.tree.style(marker) else {
                continue;
            };
            let mut style = style.clone();
            let top = lpa_length(style.margin.top).unwrap_or(0.0);
            style.margin.top = LengthPercentageAuto::length(top + shift);
            changed |= self.tree.set_style(marker, style).is_ok();
        }
        if changed {
            if let Err(e) = self.compute_taffy(root, size) {
                log::warn!("Failed to lay out again after aligning the marker images: {:?}", e);
            }
        }
    }

    /// Move each outside marker image whose item's first baseline is a table's onto that table's
    /// first row as lattice placed it. The taffy pass put it on a guess: taffy lays a table out as
    /// flex boxes, without the border spacing and with every border whole, and the rows get
    /// their real places only in the table pass. The marker is out of flow, so moving its boxes
    /// moves nothing else.
    fn align_image_markers_on_tables(&mut self, layout_tree: &mut LayoutTree) {
        let Some(index) = self.baseline_index.take() else {
            return;
        };
        let doc = Arc::clone(&layout_tree.render_tree.doc);
        let ctx = BaselineCtx {
            line_boxes: &index.line_boxes,
            dom_of: &index.dom_of,
            authored_spaces: &index.authored_spaces,
            doc: &*doc,
        };
        let mut moves = Vec::new();
        for (marker, item) in self.image_markers.clone() {
            let Some(table) = self.baseline_table(&ctx, item) else {
                continue;
            };
            let layout_id = |taffy: TaffyNodeId| {
                let dom = index.dom_of.get(&taffy)?;
                self.dom_to_layout_mapping.get(dom).copied()
            };
            let (Some(table), Some(marker_id)) = (layout_id(table), layout_id(marker)) else {
                continue;
            };
            let image = index
                .dom_of
                .get(&marker)
                .and_then(|dom| self.dom_to_layout_mapping.get(&marker_image_of(*dom)))
                .and_then(|id| layout_tree.arena.get(id));
            let (Some(image), Some(baseline)) = (image, table_first_baseline(self, layout_tree, table)) else {
                continue;
            };
            // An image's baseline is its bottom margin edge.
            let bottom = image.box_model.margin_box.y + image.box_model.margin_box.height;
            moves.push((marker_id, baseline - bottom));
        }
        for (marker, shift) in moves {
            if shift.abs() > 0.01 {
                layout_tree.shift_subtree(marker, 0.0, shift);
            }
        }
        self.baseline_index = Some(index);
    }

    /// The table `node`'s first baseline comes from, if it comes from one: where
    /// [`Self::node_baseline`] walks down to, stopped at the table.
    fn baseline_table(&mut self, ctx: &BaselineCtx<'_>, node: TaffyNodeId) -> Option<TaffyNodeId> {
        if let Some(has_baseline) = Self::table_has_first_baseline(ctx, node) {
            return has_baseline.then_some(node);
        }
        if ctx.line_boxes.contains(&node) || self.tree.get_node_context(node).is_some() {
            return None;
        }
        for child in self.tree.children(node).unwrap_or_default() {
            if self.tree.style(child).is_ok_and(|s| s.position == Position::Absolute) {
                continue;
            }
            // A table whose first row has a cell has a first baseline, also when that row holds no
            // line (the bottom of its lowest cell), so it is looked for whether or not the walk
            // before lattice found one in the child. A child with a baseline and no table ends
            // the walk.
            if let Some(table) = self.baseline_table(ctx, child) {
                return Some(table);
            }
            if self.node_baseline(ctx, child, false).is_some() {
                return None;
            }
        }
        None
    }

    /// For a table, whether it has a first baseline (see [`super::table::has_first_baseline`]);
    /// `None` for anything else.
    fn table_has_first_baseline(ctx: &BaselineCtx<'_>, node: TaffyNodeId) -> Option<bool> {
        let &dom = ctx.dom_of.get(&node)?;
        let style = ctx.doc.computed_style(dom);
        (style.has(gosub_interface::style::Prop::Display)
            && matches!(style.box_group.display, CssDisplay::Table | CssDisplay::InlineTable))
        .then(|| super::table::has_first_baseline(ctx.doc, dom))
    }

    /// The rounds of [`Self::align_baselines`] over `lines`, the line boxes under `root`.
    fn align_lines(
        &mut self,
        layout_tree: &LayoutTree,
        index: &BaselineIndex,
        lines: &[TaffyNodeId],
        root: TaffyNodeId,
        size: Size<AvailableSpace>,
    ) {
        const MAX_ROUNDS: usize = 4;

        let ctx = BaselineCtx {
            line_boxes: &index.line_boxes,
            dom_of: &index.dom_of,
            authored_spaces: &index.authored_spaces,
            doc: &*layout_tree.render_tree.doc,
        };

        for _ in 0..MAX_ROUNDS {
            let mut changed = false;
            for line in lines {
                let mut spaces = Vec::new();
                for (item, shift, extent) in self.line_shifts(&ctx, *line, &mut spaces) {
                    changed |= self.shift_item(item, shift);
                    changed |= self.extend_item(item, extent);
                }
                for (item, starts_row) in spaces {
                    changed |= self.collapse_space(item, starts_row);
                }
            }
            if !changed {
                break;
            }
            if let Err(e) = self.compute_taffy(root, size) {
                log::warn!("Failed to lay out again after baseline alignment: {:?}", e);
                break;
            }
        }
    }

    /// How far down each item of `line` has to move for its row to share one baseline: zero for
    /// the item whose baseline is lowest, and for items that take no part. And how much bottom
    /// margin each needs on top of its own for the row to reach the strut's descent: the first
    /// item of a row that falls short gets it, the others none.
    ///
    /// Also hands back, in `spaces`, each space item of the line and whether it starts a row.
    fn line_shifts(
        &mut self,
        ctx: &BaselineCtx<'_>,
        line: TaffyNodeId,
        spaces: &mut Vec<(TaffyNodeId, bool)>,
    ) -> Vec<(TaffyNodeId, f32, f32)> {
        // Every item is aligned flex-start, so its margin box starts at its row's top; that is
        // how the wrapped rows - which taffy does not expose - are told apart.
        // Each row: its top, then its items with their baselines from that top.
        let mut rows: Vec<(f32, Vec<ItemBaseline>)> = Vec::new();
        for item in self.tree.children(line).unwrap_or_default() {
            if self.tree.style(item).is_ok_and(|s| s.position == Position::Absolute) {
                continue;
            }
            let Ok(layout) = self.tree.layout(item).copied() else {
                continue;
            };
            let css_margin_top = self
                .baseline_shifts
                .get(&item)
                .map_or(layout.margin.top, |(css, _)| *css);
            let baseline = self.item_baseline(ctx, item).map(|b| css_margin_top + b);
            let top = layout.location.y - layout.margin.top;
            match rows.iter_mut().find(|(row_top, _)| (row_top - top).abs() < 0.5) {
                Some((_, items)) => items.push((item, baseline)),
                None => rows.push((top, vec![(item, baseline)])),
            }
        }

        // Each line box starts with a strut in its block's font (CSS 2 §10.8.1): a row's baseline
        // is at least its ascent down, and the row reaches at least its descent below that.
        let strut = self.line_strut(ctx, line);

        let mut shifts = Vec::new();
        for (row, (_, mut items)) in rows.into_iter().enumerate() {
            // A row of only empty inline boxes and collapsed spaces is zero-height, strut and all
            // (CSS 2 §9.4.2).
            let strut = strut.filter(|_| !items.iter().all(|(item, _)| self.holds_nothing(ctx, *item)));
            // Spaces at either end of a row are removed in CSS (css-text-3 §4.1.2), so they take
            // no part: a space in a smaller font, moved down to the baseline, made the line taller.
            // That is the space before " (site)" when the site wraps after a long title.
            let space = |item: &TaffyNodeId| matches!(self.tree.get_node_context(*item), Some(TaffyContext::Text(t)) if !t.text.is_empty() && t.text.chars().all(char::is_whitespace));
            // An `&nbsp;` the word splitter kept is content, so the spaces at a row's start end at it.
            let first = items
                .iter()
                .take_while(|(item, _)| space(item) && !ctx.authored_spaces.contains(item))
                .count();
            let last = items.len() - items.iter().rev().take_while(|(item, _)| space(item)).count();
            // Only a space CSS collapses is removed at a line's start: source whitespace under
            // `white-space: normal`, not an `&nbsp;`, an ideographic space or a preserved one.
            // A collapsed space is drawn as one NBSP, the same as an `&nbsp;`, so the DOM text
            // behind it decides: an `&nbsp;` of its own has no ASCII whitespace in it. In a text
            // the word splitter cut up, the DOM text has spaces either way; it marked its `&nbsp;`s.
            let collapsible = |item: &TaffyNodeId| {
                if ctx.authored_spaces.contains(item) {
                    return false;
                }
                let Some(dom) = ctx.dom_of.get(item) else {
                    return false;
                };
                matches!(self.tree.get_node_context(*item), Some(TaffyContext::Text(t)) if is_collapsed_space(ctx.doc, *dom, &t.text))
            };
            for (i, (item, baseline)) in items.iter_mut().enumerate() {
                if i < first || i >= last {
                    *baseline = None;
                }
                // A space that ends a row may keep its width: it hangs past the row's end. One
                // in the middle must have it back if a relayout moved it there. The first row is
                // left alone: an inline box's first row can start in the middle of its parent's
                // line, where a space at its start is the one between two words.
                if i < first && row > 0 && collapsible(item) {
                    spaces.push((*item, true));
                } else if i < last && space(item) {
                    spaces.push((*item, false));
                }
            }
            let ascent = strut.map_or(f32::MIN, |(ascent, _)| ascent);
            let line_baseline = items.iter().filter_map(|(_, b)| *b).fold(ascent, f32::max);
            let row: Vec<(TaffyNodeId, f32)> = items
                .into_iter()
                .map(|(item, b)| (item, b.map_or(0.0, |b| line_baseline - b)))
                .collect();
            // The row's bottom once shifted, each item at its CSS bottom margin.
            let bottom = |this: &Self, (item, shift): (TaffyNodeId, f32)| -> Option<f32> {
                let layout = this.tree.layout(item).ok()?;
                let top = this
                    .baseline_shifts
                    .get(&item)
                    .map_or(layout.margin.top, |(css, _)| *css);
                let below = this
                    .strut_extents
                    .get(&item)
                    .map_or(layout.margin.bottom, |(css, _)| *css);
                Some(top + shift + layout.size.height + below)
            };
            let reach = row.iter().filter_map(|&item| bottom(self, item)).fold(0.0, f32::max);
            // Where the strut's descent ends; the item that gets the extent reaches down to it,
            // whichever item of the row was the lowest.
            let floor = strut
                .map(|(ascent, line_height)| line_baseline + line_height - ascent)
                .filter(|floor| *floor > reach);
            let mut extended = false;
            for (item, shift) in row {
                let extent = match floor {
                    Some(floor) if !extended && self.extendable(item) => {
                        extended = true;
                        bottom(self, (item, shift)).map_or(0.0, |bottom| (floor - bottom).max(0.0))
                    }
                    _ => 0.0,
                };
                shifts.push((item, shift, extent));
            }
        }
        shifts
    }

    /// The ascent and line height of the strut `line` starts with: its block's font at the line
    /// height its text gets, rounded up as a text item's height is. A glue box is part of the
    /// line it sits in, so it has that line's. `None` for a line in an anonymous box.
    fn line_strut(&mut self, ctx: &BaselineCtx<'_>, line: TaffyNodeId) -> Option<(f32, f32)> {
        let mut owner = self.tree.parent(line);
        while let Some(node) = owner.filter(|node| ctx.line_boxes.contains(node)) {
            owner = self.tree.parent(node);
        }
        let block = ctx.dom_of.get(&owner?).copied()?;
        let (ascent, line_height) = self.font_metrics(&strut_font_info(ctx.doc, block));
        Some((ascent, line_height.ceil()))
    }

    /// Whether `item` holds nothing a line box counts (CSS 2 §9.4.2): no text but collapsed
    /// spaces, no inline box with a margin, padding or border, nothing replaced and no other
    /// in-flow box. A line of only such items is zero-height and has no baseline.
    fn holds_nothing(&self, ctx: &BaselineCtx<'_>, item: TaffyNodeId) -> bool {
        if self.tree.style(item).is_ok_and(|s| s.position == Position::Absolute) {
            return true;
        }
        let dom = ctx.dom_of.get(&item).copied();
        match self.tree.get_node_context(item) {
            Some(TaffyContext::Text(text)) => {
                let Some(dom) = dom else {
                    return false;
                };
                text.text.chars().all(char::is_whitespace)
                    && !ctx.doc.computed_style(dom).inherited.white_space.preserves_spaces()
                    && ctx.doc.get_node_by_id(dom).is_some_and(
                        |n| matches!(&n.node_type, NodeType::Text(t) if t.chars().all(|c| c.is_ascii_whitespace())),
                    )
            }
            Some(_) => false,
            None => {
                let Ok(style) = self.tree.style(item) else {
                    return false;
                };
                if style.item_is_replaced {
                    return false;
                }
                // A glue box has no element of its own; an element has to be an inline box.
                if !ctx.line_boxes.contains(&item) {
                    let Some(dom) = dom else {
                        return false;
                    };
                    if ctx.doc.computed_style(dom).box_group.display != CssDisplay::Inline {
                        return false;
                    }
                }
                let margin_top = self.baseline_shifts.get(&item).map(|(css, _)| *css);
                let margin_bottom = self.strut_extents.get(&item).map(|(css, _)| *css);
                // A zero percentage is a zero edge, whatever it resolves against.
                let edge = |value: LengthPercentageAuto| match value.expand() {
                    taffy::ExpandedLengthPercentageAuto::Percent(0.0) => Some(0.0),
                    _ => lpa_length(value),
                };
                let margins = [
                    margin_top.or(edge(style.margin.top)),
                    margin_bottom.or(edge(style.margin.bottom)),
                    edge(style.margin.left),
                    edge(style.margin.right),
                ];
                let edges = [style.padding, style.border]
                    .into_iter()
                    .flat_map(|rect| [rect.top, rect.bottom, rect.left, rect.right])
                    .map(|value| edge(value.into()));
                if !margins.into_iter().chain(edges).all(|px| px == Some(0.0)) {
                    return false;
                }
                self.tree
                    .children(item)
                    .unwrap_or_default()
                    .into_iter()
                    .all(|child| self.holds_nothing(ctx, child))
            }
        }
    }

    /// Whether `item`'s bottom margin is a length that extra can be added to.
    fn extendable(&self, item: TaffyNodeId) -> bool {
        self.strut_extents.contains_key(&item)
            || self
                .tree
                .style(item)
                .is_ok_and(|style| lpa_length(style.margin.bottom).is_some())
    }

    /// Give `item` `extent` px of extra bottom margin. Returns whether that changed anything.
    fn extend_item(&mut self, item: TaffyNodeId, extent: f32) -> bool {
        let current = self.strut_extents.get(&item).copied();
        if (extent - current.map_or(0.0, |(_, e)| e)).abs() < 0.25 {
            return false;
        }
        let Ok(style) = self.tree.style(item) else {
            return false;
        };
        let mut style = style.clone();
        let Some(css_margin_bottom) = current.map(|(css, _)| css).or(lpa_length(style.margin.bottom)) else {
            return false;
        };
        style.margin.bottom = LengthPercentageAuto::length(css_margin_bottom + extent);
        if self.tree.set_style(item, style).is_err() {
            return false;
        }
        self.strut_extents.insert(item, (css_margin_bottom, extent));
        true
    }

    /// Take the indent off each line whose indented first item broke a word: the indent was for
    /// the first row only, and an item that wraps is one box, so all its rows had it. Such a line
    /// is left unindented, as the inline boxes that wrap by themselves are when the lines are
    /// built (see [`TaffyLayouter::segment_style`]). Only a layout shows whether a word broke; it
    /// did when its item came out narrower than the word. Returns whether anything changed.
    ///
    /// A relayout of the same tree at another width asks again, so the indent is put back first
    /// (see [`TaffyLayouter::reindent_words`]).
    fn unindent_broken_words(&mut self, layout_tree: &LayoutTree) -> bool {
        let mut changed = false;
        for i in 0..self.indented_words.len() {
            if self.indented_words[i].unindented {
                continue;
            }
            let words = self.indented_words[i].words.clone();
            let broke = words.iter().any(|(id, item)| {
                let laid_out = self.tree.layout(*item).map(|layout| f64::from(layout.size.width));
                matches!((laid_out, self.inline_item_width(layout_tree, id)), (Ok(laid_out), Some(word)) if laid_out + 0.5 < word)
            });
            if broke {
                changed |= self.set_word_indent(i, false);
            }
        }
        changed
    }

    /// Put back the indent [`TaffyLayouter::unindent_broken_words`] took off, before a layout at
    /// a width where the word may fit. Returns whether anything changed.
    fn reindent_words(&mut self) -> bool {
        let mut changed = false;
        for i in 0..self.indented_words.len() {
            if self.indented_words[i].unindented {
                changed |= self.set_word_indent(i, true);
            }
        }
        changed
    }

    /// Give the line of `indented_words[i]` its indent, or take it off.
    fn set_word_indent(&mut self, i: usize, indented: bool) -> bool {
        let line = &self.indented_words[i];
        let (first, line_node) = (line.first, line.line);
        let first_margin = if indented {
            line.first_margin.1.margin()
        } else {
            LengthPercentageAuto::length(line.first_margin.0)
        };
        let line_box = line.line_box.map(|(without, with)| {
            if indented {
                (with.0.margin(), with.1)
            } else {
                (LengthPercentageAuto::length(without.0), without.1)
            }
        });
        let mut changed = false;
        if let Ok(mut style) = self.tree.style(first).cloned() {
            style.margin.left = first_margin;
            changed |= self.tree.set_style(first, style).is_ok();
        }
        if let Some((margin, width)) = line_box {
            if let Ok(mut style) = self.tree.style(line_node).cloned() {
                style.margin.left = margin;
                if let Some(width) = width {
                    style.size.width = Dimension::from_length(width);
                }
                changed |= self.tree.set_style(line_node, style).is_ok();
            }
        }
        self.indented_words[i].unindented = !indented;
        changed
    }

    /// Take the width off a space that starts a row, or give it back to one that no longer does.
    /// The space before a wrapped word moved onto the next row with it and indented that row by
    /// a space: CSS removes a collapsible space at the start of a line (css-text-3 §4.1.2), so
    /// the second line of a wrapped Hacker News title started one space in. Returns whether
    /// anything changed.
    ///
    /// The height goes too. The relayout can put the emptied space back at the end of the row
    /// before, in the sliver a full row leaves; measured at that width it wrapped onto a second
    /// line of its own, and the row came out a line taller. So does the minimum width a space
    /// that may break inside words is given (see [`TaffyLayouter::narrowest_line`]), which kept it
    /// as wide as before.
    fn collapse_space(&mut self, item: TaffyNodeId, starts_row: bool) -> bool {
        let Ok(style) = self.tree.style(item) else {
            return false;
        };
        let mut style = style.clone();
        match (starts_row, self.collapsed_spaces.get(&item).copied()) {
            (true, None) => {
                // Spaces are given their width as a length; anything else is left be.
                let taffy::ExpandedDimension::Length(width) = style.size.width.expand() else {
                    return false;
                };
                // A space's height is `auto`, or a length where a line pinned it.
                let height = match style.size.height.expand() {
                    taffy::ExpandedDimension::Length(height) => Some(height),
                    _ => None,
                };
                let min_width = lpa_length(style.min_size.width);
                self.collapsed_spaces.insert(
                    item,
                    SpaceSize {
                        width,
                        height,
                        min_width,
                    },
                );
                style.size.width = Dimension::from_length(0.0);
                style.size.height = Dimension::from_length(0.0);
                style.min_size.width = LengthPercentageAuto::length(0.0);
            }
            (false, Some(size)) => {
                self.collapsed_spaces.remove(&item);
                style.size.width = Dimension::from_length(size.width);
                style.size.height = size.height.map_or(Dimension::auto(), Dimension::from_length);
                style.min_size.width = size
                    .min_width
                    .map_or(LengthPercentageAuto::auto(), LengthPercentageAuto::length);
            }
            _ => return false,
        }
        self.tree.set_style(item, style).is_ok()
    }

    /// The items whose top margin is not the one their baseline shift says.
    #[cfg(test)]
    pub(crate) fn stale_baseline_shifts(&self) -> Vec<TaffyNodeId> {
        self.baseline_shifts
            .iter()
            .filter(|(&item, &(css, shift))| {
                self.tree.style(item).map_or(true, |style| {
                    lpa_length(style.margin.top).is_none_or(|top| (top - (css + shift)).abs() >= 0.25)
                })
            })
            .map(|(&item, _)| item)
            .collect()
    }

    /// Give `item` `shift` px of extra top margin. Returns whether that changed anything.
    fn shift_item(&mut self, item: TaffyNodeId, shift: f32) -> bool {
        let current = self.baseline_shifts.get(&item).copied();
        if (shift - current.map_or(0.0, |(_, s)| s)).abs() < 0.25 {
            return false;
        }
        let Ok(style) = self.tree.style(item) else {
            return false;
        };
        let mut style = style.clone();
        // An `auto` or percentage margin cannot simply be added to; leave such items be.
        let Some(css_margin_top) = current.map(|(css, _)| css).or(lpa_length(style.margin.top)) else {
            return false;
        };
        style.margin.top = LengthPercentageAuto::length(css_margin_top + shift);
        if self.tree.set_style(item, style).is_err() {
            return false;
        }
        self.baseline_shifts.insert(item, (css_margin_top, shift));
        true
    }

    /// Where `item`'s baseline is, down from its border-box top, as an item on a line - or `None`
    /// when it takes no part in baseline alignment.
    fn item_baseline(&mut self, ctx: &BaselineCtx<'_>, item: TaffyNodeId) -> Option<f32> {
        // A glue box is one row of a line's items, aligned among themselves: its baseline is theirs.
        if ctx.line_boxes.contains(&item) {
            return self.node_baseline(ctx, item, false);
        }
        let layout = *self.tree.layout(item).ok()?;
        // The bottom margin edge: the baseline of a replaced box, or of a box with no line in it.
        // Its own margin, not what the strut added to reach the line's descent below it.
        let margin_bottom = self
            .strut_extents
            .get(&item)
            .map_or(layout.margin.bottom, |(css, _)| *css);
        let bottom = layout.size.height + margin_bottom;
        let style = ctx.dom_of.get(&item).map(|dom| ctx.doc.computed_style(*dom));
        if let Some(style) = &style {
            if style.has(gosub_interface::style::Prop::VerticalAlign)
                && matches!(
                    style.box_group.vertical_align,
                    CssVerticalAlign::Top
                        | CssVerticalAlign::Bottom
                        | CssVerticalAlign::Middle
                        | CssVerticalAlign::TextTop
                        | CssVerticalAlign::TextBottom
                )
            {
                return None;
            }
        }

        match self.tree.get_node_context(item).cloned() {
            Some(TaffyContext::Text(text)) => Some(self.font_metrics(&text.font_info).0),
            Some(TaffyContext::Image(_) | TaffyContext::Svg(_)) => Some(bottom),
            // A control that shows a line of text keeps it centred; its baseline is that text's.
            Some(TaffyContext::FormControl(control)) => match control.control {
                FormControl::TextField { multiline: false, .. }
                | FormControl::Button { .. }
                | FormControl::Select { .. } => {
                    let (ascent, line_height) = self.font_metrics(&control.font_info);
                    Some((layout.size.height - line_height) / 2.0 + ascent)
                }
                _ => Some(bottom),
            },
            // An `<img>` still loading has no context yet, and is replaced all the same: its
            // baseline does not wait for its pixels.
            None if self.tree.style(item).is_ok_and(|style| style.item_is_replaced) => Some(bottom),
            None => {
                let style = style?;
                match style.box_group.display {
                    CssDisplay::InlineBlock => {
                        // CSS 2 §10.8.1: the last line box's baseline, unless the box clips.
                        let clips = style.box_group.overflow_x != CssOverflow::Visible
                            || style.box_group.overflow_y != CssOverflow::Visible;
                        if clips {
                            Some(bottom)
                        } else {
                            Some(self.node_baseline(ctx, item, true).unwrap_or(bottom))
                        }
                    }
                    // A table's baseline is its first row's, a flex or grid container's its
                    // first line's.
                    CssDisplay::InlineTable | CssDisplay::Table | CssDisplay::InlineFlex | CssDisplay::InlineGrid => {
                        Some(self.node_baseline(ctx, item, false).unwrap_or(bottom))
                    }
                    // An inline box: its first line. An empty one has none and takes no part.
                    _ => self.node_baseline(ctx, item, false),
                }
            }
        }
    }

    /// The first (or `last`) baseline inside `node`, down from its border-box top.
    fn node_baseline(&mut self, ctx: &BaselineCtx<'_>, node: TaffyNodeId, last: bool) -> Option<f32> {
        // A table's first baseline is its first row's, and a row without a cell has none
        // (css-tables-3 §3.10.2), whatever lines its later rows hold.
        if !last && Self::table_has_first_baseline(ctx, node) == Some(false) {
            return None;
        }
        if ctx.line_boxes.contains(&node) {
            // The line's first or last row: the one with the smallest or largest top. A row
            // with nothing on the baseline, a `<br>` alone, has the strut's.
            let ascent = self.line_strut(ctx, node).map(|(ascent, _)| ascent);
            let mut rows: Vec<(f32, Option<f32>)> = Vec::new();
            for item in self.tree.children(node).unwrap_or_default() {
                if self.tree.style(item).is_ok_and(|s| s.position == Position::Absolute) {
                    continue;
                }
                let Ok(layout) = self.tree.layout(item).copied() else {
                    continue;
                };
                let top = layout.location.y - layout.margin.top;
                let baseline = self
                    .item_baseline(ctx, item)
                    .map(|baseline| layout.location.y + baseline)
                    .or(ascent
                        .filter(|_| !self.holds_nothing(ctx, item))
                        .map(|ascent| top + ascent));
                match rows.iter_mut().find(|(row_top, _)| (row_top - top).abs() < 0.5) {
                    Some((_, row_baseline)) => {
                        *row_baseline = match (*row_baseline, baseline) {
                            (Some(a), Some(b)) => Some(a.max(b)),
                            (a, b) => a.or(b),
                        }
                    }
                    None => rows.push((top, baseline)),
                }
            }
            // A line a `<br>` makes on its own has no items, and still its strut.
            if self.tree.children(node).is_ok_and(|items| items.is_empty()) {
                return ascent;
            }
            let rows: Vec<(f32, f32)> = rows.into_iter().filter_map(|(top, b)| Some((top, b?))).collect();
            let pick = |a: &&(f32, f32), b: &&(f32, f32)| a.0.total_cmp(&b.0);
            let row = if last {
                rows.iter().max_by(pick)
            } else {
                rows.iter().min_by(pick)
            };
            return row.map(|(_, baseline)| *baseline);
        }

        match self.tree.get_node_context(node).cloned() {
            Some(TaffyContext::Text(text)) => {
                let (ascent, line_height) = self.font_metrics(&text.font_info);
                let height = self.tree.layout(node).ok()?.size.height;
                Some(if last { height - line_height + ascent } else { ascent })
            }
            Some(_) => None,
            None => {
                let mut children = self.tree.children(node).unwrap_or_default();
                if last {
                    children.reverse();
                }
                for child in children {
                    if self.tree.style(child).is_ok_and(|s| s.position == Position::Absolute) {
                        continue;
                    }
                    if let Some(baseline) = self.node_baseline(ctx, child, last) {
                        return Some(self.tree.layout(child).ok()?.location.y + baseline);
                    }
                }
                None
            }
        }
    }

    /// `font_info`'s first-line ascent, half-leading included, and its line height.
    fn font_metrics(&mut self, font_info: &FontInfo) -> (f32, f32) {
        let key = (
            font_info.family.clone(),
            (font_info.size as f32).to_bits(),
            font_info.weight,
            font_info.line_height.map_or(u32::MAX, |v| (v as f32).to_bits()),
        );
        if let Some(metrics) = self.font_metrics.get(&key) {
            return *metrics;
        }
        let style = gosub_interface::font_system::TextStyle {
            family: font_info.family.clone(),
            size: font_info.size as f32,
            weight: gosub_interface::font_system::FontWeight(font_info.weight.clamp(1, 1000) as u16),
            style: gosub_interface::font::FontStyle::Normal,
            stretch: gosub_interface::font_system::FontStretch::NORMAL,
            line_height: font_info.line_height.map(|v| v as f32),
            letter_spacing: 0.0,
            max_width: None,
            align: gosub_interface::font_system::TextAlign::Start,
            word_break: font_info.word_break,
            overflow_wrap: font_info.overflow_wrap,
            display_scale: 1.0,
        };
        let shaped = self.font_system.lock().shape("x", &style);
        let metrics = (shaped.ascent, shaped.line_height);
        self.font_metrics.insert(key, metrics);
        metrics
    }

    pub(super) fn dom_to_layout_mapping(&self) -> &HashMap<DomNodeId, LayoutElementId> {
        &self.dom_to_layout_mapping
    }

    /// The settled static offset of the absolutely positioned table `id`, if a pass replays one.
    pub(super) fn table_static_offset(&self, id: DomNodeId) -> Option<f64> {
        self.table_static_offsets.get(&id).copied()
    }

    /// Note the static offset the table pass used for the table `id`.
    pub(super) fn record_table_static_offset(&mut self, id: DomNodeId, offset: f64) {
        self.used_static_offsets.insert(id, offset);
    }

    /// The word boxes of a text node that was split into words, which `dom_to_layout_mapping`
    /// does not hold.
    pub(super) fn text_words(&self, text: DomNodeId) -> &[LayoutElementId] {
        self.text_words.get(&text).map_or(&[], Vec::as_slice)
    }

    /// Measure a cell subtree's max-content border-box width: one taffy compute
    /// with MaxContent available space. Box models in the LayoutTree are
    /// untouched (the subsequent `relayout_cell` at the final width rewrites
    /// taffy's internal layout anyway).
    ///
    /// Min-content is deliberately NOT asked of taffy: while an inline-block was a
    /// non-wrapping flex row, taffy's min-content of a cell holding one summed
    /// every item in it - Wikipedia's comma-separated infobox lists came out as
    /// one 1100px unbreakable run and the 22em infobox grew past the page.
    /// The widest unbreakable *word* is what min-content means, and
    /// `word_width` measures that through the same shaper.
    /// Ascent of `text`'s first line under `font_info` - the distance from the line-box
    /// top to the first baseline, as the font system will paint it (half-leading included
    /// for an explicit line-height). Used for table-cell baseline alignment.
    /// The ascent of the strut that a line in `block` starts with, half-leading included: where
    /// the baseline of a line with nothing on it sits below the line's top.
    pub(super) fn strut_ascent(&self, doc: &dyn PipelineDocument, block: DomNodeId) -> Option<f32> {
        self.first_line_ascent("x", &strut_font_info(doc, block))
    }

    pub(super) fn first_line_ascent(&self, text: &str, font_info: &crate::common::font::FontInfo) -> Option<f32> {
        if text.is_empty() {
            return None;
        }
        let style = gosub_interface::font_system::TextStyle {
            family: font_info.family.clone(),
            size: font_info.size as f32,
            weight: gosub_interface::font_system::FontWeight(font_info.weight.clamp(1, 1000) as u16),
            style: gosub_interface::font::FontStyle::Normal,
            stretch: gosub_interface::font_system::FontStretch::NORMAL,
            line_height: font_info.line_height.map(|v| v as f32),
            letter_spacing: font_info.letter_spacing as f32,
            max_width: None,
            align: gosub_interface::font_system::TextAlign::Start,
            word_break: font_info.word_break,
            overflow_wrap: font_info.overflow_wrap,
            display_scale: 1.0,
        };
        let shaped = self.font_system.lock().shape(text, &style);
        (shaped.ascent > 0.0).then_some(shaped.ascent)
    }

    pub(super) fn measure_max_content_width(&mut self, cell_layout_id: LayoutElementId) -> Option<f32> {
        let &taffy_id = self.layout_taffy_mapping.get(&cell_layout_id)?;

        let size = Size {
            width: AvailableSpace::MaxContent,
            height: AvailableSpace::MaxContent,
        };
        if self.compute_taffy(taffy_id, size).is_err() {
            return None;
        }
        Some(self.tree.layout(taffy_id).map(|l| l.size.width).unwrap_or(0.0))
    }

    /// Width of one unbreakable run of text under `font_info`, measured unconstrained
    /// through the layouter's shared measurement cache - the same shaping taffy already did
    /// for that word, so a table pass adds no shaping of its own.
    pub(super) fn word_width(&mut self, run: &str, font_info: &crate::common::font::FontInfo) -> f32 {
        measure_str_cached(
            run,
            font_info,
            MAX_CONTENT_WIDTH,
            &self.font_system,
            &mut self.measure_cache,
        )
        .width
    }

    /// The min-content width of one whitespace-separated word: the whole word, unless the breaks
    /// `word-break` or `overflow-wrap` allow inside it count towards min-content, in which case
    /// it is as narrow as the shaper can break it.
    pub(super) fn min_content_word_width(&mut self, word: &str, font_info: &crate::common::font::FontInfo) -> f32 {
        min_content_word_width(word, font_info, &self.font_system, &mut self.measure_cache)
    }

    /// Override the cell's border widths in its taffy style with the collapse
    /// layout borders (half the resolved boundary width per edge) - every
    /// later measure/re-layout of the cell then agrees with lattice's
    /// collapse geometry.
    pub(super) fn set_cell_borders(&mut self, cell_layout_id: LayoutElementId, borders: gosub_lattice::BoxEdges) {
        let Some(&taffy_id) = self.layout_taffy_mapping.get(&cell_layout_id) else {
            return;
        };
        let Ok(style) = self.tree.style(taffy_id) else {
            return;
        };
        let mut style = style.clone();
        style.border.top = LengthPercentage::length(borders.top as f32);
        style.border.right = LengthPercentage::length(borders.right as f32);
        style.border.bottom = LengthPercentage::length(borders.bottom as f32);
        style.border.left = LengthPercentage::length(borders.left as f32);
        if let Err(e) = self.tree.set_style(taffy_id, style) {
            log::warn!(
                "lattice: failed to set collapsed borders for {:?}: {:?}",
                cell_layout_id,
                e
            );
        }
    }

    /// Re-run taffy layout for a single table-cell subtree at the border-box
    /// width lattice assigned to it, then rewrite the subtree's box models
    /// anchored at the cell's current absolute position (lattice repositions the
    /// cell itself afterwards via `apply_positions`). Returns the cell's
    /// content-box height at that width, or `None` when the cell is unknown or
    /// the compute fails.
    ///
    /// Captions come through here too, at the width lattice gives them.
    ///
    /// `padding` is the cell's padding as lattice resolved it. Its percentages resolve against
    /// the table, which taffy, with the cell as the root, cannot see, so it replaces the cell's
    /// own padding for this compute.
    ///
    /// Measured, the cell's height is auto and so are the percentage heights under it, and the
    /// height returned is its content box. At a final height, percentage heights under it resolve
    /// against that, and the height returned is what its children take up.
    pub(super) fn relayout_cell(
        &mut self,
        layout_tree: &mut LayoutTree,
        cell_layout_id: LayoutElementId,
        border_box_width: f32,
        padding: gosub_lattice::BoxEdges,
        height: CellHeight,
    ) -> Option<f32> {
        let &taffy_id = self.layout_taffy_mapping.get(&cell_layout_id)?;
        let (old_origin, vertical_edges) = layout_tree.get_node_by_id(cell_layout_id).map(|el| {
            let bm = &el.box_model;
            (
                Coordinate::new(bm.border_box.x, bm.border_box.y),
                bm.border.top + bm.border.bottom + padding.top + padding.bottom,
            )
        })?;

        // Lattice has settled the cell's width; its own `width` is one of the inputs to that and
        // has done its job. Left in the style, a percentage would resolve a second time, now
        // against the cell itself, since the cell is the root here: `width: 1%` on a 50px cell
        // made a 0.5px box and squeezed the content to nothing. The same goes for a caption's
        // width, which lattice resolves against the table wrapper.
        let original = self.tree.style(taffy_id).ok()?.clone();
        let mut fixed = original.clone();
        fixed.padding = taffy::Rect {
            left: LengthPercentage::length(padding.left as f32),
            right: LengthPercentage::length(padding.right as f32),
            top: LengthPercentage::length(padding.top as f32),
            bottom: LengthPercentage::length(padding.bottom as f32),
        };
        // In the cell's own box-sizing: switching it would also change what its `height`
        // measures.
        let width = match fixed.box_sizing {
            BoxSizing::ContentBox => {
                let basis = Some(border_box_width);
                let edges =
                    fixed.padding.resolve_or_zero(basis, |_, b| b) + fixed.border.resolve_or_zero(basis, |_, b| b);
                (border_box_width - edges.horizontal_axis_sum()).max(0.0)
            }
            BoxSizing::BorderBox => border_box_width,
        };
        fixed.size.width = Dimension::length(width);
        fixed.min_size.width = LengthPercentageAuto::auto();
        fixed.max_size.width = LengthPercentageAuto::auto();
        if let Err(e) = self.tree.set_style(taffy_id, fixed) {
            log::warn!("lattice: cell re-layout failed for {:?}: {:?}", cell_layout_id, e);
            return None;
        }

        let size = Size {
            width: AvailableSpace::Definite(border_box_width),
            height: match height {
                CellHeight::Measure { .. } => AvailableSpace::MaxContent,
                CellHeight::Final { height, .. } => AvailableSpace::Definite(height),
            },
        };
        // A cell's `height` is a minimum that lattice applies to the row (CSS 2 §17.5.3), and its
        // `max-height` is undefined (§10.7), so neither caps what is measured here. For this
        // compute only: the first pass keeps them, and the table's first height with them.
        let Ok(mut measured) = self.tree.style(taffy_id).cloned() else {
            self.restore_cell(taffy_id, &original, Vec::new());
            return None;
        };
        measured.size.height = match height {
            CellHeight::Final { height, .. } if measured.box_sizing == BoxSizing::ContentBox => {
                Dimension::length((f64::from(height) - vertical_edges).max(0.0) as f32)
            }
            CellHeight::Final { height, .. } => Dimension::length(height),
            CellHeight::Measure { .. } => Dimension::auto(),
        };
        measured.max_size.height = LengthPercentageAuto::auto();
        if self.tree.set_style(taffy_id, measured).is_err() {
            self.restore_cell(taffy_id, &original, Vec::new());
            return None;
        }
        let saved = self.set_percent_heights_under(layout_tree, cell_layout_id, taffy_id, height);
        if let Err(e) = self.compute_taffy(taffy_id, size) {
            log::warn!("lattice: cell re-layout failed for {:?}: {:?}", cell_layout_id, e);
            self.restore_cell(taffy_id, &original, saved);
            return None;
        }
        // The cell's lines wrap at its new width, so their rows - and the baselines shared
        // along them - are not the ones the full layout aligned.
        self.align_baselines(layout_tree, taffy_id, size);

        // The cell is the computation root, so its taffy location is meaningless
        // here; cancel it out so the subtree stays anchored at the cell's
        // current absolute position.
        let root_location = self
            .tree
            .layout(taffy_id)
            .map(|l| Coordinate::new(l.location.x as f64, l.location.y as f64))
            .unwrap_or(Coordinate::ZERO);
        let offset = Coordinate::new(old_origin.x - root_location.x, old_origin.y - root_location.y);
        self.populate_boxmodel(layout_tree, cell_layout_id, offset, border_box_width as f64);

        self.restore_cell(taffy_id, &original, saved);

        if matches!(height, CellHeight::Measure { .. }) {
            let el = layout_tree.get_node_by_id(cell_layout_id)?;
            return Some(el.box_model.content_box.height as f32);
        }
        // From taffy: an anonymous line box, a blank line from a `<br>` say, has no layout element.
        // An absolutely positioned child takes up no room; a float, absolute in taffy, does.
        let doc = &layout_tree.render_tree.doc;
        let out_of_flow: Vec<TaffyNodeId> = layout_tree
            .get_node_by_id(cell_layout_id)?
            .children
            .iter()
            .filter(|&&child| {
                layout_tree.get_node_by_id(child).is_some_and(|el| {
                    let position = doc.computed_style(el.dom_node_id).box_group.position;
                    matches!(position, CssPosition::Absolute | CssPosition::Fixed)
                })
            })
            .filter_map(|child| self.layout_taffy_mapping.get(child).copied())
            .collect();
        let cell = self.tree.layout(taffy_id).ok()?;
        let top = cell.border.top + cell.padding.top;
        let bottom = self
            .tree
            .children(taffy_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|child| !out_of_flow.contains(child))
            .filter_map(|child| self.tree.layout(child).ok())
            .map(|child| child.location.y + child.size.height + child.margin.bottom)
            .fold(top, f32::max);
        Some(bottom - top)
    }

    /// The boxes under a cell whose percentage height resolves against it: its block children,
    /// and the items on its lines.
    fn percent_heights_under(
        &self,
        layout_tree: &LayoutTree,
        cell_layout_id: LayoutElementId,
        cell: TaffyNodeId,
    ) -> Vec<PercentHeight> {
        let doc = &layout_tree.render_tree.doc;
        let mut found = Vec::new();
        let mut stack = layout_tree
            .get_node_by_id(cell_layout_id)
            .map(|el| el.children.clone())
            .unwrap_or_default();
        while let Some(id) = stack.pop() {
            let Some(el) = layout_tree.get_node_by_id(id) else {
                continue;
            };
            stack.extend(el.children.iter().copied());
            let Some(&node) = self.layout_taffy_mapping.get(&id) else {
                continue;
            };
            let line_fraction = match self.percent_line_items.get(&node) {
                Some(&(line, fraction)) if self.block_around(line) == Some(cell) => Some(fraction),
                Some(_) => continue,
                None => None,
            };
            let percent = self
                .tree
                .style(node)
                .is_ok_and(|style| matches!(style.size.height.expand(), taffy::ExpandedDimension::Percent(_)));
            if line_fraction.is_none() && !(percent && self.tree.parent(node) == Some(cell)) {
                continue;
            }
            let style = doc.computed_style(el.dom_node_id);
            found.push(PercentHeight {
                node,
                line_fraction,
                out_of_flow: matches!(style.box_group.position, CssPosition::Absolute | CssPosition::Fixed),
                scroller: [style.box_group.overflow_x, style.box_group.overflow_y]
                    .into_iter()
                    .any(|o| matches!(o, CssOverflow::Auto | CssOverflow::Scroll)),
            });
        }
        found
    }

    /// Whether anything under the cell has a percentage height that resolves against it: in flow,
    /// and absolutely positioned.
    pub(super) fn percent_heights_under_cell(
        &self,
        layout_tree: &LayoutTree,
        cell_layout_id: LayoutElementId,
    ) -> (bool, bool) {
        let Some(&cell) = self.layout_taffy_mapping.get(&cell_layout_id) else {
            return (false, false);
        };
        let found = self.percent_heights_under(layout_tree, cell_layout_id, cell);
        (
            found.iter().any(|p| !p.out_of_flow),
            found.iter().any(|p| p.out_of_flow),
        )
    }

    /// Set the percentage heights under a cell for one `relayout_cell` compute, and return the
    /// heights to put back. In flow and measured, they count as auto - as 0 for a scroller under a
    /// cell whose height they will resolve against later (css-tables-3 §3.10.6). At the final
    /// height, a line item's is set from the cell's, which taffy cannot do through the line box,
    /// and where they do not resolve they stay auto. An absolutely positioned box's always
    /// resolves against its containing block (CSS 2 §10.5), in taffy.
    fn set_percent_heights_under(
        &mut self,
        layout_tree: &LayoutTree,
        cell_layout_id: LayoutElementId,
        cell: TaffyNodeId,
        height: CellHeight,
    ) -> Vec<(TaffyNodeId, Dimension)> {
        let basis = match height {
            CellHeight::Final { .. } => self.definite_content_height(cell, None, 0),
            CellHeight::Measure { .. } => None,
        };
        let mut saved = Vec::new();
        for item in self.percent_heights_under(layout_tree, cell_layout_id, cell) {
            if item.out_of_flow {
                continue;
            }
            let Ok(style) = self.tree.style(item.node).cloned() else {
                continue;
            };
            let set = match (height, item.line_fraction, basis) {
                (CellHeight::Measure { specified }, _, _) => {
                    if specified && item.scroller && !style.item_is_replaced {
                        Dimension::length(0.0)
                    } else {
                        Dimension::auto()
                    }
                }
                (CellHeight::Final { specified: false, .. }, _, _) => Dimension::auto(),
                (CellHeight::Final { .. }, Some(fraction), Some(basis)) => Dimension::length(fraction * basis),
                // A block child's resolves against the cell's height in taffy.
                (CellHeight::Final { .. }, _, _) => continue,
            };
            let old = style.size.height;
            let mut changed = style;
            changed.size.height = set;
            if self.tree.set_style(item.node, changed).is_ok() {
                saved.push((item.node, old));
            }
        }
        saved
    }

    /// Put back the sizes and padding `relayout_cell` set for one compute, from the cell's
    /// `original` style and the heights `saved` under it. Only those: a baseline shift made
    /// meanwhile stays.
    fn restore_cell(&mut self, cell: TaffyNodeId, original: &Style, saved: Vec<(TaffyNodeId, Dimension)>) {
        if let Ok(mut style) = self.tree.style(cell).cloned() {
            style.size = original.size;
            style.min_size.width = original.min_size.width;
            style.max_size = original.max_size;
            style.padding = original.padding;
            let _ = self.tree.set_style(cell, style);
        }
        for (node, height) in saved {
            if let Ok(mut style) = self.tree.style(node).cloned() {
                style.size.height = height;
                let _ = self.tree.set_style(node, style);
            }
        }
    }

    fn populate_boxmodel(
        &self,
        layout_tree: &mut LayoutTree,
        layout_node_id: LayoutElementId,
        offset: Coordinate,
        parent_content_width: f64,
    ) {
        let Some(taffy_node_id) = self.layout_taffy_mapping.get(&layout_node_id) else {
            log::warn!("No taffy mapping for layout node {:?}", layout_node_id);
            return;
        };
        let Ok(layout) = self.tree.layout(*taffy_node_id) else {
            log::warn!("Failed to get taffy layout for node {:?}", taffy_node_id);
            return;
        };
        let mut layout = *layout;
        // Baseline alignment moves a box down through its top margin, and the strut reaches
        // below it through its bottom one. Both are the line's, not the box's: its margin box (a
        // hit region, say) is its CSS margin around its border box.
        if let Some((css_margin_top, _)) = self.baseline_shifts.get(taffy_node_id) {
            layout.margin.top = *css_margin_top;
        }
        if let Some((css_margin_bottom, _)) = self.strut_extents.get(taffy_node_id) {
            layout.margin.bottom = *css_margin_bottom;
        }

        // The anonymous flex container wrapping this node *is* its line box.
        let line_box_width = self
            .anon_container_map
            .get(&layout_node_id)
            .and_then(|anon| self.tree.layout(*anon).ok())
            .map(|l| l.size.width as f64);

        let Some(el) = layout_tree.get_node_by_id_mut(layout_node_id) else {
            log::warn!("Layout node {:?} not found in arena", layout_node_id);
            return;
        };
        el.box_model = taffy_layout_to_boxmodel(&layout, offset);
        // For text nodes, available_width is the wrap limit passed to the renderer, so it has to
        // be the width of the *line box*, not of the block. The two differ when a float shortens
        // the line boxes: shaping at the block's width there would lay the text out in one long
        // run straight through the float. Fall back to the block's content width for text that is
        // not inside an anonymous line container.
        if let ElementContext::Text(ref mut text_ctx) = el.context {
            text_ctx.available_width = line_box_width.unwrap_or(parent_content_width);
        }
        let my_content_width = el.box_model.content_box.width;
        let child_ids = el.children.clone();

        // Inline elements (those placed in an anonymous flex container by their parent) do not
        // establish a new containing block. Their children should inherit the enclosing block's
        // content width so that Skia uses the same wrap boundary that Parley used during layout.
        // Without this, Skia receives the inline element's shrunk natural width and wraps text
        // that Parley measured as a single line, causing height mismatches and overlapping content.
        let is_inline_node = self.anon_container_map.contains_key(&layout_node_id);
        let content_width_for_children = if is_inline_node {
            parent_content_width
        } else {
            my_content_width
        };

        // Absolute position of this node's content area - used as the base offset for direct children.
        let children_offset = Coordinate::new(offset.x + layout.location.x as f64, offset.y + layout.location.y as f64);

        for child_id in child_ids {
            // If this child lives inside an anonymous flex container (created by process_inlines),
            // its taffy position is relative to that container, not to the current node. Add the
            // anonymous container's own taffy-computed offset so the absolute position is correct.
            let anon_offset = if let Some(&anon_taffy_id) = self.anon_container_map.get(&child_id) {
                if let Ok(anon_layout) = self.tree.layout(anon_taffy_id) {
                    Coordinate::new(anon_layout.location.x as f64, anon_layout.location.y as f64)
                } else {
                    Coordinate::ZERO
                }
            } else {
                Coordinate::ZERO
            };
            let glue_offset = self
                .glue_map
                .get(&child_id)
                .and_then(|glue| self.tree.layout(*glue).ok())
                .map_or(Coordinate::ZERO, |l| {
                    Coordinate::new(l.location.x as f64, l.location.y as f64)
                });
            let anon_offset = Coordinate::new(anon_offset.x + glue_offset.x, anon_offset.y + glue_offset.y);

            self.populate_boxmodel(
                layout_tree,
                child_id,
                Coordinate::new(children_offset.x + anon_offset.x, children_offset.y + anon_offset.y),
                content_width_for_children,
            );
        }
    }

    fn generate_tree(&mut self, render_tree: RenderTree, root_id: RenderNodeId) -> LayoutTree {
        self.measure_cache.clear();
        // A font registered since the last tree changes metrics as well as widths.
        self.font_metrics.clear();
        self.tree = SendTaffyTree(TaffyTree::new());
        // Taffy's built-in rounding snaps layout values to integer CSS pixels, which causes
        // text containers to lose sub-pixel width (e.g. 52.344 -> 52.0). This makes pango
        // render at a surface too narrow for the text and produces spurious line wraps.
        // Our renderer handles DPR scaling itself via ceil(width) * dpr, so we disable
        // taffy's rounding here.
        self.tree.disable_rounding();
        self.root_id = TaffyNodeId::new(0); // Will be filled in later
        self.layout_taffy_mapping.clear();
        self.anon_container_map.clear();
        self.empty_lines.clear();
        self.dom_to_layout_mapping.clear();
        self.flattened_inlines.clear();
        self.text_words.clear();
        self.authored_spaces.clear();
        self.banded_percent_indents.clear();
        self.glue_map.clear();
        self.tab_stops.clear();
        self.lines_started.clear();
        self.indented_words.clear();
        self.baseline_shifts.clear();
        self.strut_extents.clear();
        self.image_markers.clear();
        self.collapsed_spaces.clear();
        self.baseline_index = None;
        self.percent_line_items.clear();
        self.inline_level.clear();
        self.positioned.clear();

        let mut layout_tree = LayoutTree {
            render_tree,
            arena: HashMap::new(),
            root_id: LayoutElementId::new(0), // Will be filled in later
            next_node_id: Arc::new(RwLock::new(LayoutElementId::new(0))),
            root_dimension: geo::Dimension::ZERO,
            popup: None,
        };

        let Some((layout_element_root_id, taffy_root_id)) = self.generate_taffy_element(&mut layout_tree, root_id, 0)
        else {
            log::error!("Failed to generate taffy element for root node {:?}", root_id);
            return layout_tree;
        };

        layout_tree.root_id = layout_element_root_id;
        self.root_id = taffy_root_id;

        layout_tree
    }

    // Process inline elements by adding them to the taffy tree, wrapped in anonymous flex
    // containers. A run with no `<br>` produces a single wrapping container (the old behaviour); a
    // run containing `<br>` is split into one container per line box, which the block parent stacks
    // vertically - that is how a `<br>` becomes a line break.
    fn process_inlines(
        &mut self,
        layout_tree: &LayoutTree,
        current_inline_group: &[InlineEntry],
        element_node: &mut LayoutElementNode,
        leaf_id: TaffyNodeId,
        justify: Option<taffy::JustifyContent>,
    ) {
        log::debug!("Processing inline elements: {:?}", current_inline_group.len());

        if current_inline_group.is_empty() {
            return;
        }

        // Line boxes beside a float are shorter than the ones below it, and the anonymous
        // container *is* the line box here, so a block crossed by a float needs one container per
        // band rather than one for the whole block. `cursor` carries the position in that band
        // list across the whole block, including over `<br>` boundaries.
        // A table cell is a flex column, so the axis that moves a line box across the cell is the
        // cross axis - the cell's `align_items`, set from its `text-align`. An `align_self` on the
        // line box would override that, so inside a cell it is left off. Wikipedia's infobox
        // section headers are `text-align: center` and came out flush left for want of this.
        let block_style = layout_tree.render_tree.doc.computed_style(element_node.dom_node_id);
        let line_style = LineStyle {
            justify,
            cell_aligned: matches!(block_style.box_group.display, CssDisplay::TableCell),
            no_wrap: matches!(block_style.inherited.white_space, WhiteSpace::NoWrap | WhiteSpace::Pre),
            // The line boxes of an inline box whose content cannot outgrow its container take that
            // container's width, so a percentage on an inline-level child has something definite to
            // resolve against. The inline box itself is widened to match in `extract_taffy_data`.
            full_width: layout_tree
                .render_tree
                .doc
                .get_node_by_id(element_node.dom_node_id)
                .is_some_and(|node| {
                    matches!(
                        layout_tree
                            .render_tree
                            .doc
                            .computed_style(element_node.dom_node_id)
                            .declared_display(),
                        None | Some(CssDisplay::Inline)
                    ) && self.inline_box_content_is_container_bound(layout_tree, &node, 0)
                }),
            // A hanging indent moves the line box in and its first row back out, and a box that
            // shrinks to fit is sized with both: a single line came out wrapped.
            indent: line_indent(&block_style).filter(|indent| {
                !indent.hanging || width_is_definite(&*layout_tree.render_tree.doc, element_node.dom_node_id)
            }),
        };
        let bands = self.float_insets.get(&element_node.dom_node_id).cloned();
        let mut cursor = bands.as_ref().map(|bands| BandCursor::new(bands));
        // Whether the next line box starts with a line `text-indent` is for: the block's first
        // formatted line, which is this run's only when the block has no line box and no in-flow
        // child yet (CSS 2.1 §16.1), and under `each-line` every line after a forced break.
        let mut opens = line_style.indent.is_some()
            && !self.lines_started.contains(&element_node.dom_node_id)
            && !self.has_in_flow_child(layout_tree, element_node);
        let each_line = line_style.indent.is_some_and(|indent| indent.each_line);
        self.lines_started.insert(element_node.dom_node_id);

        // Split the run into line boxes at `<br>` boundaries. An empty segment (consecutive `<br>`s
        // or a leading `<br>`) still emits a line box of the break's line-height, so runs of `<br>`
        // produce blank lines rather than collapsing.
        let mut segment: Vec<(LayoutElementId, TaffyNodeId)> = Vec::new();
        for entry in current_inline_group {
            match entry {
                InlineEntry::Item(id, taffy) => segment.push((*id, *taffy)),
                InlineEntry::Break(lh) => {
                    let line_style = self.segment_style(layout_tree, line_style, &segment, opens);
                    let tab_start = Self::tab_start(line_style, opens, cursor.as_ref().map(BandCursor::block_width));
                    self.settle_tabs(layout_tree, &segment, element_node.dom_node_id, tab_start);
                    if segment.is_empty() {
                        let placement = cursor.as_mut().map(BandCursor::placement);
                        if let Some(c) = cursor.as_mut() {
                            c.take_lines(1, *lh as f32);
                        }
                        self.emit_line(
                            layout_tree,
                            &[],
                            Some(*lh),
                            element_node,
                            leaf_id,
                            line_style,
                            placement,
                            opens,
                        );
                    } else {
                        // The break ends the line the segment leaves open rather than adding one,
                        // so it only makes that line taller - and that has to be charged *with*
                        // the line, before the cursor decides the band is full.
                        let charged = self.inline_line_height(layout_tree, element_node.dom_node_id, &segment);
                        if let Some(c) = cursor.as_mut() {
                            c.set_closing_extra(*lh as f32 - charged);
                        }
                        self.emit_banded(
                            layout_tree,
                            &segment,
                            element_node,
                            leaf_id,
                            line_style,
                            cursor.as_mut(),
                            opens,
                        );
                        segment.clear();
                    }
                    opens = each_line;
                }
            }
        }
        if !segment.is_empty() {
            let line_style = self.segment_style(layout_tree, line_style, &segment, opens);
            let tab_start = Self::tab_start(line_style, opens, cursor.as_ref().map(BandCursor::block_width));
            self.settle_tabs(layout_tree, &segment, element_node.dom_node_id, tab_start);
            self.emit_banded(
                layout_tree,
                &segment,
                element_node,
                leaf_id,
                line_style,
                cursor.as_mut(),
                opens,
            );
        }
    }

    /// The style of the line box `segment` goes into: the block's, without the indent when the
    /// line `opens` and its first item wraps by itself (see [`Self::first_run_wraps`]). The first
    /// row's indent goes on that item, so every row of it would get it; such a line is left
    /// unindented instead.
    fn segment_style(
        &self,
        layout_tree: &LayoutTree,
        line_style: LineStyle,
        segment: &[(LayoutElementId, TaffyNodeId)],
        opens: bool,
    ) -> LineStyle {
        if opens && line_style.indent.is_some() && self.first_run_wraps(layout_tree, segment) {
            LineStyle {
                indent: None,
                ..line_style
            }
        } else {
            line_style
        }
    }

    /// Whether the first in-flow item of a line, or the text it touches, may wrap by itself: an
    /// inline box kept whole (see [`Self::is_plain_inline`]) or `pre-wrap` text. It may hold a
    /// single word and not wrap at all; it is not measured. A word that may break inside is left
    /// to [`Self::unindent_broken_words`], which knows whether it did.
    fn first_run_wraps(&self, layout_tree: &LayoutTree, items: &[(LayoutElementId, TaffyNodeId)]) -> bool {
        let doc = &*layout_tree.render_tree.doc;
        let in_flow = |taffy: &TaffyNodeId| {
            self.tree
                .style(*taffy)
                .is_ok_and(|style| style.position != Position::Absolute)
        };
        let Some(first) = items.iter().position(|(_, taffy)| in_flow(taffy)) else {
            return false;
        };
        let run = 1 + items[first..]
            .windows(2)
            .take_while(|pair| items_touch(layout_tree, &pair[0].0, &pair[1].0))
            .count();
        items[first..first + run].iter().any(|(id, taffy)| {
            let Some(el) = layout_tree.arena.get(id) else {
                return false;
            };
            match &el.context {
                ElementContext::Text(t) => {
                    !t.no_wrap
                        && doc
                            .computed_style(el.dom_node_id)
                            .inherited
                            .white_space
                            .preserves_spaces()
                }
                // An inside marker is an inline box too, but holds only its marker.
                ElementContext::None => {
                    !is_marker_box(el.dom_node_id)
                        && !self.tree.style(*taffy).is_ok_and(|style| style.item_is_replaced)
                        && doc.computed_style(el.dom_node_id).box_group.display == CssDisplay::Inline
                }
                _ => false,
            }
        })
    }

    /// Whether `block` already holds an in-flow child: a block-level box, which the first line
    /// would have come before, or an item of an earlier line. Out-of-flow boxes and an outside
    /// marker are not part of its flow.
    fn has_in_flow_child(&self, layout_tree: &LayoutTree, block: &LayoutElementNode) -> bool {
        let doc = &*layout_tree.render_tree.doc;
        block.children.iter().any(|child| {
            layout_tree.arena.get(child).is_some_and(|child| {
                let id = child.dom_node_id;
                !is_outside_marker(doc, id) && !position_is_out_of_flow(doc, id) && float_side(doc, id).is_none()
            })
        })
    }

    /// Where tab stops are counted from on a line, relative to where its first item starts: they
    /// are multiples of the tab size from the block's content edge (css-text-3 §4.1.3), and an
    /// indented line starts that far in. A percentage needs the block's width, which is only
    /// known here beside a float (`block_width`); elsewhere it counts as none.
    fn tab_start(line_style: LineStyle, opens: bool, block_width: Option<f32>) -> f64 {
        let Some(indent) = line_style.indent else {
            return 0.0;
        };
        match (indent.length, block_width) {
            (CssLp::Px(_), _) => f64::from(row_indents(Some(indent), opens, 0.0).0),
            (_, Some(block_width)) => f64::from(row_indents(Some(indent), opens, block_width).0),
            _ => 0.0,
        }
    }

    /// Emit one run of inline items, split across the float bands it flows through.
    ///
    /// Without bands this is a single container, exactly as before. With them, the items are
    /// packed into lines at each band's width until that band is full, and what is left starts a
    /// new container in the next band - which is how text runs narrow beside a float and then
    /// returns to full width underneath it.
    #[allow(
        clippy::too_many_arguments,
        reason = "the arguments of `emit_line`, which it passes on"
    )]
    fn emit_banded(
        &mut self,
        layout_tree: &LayoutTree,
        items: &[(LayoutElementId, TaffyNodeId)],
        element_node: &mut LayoutElementNode,
        leaf_id: TaffyNodeId,
        line_style: LineStyle,
        cursor: Option<&mut BandCursor>,
        opens: bool,
    ) {
        let Some(cursor) = cursor else {
            self.emit_line(layout_tree, items, None, element_node, leaf_id, line_style, None, opens);
            return;
        };

        let line_height = self.inline_line_height(layout_tree, element_node.dom_node_id, items);
        // Taken up front so an early return cannot leak it into the next run.
        let closing_extra = std::mem::take(&mut cursor.closing_extra);
        // `nowrap` and `pre` leave a run no soft wrap opportunity, so it is one line and is not
        // split between bands. A line too wide for the room beside a float goes below it, as a
        // line box too small for any of its content does (CSS 2 §9.5). A run that cannot be
        // measured stays in the band it reached, as an unmeasurable run that may wrap does. What
        // can be measured is still a lower bound: a run whose measured items alone are too wide
        // goes below the float too.
        if line_style.no_wrap {
            let widths: Vec<Option<f64>> = items
                .iter()
                .map(|(id, _)| self.inline_item_width(layout_tree, id))
                .collect();
            let measured = widths.iter().all(Option::is_some);
            let (indent, _) = row_indents(line_style.indent, opens, cursor.block_width());
            let width: f64 = widths.iter().flatten().sum::<f64>() + f64::from(indent);
            while (cursor.lines_left(line_height) == 0 || width > cursor.current().line_width as f64)
                && cursor.advance()
            {}
            let placement = cursor.placement();
            self.emit_line(
                layout_tree,
                items,
                None,
                element_node,
                leaf_id,
                line_style,
                Some(placement),
                opens,
            );
            if measured {
                cursor.take_lines_tall_last(1, line_height, closing_extra);
            } else {
                cursor.exhaust();
            }
            return;
        }
        let mut rest = items;
        // Only the run's first line box starts with the line the indent is for; the others go
        // on after a soft wrap.
        let mut opens = opens;
        while !rest.is_empty() {
            let band = cursor.current();
            // Measuring every item lets the split match where taffy will actually wrap. If any
            // item cannot be measured the split would be guesswork, so the whole run goes into
            // one container at the current band's width instead.
            let capacity = cursor.lines_left(line_height);
            let indents = row_indents(line_style.indent, opens, cursor.block_width());
            let Some((taken, lines)) = self.fill_band(layout_tree, rest, band, capacity, indents) else {
                let placement = cursor.placement();
                cursor.exhaust();
                self.emit_line(
                    layout_tree,
                    rest,
                    None,
                    element_node,
                    leaf_id,
                    line_style,
                    Some(placement),
                    opens,
                );
                return;
            };
            if taken == 0 {
                // Nothing fits this band - a float leaves it too narrow for even one item - so
                // drop to the next one rather than emitting an empty container. CSS puts a line
                // that cannot fit beside a float below it, which is exactly this.
                if !cursor.advance() {
                    self.emit_line(
                        layout_tree,
                        rest,
                        None,
                        element_node,
                        leaf_id,
                        line_style,
                        Some(cursor.placement()),
                        opens,
                    );
                    return;
                }
                continue;
            }
            // A space that falls at a band boundary is a line break's worth of whitespace, which
            // CSS collapses away. Keeping it also risked a blank line: a trailing space pushed
            // past the band's width wraps to a line of its own in that container.
            let chunk_end = trim_trailing_whitespace(layout_tree, &self.authored_spaces, &rest[..taken]);
            let placement = cursor.placement();
            self.emit_line(
                layout_tree,
                &rest[..chunk_end],
                None,
                element_node,
                leaf_id,
                line_style,
                Some(placement),
                opens,
            );
            opens = false;
            // The line that closes the whole run is the last line of its last chunk.
            let remaining = skip_leading_whitespace(layout_tree, &self.authored_spaces, &rest[taken..]);
            let tail = if remaining.is_empty() { closing_extra } else { 0.0 };
            cursor.take_lines_tall_last(lines, line_height, tail);
            rest = remaining;
        }
    }

    /// The line height to charge each line of `items` in `block` against a band's height: that of
    /// the first text item, which is what decides the line box's height in practice, and at
    /// least the block's strut, which every line box starts with (CSS 2 §10.8.1).
    fn inline_line_height(
        &self,
        layout_tree: &LayoutTree,
        block: DomNodeId,
        items: &[(LayoutElementId, TaffyNodeId)],
    ) -> f32 {
        // `normal` carries no exact height; the font's natural line is close to 1.2em.
        let height = |font: &FontInfo| font.line_height.unwrap_or(font.size * 1.2);
        let text = items
            .iter()
            .filter_map(|(id, _)| match &layout_tree.arena.get(id)?.context {
                ElementContext::Text(text) => Some(height(&text.font_info)),
                _ => None,
            })
            .find(|line_height| *line_height > 0.0)
            .unwrap_or(DEFAULT_FONT_SIZE);
        let strut = height(&strut_font_info(&*layout_tree.render_tree.doc, block));
        text.max(strut) as f32
    }

    /// How many leading items of `rest` fit in `band` within `max_lines` line boxes, and how many
    /// lines they take. `None` when an item's width cannot be measured. `indents` is how far the
    /// first line and the lines after it start in (see [`row_indents`]).
    fn fill_band(
        &mut self,
        layout_tree: &LayoutTree,
        rest: &[(LayoutElementId, TaffyNodeId)],
        band: FloatBand,
        max_lines: usize,
        indents: (f32, f32),
    ) -> Option<(usize, usize)> {
        if max_lines == 0 {
            return Some((0, 0));
        }
        let width = band.line_width as f64;
        let mut lines = 1usize;
        let mut used = f64::from(indents.0);
        let mut line_empty = true;
        for (i, (id, _)) in rest.iter().enumerate() {
            let item_width = self.inline_item_width(layout_tree, id)?;
            // The first item on a line always goes on it, however wide: a word longer than the
            // line overflows rather than vanishing, which is what taffy does too.
            if !line_empty && used + item_width > width {
                if lines == max_lines {
                    return Some((i, lines));
                }
                lines += 1;
                used = f64::from(indents.1);
                line_empty = true;
            }
            used += item_width;
            // Out-of-flow items are measured as zero wide and take no place on the line.
            line_empty &= item_width == 0.0;
        }
        Some((rest.len(), lines))
    }

    /// Natural width of one inline item, measured the same way taffy will measure it.
    fn inline_item_width(&mut self, layout_tree: &LayoutTree, id: &LayoutElementId) -> Option<f64> {
        if let Some((_, width)) = self.tab_stops.get(id) {
            return Some(*width);
        }
        match &layout_tree.arena.get(id)?.context {
            ElementContext::Text(text) => {
                // Through the shared cache, not the font system directly: `fill_band` asks for
                // every inline item in a block, and taffy has already shaped most of them at this
                // same width through `measure_node`. Shaping them again is the whole cost
                // of banding a block on a page with thousands of word boxes.
                let font_info = text.font_info.clone();
                let content = text.text.clone();
                let width = measure_str_cached(
                    &content,
                    &font_info,
                    MAX_CONTENT_WIDTH,
                    &self.font_system,
                    &mut self.measure_cache,
                )
                .width;
                Some(width as f64)
            }
            ElementContext::Image(image) => Some(image.dimension.width),
            ElementContext::Svg(svg) => Some(svg.dimension.width),
            // A collapsed-border overlay is painted over the table, never laid out inline.
            ElementContext::TableBorderOverlay(_) => Some(0.0),
            // A form control is an atomic inline of its own size; a select popup floats above
            // the page and takes no room in any line.
            ElementContext::FormControl(fc) => Some(fc.dimension.width),
            ElementContext::SelectPopup(_) => Some(0.0),
            ElementContext::None => {
                // A float or an absolutely positioned box is in the inline run only because that
                // is where it was written; it is out of flow and takes no room on the line. The
                // float that *causes* the bands is usually the first item in the very run being
                // split, so counting it would be wrong twice over.
                let dom_id = layout_tree.arena.get(id)?.dom_node_id;
                let doc = &layout_tree.render_tree.doc;
                if position_is_out_of_flow(&**doc, dom_id) || float_side(&**doc, dom_id).is_some() {
                    return Some(0.0);
                }
                // Anything else with no context - an inline-block, say - has no measurable width
                // until taffy runs, so the caller falls back rather than guessing.
                None
            }
        }
    }

    /// Turn each recorded line item's percentage height into the length it stands for, against
    /// the content height of the block its line is in: the nearest ancestor that is neither a line
    /// box nor an inline box. A block whose height is not definite leaves the percentage as it is,
    /// which taffy then treats as `auto`, as CSS does.
    fn resolve_line_percent_heights(&mut self, viewport: Option<geo::Dimension>) {
        let viewport_height = viewport.map(|v| v.height as f32);
        let items: Vec<(TaffyNodeId, TaffyNodeId, f32)> = self
            .percent_line_items
            .iter()
            .map(|(item, (line, fraction))| (*item, *line, *fraction))
            .collect();
        for (item, line, fraction) in items {
            let Some(basis) = self
                .block_around(line)
                .and_then(|block| self.definite_content_height(block, viewport_height, 0))
            else {
                continue;
            };
            let Ok(style) = self.tree.style(item) else {
                continue;
            };
            let mut style = style.clone();
            style.size.height = Dimension::length(fraction * basis);
            let _ = self.tree.set_style(item, style);
        }
    }

    /// The block `node` is in: up through line boxes and inline boxes, neither of which is a
    /// containing block. `None` above the root.
    fn block_around(&self, node: TaffyNodeId) -> Option<TaffyNodeId> {
        let mut node = self.tree.parent(node)?;
        while self.inline_level.contains(&node) {
            node = self.tree.parent(node)?;
        }
        Some(node)
    }

    /// The `min-height` and `max-height` of the box `id`, as content heights (CSS 2 §10.7): `edges`
    /// is its vertical padding and border, which come off under `box-sizing: border-box`. A
    /// percentage of a containing block whose height is not definite counts as 0 for `min-height`
    /// and `none` for `max-height` (§10.7), and `none` is infinite.
    pub(super) fn content_height_limits(
        &self,
        id: LayoutElementId,
        edges: f64,
        viewport_height: Option<f32>,
    ) -> (f64, f64) {
        let Some((node, style)) = self
            .layout_taffy_mapping
            .get(&id)
            .and_then(|&node| self.tree.style(node).ok().map(|style| (node, style)))
        else {
            return (0.0, f64::INFINITY);
        };
        let resolve = |value: LengthPercentageAuto| -> Option<f64> {
            let height = match value.expand() {
                taffy::ExpandedLengthPercentageAuto::Length(px) => px,
                taffy::ExpandedLengthPercentageAuto::Percent(fraction) => {
                    let basis = match self.block_around(node) {
                        Some(outer) => self.definite_content_height(outer, viewport_height, 0)?,
                        None => viewport_height?,
                    };
                    fraction * basis
                }
                _ => return None,
            };
            let height = f64::from(height);
            Some(if style.box_sizing == BoxSizing::BorderBox {
                (height - edges).max(0.0)
            } else {
                height
            })
        };
        let min = resolve(style.min_size.height).unwrap_or(0.0);
        let max = resolve(style.max_size.height).unwrap_or(f64::INFINITY);
        (min, max)
    }

    /// The bottom margin of the box `id` as its style gives it, and whether that style lets it
    /// collapse with its last in-flow child's (CSS 2 §8.3.1), as taffy decides it: a block in a
    /// block, not absolutely positioned, and not a block formatting context root, which a scroll
    /// container is and a `flow-root` marks with its `align-content`. Its padding, border, height
    /// and `min-height` are not looked at. A percentage margin is of `width`, the width of its
    /// containing block (§8.3).
    pub(super) fn bottom_margin(&self, id: LayoutElementId, width: f64) -> (f64, bool) {
        let Some((node, style)) = self
            .layout_taffy_mapping
            .get(&id)
            .and_then(|&node| self.tree.style(node).ok().map(|style| (node, style)))
        else {
            return (0.0, false);
        };
        let margin = match self.strut_extents.get(&node) {
            Some(&(css, _)) => f64::from(css),
            None => match style.margin.bottom.expand() {
                taffy::ExpandedLengthPercentageAuto::Length(px) => f64::from(px),
                // In f32, as taffy resolves it.
                taffy::ExpandedLengthPercentageAuto::Percent(fraction) => f64::from(fraction * width as f32),
                _ => 0.0,
            },
        };
        let in_block = self
            .tree
            .parent(node)
            .and_then(|parent| self.tree.style(parent).ok())
            .is_some_and(|parent| parent.display == Display::Block);
        let collapses = in_block
            && style.display == Display::Block
            && style.position != Position::Absolute
            && style.align_content.is_none()
            && !style.overflow.x.is_scroll_container()
            && !style.overflow.y.is_scroll_container();
        (margin, collapses)
    }

    /// Whether the box `id`, laid out with `content_height`, keeps its height when what is in it
    /// grows or shrinks: the height is definite (CSS 2 §10.5), so what does not fit overflows
    /// (§10.6.3).
    pub(super) fn keeps_its_height(
        &self,
        id: LayoutElementId,
        content_height: f64,
        viewport_height: Option<f32>,
    ) -> bool {
        let Some(&node) = self.layout_taffy_mapping.get(&id) else {
            return false;
        };
        if !self.height_is_definite(node, viewport_height, 0) {
            return false;
        }
        // An item's height along a flex column is its flex size, which only starts from `height`
        // (css-flexbox §4.5, §9.7). It is the item's own only where the flex layout left it.
        let in_column = self
            .tree
            .parent(node)
            .and_then(|parent| self.tree.style(parent).ok())
            .is_some_and(|parent| {
                parent.display == Display::Flex
                    && matches!(
                        parent.flex_direction,
                        FlexDirection::Column | FlexDirection::ColumnReverse
                    )
            });
        !in_column
            || self
                .definite_content_height(node, viewport_height, 0)
                .is_some_and(|height| (f64::from(height) - content_height).abs() < 0.5)
    }

    /// Whether a block's height is definite: a length, or a percentage of a block whose height is
    /// definite in turn (CSS 2 §10.5) - at the root, of the viewport. As
    /// [`Self::definite_content_height`], without needing the length.
    fn height_is_definite(&self, block: TaffyNodeId, viewport_height: Option<f32>, depth: usize) -> bool {
        if depth >= MAX_LAYOUT_DEPTH {
            return false;
        }
        if let Some((line, _)) = self.percent_line_items.get(&block) {
            return self
                .block_around(*line)
                .is_some_and(|outer| self.height_is_definite(outer, viewport_height, depth + 1));
        }
        let Ok(style) = self.tree.style(block) else {
            return false;
        };
        match style.size.height.expand() {
            taffy::ExpandedDimension::Length(_) => true,
            taffy::ExpandedDimension::Percent(_) => match self.block_around(block) {
                Some(outer) => self.height_is_definite(outer, viewport_height, depth + 1),
                None => viewport_height.is_some(),
            },
            _ => false,
        }
    }

    /// A block's content height, when it is definite: a length, or a percentage of a block whose
    /// height is definite in turn (CSS 2 §10.5) - at the root, of the viewport. A line item read
    /// here is a block for its own lines, and goes by its recorded percentage rather than the
    /// length a previous resolution left in its style.
    fn definite_content_height(&self, block: TaffyNodeId, viewport_height: Option<f32>, depth: usize) -> Option<f32> {
        if depth >= MAX_LAYOUT_DEPTH {
            return None;
        }
        let style = self.tree.style(block).ok()?;
        // The content height of the containing block, which its percentages are of. Asked for at
        // most once: a height and both limits can be percentages, and each level asking three
        // times made a deep chain of them exponential.
        let outer_height = std::cell::OnceCell::new();
        let basis = || -> Option<f32> {
            *outer_height.get_or_init(|| {
                let outer = match self.percent_line_items.get(&block) {
                    Some((line, _)) => Some(self.block_around(*line)?),
                    None => self.block_around(block),
                };
                match outer {
                    // An absolutely positioned box's percentages are of its containing block's
                    // padding box (CSS 2 §10.1, §10.5). A percentage padding is of a width not
                    // known here, and is left out (GOS-635).
                    Some(outer) if self.positioned.contains(&block) => {
                        let padding = self.tree.style(outer).ok()?.padding;
                        let length = |value: LengthPercentage| match value.expand() {
                            taffy::ExpandedLengthPercentage::Length(px) => px,
                            _ => 0.0,
                        };
                        Some(
                            self.definite_content_height(outer, viewport_height, depth + 1)?
                                + length(padding.top)
                                + length(padding.bottom),
                        )
                    }
                    Some(outer) => self.definite_content_height(outer, viewport_height, depth + 1),
                    None => viewport_height,
                }
            })
        };
        let height = match self.percent_line_items.get(&block) {
            Some((_, fraction)) => fraction * basis()?,
            None => match style.size.height.expand() {
                taffy::ExpandedDimension::Length(height) => height,
                taffy::ExpandedDimension::Percent(fraction) => fraction * basis()?,
                _ => return None,
            },
        };
        content_box_height(style, height, basis)
    }

    /// Emit one line box as an anonymous flex container holding `items`. When `items` is empty and
    /// `empty_line_height` is `Some`, the container is pinned to that height so a blank line (from a
    /// standalone `<br>`) keeps its vertical extent; an empty line with no height is skipped.
    #[allow(clippy::too_many_arguments)]
    fn emit_line(
        &mut self,
        layout_tree: &LayoutTree,
        items: &[(LayoutElementId, TaffyNodeId)],
        empty_line_height: Option<f64>,
        element_node: &mut LayoutElementNode,
        leaf_id: TaffyNodeId,
        line_style: LineStyle,
        placement: Option<LinePlacement>,
        opens: bool,
    ) {
        // All inline elements (even a single one) are wrapped in an anonymous flex container.
        // This ensures the text measure function always receives AvailableSpace::Definite from
        // the flex algorithm, preventing single-child text nodes from getting MaxContent width
        // (which would make them lay out on one line and overflow their block parent).
        let mut style = Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            // Every item is a place the line may wrap, unless the block says it may not: each
            // text item keeps its own words together then, but a run of several items - the text
            // around a `<b>` - would still wrap between them.
            flex_wrap: if line_style.no_wrap {
                FlexWrap::NoWrap
            } else {
                FlexWrap::Wrap
            },
            // The block's `text-align`: positions runs that don't fill the line box.
            justify_content: line_style.justify,
            align_self: (!line_style.cell_aligned).then_some(AlignSelf::FLEX_START),
            // Each item keeps its own height at the top of its row, where baseline alignment
            // (`align_baselines`) moves it down from. The default, stretch, made every inline
            // box as tall as the tallest thing on its line, background and all.
            align_items: Some(AlignItems::FLEX_START),
            // FlexStart ensures multi-row intrinsic height = sum of all row heights.
            // Taffy's default (None = Stretch) fails to include wrapped rows in the
            // container's auto height, causing rows beyond the first to overflow.
            align_content: Some(AlignContent::FLEX_START),
            gap: Size {
                width: LengthPercentage::length(0.0),
                height: LengthPercentage::length(0.0),
            },
            size: Size {
                width: if line_style.full_width {
                    Dimension::percent(1.0)
                } else {
                    Dimension::auto()
                },
                height: Dimension::auto(),
            },
            ..Default::default()
        };
        // Line boxes - not the block itself - are what a float shortens, and the anonymous
        // container *is* the line box here, so the inset goes on its margins. The block keeps its
        // full width, so its background and borders still span the float, as CSS requires.
        if let Some(placement) = placement {
            style.margin.left = LengthPercentageAuto::length(placement.band.left_inset);
            style.size.width = Dimension::from_length(placement.band.line_width);
            if placement.offset_top > 0.0 {
                style.margin.top = LengthPercentageAuto::length(placement.offset_top);
            }
        }
        // `text-indent`: a hanging indent moves the whole line box in, and its first row back out.
        let (line_indent, mut first_item_indent) = line_style.indent.map_or((None, None), |indent| {
            indent_margins(indent, opens, placement.map(|placement| placement.block_width))
        });
        let unindented = line_indent.map(|_| match placement {
            Some(placement) => (placement.band.left_inset, Some(placement.band.line_width)),
            None => (0.0, None),
        });
        if let (Some(indent), Some(placement)) = (line_style.indent, placement) {
            if matches!(indent.length, CssLp::Percent(_)) {
                self.banded_percent_indents
                    .insert(element_node.id, placement.block_width);
            }
        }
        if let Some(indent) = line_indent {
            match placement {
                Some(placement) => {
                    let indent = lpa_length(indent).unwrap_or(0.0);
                    style.margin.left = LengthPercentageAuto::length(placement.band.left_inset + indent);
                    style.size.width = Dimension::from_length((placement.band.line_width - indent).max(0.0));
                }
                None => style.margin.left = indent,
            }
        }
        if items.is_empty() {
            match empty_line_height {
                // No child can give the line height, so pin it to the break's line-height.
                Some(lh) => style.size.height = Dimension::from_length(lh as f32),
                None => return,
            }
        }

        let Ok(taffy_container_id) = self.tree.new_leaf(style) else {
            return;
        };
        if let Err(e) = self.tree.add_child(leaf_id, taffy_container_id) {
            log::warn!("Failed to add anonymous container to taffy tree: {:?}", e);
        }
        if items.is_empty() {
            self.empty_lines.insert(taffy_container_id);
        }

        self.inline_level.insert(taffy_container_id);
        // A percentage height on an inline-level box resolves against its containing block, the
        // block this line is in (CSS 2 §10.5). The line box is ours, not CSS's, and its auto height
        // would make taffy resolve the percentage against nothing, so it is turned into the length
        // it stands for - once the tree is built, when the block is known even for a line inside
        // an inline box. `<button style="height:100px"><img style="height:100%">` drew no image.
        for (inline_layout_element_id, inline_taffy_node_id) in items {
            if !percent_height_resolves_in_line(layout_tree, *inline_layout_element_id) {
                continue;
            }
            if let Ok(item) = self.tree.style(*inline_taffy_node_id) {
                if let taffy::ExpandedDimension::Percent(fraction) = item.size.height.expand() {
                    self.percent_line_items
                        .insert(*inline_taffy_node_id, (taffy_container_id, fraction));
                }
            }
        }

        // Every item is a flex item, and the line wraps between any two of them; CSS breaks a
        // line only at a space. Text items that touch - `(` and the link after it in
        // `(<a>example.com</a>)` - go into one box that does not wrap, so the line cannot break
        // between them.
        let touches = |before: &LayoutElementId, after: &LayoutElementId| items_touch(layout_tree, before, after);
        // A flex item is never narrower than its min-content width unless told otherwise, and
        // under `overflow-wrap: break-word` that is the longest word: the line box would hand the
        // text that much room and the shaper would never break the word. A word that may break
        // inside can be as narrow as its widest grapheme. Only in a line box: text that is an
        // author flex or grid item keeps its automatic minimum.
        let breaks_inside_words = |id: &LayoutElementId| {
            layout_tree
                .arena
                .get(id)
                .is_some_and(|el| matches!(&el.context, ElementContext::Text(t) if t.font_info.breaks_inside_words()))
        };
        // Preserved white space is never broken from what comes before it: under `pre-wrap` it
        // hangs at the end of the line, and `break-spaces` breaks only after a space (css-text-3
        // §5.1). Only a tab or an item of nothing but spaces is held: text after the spaces has
        // to stay free to wrap.
        let tabs: Vec<LayoutElementId> = items
            .iter()
            .filter(|(id, _)| self.tab_stops.contains_key(id))
            .map(|(id, _)| *id)
            .collect();
        let holds_to = |before: &LayoutElementId, id: &LayoutElementId| {
            let Some(el) = layout_tree.arena.get(id) else {
                return false;
            };
            let white_space = layout_tree
                .render_tree
                .doc
                .computed_style(el.dom_node_id)
                .inherited
                .white_space;
            let is_tab = |id: &LayoutElementId| tabs.contains(id);
            let is_space = is_tab(id)
                || (white_space.preserves_spaces()
                    && matches!(&el.context, ElementContext::Text(t) if !t.text.is_empty() && t.text.chars().all(|c| c == ' ')));
            let after_space = is_tab(before)
                || layout_tree.arena.get(before).is_some_and(
                    |el| matches!(&el.context, ElementContext::Text(t) if t.text.ends_with(char::is_whitespace)),
                );
            is_space && !(white_space == WhiteSpace::BreakSpaces && after_space)
        };
        let mut rest = items;
        while !rest.is_empty() {
            let run = 1 + rest
                .windows(2)
                .take_while(|pair| touches(&pair[0].0, &pair[1].0) || holds_to(&pair[0].0, &pair[1].0))
                .count();
            let mut parent = if run > 1 {
                let shrinks = rest[..run].iter().any(|(id, _)| breaks_inside_words(id));
                self.glue_box(taffy_container_id, shrinks)
            } else {
                None
            };
            // The first row's indent goes on the first item that takes a place on it. One with a
            // margin of its own that cannot be added to is put in a box of its own to share it.
            if let Some(indent) = first_item_indent {
                let first = parent.unwrap_or(rest[0].1);
                let in_flow = self
                    .tree
                    .style(first)
                    .is_ok_and(|style| style.position != Position::Absolute);
                if in_flow {
                    let first_margin = self
                        .tree
                        .style(first)
                        .ok()
                        .and_then(|style| lpa_length(style.margin.left));
                    let words: Vec<_> = rest[..run]
                        .iter()
                        .copied()
                        .filter(|(id, _)| breaks_inside_words(id))
                        .collect();
                    if self.add_margin_left(first, indent) {
                        let indented_margin = self
                            .tree
                            .style(first)
                            .ok()
                            .and_then(|style| Edge::of(style.margin.left));
                        let line_box = unindented.and_then(|without| {
                            let style = self.tree.style(taffy_container_id).ok()?;
                            let width = match style.size.width.expand() {
                                taffy::ExpandedDimension::Length(width) => Some(width),
                                _ => None,
                            };
                            Some((without, (Edge::of(style.margin.left)?, width)))
                        });
                        if let (Some(without), Some(with), false) = (first_margin, indented_margin, words.is_empty()) {
                            self.indented_words.push(IndentedWords {
                                first,
                                first_margin: (without, with),
                                line: taffy_container_id,
                                line_box,
                                words,
                                unindented: false,
                            });
                        }
                    } else {
                        parent = self.glue_box(taffy_container_id, false);
                        if let Some(glue) = parent {
                            self.share_margin_left(first, glue, indent);
                        }
                    }
                    first_item_indent = None;
                }
            }
            for (inline_layout_element_id, inline_taffy_node_id) in &rest[..run] {
                if let Some(narrowest) = self.narrowest_line(layout_tree, inline_layout_element_id) {
                    if let Ok(mut item) = self.tree.style(*inline_taffy_node_id).cloned() {
                        item.min_size.width = LengthPercentageAuto::length(narrowest);
                        let _ = self.tree.set_style(*inline_taffy_node_id, item);
                    }
                }
                if let Err(e) = self
                    .tree
                    .add_child(parent.unwrap_or(taffy_container_id), *inline_taffy_node_id)
                {
                    log::warn!("Failed to add inline child to taffy tree: {:?}", e);
                }
                element_node.children.push(*inline_layout_element_id);
                // Record that this layout element sits inside an anonymous container so that
                // populate_boxmodel can add the container's taffy-computed offset.
                self.anon_container_map
                    .insert(*inline_layout_element_id, taffy_container_id);
                if let Some(glue) = parent {
                    self.glue_map.insert(*inline_layout_element_id, glue);
                }
            }
            rest = &rest[run..];
        }
    }

    /// Add `margin` to the left margin of `node`, when the two can be added: either is zero, or
    /// both are lengths. Returns whether it was.
    fn add_margin_left(&mut self, node: TaffyNodeId, margin: LengthPercentageAuto) -> bool {
        let Ok(style) = self.tree.style(node) else {
            return false;
        };
        let mut style = style.clone();
        style.margin.left = match (lpa_length(style.margin.left), lpa_length(margin)) {
            (Some(0.0), _) => margin,
            (Some(own), Some(add)) => LengthPercentageAuto::length(own + add),
            _ => return false,
        };
        self.tree.set_style(node, style).is_ok()
    }

    /// Indent `item` by `indent` through `glue`, the box it is put in, when its own left margin
    /// and the indent cannot be added up. A percentage is of the line box, so it goes on `glue`,
    /// which sits in the line box; a length can go on either. An `auto` margin stays on the item,
    /// where it comes to nothing in a box no wider than the item.
    fn share_margin_left(&mut self, item: TaffyNodeId, glue: TaffyNodeId, indent: LengthPercentageAuto) {
        use taffy::ExpandedLengthPercentageAuto as Margin;
        let Ok(style) = self.tree.style(item) else {
            return;
        };
        let (on_glue, on_item) = match (style.margin.left.expand(), indent.expand()) {
            (Margin::Percent(own), Margin::Length(px)) => (LengthPercentageAuto::percent(own), Some(px)),
            (Margin::Percent(own), Margin::Percent(add)) => (LengthPercentageAuto::percent(own + add), Some(0.0)),
            _ => (indent, None),
        };
        let mut style = style.clone();
        if let Some(px) = on_item {
            style.margin.left = LengthPercentageAuto::length(px);
            let _ = self.tree.set_style(item, style);
        }
        if let Ok(glue_style) = self.tree.style(glue) {
            let mut glue_style = glue_style.clone();
            glue_style.margin.left = on_glue;
            let _ = self.tree.set_style(glue, glue_style);
        }
    }

    /// The width of the narrowest line a text item that may break inside its words can be set in:
    /// its widest grapheme. `None` for any other item.
    fn narrowest_line(&mut self, layout_tree: &LayoutTree, id: &LayoutElementId) -> Option<f32> {
        let ElementContext::Text(text) = &layout_tree.arena.get(id)?.context else {
            return None;
        };
        if !text.font_info.breaks_inside_words() {
            return None;
        }
        Some(
            measure_str_cached(
                &text.text,
                &text.font_info,
                1.0,
                &self.font_system,
                &mut self.measure_cache,
            )
            .width,
        )
    }

    /// A box in `line` for text items that must stay together: a row that does not wrap, its
    /// items at its top for baseline alignment to move down, as in the line box itself. It
    /// `shrinks` when one of its items may break inside a word: the line still does not break
    /// between the items, but that item can then take the break the line needs.
    fn glue_box(&mut self, line: TaffyNodeId, shrinks: bool) -> Option<TaffyNodeId> {
        let mut style = Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::NoWrap,
            flex_shrink: 0.0,
            align_items: Some(AlignItems::FLEX_START),
            ..Default::default()
        };
        if shrinks {
            style.flex_shrink = 1.0;
            style.min_size.width = LengthPercentageAuto::length(0.0);
        }
        let glue = self.tree.new_leaf(style).ok()?;
        if let Err(e) = self.tree.add_child(line, glue) {
            log::warn!("Failed to add glue box to taffy tree: {:?}", e);
            return None;
        }
        self.inline_level.insert(glue);
        Some(glue)
    }

    /// Split a text node in a *mixed* inline run (alongside inline-level elements) into one inline
    /// box per word, so text wraps around its sibling inline boxes like a browser line box - an
    /// atomic per-node text box can only wrap as a whole, jumping to its own line instead.
    ///
    /// Words are separated by explicit single-space boxes; each space is its own flex item so it
    /// doubles as a wrap point and carries exactly one space's width - attaching it to the word
    /// would double-count against the trailing-NBSP fudge in the measure callback.
    fn push_text_words(
        &mut self,
        layout_tree: &mut LayoutTree,
        text_node: &Node,
        render_node_id: RenderNodeId,
        group: &mut Vec<InlineEntry>,
    ) {
        let (had_leading, had_trailing, words) = {
            let NodeType::Text(full) = &text_node.node_type else {
                return;
            };
            let doc = &layout_tree.render_tree.doc;
            (
                full.starts_with(|c: char| c.is_ascii_whitespace())
                    && text_has_inline_neighbor(doc, text_node.node_id, false)
                    && !follows_collapsible_space(doc, text_node.node_id),
                full.ends_with(|c: char| c.is_ascii_whitespace())
                    && text_has_inline_neighbor(doc, text_node.node_id, true),
                split_collapsible_whitespace(full)
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
            )
        };
        if words.is_empty() {
            return;
        }

        // Interleave words with single-space tokens: [ ]? w0 [ ] w1 [ ] ... [ ]?
        let mut tokens: Vec<String> = Vec::with_capacity(words.len() * 2 + 1);
        if had_leading {
            tokens.push(" ".to_string());
        }
        let last = words.len() - 1;
        for (i, word) in words.into_iter().enumerate() {
            tokens.push(word);
            if i < last {
                tokens.push(" ".to_string());
            }
        }
        if had_trailing {
            tokens.push(" ".to_string());
        }

        for tok in tokens {
            // A word of whitespace can only be `&nbsp;`s: the words were split at ASCII whitespace.
            let authored = tok.chars().all(char::is_whitespace) && !tok.starts_with(|c: char| c.is_ascii_whitespace());
            let mut token_node = text_node.clone();
            token_node.node_type = NodeType::Text(tok);
            if let Some(pair) = self.build_text_word_leaf(layout_tree, &token_node, render_node_id) {
                if authored {
                    self.authored_spaces.insert(pair.0);
                }
                group.push(InlineEntry::Item(pair.0, pair.1));
            }
        }
    }

    /// Split preserved text at its newlines and tabs. Each newline is a segment break that ends
    /// the line, as a `<br>` does (css-text-3 §4.1.1). Each tab is a box of its own, sized to
    /// reach the next tab stop once its line is known (§4.1.3, see [`Self::settle_tabs`]). The
    /// pieces between them are text boxes of their own.
    fn push_preserved_lines(
        &mut self,
        layout_tree: &mut LayoutTree,
        text_node: &Node,
        render_node_id: RenderNodeId,
        group: &mut Vec<InlineEntry>,
    ) {
        let NodeType::Text(full) = &text_node.node_type else {
            return;
        };
        let style = layout_tree.render_tree.doc.computed_style(text_node.node_id);
        let line_height = line_height_px(&style, f64::from(style.inherited.font_size));
        for (i, line) in full.split('\n').enumerate() {
            if i > 0 {
                group.push(InlineEntry::Break(line_height));
            }
            for (j, piece) in line.split('\t').enumerate() {
                if j > 0 {
                    // A space that is not ASCII whitespace, so the box is never trimmed away at
                    // a line edge; it draws nothing visible.
                    let mut tab_node = text_node.clone();
                    tab_node.node_type = NodeType::Text("\u{00A0}".to_string());
                    if let Some(pair) = self.build_text_word_leaf(layout_tree, &tab_node, render_node_id) {
                        self.tab_stops.insert(pair.0, (style.inherited.tab_size, 0.0));
                        group.push(InlineEntry::Item(pair.0, pair.1));
                    }
                }
                if piece.is_empty() {
                    continue;
                }
                let mut piece_node = text_node.clone();
                piece_node.node_type = NodeType::Text(piece.to_string());
                if let Some(pair) = self.build_text_word_leaf(layout_tree, &piece_node, render_node_id) {
                    group.push(InlineEntry::Item(pair.0, pair.1));
                }
            }
        }
    }

    /// Size the tab boxes of one line so each ends on the next tab stop: a multiple of the tab
    /// size from the start of the line, at least half a `ch` on (css-text-3 §4.1.3, §8.3). A
    /// number of spaces is measured in the font of `block`, the tab's block container.
    ///
    /// The line is taken to be `items` unwrapped: under `pre-wrap` a tab after a soft wrap is
    /// placed as if the line had not wrapped. An item with no width before layout, such as an
    /// auto-width inline-block, counts as zero wide.
    fn settle_tabs(
        &mut self,
        layout_tree: &LayoutTree,
        items: &[(LayoutElementId, TaffyNodeId)],
        block: DomNodeId,
        start: f64,
    ) {
        if !items.iter().any(|(id, _)| self.tab_stops.contains_key(id)) {
            return;
        }
        let doc = &layout_tree.render_tree.doc;
        let font_info = control_font_info(&**doc, block);
        let letter_spacing = used::letter_spacing(doc.computed_style(block).inherited.letter_spacing, font_info.size);
        let (space, ch) = {
            let mut font_system = self.font_system.lock();
            let mut advance = |text: &str| {
                get_text_layout(text, &font_info, MAX_CONTENT_WIDTH, &mut *font_system)
                    .map(|d| d.width)
                    .unwrap_or(font_info.size * 0.5)
            };
            (advance("\u{00A0}"), advance("0"))
        };
        let mut x = start;
        for (id, taffy_id) in items {
            let Some((tab_size, _)) = self.tab_stops.get(id).copied() else {
                // A white-space-only box is pinned to its measured width; the measure of its text
                // here would round it up and add the trailing-space allowance.
                let pinned = self
                    .tree
                    .style(*taffy_id)
                    .ok()
                    .and_then(|style| match style.size.width.expand() {
                        taffy::ExpandedDimension::Length(width) => Some(f64::from(width)),
                        _ => None,
                    });
                x += pinned
                    .or_else(|| self.inline_item_width(layout_tree, id))
                    .unwrap_or(0.0);
                continue;
            };
            let interval = match tab_size {
                TabSize::Spaces(n) => f64::from(n) * (space + letter_spacing),
                TabSize::Length(px) => f64::from(px),
            };
            let width = if interval > 0.0 {
                let mut stop = ((x / interval).floor() + 1.0) * interval;
                if stop - x < ch / 2.0 {
                    stop += interval;
                }
                stop - x
            } else {
                0.0
            };
            if let Ok(style) = self.tree.style(*taffy_id) {
                let mut style = style.clone();
                style.size.width = Dimension::from_length(width as f32);
                style.min_size.width = LengthPercentageAuto::length(width as f32);
                if let Err(e) = self.tree.set_style(*taffy_id, style) {
                    log::warn!("Failed to size a tab: {:?}", e);
                }
            }
            self.tab_stops.insert(*id, (tab_size, width));
            x += width;
        }
    }

    /// Build a single-word inline text box, reusing `extract_taffy_data` so font/whitespace
    /// resolution matches the whole-node path. `dom_to_layout_mapping` is intentionally not written:
    /// one text node maps to many word boxes and the single-slot map cannot represent that. They are
    /// listed in `text_words` instead.
    fn build_text_word_leaf(
        &mut self,
        layout_tree: &mut LayoutTree,
        word_node: &Node,
        render_node_id: RenderNodeId,
    ) -> Option<(LayoutElementId, TaffyNodeId)> {
        let (taffy_context, taffy_style) = self.extract_taffy_data(layout_tree, word_node)?;
        let element_context = to_element_context(taffy_context.as_ref());
        let taffy_id = match taffy_context {
            Some(ctx) => self.tree.new_leaf_with_context(taffy_style, ctx).ok()?,
            None => self.tree.new_leaf(taffy_style).ok()?,
        };
        let element_node = LayoutElementNode {
            id: layout_tree.next_node_id(),
            dom_node_id: word_node.node_id,
            render_node_id,
            parent: None,
            box_model: box_model::BoxModel::ZERO,
            children: vec![],
            context: element_context,
            background_media: None,
            collapsed_borders: None,
            table_layers: Vec::new(),
            collapsed_slots: Vec::new(),
            cell_clip: None,
        };
        let layout_element_id = element_node.id;
        layout_tree.arena.insert(layout_element_id, element_node);
        self.layout_taffy_mapping.insert(layout_element_id, taffy_id);
        self.text_words
            .entry(word_node.node_id)
            .or_default()
            .push(layout_element_id);
        Some((layout_element_id, taffy_id))
    }

    /// Whether `node` is an inline element that draws nothing of its own, so its content can sit
    /// in its parent's line as if the element were not there.
    ///
    /// Each inline element is laid out as one box, a flex item of the line it sits in. A link
    /// whose text wraps then becomes a two-line rectangle, and whatever follows it has to start
    /// below that rectangle instead of after its last word: the " (site)" after a Hacker News
    /// title that wraps lands on a line of its own. A box that paints nothing and takes no space
    /// is not needed for any of that, so its words join the parent's line instead.
    ///
    /// Anything the box would show or change keeps it: a background, border, padding, margin or
    /// outline, a position, a vertical-align, an opacity or blend mode. So does a
    /// float or positioned child, and an element with no content, whose position would be lost.
    /// Only elements known not to be replaced qualify.
    ///
    /// A block-level child does not keep it: an inline box is broken around a block inside it
    /// (CSS 2.1 §9.2.1.1), and that is what laying its content out in the parent's lines does.
    fn is_plain_inline(&self, layout_tree: &LayoutTree, node: &Node) -> bool {
        let NodeType::Element(data) = &node.node_type else {
            return false;
        };
        if !matches!(
            data.tag_name.cow_to_ascii_lowercase().as_ref(),
            "a" | "abbr"
                | "b"
                | "big"
                | "cite"
                | "code"
                | "data"
                | "del"
                | "dfn"
                | "em"
                | "font"
                | "i"
                | "ins"
                | "kbd"
                | "label"
                | "nobr"
                | "q"
                | "s"
                | "samp"
                | "small"
                | "span"
                | "strike"
                | "strong"
                | "time"
                | "tt"
                | "u"
                | "var"
        ) {
            return false;
        }
        let doc = &layout_tree.render_tree.doc;
        let style = doc.computed_style(node.node_id);
        let zero = |v: CssLp| matches!(v, CssLp::Px(0.0) | CssLp::Percent(0.0));
        // `auto` is zero on an inline box (CSS 2.1 §10.3.1).
        let zero_or_auto = |v: CssLpa| matches!(v, CssLpa::Auto | CssLpa::Px(0.0) | CssLpa::Percent(0.0));
        let b = &style.box_group;
        let plain = b.display == CssDisplay::Inline
            && b.position == CssPosition::Static
            && b.float == CssFloat::None
            && b.vertical_align == CssVerticalAlign::Baseline
            && b.overflow_x == CssOverflow::Visible
            && b.overflow_y == CssOverflow::Visible
            && b.opacity >= 1.0
            && (b.mix_blend_mode.is_empty() || b.mix_blend_mode.as_ref() == "normal")
            && style.background.color.a == 0
            && style
                .background
                .layers
                .iter()
                .all(|layer| matches!(layer.image, BackgroundImage::None))
            && style.border.top_width == 0.0
            && style.border.right_width == 0.0
            && style.border.bottom_width == 0.0
            && style.border.left_width == 0.0
            && (style.outline.width == 0.0 || style.outline.style == BorderStyle::None)
            && zero(style.padding.top)
            && zero(style.padding.right)
            && zero(style.padding.bottom)
            && zero(style.padding.left)
            && zero_or_auto(style.margin.top)
            && zero_or_auto(style.margin.right)
            && zero_or_auto(style.margin.bottom)
            && zero_or_auto(style.margin.left);
        if !plain {
            return false;
        }

        let mut has_content = false;
        for child in &node.children {
            let Some(child) = doc.get_node_by_id(*child) else {
                continue;
            };
            match &child.node_type {
                NodeType::Text(text) => has_content |= !is_collapsible_whitespace(text),
                NodeType::Element(_) => {
                    if !(child.is_inline_element() || child.is_inline_block_element() || is_in_flow_block(doc, &child))
                    {
                        return false;
                    }
                    has_content = true;
                }
                NodeType::Comment(_) => {}
            }
        }
        has_content
    }

    /// Whether `node` has a block-level box inside it that breaks it in two (see
    /// [`is_in_flow_block`]), as a child or inside an inline child.
    fn holds_a_block(layout_tree: &LayoutTree, node: &Node, depth: usize) -> bool {
        let doc = &layout_tree.render_tree.doc;
        depth < MAX_LAYOUT_DEPTH
            && node
                .children
                .iter()
                .filter_map(|child| doc.get_node_by_id(*child))
                .any(|child| {
                    is_in_flow_block(doc, &child)
                        || (child.is_inline_element() && Self::holds_a_block(layout_tree, &child, depth + 1))
                })
    }

    /// Lay out the content of a plain inline element (see [`Self::is_plain_inline`]) in the
    /// parent's line: text as words, nested plain elements the same way, anything else as the
    /// inline box it would have been. A block child ends the lines so far and goes into `flow`'s
    /// block as a child of its own; the lines after it start below it. The element keeps an arena
    /// entry - focus, `#fragment` targets and hover repaints all look an element up by its DOM
    /// node - with no taffy node and no place in the parent's children; its box is settled from
    /// its content after layout. Returns that content.
    #[allow(clippy::too_many_arguments)]
    fn push_flattened_inline(
        &mut self,
        layout_tree: &mut LayoutTree,
        render_node_id: RenderNodeId,
        parent: LayoutElementId,
        flow: &mut LineFlow<'_>,
        group: &mut Vec<InlineEntry>,
        trailing_ws_count: &mut usize,
        starts_a_line: bool,
        depth: usize,
    ) -> Vec<LayoutElementId> {
        let mut content = Vec::new();
        let Some(render_node) = layout_tree.render_tree.get_node_by_id(render_node_id) else {
            return content;
        };
        let children = render_node.children.clone();
        let Some(dom_node) = layout_tree.render_tree.get_document_node_by_render_id(render_node_id) else {
            return content;
        };
        // Taken before the content's, so layout ids stay in tree order.
        let id = layout_tree.next_node_id();
        let items = |group: &[InlineEntry]| -> Vec<LayoutElementId> {
            group
                .iter()
                .filter_map(|entry| match entry {
                    InlineEntry::Item(id, _) => Some(*id),
                    InlineEntry::Break(_) => None,
                })
                .collect()
        };

        for child_id in children {
            let Some(child) = layout_tree.render_tree.get_document_node_by_render_id(child_id) else {
                continue;
            };
            let white_space = layout_tree
                .render_tree
                .doc
                .computed_style(child.node_id)
                .inherited
                .white_space;
            let preserved = white_space.preserves_spaces();
            match &child.node_type {
                NodeType::Text(text) if preserved && text.contains(['\n', '\t']) => {
                    let before = group.len();
                    self.push_preserved_lines(layout_tree, &child, child_id, group);
                    content.extend(items(&group[before..]));
                    *trailing_ws_count = 0;
                    continue;
                }
                NodeType::Text(text) if !is_collapsible_whitespace(text) && splits_into_words(white_space) => {
                    let before = group.len();
                    self.push_text_words(layout_tree, &child, child_id, group);
                    content.extend(items(&group[before..]));
                    *trailing_ws_count = 0;
                    continue;
                }
                NodeType::Element(data) if data.tag_name.eq_ignore_ascii_case("br") => {
                    let style = layout_tree.render_tree.doc.computed_style(child.node_id);
                    let line_height = line_height_px(&style, f64::from(style.inherited.font_size));
                    group.push(InlineEntry::Break(line_height));
                    *trailing_ws_count = 0;
                    continue;
                }
                NodeType::Element(_) if depth < MAX_LAYOUT_DEPTH && self.is_plain_inline(layout_tree, &child) => {
                    content.extend(self.push_flattened_inline(
                        layout_tree,
                        child_id,
                        id,
                        flow,
                        group,
                        trailing_ws_count,
                        starts_a_line,
                        depth + 1,
                    ));
                    continue;
                }
                NodeType::Element(_) if is_in_flow_block(&layout_tree.render_tree.doc, &child) => {
                    // As the block's own loop does with a block child: the lines so far are done.
                    group.truncate(group.len().saturating_sub(*trailing_ws_count));
                    self.process_inlines(layout_tree, group, flow.node, flow.leaf, flow.justify);
                    group.clear();
                    *trailing_ws_count = 0;
                    let Some((block_id, block_taffy_id)) =
                        self.generate_taffy_element(layout_tree, child_id, depth + 1)
                    else {
                        continue;
                    };
                    if let Err(e) = self.tree.add_child(flow.leaf, block_taffy_id) {
                        log::warn!("Failed to add child to taffy tree: {:?}", e);
                    }
                    flow.node.children.push(block_id);
                    content.push(block_id);
                    continue;
                }
                _ => {}
            }

            let is_ws =
                matches!(&child.node_type, NodeType::Text(text) if is_collapsible_whitespace(text)) && !preserved;
            // Leading whitespace of a line box is dropped, and a space right after another
            // collapses into it, as in the parent's own loop.
            if is_ws
                && ((group.is_empty() && starts_a_line)
                    || follows_collapsible_space(&layout_tree.render_tree.doc, child.node_id))
            {
                continue;
            }
            let Some((child_layout_id, child_taffy_id)) = self.generate_taffy_element(layout_tree, child_id, depth + 1)
            else {
                continue;
            };
            group.push(InlineEntry::Item(child_layout_id, child_taffy_id));
            content.push(child_layout_id);
            *trailing_ws_count = if is_ws { *trailing_ws_count + 1 } else { 0 };
        }

        layout_tree.arena.insert(
            id,
            LayoutElementNode {
                id,
                dom_node_id: dom_node.node_id,
                render_node_id,
                parent: Some(parent),
                box_model: box_model::BoxModel::ZERO,
                children: content.clone(),
                context: ElementContext::None,
                background_media: None,
                collapsed_borders: None,
                table_layers: Vec::new(),
                collapsed_slots: Vec::new(),
                cell_clip: None,
            },
        );
        self.dom_to_layout_mapping.insert(dom_node.node_id, id);
        self.flattened_inlines.push(id);
        content
    }

    /// Give each flattened inline element (see [`Self::push_flattened_inline`]) the box around
    /// its content, now that the content is placed. Content that never got a box - trailing
    /// whitespace stripped from a line - has none and is skipped.
    fn settle_flattened_inlines(&self, layout_tree: &mut LayoutTree) {
        for id in &self.flattened_inlines {
            let Some(el) = layout_tree.arena.get(id) else {
                continue;
            };
            let mut bounds: Option<geo::Rect> = None;
            for child in &el.children {
                let Some(b) = layout_tree.arena.get(child).map(|c| c.box_model.border_box) else {
                    continue;
                };
                if b.width <= 0.0 && b.height <= 0.0 {
                    continue;
                }
                bounds = Some(match bounds {
                    None => b,
                    Some(u) => {
                        let (x, y) = (u.x.min(b.x), u.y.min(b.y));
                        let right = (u.x + u.width).max(b.x + b.width);
                        let bottom = (u.y + u.height).max(b.y + b.height);
                        geo::Rect::new(x, y, right - x, bottom - y)
                    }
                });
            }
            let Some(bounds) = bounds else {
                continue;
            };
            if let Some(el) = layout_tree.arena.get_mut(id) {
                el.box_model.content_box = bounds;
                el.box_model.padding_box = bounds;
                el.box_model.border_box = bounds;
                el.box_model.margin_box = bounds;
            }
        }
    }

    // Process node and turn it into a taffy node. It will recursively process any children and takes care to wrap any multiple inline elements
    // into an anonymous taffy block element. This way we can sort of emulate inline elements within taffy.
    /// Take an outside marker out of flow and end it where the item's border box starts
    /// (css-lists-3 §3.1), so the item's border and padding stay between marker and text, as in
    /// Firefox. Taffy places an absolutely positioned child against its parent's padding box,
    /// which is the list item here, whatever the CSS containing block would be; a marker's
    /// position is the item's to give, so that is the box it belongs against. The right margin
    /// takes it past the item's left border. With no vertical inset it keeps the static position,
    /// at the top of the content box, which is where the first line starts.
    fn hang_outside_marker(&mut self, item: TaffyNodeId, marker: TaffyNodeId) {
        // Borders reach taffy as lengths only.
        let item_border_left = self
            .tree
            .style(item)
            .map_or(0.0, |style| match style.border.left.expand() {
                taffy::ExpandedLengthPercentage::Length(px) => px,
                _ => 0.0,
            });
        let Ok(style) = self.tree.style(marker) else {
            return;
        };
        let mut style = style.clone();
        style.position = Position::Absolute;
        style.inset = taffy::Rect {
            left: LengthPercentageAuto::auto(),
            right: LengthPercentageAuto::percent(1.0),
            top: LengthPercentageAuto::auto(),
            bottom: LengthPercentageAuto::auto(),
        };
        style.margin.right = LengthPercentageAuto::length(item_border_left);
        if let Err(e) = self.tree.set_style(marker, style) {
            log::warn!("Failed to set the marker's style: {:?}", e);
        }
    }

    fn generate_taffy_element(
        &mut self,
        layout_tree: &mut LayoutTree,
        render_node_id: RenderNodeId,
        depth: usize,
    ) -> Option<(LayoutElementId, TaffyNodeId)> {
        let render_node = layout_tree.render_tree.get_node_by_id(render_node_id)?;
        let dom_node = layout_tree
            .render_tree
            .doc
            .get_node_by_id(DomNodeId::from(render_node.node_id))?;

        let (taffy_context, mut taffy_style) = self.extract_taffy_data(layout_tree, &dom_node)?;

        // `text-align` inherits, so this is the block's computed value; the line boxes below are
        // anonymous and have no style of their own to read.
        let line_justify = line_box_justify(
            layout_tree
                .render_tree
                .doc
                .computed_style(dom_node.node_id)
                .inherited
                .text_align,
        );

        // Flex and grid containers are formatting contexts where ALL children - inline or block -
        // are direct layout participants. Wrapping inline children in an anonymous flex container
        // would insert an extra level that breaks the parent's `gap`, `align-items`, etc.
        // INLINE elements also map to taffy Flex, but their children are inline CONTENT: they
        // must go through the line-grouping path or inter-element whitespace (which real flex
        // containers rightly drop) would vanish between nested spans.
        let is_inline_container = matches!(
            layout_tree
                .render_tree
                .doc
                .computed_style(dom_node.node_id)
                .declared_display(),
            None | Some(CssDisplay::Inline)
        ) && matches!(dom_node.node_type, NodeType::Element(_));
        // An inline box does not start a line - it continues its parent's - so whitespace at its
        // start is only leading whitespace if the line itself is empty, which this element cannot
        // know. Dropping it regardless lost the space in
        // `1964<span>;</span><span> </span>62 years ago`, which rendered as "1964;62 years ago":
        // Parsoid gives every entity its own element, so a single space routinely arrives as the
        // whole content of one. A block container *does* start a line, and there the trim is right.
        let starts_a_line = !matches!(
            layout_tree
                .render_tree
                .doc
                .computed_style(dom_node.node_id)
                .box_group
                .display,
            CssDisplay::Inline
        );

        // The table displays are mapped onto taffy flex containers too, but their inline content
        // still belongs in line boxes - a caption that stacked its words as flex items put every
        // word on a line of its own. Only the table boxes are excluded, rather than asking the
        // CSS display outright: *inline* elements are mapped onto flex containers as well and
        // are handled by `is_inline_container` above.
        let is_table_box = matches!(
            layout_tree
                .render_tree
                .doc
                .computed_style(dom_node.node_id)
                .box_group
                .display,
            CssDisplay::Table
                | CssDisplay::InlineTable
                | CssDisplay::TableCaption
                | CssDisplay::TableCell
                | CssDisplay::TableFooterGroup
                | CssDisplay::TableHeaderGroup
                | CssDisplay::TableRow
                | CssDisplay::TableRowGroup
        );
        let parent_is_flex_or_grid =
            matches!(taffy_style.display, Display::Flex | Display::Grid) && !is_inline_container && !is_table_box;

        // The context will be moved to the taffy tree, so we need to convert it before that happens.
        let element_context = match taffy_context {
            Some(ref ctx) => to_element_context(Some(ctx)),
            None => to_element_context(None),
        };

        // `height`, `min-height` and `max-height` do not apply to a non-replaced inline box (CSS 2
        // §10.6.1): it is as tall as its lines. One that floats or is absolutely positioned
        // (absolute in taffy, both) or is a flex or grid item is blockified, and not inline, and so
        // is the root element (css-display-3 §2.7). A widget is an atomic inline box under
        // `display: inline` as well (HTML §15.5).
        let doc = &layout_tree.render_tree.doc;
        let is_widget = |tag: &str| {
            ["button", "select", "textarea", "progress", "meter"]
                .iter()
                .any(|widget| widget.eq_ignore_ascii_case(tag))
        };
        let in_flex_or_grid = || {
            doc.parent(dom_node.node_id).is_some_and(|parent| {
                matches!(
                    doc.computed_style(parent).declared_display(),
                    Some(CssDisplay::Flex | CssDisplay::InlineFlex | CssDisplay::Grid | CssDisplay::InlineGrid)
                )
            })
        };
        if is_inline_container
            && taffy_style.position != Position::Absolute
            && doc.root() != Some(dom_node.node_id)
            && !matches!(
                element_context,
                ElementContext::Image(_) | ElementContext::Svg(_) | ElementContext::FormControl(_)
            )
            && !doc
                .tag_name(dom_node.node_id)
                .is_some_and(|tag| is_replaced_tag(&tag) || is_widget(&tag))
            && !in_flex_or_grid()
        {
            taffy_style.size.height = Dimension::auto();
            taffy_style.min_size.height = LengthPercentageAuto::auto();
            taffy_style.max_size.height = LengthPercentageAuto::auto();
        }

        let result = match taffy_context {
            Some(ctx) => self.tree.new_leaf_with_context(taffy_style.to_owned(), ctx),
            None => self.tree.new_leaf(taffy_style.to_owned()),
        };

        let Ok(leaf_id) = result else {
            return None;
        };
        if is_inline_container
            && !matches!(
                element_context,
                ElementContext::Image(_) | ElementContext::Svg(_) | ElementContext::FormControl(_)
            )
        {
            self.inline_level.insert(leaf_id);
        }
        if position_is_out_of_flow(&*layout_tree.render_tree.doc, dom_node.node_id) {
            self.positioned.insert(leaf_id);
        }

        let background_media = self.resolve_background_media(layout_tree, dom_node.node_id);

        let mut element_node = LayoutElementNode {
            id: layout_tree.next_node_id(),
            dom_node_id: dom_node.node_id,
            render_node_id,
            // Back-patched below once all children are attached (covers block + inline children).
            parent: None,
            box_model: box_model::BoxModel::ZERO,
            children: vec![],
            context: element_context,
            background_media,
            collapsed_borders: None,
            table_layers: Vec::new(),
            collapsed_slots: Vec::new(),
            cell_clip: None,
        };

        // Children are tracked in both the taffy tree and the element_node's children vec.
        let mut current_inline_group = Vec::new();
        // Track how many trailing whitespace-only text nodes are at the end of the current inline
        // group so they can be stripped before flushing, mirroring how leading whitespace is dropped.
        // Trailing whitespace (e.g. "\n" after the last text node inside a <p>) would otherwise
        // produce an empty flex row in the anonymous container, adding a spurious blank line.
        let mut trailing_ws_count = 0usize;
        // An inline `<svg>` is a replaced element: usvg has already parsed the whole subtree and
        // the painter draws the graphic from that tree, so laying the children out again would
        // both duplicate them and stop taffy seeing the `<svg>` as a leaf - and a non-leaf never
        // has its measure function called, which is the only thing that gives the element its
        // intrinsic size. Without this the graphic collapses to nothing unless CSS sizes it.
        let mut render_node_children = if matches!(element_node.context, ElementContext::Svg(_)) {
            Vec::new()
        } else if depth >= MAX_LAYOUT_DEPTH {
            // Same treatment as an inline `<svg>`: keep the element, make it a leaf.
            log::warn!("Layout nesting deeper than {MAX_LAYOUT_DEPTH} levels; not laying out the rest of the subtree");
            Vec::new()
        } else {
            render_node.children.clone()
        };
        // A marker with an image holds both the image with its space and the text it shows
        // without it; keep the one that applies.
        if is_marker_box(dom_node.node_id) {
            let shows_image = self.marker_image_context(layout_tree, dom_node.node_id).is_some();
            render_node_children.retain(|child| {
                let child = DomNodeId::from(*child);
                if is_marker_image(child) || is_marker_space(child) {
                    shows_image
                } else {
                    !(shows_image && is_marker_text(child))
                }
            });
        }
        // Flex and grid items are laid out and painted in order-modified document order
        // (css-flexbox-1 §5.4, css-grid-2 §9.1). Taffy has no `order`, so the children go to it
        // already sorted; the sort is stable, so equal values keep document order. Out-of-flow
        // children count as `order: 0`, which is where the spec paints them.
        if parent_is_flex_or_grid {
            render_node_children.sort_by_cached_key(|child_id| {
                let Some(child) = layout_tree.render_tree.get_document_node_by_render_id(*child_id) else {
                    return 0;
                };
                if !matches!(child.node_type, NodeType::Element(_)) {
                    return 0;
                }
                let style = layout_tree.render_tree.doc.computed_style(child.node_id);
                if matches!(style.box_group.position, CssPosition::Absolute | CssPosition::Fixed) {
                    return 0;
                }
                style.flex.order
            });
        }

        // A block whose first line is indented lays its lines out from words too, the way a mixed
        // run does: a text box the font system wraps can only be moved as a whole, every line of
        // it. That gives up the font system's justification and bidi ordering in such a block.
        let indented = !parent_is_flex_or_grid
            && line_indent(&layout_tree.render_tree.doc.computed_style(dom_node.node_id)).is_some();

        // A "mixed" inline run - a (non-flex/grid) element with at least one inline-level *element*
        // child, not just text - needs its text nodes split into per-word boxes so text flows and
        // wraps around the inline boxes like a browser line box. Pure-text blocks (no inline-element
        // children) keep the single whole-node run to preserve Parley text shaping/justification.
        let has_inline_element_child = indented
            || (!parent_is_flex_or_grid
                && render_node_children.iter().any(|cid| {
                    layout_tree
                        .render_tree
                        .get_document_node_by_render_id(*cid)
                        .is_some_and(|n| {
                            matches!(n.node_type, NodeType::Element(_))
                                && (n.is_inline_element() || n.is_inline_block_element())
                                && !is_outside_marker(&*layout_tree.render_tree.doc, n.node_id)
                        })
                }));

        // A plain inline element's content joins this element's lines only where it shares them
        // with something else; on its own it is the whole line, and its box changes nothing. In
        // an indented block it joins them anyway, so its first row alone is indented.
        let shares_lines = indented
            || (!parent_is_flex_or_grid
                && render_node_children
                    .iter()
                    .filter(|cid| {
                        layout_tree
                            .render_tree
                            .get_document_node_by_render_id(**cid)
                            .is_some_and(|n| match &n.node_type {
                                NodeType::Text(text) => !is_collapsible_whitespace(text),
                                NodeType::Element(_) => !is_outside_marker(&*layout_tree.render_tree.doc, n.node_id),
                                NodeType::Comment(_) => false,
                            })
                    })
                    .count()
                    > 1);

        for child_id in render_node_children.iter() {
            let Some(child_node) = layout_tree.render_tree.get_document_node_by_render_id(*child_id) else {
                continue;
            };

            // An outside marker is no part of the item's lines: it hangs in front of the first.
            if is_outside_marker(&*layout_tree.render_tree.doc, child_node.node_id) {
                if let Some((marker_id, marker_taffy_id)) =
                    self.generate_taffy_element(layout_tree, *child_id, depth + 1)
                {
                    self.hang_outside_marker(leaf_id, marker_taffy_id);
                    // Asked of what was laid out, not of the media store again: a fetch that lands
                    // after the marker kept its text must not make it an image marker.
                    if self
                        .dom_to_layout_mapping
                        .contains_key(&marker_image_of(child_node.node_id))
                    {
                        self.image_markers.insert(marker_taffy_id, leaf_id);
                    }
                    if let Err(e) = self.tree.add_child(leaf_id, marker_taffy_id) {
                        log::warn!("Failed to add child to taffy tree: {:?}", e);
                    }
                    element_node.children.push(marker_id);
                }
                continue;
            }

            // One with a block inside is broken around it, on its own in its parent or not.
            if (shares_lines || (!parent_is_flex_or_grid && Self::holds_a_block(layout_tree, &child_node, depth)))
                && self.is_plain_inline(layout_tree, &child_node)
            {
                let parent = element_node.id;
                self.push_flattened_inline(
                    layout_tree,
                    *child_id,
                    parent,
                    &mut LineFlow {
                        node: &mut element_node,
                        leaf: leaf_id,
                        justify: line_justify,
                    },
                    &mut current_inline_group,
                    &mut trailing_ws_count,
                    starts_a_line,
                    depth + 1,
                );
                continue;
            }

            // In a mixed inline run, split text into per-word inline boxes (see push_text_words).
            // Whitespace-only nodes fall through to the normal NBSP-separator path below.
            // Preserved text (`white-space: pre`/`pre-wrap`) is never word-split - its spaces
            // are significant and `pre` forbids wrapping anyway, so it stays one atomic box per
            // line, split only at its newlines. A tab needs a box of its own, so preserved text
            // holding one is split even where it is all the block holds.
            if let NodeType::Text(text) = &child_node.node_type {
                let white_space = layout_tree
                    .render_tree
                    .doc
                    .computed_style(child_node.node_id)
                    .inherited
                    .white_space;
                let preserved = white_space.preserves_spaces();
                if preserved
                    && !parent_is_flex_or_grid
                    && (text.contains('\t') || (has_inline_element_child && text.contains('\n')))
                {
                    self.push_preserved_lines(layout_tree, &child_node, *child_id, &mut current_inline_group);
                    trailing_ws_count = 0;
                    continue;
                }
                // ASCII, not `str::trim`: `trim` uses the Unicode whitespace set, so a text
                // node holding only an `&nbsp;` looked like source formatting.
                if has_inline_element_child && !is_collapsible_whitespace(text) && splits_into_words(white_space) {
                    self.push_text_words(layout_tree, &child_node, *child_id, &mut current_inline_group);
                    trailing_ws_count = 0;
                    continue;
                }
            }

            let Some((child_layout_element_id, child_taffy_id)) =
                self.generate_taffy_element(layout_tree, *child_id, depth + 1)
            else {
                continue;
            };

            // In a flex/grid parent every child is a direct layout participant - inline or block -
            // so skip the anonymous-container wrapping and add them straight to the parent.
            if parent_is_flex_or_grid {
                // Still discard pure-whitespace text nodes; they carry no visual content.
                if let NodeType::Text(text) = &child_node.node_type {
                    if is_collapsible_whitespace(text) {
                        // Drop leading whitespace (before any inline sibling) of a box that
                        // starts a line. Keep inter-element whitespace - it collapses to a single
                        // space in extract_taffy_data and visually separates adjacent inline
                        // elements (e.g. between </span><span>).
                        if current_inline_group.is_empty() && starts_a_line {
                            continue;
                        }
                    }
                }
                if let Err(e) = self.tree.add_child(leaf_id, child_taffy_id) {
                    log::warn!("Failed to add child to taffy tree: {:?}", e);
                }
                element_node.children.push(child_layout_element_id);
                continue;
            }

            // Don't add inline elements to the taffy tree yet. We need to group them first and possibly wrap inside a block
            if child_node.is_inline_element() || child_node.is_inline_block_element() || child_node.is_text() {
                // <br> is a forced line break, not a paintable inline item. Record a break marker
                // carrying the line-height (for the case it stands alone as an empty line) and skip
                // adding its taffy node as a flex item; process_inlines splits the run here.
                if matches!(&child_node.node_type, NodeType::Element(d) if d.tag_name.eq_ignore_ascii_case("br")) {
                    let doc = &layout_tree.render_tree.doc;
                    let nid = child_node.node_id;
                    let style = doc.computed_style(nid);
                    let font_size = f64::from(style.inherited.font_size);
                    let line_height = line_height_px(&style, font_size);
                    current_inline_group.push(InlineEntry::Break(line_height));
                    trailing_ws_count = 0;
                    continue;
                }
                let is_ws = if let NodeType::Text(text) = &child_node.node_type {
                    // ASCII, not `str::trim`: `trim` uses the Unicode whitespace set, so a text
                    // node holding only an `&nbsp;` looked like source formatting and was skipped
                    // as leading whitespace. Parsoid gives every entity its own element, which is
                    // how Wikipedia's `Designed<span>&nbsp;</span>by` lost its space entirely.
                    if is_collapsible_whitespace(text) {
                        // Under `white-space: pre`/`pre-wrap` whitespace is content: it is
                        // never dropped as leading nor stripped as trailing.
                        let preserved = matches!(
                            layout_tree
                                .render_tree
                                .doc
                                .computed_style(child_node.node_id)
                                .inherited
                                .white_space,
                            white_space if white_space.preserves_spaces()
                        );
                        // Drop leading whitespace (before any inline sibling) of a box that
                        // starts a line. Keep inter-element whitespace - it collapses to a single
                        // space in extract_taffy_data and visually separates adjacent inline
                        // elements (e.g. between </span><span>).
                        if current_inline_group.is_empty() && starts_a_line && !preserved {
                            continue;
                        }
                        // A space right after another collapses into it.
                        if !preserved && follows_collapsible_space(&layout_tree.render_tree.doc, child_node.node_id) {
                            continue;
                        }
                        !preserved
                    } else {
                        false
                    }
                } else {
                    false
                };

                log::debug!("Pushing element as inline: {:?}", child_node.node_id);
                current_inline_group.push(InlineEntry::Item(child_layout_element_id, child_taffy_id));
                if is_ws {
                    trailing_ws_count += 1;
                } else {
                    trailing_ws_count = 0;
                }
                continue;
            }

            log::debug!("Element {:?} is not an inline", child_node.node_id);

            // Strip trailing whitespace before flushing, then flush.
            current_inline_group.truncate(current_inline_group.len().saturating_sub(trailing_ws_count));
            self.process_inlines(
                layout_tree,
                &current_inline_group,
                &mut element_node,
                leaf_id,
                line_justify,
            );
            current_inline_group.clear();
            trailing_ws_count = 0;

            if let Err(e) = self.tree.add_child(leaf_id, child_taffy_id) {
                log::warn!("Failed to add child to taffy tree: {:?}", e);
            }
            element_node.children.push(child_layout_element_id);
        }

        // Strip trailing whitespace and deal with any remaining inline elements. An inline box
        // that something follows on the same line keeps it: the line goes on after it, and the
        // space after is the one that collapses (see `follows_collapsible_space`), so
        // `a<span> </span> b` keeps its one space.
        let line_goes_on = !starts_a_line
            && matches!(dom_node.node_type, NodeType::Element(_))
            && text_has_inline_neighbor(&layout_tree.render_tree.doc, dom_node.node_id, true);
        if !line_goes_on {
            current_inline_group.truncate(current_inline_group.len().saturating_sub(trailing_ws_count));
        }
        self.process_inlines(
            layout_tree,
            &current_inline_group,
            &mut element_node,
            leaf_id,
            line_justify,
        );

        // The layout-tree is the structure handed to the rest of the pipeline; taffy stays
        // internal to this layouter so other layout engines can be swapped in.
        let layout_element_id = element_node.id;
        let child_ids = element_node.children.clone();
        layout_tree.arena.insert(layout_element_id, element_node);
        // Point every child (block and inline) back at this node so the containing block can be
        // found by walking up - e.g. the cage for `position: sticky`.
        for child_id in child_ids {
            if let Some(child) = layout_tree.arena.get_mut(&child_id) {
                child.parent = Some(layout_element_id);
            }
        }

        // Needed by populate_boxmodel later in this stage.
        self.layout_taffy_mapping.insert(layout_element_id, leaf_id);
        self.dom_to_layout_mapping.insert(dom_node.node_id, layout_element_id);

        Some((layout_element_id, leaf_id))
    }

    /// Resolves the element's CSS `background-image` (if any) to a media id: reads the computed
    /// value, resolves the URL against the document base URL, and loads it into the media store.
    /// Returns `None` when there is no background image or it fails to load.
    fn resolve_background_media(&self, layout_tree: &LayoutTree, dom_node_id: DomNodeId) -> Option<BackgroundMedia> {
        let doc = &layout_tree.render_tree.doc;
        let style = doc.computed_style(dom_node_id);
        let (url, layer) = style.background.first_url()?;
        if url.is_empty() || url.eq_ignore_ascii_case("none") {
            return None;
        }

        let abs = to_absolute_url(url, &doc.base_url());
        // Non-blocking: while the background image is still fetching, render without it; the reflow
        // after the fetch completes paints it in.
        let media_id = match self.media_store.request_media(&abs, MediaInitiator::Plain) {
            MediaRequest::Ready(media_id) => media_id,
            MediaRequest::Pending => return None,
        };

        let layout = layer.tile;

        // Store the intrinsic size + layout; the painter finalizes the tile geometry once the box
        // is known. A raster image is used directly. An SVG background is rasterized to a raster
        // tile at a box-independent size (its intrinsic size, or an explicit `background-size`
        // length) so it reuses the single raster path for repeat / cover / contain; `compute_bg_tiling`
        // then scales that raster for cover/contain once the box is known. (An SVG intrinsic size is
        // typically large - e.g. 400x300 - so cover/contain downscale and stay crisp.)
        // A raster background's size is known without decoding it (see the <img> path).
        if let Some((w, h)) = self.media_store.image_intrinsic_size(media_id) {
            return Some(BackgroundMedia::Image {
                media_id,
                natural: (w as f32, h as f32),
                layout,
            });
        }
        match self.media_store.get(media_id, MediaType::Image).as_deref()? {
            Media::Image(mi) => Some(BackgroundMedia::Image {
                media_id,
                natural: (mi.image.intrinsic_width() as f32, mi.image.intrinsic_height() as f32),
                layout,
            }),
            Media::Svg(ms) => {
                let size = ms.svg.tree.size();
                let (rw, rh) = match layout.size {
                    BackgroundSize::Explicit(CssLpa::Px(w), CssLpa::Px(h)) => (w, h),
                    _ => (size.width(), size.height()),
                };
                let rw = (rw.round() as u32).max(1);
                let rh = (rh.round() as u32).max(1);
                match self.media_store.svg_raster_tile(media_id, rw, rh) {
                    Some(raster_id) => Some(BackgroundMedia::Image {
                        media_id: raster_id,
                        natural: (rw as f32, rh as f32),
                        layout,
                    }),
                    // Rasterization failed - fall back to the (stretch) SVG paint path.
                    None => Some(BackgroundMedia::Svg(media_id)),
                }
            }
        }
    }

    /// The image the `::marker` that `marker` belongs to (the marker box or one of its parts)
    /// shows: its `list-style-image`, once loaded. `None` while it is still loading and when it
    /// failed, and the marker then shows its text instead.
    fn marker_image_context(&self, layout_tree: &LayoutTree, marker: DomNodeId) -> Option<TaffyContext> {
        let doc = &layout_tree.render_tree.doc;
        let image = marker_image_of(marker);
        let src = to_absolute_url(&doc.marker_image(image)?, &doc.base_url());
        let MediaRequest::Ready(media_id) = self.media_store.request_media(&src, MediaInitiator::Plain) else {
            return None;
        };
        // An image that does not decode is no image, and the marker keeps its text (css-lists-3
        // §3.1); a synchronous load has only read the header so far.
        if self.media_store.is_placeholder(media_id) || !self.media_store.decodes(media_id) {
            return None;
        }
        // Nothing specifies its size: `width` and `height` do not apply to a marker's contents.
        // So it is the default sizing algorithm against a 1em square (css-lists-3 §3.3), which
        // only shows for an SVG that does not give both dimensions.
        let em = doc.computed_style(image).inherited.font_size;
        let (width, height) = self.media_store.natural_size(media_id)?.concrete((em, em));
        let dimension = geo::Dimension::new(f64::from(width), f64::from(height));
        let max_height = max_height_of(LengthPercentageAuto::auto());
        Some(match self.media_store.image_intrinsic_size(media_id) {
            Some(_) => TaffyContext::image(&src, media_id, dimension, image, false, None, max_height),
            None => TaffyContext::svg(&src, media_id, dimension, image, max_height),
        })
    }

    /// Whether an inline box holds nothing but replaced elements that are already bound by their
    /// containing block, so giving the box that container's width cannot move its content.
    ///
    /// An inline box has two widths in CSS and one here. Its *line box* is as wide as the
    /// containing block, and that is what a percentage on a child resolves against - CSS 2.1 §10.1
    /// makes the containing block the nearest **block container**, so inline ancestors are skipped.
    /// Its own box shrink-wraps its content and may overflow. Taffy is given one shrink-to-fit flex
    /// container for both, so a child's `max-width: 100%` resolves against a width that is itself
    /// derived from that child, and an image comes out at its intrinsic size: the ingewikkeld.dev
    /// footer logo, 900x900 inside a 64px circle. Forcing the `<a>` to `display: block` gives 36x36,
    /// which is where the gap is.
    ///
    /// Taking the container's width for *every* inline box would be wrong: one wrapping a
    /// definite-width image is meant to shrink-wrap and overflow, and a visible background on it
    /// would then paint too narrow - Wikipedia's `<span><a><img width=350>` is that shape, and it
    /// moved 350 -> 337.8 when this was tried unconditionally.
    ///
    /// So it is taken only where it is provably a no-op on the content: every replaced element
    /// inside has `width: auto` **and** a percentage `max-width`, so none of them can exceed the
    /// containing block the width is taken from. A definite width, no maximum at all, or any text
    /// with ink, and the box shrink-wraps as before.
    ///
    /// The box itself then spans its container, so a small logo inside a wide link gets a link box,
    /// and therefore a hit area, wider than the image. Accepted deliberately: the alternative is
    /// inline layout that is not a flex container.
    ///
    /// The nested-inline case recurses over the DOM, once per level, so `depth` stops it at
    /// [`MAX_LAYOUT_DEPTH`]: a document nesting 20,000 `<span>`s overflowed the stack here. Past
    /// the cap the answer is "no", the shrink-wrap default, and the content is not laid out anyway.
    fn inline_box_content_is_container_bound(&self, layout_tree: &LayoutTree, node: &Node, depth: usize) -> bool {
        if depth >= MAX_LAYOUT_DEPTH {
            return false;
        }
        let mut found_replaced = false;
        for child_id in &node.children {
            let Some(child) = layout_tree.render_tree.doc.get_node_by_id(*child_id) else {
                continue;
            };
            match &child.node_type {
                // Whitespace between the tags is not content: the footer puts its image on a line
                // of its own, so the `<a>` has a text child either side of it.
                NodeType::Text(text) if text.trim().is_empty() => continue,
                NodeType::Element(data) => {
                    let style = CssTaffyConverter::new(child.node_id, &*layout_tree.render_tree.doc).convert(false);
                    if data.tag_name.eq_ignore_ascii_case("img")
                        || data.tag_name.eq_ignore_ascii_case("svg")
                        || data.tag_name.eq_ignore_ascii_case("video")
                    {
                        // `into_option` answers for lengths, so a percentage reads as `None`;
                        // `auto` is ruled out separately.
                        let percentage_max =
                            !style.max_size.width.is_auto() && lpa_length(style.max_size.width).is_none();
                        if !style.size.width.is_auto() || !percentage_max {
                            return false;
                        }
                        found_replaced = true;
                        continue;
                    }
                    // A nested inline box qualifies on the same terms, so `<span><a><img>` works.
                    let inline = matches!(
                        layout_tree
                            .render_tree
                            .doc
                            .computed_style(child.node_id)
                            .declared_display(),
                        None | Some(CssDisplay::Inline)
                    );
                    if !inline || !self.inline_box_content_is_container_bound(layout_tree, &child, depth + 1) {
                        return false;
                    }
                    found_replaced = true;
                }
                // Text with ink, or anything else, can legitimately overflow.
                _ => return false,
            }
        }
        found_replaced
    }

    /// Extracts taffy variables based the DOM node. It will generate the taffy style based on the node CSS properties,
    /// any context that might be needed (images, svg, text).
    fn extract_taffy_data(&self, layout_tree: &LayoutTree, dom_node: &Node) -> Option<(Option<TaffyContext>, Style)> {
        let mut taffy_context = None;
        let mut taffy_style = Style::default();

        match &dom_node.node_type {
            NodeType::Element(data) => {
                let conv = CssTaffyConverter::new(dom_node.node_id, &*layout_tree.render_tree.doc);
                taffy_style = conv.convert(false);

                // Second pass only: replace the CSS insets of an absolutely positioned box that
                // stretches between opposing insets with ones rebased onto its parent, so taffy
                // sizes it against the CSS containing block rather than whatever ancestor happens
                // to be its parent. Empty on the first pass. See `abspos::RebasedInsets`.
                // Both halves are needed: the inline box AND the anonymous line box inside it (see
                // `LineStyle::full_width`). Making only one definite leaves the other shrinking to
                // the content, and the child's percentage still resolves against itself.
                if matches!(
                    layout_tree
                        .render_tree
                        .doc
                        .computed_style(dom_node.node_id)
                        .declared_display(),
                    None | Some(CssDisplay::Inline)
                ) && taffy_style.size.width.is_auto()
                    && self.inline_box_content_is_container_bound(layout_tree, dom_node, 0)
                {
                    taffy_style.size.width = Dimension::percent(1.0);
                }

                if let Some(rebased) = self.abspos_insets.get(&dom_node.node_id) {
                    if let (Some(l), Some(r)) = (rebased.left, rebased.right) {
                        taffy_style.inset.left = LengthPercentageAuto::length(l);
                        taffy_style.inset.right = LengthPercentageAuto::length(r);
                    }
                    if let (Some(t), Some(b)) = (rebased.top, rebased.bottom) {
                        taffy_style.inset.top = LengthPercentageAuto::length(t);
                        taffy_style.inset.bottom = LengthPercentageAuto::length(b);
                    }
                    if let Some(w) = rebased.width {
                        taffy_style.size.width = Dimension::length(w);
                    }
                    if let Some(h) = rebased.height {
                        taffy_style.size.height = Dimension::length(h);
                    }
                }

                // A marker's image, which only has a box once it has loaded.
                if is_marker_image(dom_node.node_id) {
                    taffy_context = Some(self.marker_image_context(layout_tree, dom_node.node_id)?);
                }

                // Images get a taffy context so their intrinsic size participates in layout.
                if data.tag_name.eq_ignore_ascii_case("img") {
                    let doc = &*layout_tree.render_tree.doc;
                    let Some(selected) = doc.image_source(dom_node.node_id) else {
                        log::debug!("img element has no source to show");
                        return None;
                    };
                    let src = to_absolute_url(&selected.url, &doc.base_url());
                    let initiator = if selected.imageset {
                        MediaInitiator::ImageSet
                    } else {
                        MediaInitiator::Plain
                    };

                    log::debug!("Loading (image) resource: {}", src);

                    // Non-blocking: an uncached image kicks off a background fetch and returns
                    // Pending without stalling layout. The element is kept with a placeholder size
                    // (HTML width/height attrs if present, else 0x0); a reflow lands once the fetch
                    // completes and installs the real intrinsic size.
                    match self.media_store.request_media(src.as_str(), initiator) {
                        MediaRequest::Ready(media_id) => {
                            // When the media is a placeholder (load failed), use a small fixed
                            // size so the broken-image icon doesn't blow up the layout. The
                            // rasterizer scales the icon to whatever rect the element actually
                            // occupies, so display quality is unaffected.
                            let is_placeholder = self.media_store.is_placeholder(media_id);
                            // A raster image's size is known without its pixels: asking for
                            // them here would decode every image on the page during layout,
                            // and under a decoded-pixel budget evict the rest while doing so.
                            let known = if is_placeholder {
                                None
                            } else {
                                self.media_store.image_intrinsic_size(media_id)
                            };
                            let media = if known.is_some() {
                                None
                            } else {
                                self.media_store.get(media_id, MediaType::Image)
                            };
                            // Resolve the intrinsic size, whether this is an SVG, and whether the
                            // decoded raster is fully transparent (nothing visible to paint).
                            let (dimension, is_svg, is_transparent) = match (known, media.as_deref()) {
                                (Some((w, h)), _) => (
                                    geo::Dimension::new(w as f64, h as f64),
                                    false,
                                    self.media_store.is_fully_transparent(media_id),
                                ),
                                (None, Some(media)) => match media {
                                    // Use the SVG's intrinsic size so the element gets a non-zero box.
                                    // A failed/placeholder load uses the same small fixed size as images.
                                    Media::Svg(media_svg) => {
                                        let d = if is_placeholder {
                                            geo::Dimension::new(32.0, 32.0)
                                        } else {
                                            let size = media_svg.svg.tree.size();
                                            geo::Dimension::new(size.width() as f64, size.height() as f64)
                                        };
                                        (d, true, false)
                                    }
                                    Media::Image(media_image) => {
                                        let d = if is_placeholder {
                                            geo::Dimension::new(32.0, 32.0)
                                        } else {
                                            img_natural_size(&media_image.image)
                                        };
                                        let transparent =
                                            !is_placeholder && self.media_store.is_fully_transparent(media_id);
                                        (d, false, transparent)
                                    }
                                },
                                // No media and no placeholder either: nothing to size the box
                                // from and nothing to paint.
                                (None, None) => (geo::Dimension::ZERO, false, true),
                            };
                            // A `2x` candidate has twice the pixels for the same CSS size: the
                            // natural size is the decoded one over the density (HTML "update the
                            // image data").
                            let dimension = if !is_placeholder && selected.density > 0.0 && selected.density != 1.0 {
                                let density = f64::from(selected.density);
                                geo::Dimension::new(dimension.width / density, dimension.height / density)
                            } else {
                                dimension
                            };

                            // Pin the intrinsic aspect ratio so a block-level replaced element keeps
                            // its shape when only one axis is constrained (e.g. `width:100%; height:auto`
                            // inside a `figure`). Without this, taffy's block layout leaves height
                            // unconstrained and the image stretches to fill its box. Skip it when the
                            // author fixed BOTH axes to definite lengths - the explicit box wins then,
                            // matching CSS `aspect-ratio: auto` for replaced elements. A ratio
                            // declared without `auto` beats the natural one (css-sizing-4 §5.1).
                            let declared_ratio = matches!(
                                layout_tree
                                    .render_tree
                                    .doc
                                    .computed_style(dom_node.node_id)
                                    .box_group
                                    .aspect_ratio,
                                AspectRatio::Ratio(_)
                            );
                            if !is_placeholder && !declared_ratio && dimension.width > 0.0 && dimension.height > 0.0 {
                                let both_fixed = taffy_style.size.width.into_option().is_some()
                                    && taffy_style.size.height.into_option().is_some();
                                let ratio = (dimension.width / dimension.height) as f32;
                                if !both_fixed && ratio.is_finite() && ratio > 0.0 {
                                    taffy_style.aspect_ratio = Some(ratio);

                                    // A maximum on one axis is a maximum on the other, through the
                                    // ratio - css-sizing-4 §5.2.1 calls it the transferred size.
                                    // Taffy transfers a *definite* cross size (`height: 24px` sizes
                                    // the width too) but not a maximum one, and for a flex item the
                                    // main size then comes from the intrinsic width: the 900x900
                                    // logo in the ingewikkeld.dev nav, which is a flex item under
                                    // `max-height: 1.5rem`, laid out 900x24. So the transfer is
                                    // done here, where the ratio is known.
                                    //
                                    // Only when the author left the width open: an explicit width
                                    // is the used width, and a maximum transferred from the other
                                    // axis must not narrow it.
                                    if taffy_style.size.width.is_auto() {
                                        taffy_style.max_size.width = transferred_max_width(
                                            taffy_style.max_size.height,
                                            taffy_style.max_size.width,
                                            ratio,
                                        );
                                    }
                                }
                            }

                            // Browsers show the `alt` text only when the image itself renders
                            // nothing useful: a broken/placeholder load, or a fully transparent
                            // image. A normally-decoded, visible image never shows its alt.
                            let alt = if is_placeholder || is_transparent {
                                data.get_attribute("alt")
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                            } else {
                                None
                            };

                            taffy_context = Some(if is_svg {
                                TaffyContext::svg(
                                    src.as_str(),
                                    media_id,
                                    dimension,
                                    dom_node.node_id,
                                    max_height_of(taffy_style.max_size.height),
                                )
                            } else {
                                TaffyContext::image(
                                    src.as_str(),
                                    media_id,
                                    dimension,
                                    dom_node.node_id,
                                    is_placeholder,
                                    alt,
                                    max_height_of(taffy_style.max_size.height),
                                )
                            });
                        }
                        MediaRequest::Pending => {
                            // The cascade already carries the width/height attributes as
                            // presentational hints; the reflow after the fetch installs the real size.
                        }
                    }
                }

                if taffy_context.is_none() {
                    if let Some(fc) = self.extract_form_control(layout_tree, dom_node, data) {
                        taffy_context = Some(TaffyContext::FormControl(fc));
                        // A widget sizes like a replaced element: `display: block` with an auto
                        // width keeps its intrinsic width instead of filling the line (CSS 2
                        // §10.3.4), and a flex or grid item may shrink below its min-content
                        // (css-sizing-3 §5.2.2, compressible replaced elements).
                        taffy_style.item_is_replaced = true;
                        // A drag-resized control keeps the size the user gave it (border box).
                        if let Some((w, h)) = layout_tree.render_tree.doc.interaction().control_size(dom_node.node_id) {
                            taffy_style.box_sizing = taffy::BoxSizing::BorderBox;
                            taffy_style.size = Size {
                                width: Dimension::from_length(w as f32),
                                height: Dimension::from_length(h as f32),
                            };
                            taffy_style.min_size = Size::auto();
                            taffy_style.max_size = Size::auto();
                        }
                    }
                }

                if data.tag_name.eq_ignore_ascii_case("svg") {
                    let svg_xml = layout_tree.render_tree.doc.svg_xml(dom_node.node_id);
                    match self
                        .media_store
                        .load_media_from_data(MediaType::Svg, svg_xml.into_bytes().as_slice())
                    {
                        Ok(media_id) => {
                            let media = self.media_store.get(media_id, MediaType::Svg);
                            let dimension = match media.as_deref() {
                                Some(Media::Svg(media_svg)) => {
                                    let size = media_svg.svg.tree.size();
                                    geo::Dimension::new(size.width() as f64, size.height() as f64)
                                }
                                _ => geo::Dimension::ZERO,
                            };
                            taffy_context = Some(TaffyContext::svg(
                                "gosub://internal",
                                media_id,
                                dimension,
                                dom_node.node_id,
                                max_height_of(taffy_style.max_size.height),
                            ));
                        }
                        Err(e) => {
                            log::warn!("Could not load SVG media: {:?}", e);
                        }
                    }
                }

                // A replaced element or form control keeps its own width as a block, where a
                // non-replaced block is stretched to its container (CSS 2 §10.3.4): without
                // this, `display: block` on an input or an image made it full width. An `<img>`
                // still loading has no context yet, but is replaced all the same. An inline
                // `<svg>` is left out for now: its CSS width does not always reach this style (a
                // `width: 100%` reads as auto), and the stretch is what gives it that width.
                taffy_style.item_is_replaced = data.tag_name.eq_ignore_ascii_case("img")
                    || is_marker_image(dom_node.node_id)
                    || matches!(taffy_context, Some(TaffyContext::FormControl(_)));
            }
            NodeType::Text(text) => {
                let parent_node = match dom_node.parent_id {
                    Some(parent_id) => layout_tree.render_tree.doc.get_node_by_id(parent_id),
                    None => None,
                };
                parent_node.as_ref()?;

                let doc = &layout_tree.render_tree.doc;

                let style = doc.computed_style(dom_node.node_id);
                let text_style = &style.inherited;
                let font_size = f64::from(text_style.font_size);
                let font_family = text_style.font_family.to_string();
                let font_weight = f64::from(text_style.font_weight.to_number());
                let font_italic = text_style.font_style == gosub_interface::style::FontStyle::Italic;

                // `left`/`right` are physical and `start`/`end` logical; they only coincide in LTR,
                // which is all the pipeline handles today. Collapse them here rather than in the
                // cascade, so the distinction survives for when direction is honoured.
                let alignment = match text_style.text_align.for_inline_content() {
                    TextAlign::Center => FontAlignment::Center,
                    TextAlign::End | TextAlign::Right => FontAlignment::End,
                    TextAlign::Justify => FontAlignment::Justify,
                    _ => FontAlignment::Start,
                };

                let line_height = line_height_of(&style, font_size);

                // Half-leading now lives in the shaped glyph positions (the font system places
                // baselines inside each line box), so the box itself needs no extra offset.
                let text_offset = Coordinate::new(0.0, 0.0);

                let white_space = text_style.white_space;
                let preserve_spaces = white_space.preserves_spaces();

                // Apply CSS white-space: normal - collapse newlines/runs of whitespace to a
                // single space and strip leading/trailing whitespace.  Raw HTML text nodes
                // contain the literal source indentation (e.g. "\n    Red box...\n  ") which
                // pango would render as a blank first line if left untouched.
                // Whitespace-only source nodes (e.g. "\n  " between </span><span>) collapse
                // to a single space so they produce an inter-element gap when kept.
                // `white-space: pre`/`pre-wrap` skip collapsing: the text keeps its spaces
                // and newlines verbatim (Pango honors \n as line breaks natively).
                // Two different "all whitespace" questions. *Collapsible* whitespace (spaces,
                // tabs, newlines) is source formatting that collapses to one space. Whitespace
                // that CSS does not collapse - U+00A0 and the other fixed-width spaces - is
                // content, and the node must keep exactly what it says.
                let collapsible_only = !text.is_empty() && text.chars().all(|c: char| c.is_ascii_whitespace());
                let whitespace_only = !text.is_empty() && text.chars().all(char::is_whitespace);
                let mut text: String = if preserve_spaces {
                    // Spaces are significant; under `pre` substitute NBSP so Pango never elides
                    // them at line-box edges (same advance width). `pre-wrap` keeps real spaces:
                    // they must stay line-break opportunities.
                    if white_space == WhiteSpace::Pre {
                        text.cow_replace(' ', "\u{00A0}").into_owned()
                    } else {
                        text.to_string()
                    }
                } else {
                    // Preserve one leading/trailing inter-element gap as NBSP (non-breaking) so
                    // pango does not wrap at the boundary space, while still rendering a visible
                    // gap. The gap only survives when an inline sibling exists on that side:
                    // whitespace at the very start or end of a block's inline content is removed
                    // entirely by CSS white-space collapsing, so "\n      Row 1..." in a div must
                    // not indent the line.
                    let had_leading_space = text.starts_with(|c: char| c.is_ascii_whitespace())
                        && text_has_inline_neighbor(doc, dom_node.node_id, false)
                        && !follows_collapsible_space(doc, dom_node.node_id);
                    let had_trailing_space = text.ends_with(|c: char| c.is_ascii_whitespace())
                        && text_has_inline_neighbor(doc, dom_node.node_id, true);
                    let mut collapsed: String = split_collapsible_whitespace(text).collect::<Vec<_>>().join(" ");
                    if !collapsible_only {
                        if had_leading_space && !collapsed.is_empty() {
                            collapsed.insert(0, '\u{00A0}');
                        }
                        if had_trailing_space && !collapsed.is_empty() {
                            collapsed.push('\u{00A0}');
                        }
                    }
                    collapsed
                };
                if collapsible_only && !preserve_spaces {
                    // Inter-element whitespace (e.g. between </span><span>). Collapse to a single
                    // NBSP so the text context is non-empty and measures at the font's real space
                    // advance (Pango includes NBSP in the logical extents).
                    text = "\u{00A0}".to_string();
                }
                if whitespace_only && !preserve_spaces {
                    // Parley measures a run of only whitespace as 0 wide when called with
                    // MinContent (max_advance=0), which collapses the flex item to nothing, so the
                    // width is set explicitly and `flex_shrink` pinned. This used to apply only to
                    // collapsible whitespace, so a node holding just an `&nbsp;` came out 0 wide -
                    // and since Parsoid gives every entity its own element, Wikipedia's
                    // `Designed<span>&nbsp;</span>by` rendered as "Designedby".
                    // A provisional width; the real one is measured below, once the font is
                    // known. This stands in if that measurement comes back empty.
                    let space_width = (font_size * 0.3) as f32;
                    taffy_style.size.width = Dimension::from_length(space_width);
                    taffy_style.flex_shrink = 0.0;
                }
                if whitespace_only && preserve_spaces {
                    taffy_style.flex_shrink = 0.0;
                }

                // `pre` and `nowrap` both forbid wrapping (`pre-wrap` keeps it).
                let no_wrap = matches!(white_space, WhiteSpace::NoWrap | WhiteSpace::Pre);
                if no_wrap {
                    taffy_style.flex_shrink = 0.0;
                }

                // Apply `text-transform` (inherited from the parent element) to the run before it
                // is measured and painted - TaffyContext::text is the single source used for both,
                // so transforming here keeps layout width and drawn glyphs in sync.
                let text = apply_text_transform(text, text_style.text_transform);

                let decoration = text_style.text_decoration_line;

                // A percentage `letter-spacing` is of the font size, settled here (css-text-4
                // §8.2: it is a used value).
                let letter_spacing = used::letter_spacing(text_style.letter_spacing, font_size);
                // `nowrap` and `pre` have no soft wrap opportunities for these to add to.
                let (word_break, overflow_wrap) = if no_wrap {
                    (WordBreak::Normal, OverflowWrap::Normal)
                } else {
                    text_style.word_breaking()
                };

                let font_info = FontInfo {
                    family: font_family,
                    size: font_size,
                    weight: font_weight as i32,
                    width: 100, // 100%, normal
                    slant: if font_italic { 1 } else { 0 },
                    line_height,
                    letter_spacing,
                    alignment,
                    underline: decoration.underline,
                    line_through: decoration.line_through,
                    word_break,
                    overflow_wrap,
                };

                // The gap between two words of a mixed inline run is one of these whitespace
                // boxes, so a width a fifth too wide reads as loose spacing across a whole
                // paragraph. Measure it rather than estimating: the text is a non-breaking space
                // by now, which - unlike a plain one - parley will not trim away, so its advance
                // at max-content is the font's real space width.
                if whitespace_only {
                    let measured = {
                        let mut font_system = self.font_system.lock();
                        get_text_layout(&text, &font_info, MAX_CONTENT_WIDTH, &mut *font_system)
                            .ok()
                            .map(|d| d.width as f32)
                            .filter(|w| *w > 0.0)
                    };
                    if let Some(width) = measured {
                        taffy_style.size.width = Dimension::from_length(width);
                    }
                }

                taffy_context = Some(TaffyContext::text(
                    text.as_str(),
                    font_info,
                    dom_node.node_id,
                    text_offset,
                    no_wrap,
                ));
            }
            NodeType::Comment(_) => {
                // No need to layout for comment nodes. In fact, they should have been removed already
                // by the render-tree building stage.
                return None;
            }
        }

        Some((taffy_context, taffy_style))
    }
}

impl TaffyLayouter {
    /// Single-line measure at unbounded width; crude per-char estimate if shaping fails.
    fn measure_control_text(&self, text: &str, font_info: &FontInfo) -> geo::Dimension {
        let measured = {
            let mut fs = self.font_system.lock();
            get_text_layout(text, font_info, 1_000_000_000.0, &mut *fs)
        };
        match measured {
            Ok(d) => geo::Dimension::new(d.width.ceil(), d.height.ceil()),
            Err(_) => geo::Dimension::new(
                text.chars().count() as f64 * font_info.size * 0.5,
                font_info.line_height_px().max(font_info.size),
            ),
        }
    }

    /// The form-control context for input/textarea/select/progress/meter, `None` for anything else.
    fn extract_form_control(
        &self,
        layout_tree: &LayoutTree,
        dom_node: &Node,
        data: &crate::common::document::node::ElementData,
    ) -> Option<ElementContextFormControl> {
        let doc = &layout_tree.render_tree.doc;
        let node_id = dom_node.node_id;
        let tag = data.tag_name.cow_to_ascii_lowercase();
        if !matches!(tag.as_ref(), "input" | "textarea" | "select" | "progress" | "meter") {
            return None;
        }

        let font_info = control_font_info(&**doc, node_id);
        let disabled = data.get_attribute("disabled").is_some();
        let attr = |name: &str| data.get_attribute(name).map(|s| s.trim().to_string());
        // HTML's rules for parsing floating-point number values, which reject `NaN`, `inf` and
        // `1e999`: a NaN bound would make the `clamp` calls below panic.
        let attr_f64 = |name: &str| data.get_attribute(name).and_then(|s| parse_floating_point_number(s));

        let (control, dimension) = match tag.as_ref() {
            "input" => {
                let ty = attr("type")
                    .map(|t| t.cow_to_ascii_lowercase().into_owned())
                    .unwrap_or_else(|| "text".to_string());
                match ty.as_str() {
                    "hidden" => return None,
                    "checkbox" => (
                        FormControl::Checkbox(control_icons::load(&self.media_store, false)?),
                        geo::Dimension::new(14.0, 14.0),
                    ),
                    "radio" => (
                        FormControl::Radio(control_icons::load(&self.media_store, true)?),
                        geo::Dimension::new(14.0, 14.0),
                    ),
                    "button" | "submit" | "reset" | "file" => {
                        let label = attr("value").filter(|s| !s.is_empty()).unwrap_or_else(|| {
                            match ty.as_str() {
                                "submit" => "Submit",
                                "reset" => "Reset",
                                "file" => "Choose file",
                                _ => "",
                            }
                            .to_string()
                        });
                        let d = self.measure_control_text(if label.is_empty() { " " } else { &label }, &font_info);
                        (FormControl::Button { label }, d)
                    }
                    "range" => {
                        let min = attr_f64("min").unwrap_or(0.0);
                        let max = attr_f64("max").unwrap_or(100.0).max(min);
                        let value = attr_f64("value").unwrap_or(min / 2.0 + max / 2.0).clamp(min, max);
                        let fraction = fraction_between(value, min, max);
                        (
                            FormControl::Range { min, max, fraction },
                            geo::Dimension::new(129.0, 21.0),
                        )
                    }
                    "color" => {
                        let value = attr("value")
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "#000000".to_string());
                        (FormControl::ColorSwatch { value }, geo::Dimension::new(44.0, 21.0))
                    }
                    // Text-entry types.
                    _ => {
                        let value = attr("value").unwrap_or_default();
                        let placeholder = attr("placeholder").unwrap_or_else(|| {
                            // Date/time pickers show their edit format when empty.
                            match ty.as_str() {
                                "date" => "dd-mm-yyyy",
                                "time" => "--:--",
                                "datetime-local" => "dd-mm-yyyy --:--",
                                "month" => "--------- ----",
                                "week" => "Week --, ----",
                                _ => "",
                            }
                            .to_string()
                        });
                        let size = attr("size")
                            .and_then(|s| s.parse::<usize>().ok())
                            .filter(|n| *n > 0)
                            .map(|n| n.min(MAX_CONTROL_CHARS))
                            .unwrap_or(20);
                        // Chromium: `size` (default 20) average-char advances plus edge insets.
                        let proto = "0".repeat(size);
                        let d = self.measure_control_text(&proto, &font_info);
                        let d = geo::Dimension::new(d.width + 4.0, d.height);
                        (
                            FormControl::TextField {
                                value,
                                placeholder,
                                masked: ty == "password",
                                multiline: false,
                                resize: Resize::None,
                                grip: None,
                            },
                            d,
                        )
                    }
                }
            }
            "textarea" => {
                let value = text_content(&**doc, dom_node);
                let placeholder = attr("placeholder").unwrap_or_default();
                let cols = attr("cols")
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                    .map(|n| n.min(MAX_CONTROL_CHARS))
                    .unwrap_or(20);
                let rows = attr("rows")
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                    .map(|n| n.min(MAX_CONTROL_CHARS))
                    .unwrap_or(2);
                let cell = self.measure_control_text("0", &font_info);
                // Rows are `line-height` apart in the painter; size the box in the same units.
                let row_h = font_info.line_height_px().max(font_info.size);
                let d = geo::Dimension::new(cell.width * cols as f64 + 4.0, row_h * rows as f64);
                let resize = Resize::from_keyword(&doc.computed_style(node_id).box_group.resize);
                let grip = (resize != Resize::None)
                    .then(|| control_icons::resize_grip(&self.media_store))
                    .flatten();
                (
                    FormControl::TextField {
                        value,
                        placeholder,
                        masked: false,
                        multiline: true,
                        resize,
                        grip,
                    },
                    d,
                )
            }
            "select" => {
                let options = collect_options(&**doc, dom_node);
                let chosen = doc.selected_option(node_id);
                let label = options
                    .iter()
                    .find(|o| Some(o.node_id) == chosen)
                    .or_else(|| options.iter().find(|o| o.selected))
                    .or_else(|| options.first())
                    .map(|o| o.label.clone())
                    .unwrap_or_default();
                let mut widest = self.measure_control_text(if label.is_empty() { " " } else { &label }, &font_info);
                for o in &options {
                    let d = self.measure_control_text(&o.label, &font_info);
                    if d.width > widest.width {
                        widest = geo::Dimension::new(d.width, widest.height);
                    }
                }
                // Content area + the 28px arrow area (padding supplies the insets).
                let d = geo::Dimension::new(widest.width + 4.0, widest.height.max(font_info.line_height_px()));
                let chevron = control_icons::chevron(&self.media_store, disabled);
                (FormControl::Select { label, chevron }, d)
            }
            "progress" => {
                let max = attr_f64("max").filter(|m| *m > 0.0).unwrap_or(1.0);
                let fraction = attr_f64("value").map(|v| (v / max).clamp(0.0, 1.0));
                (FormControl::Progress { fraction }, geo::Dimension::new(160.0, 16.0))
            }
            "meter" => {
                let min = attr_f64("min").unwrap_or(0.0);
                let max = attr_f64("max").unwrap_or(1.0).max(min);
                let low = attr_f64("low").unwrap_or(min).clamp(min, max);
                let high = attr_f64("high").unwrap_or(max).clamp(low, max);
                let optimum = attr_f64("optimum").unwrap_or(min / 2.0 + max / 2.0).clamp(min, max);
                let value = attr_f64("value").unwrap_or(min).clamp(min, max);
                let fraction = fraction_between(value, min, max);
                // Green when the value shares the optimum's band (below-low / between /
                // above-high), yellow one band away, red two away.
                let band = |v: f64| -> u8 {
                    if v < low {
                        0
                    } else if v > high {
                        2
                    } else {
                        1
                    }
                };
                let level = match band(value).abs_diff(band(optimum)) {
                    0 => MeterLevel::Optimum,
                    1 => MeterLevel::Suboptimum,
                    _ => MeterLevel::Critical,
                };
                (FormControl::Meter { fraction, level }, geo::Dimension::new(80.0, 16.0))
            }
            _ => return None,
        };

        Some(ElementContextFormControl {
            node_id,
            control,
            font_info,
            dimension,
            disabled,
        })
    }
}

/// Concatenated direct text children (a `<textarea>` value, an `<option>` label).
fn text_content(doc: &dyn PipelineDocument, node: &Node) -> String {
    let mut out = String::new();
    for child_id in &node.children {
        if let Some(child) = doc.get_node_by_id(*child_id) {
            if let NodeType::Text(t) = &child.node_type {
                out.push_str(t);
            }
        }
    }
    out.trim().to_string()
}

/// Popup rows: options in order, with a label row before each `<optgroup>`'s options.
fn collect_rows(doc: &dyn PipelineDocument, select: &Node) -> Vec<PopupRow> {
    let to_row = |o: MarkupOption| PopupRow::Option {
        node_id: o.node_id,
        label: o.label,
        disabled: o.disabled,
    };
    let mut out = Vec::new();
    for child_id in &select.children {
        let Some(child) = doc.get_node_by_id(*child_id) else {
            continue;
        };
        let NodeType::Element(data) = &child.node_type else {
            continue;
        };
        if data.tag_name.eq_ignore_ascii_case("optgroup") {
            out.push(PopupRow::Group {
                label: data.get_attribute("label").cloned().unwrap_or_default(),
            });
            out.extend(collect_options(doc, &child).into_iter().map(to_row));
        } else if data.tag_name.eq_ignore_ascii_case("option") {
            out.extend(option_of(doc, &child).map(to_row));
        }
    }
    out
}

/// One `<option>` node.
fn option_of(doc: &dyn PipelineDocument, option: &Node) -> Option<MarkupOption> {
    let NodeType::Element(data) = &option.node_type else {
        return None;
    };
    let label = data
        .get_attribute("label")
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| text_content(doc, option));
    Some(MarkupOption {
        node_id: option.node_id,
        label,
        selected: data.get_attribute("selected").is_some(),
        disabled: data.get_attribute("disabled").is_some(),
    })
}

/// A `<select>`'s options in order, through `<optgroup>`s.
fn collect_options(doc: &dyn PipelineDocument, select: &Node) -> Vec<MarkupOption> {
    fn walk(doc: &dyn PipelineDocument, node: &Node, out: &mut Vec<MarkupOption>) {
        for child_id in &node.children {
            let Some(child) = doc.get_node_by_id(*child_id) else {
                continue;
            };
            let NodeType::Element(data) = &child.node_type else {
                continue;
            };
            if data.tag_name.eq_ignore_ascii_case("optgroup") {
                walk(doc, &child, out);
            } else if data.tag_name.eq_ignore_ascii_case("option") {
                let label = data
                    .get_attribute("label")
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| text_content(doc, &child));
                out.push(MarkupOption {
                    node_id: child.node_id,
                    label,
                    selected: data.get_attribute("selected").is_some(),
                    disabled: data.get_attribute("disabled").is_some(),
                });
            }
        }
    }
    let mut out = Vec::new();
    walk(doc, select, &mut out);
    out
}

/// An `<option>` as written in the markup.
struct MarkupOption {
    node_id: DomNodeId,
    label: String,
    selected: bool,
    disabled: bool,
}

/// The line height in px, or `None` for `normal` - which has no length of its own, and leaves
/// the font system to size line boxes from the font's natural metrics.
///
/// The arithmetic is in `f64` rather than in the `f32` the style is carried at: a ratio is
/// multiplied by the font size here, and doing that at single precision moves the answer by a
/// fraction of a pixel.
fn line_height_of(style: &ComputedStyle, font_size: f64) -> Option<f64> {
    match style.inherited.line_height {
        LineHeight::Normal => None,
        LineHeight::Px(px) => Some(f64::from(px)),
        LineHeight::Number(ratio) => Some(font_size * f64::from(ratio)),
    }
}

/// The line height in px, with `normal` approximated as 1.4 times the font size - the same
/// stand-in the inline-run collector uses.
fn line_height_px(style: &ComputedStyle, font_size: f64) -> f64 {
    line_height_of(style, font_size).unwrap_or(font_size * 1.4)
}

/// The font of the strut a line in `node_id` starts with: its own computed font, with the line
/// height its text would get.
fn strut_font_info(doc: &dyn PipelineDocument, node_id: DomNodeId) -> FontInfo {
    let style = doc.computed_style(node_id);
    FontInfo {
        line_height: line_height_of(&style, f64::from(style.inherited.font_size)),
        ..control_font_info(doc, node_id)
    }
}

/// The control's own computed font (it has no text children to derive one from).
fn control_font_info(doc: &dyn PipelineDocument, node_id: DomNodeId) -> FontInfo {
    let style = doc.computed_style(node_id);
    let font_size = f64::from(style.inherited.font_size);
    let font_family = style.inherited.font_family.to_string();
    let font_weight = f64::from(style.inherited.font_weight.to_number());
    let line_height = line_height_px(&style, font_size);
    FontInfo {
        family: font_family,
        size: font_size,
        weight: font_weight as i32,
        width: 100,
        slant: 0,
        line_height: Some(line_height),
        letter_spacing: 0.0,
        alignment: FontAlignment::Start,
        underline: false,
        line_through: false,
        word_break: WordBreak::Normal,
        overflow_wrap: OverflowWrap::Normal,
    }
}

// Convert a URI to an absolute URL based on the base URL if this is needed
fn to_absolute_url(uri: &str, base_uri: &str) -> String {
    // Already-absolute references (http(s)://, file://, data:, blob:, ...) are returned as-is.
    if let Ok(parsed) = url::Url::parse(uri) {
        return parsed.to_string();
    }

    // Otherwise resolve the relative reference against the document base URL using proper URL
    // join semantics: this replaces the base's last path segment (so `assets/x.png` against
    // `http://h/page.html` becomes `http://h/assets/x.png`, not `.../page.html/assets/x.png`),
    // handles leading-slash absolute paths and protocol-relative `//host/...` references, and
    // collapses `.`/`..`.
    match url::Url::parse(base_uri).and_then(|base| base.join(uri)) {
        Ok(joined) => joined.to_string(),
        // Base URL unusable (e.g. empty for an inline document) - fall back to the raw reference.
        Err(_) => uri.to_string(),
    }
}

/// Measure a bare string at `max_width`, going through `cache` so a repeated
/// (text, font, width) triple is shaped once. Used for single words measured with the
/// surrounding node's font.
pub(crate) fn measure_str_cached(
    text: &str,
    font_info: &crate::common::font::FontInfo,
    max_width: f64,
    font_system: &Arc<Mutex<dyn FontSystem>>,
    cache: &mut HashMap<MeasureKey, Size<f32>>,
) -> Size<f32> {
    let cache_key: MeasureKey = (
        text.to_string(),
        font_info.family.clone(),
        (font_info.size as f32).to_bits(),
        // `normal` (None) hashes as a bit pattern no real px value produces.
        font_info.line_height.map_or(u32::MAX, |v| (v as f32).to_bits()),
        font_info.weight,
        (max_width as f32).to_bits(),
        (font_info.letter_spacing as f32).to_bits(),
        (font_info.word_break, font_info.overflow_wrap),
    );
    if let Some(&cached) = cache.get(&cache_key) {
        return cached;
    }

    // Measure through the shared font system. The lock is released immediately after the call
    // so other callers (e.g. the rasterizer) can interleave without contention.
    let text_layout = {
        let mut fs = font_system.lock();
        get_text_layout(text, font_info, max_width, &mut *fs)
    };
    let Ok(text_layout) = text_layout else {
        return Size::ZERO;
    };

    // Ceil width to the nearest CSS pixel. Parley returns a fractional f64 width; when taffy
    // truncates to f32 and feeds that back as available_width, parley re-measures with slightly
    // less space than the text requires and wraps. Ceiling ensures allocated width >= natural
    // text width, preventing spurious wrapping at the boundary.
    let mut width = text_layout.width.ceil() as f32;

    // Parley strips trailing whitespace (including NBSP) from the line-box advance width. When we
    // appended U+00A0 as a trailing-space marker for a text node that ended with whitespace, that
    // NBSP is never counted by parley, so taffy under-allocates and pango clips it. Detect the
    // marker and add the missing space width manually. Whitespace-only nodes have their width
    // fixed explicitly in the taffy style, so the measure callback is not invoked for them.
    if text.ends_with('\u{00A0}') && text != "\u{00A0}" {
        width += (font_info.size * 0.3) as f32;
    }

    let result = Size {
        width,
        // Ceil height so the layout height matches the integer-pixel surface that pango creates
        // (prevents descenders from overflowing the box).
        height: text_layout.height.ceil() as f32,
    };
    cache.insert(cache_key, result);
    result
}

/// The CSS min-content width of a text node under `overflow-wrap: normal`: the width of its
/// widest unbreakable run, i.e. its longest word.
///
/// Shapers break inside a word when the space on offer is narrower than the word itself, so
/// measuring at width zero reports roughly one grapheme and tells taffy the box may be that
/// narrow. Every word is measured unconstrained instead and the widest wins. NBSP is not a break
/// opportunity, so splitting on ASCII whitespace is the right split - it keeps `A\u{00A0}B`
/// together, as CSS requires.
fn min_content_width(
    text_ctx: &crate::layouter::ElementContextText,
    font_system: &Arc<Mutex<dyn FontSystem>>,
    cache: &mut HashMap<MeasureKey, Size<f32>>,
) -> f64 {
    text_ctx
        .text
        .split_ascii_whitespace()
        .map(|word| f64::from(min_content_word_width(word, &text_ctx.font_info, font_system, cache)))
        .fold(0.0_f64, f64::max)
}

/// See [`TaffyLayouter::min_content_word_width`].
fn min_content_word_width(
    word: &str,
    font_info: &crate::common::font::FontInfo,
    font_system: &Arc<Mutex<dyn FontSystem>>,
    cache: &mut HashMap<MeasureKey, Size<f32>>,
) -> f32 {
    // One pixel rather than zero, which some shapers read as "no limit": the word then breaks at
    // every opportunity it has, and its widest piece is what remains.
    let width = if font_info.min_content_breaks_inside_words() {
        1.0
    } else {
        MAX_CONTENT_WIDTH
    };
    measure_str_cached(word, font_info, width, font_system, cache).width
}

/// Read a taffy `max-height` back into the form the measure callback can use.
///
/// A percentage keeps its fraction: its base is the containing block's height, which is not known
/// where the style is built.
fn max_height_of(max_height: LengthPercentageAuto) -> MaxHeight {
    match max_height.expand() {
        taffy::ExpandedLengthPercentageAuto::Length(px) => MaxHeight::Length(px),
        taffy::ExpandedLengthPercentageAuto::Percent(fraction) => MaxHeight::Percent(fraction),
        _ => MaxHeight::None,
    }
}

/// Bound a replaced element's measured size by its `max-height`, keeping the intrinsic ratio.
///
/// Taffy clamps the height by `max-height` but leaves the width where it was, so the image is
/// stretched: every ingewikkeld.dev client logo taller than its 64px box came out at its full
/// intrinsic width, psybizz at 600x68 for a 600x223 image. `transferred_max_width` closes that
/// where the maximum is a length, by turning it into a `max-width` when the style is built. A
/// **percentage** cannot be turned into one there - `max-height: 100%` resolves against the
/// containing block's height, which taffy knows and the converter does not - but it reaches the
/// measure callback as the available height, so it is applied here instead.
///
/// Only when taffy has not already fixed the width: `known_dimensions.width` is a decision, not a
/// suggestion, and a measurement must not contradict it. Taffy asks without a known width while it
/// is sizing the content, which is the answer that decides the box.
fn clamp_replaced_to_max_height(
    measured: Size<f32>,
    known: Size<Option<f32>>,
    available: Size<AvailableSpace>,
    max_height: MaxHeight,
    intrinsic: geo::Dimension,
) -> Size<f32> {
    if known.width.is_some() {
        return measured;
    }
    let limit = match max_height {
        MaxHeight::None => return measured,
        MaxHeight::Length(px) => px,
        MaxHeight::Percent(fraction) => match available.height {
            AvailableSpace::Definite(height) => height * fraction,
            // Against an indefinite height a percentage maximum computes to none (css-sizing-3).
            _ => return measured,
        },
    };
    if !limit.is_finite() || limit <= 0.0 || measured.height <= limit {
        return measured;
    }

    let (iw, ih) = (intrinsic.width as f32, intrinsic.height as f32);
    if iw <= 0.0 || ih <= 0.0 {
        return Size {
            width: measured.width,
            height: limit,
        };
    }
    Size {
        width: (limit * iw / ih).min(measured.width),
        height: limit,
    }
}

/// Whether `id` is a list item's `::marker` that hangs outside the item's box
/// (`list-style-position: outside`) instead of starting its first line.
///
/// An inline list item has no box side to hang it from, so its marker is the first thing on its
/// line, as `inside` would put it.
fn is_outside_marker(doc: &dyn PipelineDocument, id: DomNodeId) -> bool {
    is_marker_box(id)
        && doc.computed_style(id).inherited.list_style_position == ListStylePosition::Outside
        && pseudo_owner(id).is_some_and(|owner| doc.computed_style(owner).box_group.display != CssDisplay::Inline)
}

/// Whether a percentage `height` on a line item resolves against the block the line is in:
/// an in-flow box `height` applies to - an atomic inline (inline-block, a replaced element) or
/// a float, whose containing block is that block. Not a non-replaced inline box, which `height`
/// does not apply to (CSS 2 §10.6.1), and not an absolutely positioned box, whose containing
/// block is its positioned ancestor or the viewport, not this block (CSS 2 §10.1).
fn percent_height_resolves_in_line(layout_tree: &LayoutTree, id: LayoutElementId) -> bool {
    let Some(el) = layout_tree.arena.get(&id) else {
        return false;
    };
    let doc = &layout_tree.render_tree.doc;
    if position_is_out_of_flow(&**doc, el.dom_node_id) {
        return false;
    }
    if matches!(
        el.context,
        ElementContext::Image(_) | ElementContext::Svg(_) | ElementContext::FormControl(_)
    ) || float_side(&**doc, el.dom_node_id).is_some()
    {
        return true;
    }
    !matches!(
        doc.computed_style(el.dom_node_id).declared_display(),
        None | Some(CssDisplay::Inline)
    )
}

/// The content-box height of a box whose used `height` is `height`: clamped by any
/// `min-height`/`max-height` lengths, less padding and border under `border-box`. `None` when an
/// edge is not a length.
/// What `relayout_cell` lays a table cell out at.
#[derive(Clone, Copy, Debug)]
pub(super) enum CellHeight {
    /// Its content height, for the row. `specified`: the percentage heights under it will
    /// resolve against its final height.
    Measure { specified: bool },
    /// This border-box height. `specified`: the percentage heights in flow under it resolve
    /// against it.
    Final { height: f32, specified: bool },
}

/// A box under a cell with a percentage height that resolves against the cell.
struct PercentHeight {
    node: TaffyNodeId,
    /// The fraction it was recorded with, for an item on one of the cell's lines.
    line_fraction: Option<f32>,
    out_of_flow: bool,
    scroller: bool,
}

/// `height` bounded by the `min-height` and `max-height` of `style`, as a content height. A
/// percentage limit is of `basis`, the containing block's content height, and is ignored where
/// that is not definite (CSS 2 §10.7).
fn content_box_height(style: &Style, mut height: f32, basis: impl Fn() -> Option<f32>) -> Option<f32> {
    let limit = |value: LengthPercentageAuto| match value.expand() {
        taffy::ExpandedLengthPercentageAuto::Length(px) => Some(px),
        taffy::ExpandedLengthPercentageAuto::Percent(fraction) => basis().map(|basis| fraction * basis),
        _ => None,
    };
    if let Some(max) = limit(style.max_size.height) {
        height = height.min(max);
    }
    if let Some(min) = limit(style.min_size.height) {
        height = height.max(min);
    }
    if style.box_sizing == BoxSizing::BorderBox {
        let edge = |value: LengthPercentage| match value.expand() {
            taffy::ExpandedLengthPercentage::Length(px) => Some(px),
            _ => None,
        };
        let edges = edge(style.padding.top)?
            + edge(style.padding.bottom)?
            + edge(style.border.top)?
            + edge(style.border.bottom)?;
        height = (height - edges).max(0.0);
    }
    Some(height)
}

/// The length a `min-`/`max-` size holds, or `None` when it is a percentage, `auto` or `calc()`.
///
/// taffy 0.14 types these as `LengthPercentageAuto`, which answers through `expand()` rather than
/// the raw tag `Dimension::into_option` used to read.
fn lpa_length(value: LengthPercentageAuto) -> Option<f32> {
    match value.expand() {
        taffy::ExpandedLengthPercentageAuto::Length(px) => Some(px),
        _ => None,
    }
}

/// The `max-width` a replaced element inherits from its `max-height`, through the intrinsic
/// ratio - css-sizing-4 §5.2.1 calls it the transferred size.
///
/// Taffy transfers a *definite* cross size (`height: 24px` on a square logo sizes the width to
/// 24px too) but not a maximum one. For a flex item that leaves the main size coming from the
/// intrinsic width, so the 900x900 logo in the ingewikkeld.dev nav - a flex item under
/// `max-height: 1.5rem` - laid out 900x24 instead of 24x24.
///
/// `max_width` is returned unchanged when there is no maximum height to transfer.
fn transferred_max_width(
    max_height: LengthPercentageAuto,
    max_width: LengthPercentageAuto,
    ratio: f32,
) -> LengthPercentageAuto {
    let Some(max_h) = lpa_length(max_height) else {
        return max_width;
    };
    let transferred = max_h * ratio;

    // A percentage `max-width` - which is every image under Tailwind's `img { max-width: 100% }` -
    // is left alone. taffy resolves it against the containing block, and the measure callback
    // applies the maximum height through the intrinsic ratio anyway, so replacing it with the
    // transferred length would only lose the smaller of the two: a square image with
    // `max-width: 100%` and `max-height: 24px` in a 20px container would take 24px.
    match max_width.expand() {
        taffy::ExpandedLengthPercentageAuto::Length(existing) => {
            LengthPercentageAuto::length(existing.min(transferred))
        }
        taffy::ExpandedLengthPercentageAuto::Auto => LengthPercentageAuto::length(transferred),
        _ => max_width,
    }
}

/// The size an `<img>` lays out at: its intrinsic size, not the pixel buffer's.
/// A decoder may downscale a large image to bound memory, and records the real
/// size alongside; the background path reads it the same way.
fn img_natural_size(image: &crate::common::media::Image) -> geo::Dimension {
    geo::Dimension::new(image.intrinsic_width() as f64, image.intrinsic_height() as f64)
}

/// Measure a replaced element (image / SVG) honouring any dimension CSS has already
/// constrained. When only one of width/height is known, the other is derived from the
/// intrinsic aspect ratio so the element keeps its shape; when neither is known the
/// intrinsic size is used as-is. (The both-known case is short-circuited before the
/// measure callback reaches this point, but is handled here for completeness.)
fn measure_replaced(known: Size<Option<f32>>, intrinsic: geo::Dimension) -> Size<f32> {
    let iw = intrinsic.width as f32;
    let ih = intrinsic.height as f32;
    match (known.width, known.height) {
        (Some(w), Some(h)) => Size { width: w, height: h },
        (Some(w), None) => Size {
            width: w,
            height: if iw > 0.0 { w * ih / iw } else { ih },
        },
        (None, Some(h)) => Size {
            width: if ih > 0.0 { h * iw / ih } else { iw },
            height: h,
        },
        (None, None) => Size { width: iw, height: ih },
    }
}

/// Convert a taffy context to an element context. Optionally, these two structures should be merged
/// and only ElementContext should be used.
fn to_element_context(taffy_context: Option<&TaffyContext>) -> ElementContext {
    match taffy_context {
        Some(TaffyContext::Text(text_ctx)) => ElementContext::text(
            text_ctx.text.as_str(),
            text_ctx.font_info.clone(),
            text_ctx.node_id,
            text_ctx.text_offset,
            text_ctx.no_wrap,
        ),
        Some(TaffyContext::Image(image_ctx)) => ElementContext::image(
            image_ctx.src.as_str(),
            image_ctx.media_id,
            image_ctx.dimension,
            image_ctx.node_id,
            image_ctx.placeholder,
            image_ctx.alt.clone(),
            image_ctx.max_height,
        ),
        Some(TaffyContext::Svg(svg_ctx)) => ElementContext::svg(
            svg_ctx.src.as_str(),
            svg_ctx.media_id,
            svg_ctx.dimension,
            svg_ctx.node_id,
            svg_ctx.max_height,
        ),
        Some(TaffyContext::FormControl(fc)) => ElementContext::FormControl(fc.clone()),
        None => ElementContext::None,
    }
}

/// Does the text node `id` share its line box with an inline-level sibling on the given
/// side? Decides whether edge whitespace survives collapsing (CSS `white-space: normal`
/// drops whitespace at line-box edges; a single gap survives BETWEEN inline content).
/// Ascends through inline ancestors while the text sits at their edge: the space at the
/// end of `<span>a </span><span>b</span>` separates the SPANS.
fn text_has_inline_neighbor(
    doc: &Arc<dyn crate::common::document::pipeline_doc::PipelineDocument>,
    id: gosub_shared::node::NodeId,
    forward: bool,
) -> bool {
    // The same classification the tree build uses, so anonymous inline-tables (marked
    // inline-block on their synthetic Node) keep the whitespace next to them.
    let inline_level = |n: &Node| n.is_inline_element() || n.is_inline_block_element();
    let mut node = id;
    loop {
        let Some(parent) = doc.parent(node) else {
            return false;
        };
        let siblings = doc.children(parent);
        let Some(pos) = siblings.iter().position(|&s| s == node) else {
            return false;
        };
        let neighbors: Box<dyn Iterator<Item = &gosub_shared::node::NodeId>> = if forward {
            Box::new(siblings[pos + 1..].iter())
        } else {
            Box::new(siblings[..pos].iter().rev())
        };
        for &sib in neighbors {
            let Some(n) = doc.get_node_by_id(sib) else { continue };
            match &n.node_type {
                NodeType::Text(t) => {
                    if t.trim().is_empty() {
                        continue; // whitespace-only sibling: look further
                    }
                    return true;
                }
                NodeType::Element(_) => {
                    // A block-level sibling starts/ends its own line box; only an inline
                    // one shares it.
                    return inline_level(&n);
                }
                _ => continue, // comments etc.
            }
        }
        // No deciding sibling at this level: an inline parent's own siblings continue the
        // same line box - keep ascending. A block-level parent ends the line.
        let parent_inline = doc
            .get_node_by_id(parent)
            .is_some_and(|n| matches!(n.node_type, NodeType::Element(_)) && inline_level(&n));
        if !parent_inline {
            return false;
        }
        node = parent;
    }
}

/// Whether the text before `id` in its line ends in a collapsible space, looking through inline
/// element boundaries and past inline elements that hold nothing.
///
/// A collapsible space right after another one is removed, even across the edge of an inline
/// element (css-text-3 §4.1.1). Each text node collapses its own whitespace, so without this two
/// nodes each kept a space: Hacker News's `ago</a></span> <span id="unv_1"></span> | hide`
/// showed two spaces before the `|`.
/// Whether `node` is a block-level box in normal flow, which breaks an inline box around it
/// (CSS 2.1 §9.2.1.1). A float or a positioned box is out of flow and breaks nothing.
fn is_in_flow_block(doc: &Arc<dyn crate::common::document::pipeline_doc::PipelineDocument>, node: &Node) -> bool {
    // An anonymous table in inline context carries inline-block on its node while its style says
    // `table`: it is an inline-table (CSS 2.1 §17.2.1).
    if !matches!(node.node_type, NodeType::Element(_)) || node.is_inline_block_element() {
        return false;
    }
    let style = doc.computed_style(node.node_id);
    let b = &style.box_group;
    matches!(
        b.display,
        CssDisplay::Block | CssDisplay::FlowRoot | CssDisplay::Flex | CssDisplay::Grid | CssDisplay::Table
    ) && b.float == CssFloat::None
        && !matches!(b.position, CssPosition::Absolute | CssPosition::Fixed)
}

/// Whether an element with tag `tag` is content of its own, laid out as one box whatever is in
/// it: a replaced element, a form control, `math`, or a `br`.
pub(crate) fn is_atomic_tag(tag: &str) -> bool {
    matches!(
        tag.cow_to_ascii_lowercase().as_ref(),
        "img"
            | "input"
            | "button"
            | "select"
            | "textarea"
            | "video"
            | "audio"
            | "canvas"
            | "iframe"
            | "object"
            | "embed"
            | "svg"
            | "math"
            | "meter"
            | "progress"
            | "br"
    )
}

fn follows_collapsible_space(
    doc: &Arc<dyn crate::common::document::pipeline_doc::PipelineDocument>,
    id: gosub_shared::node::NodeId,
) -> bool {
    let inline_level = |n: &Node| n.is_inline_element() || n.is_inline_block_element();
    // An element that is content of its own, not a wrapper around text.
    let atomic = |n: &Node| {
        n.is_inline_block_element() || matches!(&n.node_type, NodeType::Element(d) if is_atomic_tag(&d.tag_name))
    };
    let previous = |node: gosub_shared::node::NodeId| {
        let parent = doc.parent(node)?;
        let siblings = doc.children(parent);
        let pos = siblings.iter().position(|&s| s == node)?;
        Some((parent, pos.checked_sub(1).map(|p| siblings[p])))
    };

    let mut node = id;
    loop {
        let Some((parent, before)) = previous(node) else {
            return false;
        };
        let Some(mut candidate) = before else {
            // First in its parent: an inline parent continues the line from its own previous
            // sibling, anything else starts it.
            match doc.get_node_by_id(parent) {
                Some(p) if matches!(p.node_type, NodeType::Element(_)) && inline_level(&p) && !atomic(&p) => {
                    node = parent;
                    continue;
                }
                _ => return false,
            }
        };
        // Descend into the last thing the line drew before `node`.
        loop {
            let Some(n) = doc.get_node_by_id(candidate) else {
                return false;
            };
            match &n.node_type {
                NodeType::Text(t) => {
                    if t.is_empty() {
                        break;
                    }
                    let preserved = doc.computed_style(candidate).inherited.white_space.preserves_spaces();
                    return !preserved && t.ends_with(|c: char| c.is_ascii_whitespace());
                }
                NodeType::Element(_) => {
                    // `display: none` draws nothing; look before it.
                    if doc.computed_style(candidate).box_group.display == CssDisplay::None {
                        break;
                    }
                    if !inline_level(&n) || atomic(&n) {
                        return false;
                    }
                    match doc.children(candidate).last() {
                        Some(&last) => candidate = last,
                        // An empty inline element: look before it.
                        None => break,
                    }
                }
                _ => break,
            }
        }
        node = candidate;
    }
}

/// Converts a taffy layout to our own BoxModel structure
/// Measure callback shared by the full first pass and per-cell table re-layout
/// (`relayout_cell`). Text is shaped through the font system with memoization;
/// replaced elements resolve against their intrinsic dimensions.
fn measure_node(
    font_system: &Arc<Mutex<dyn FontSystem>>,
    measure_cache: &mut HashMap<MeasureKey, Size<f32>>,
    known_dimensions: Size<Option<f32>>,
    available_space: Size<AvailableSpace>,
    node_context: Option<&mut TaffyContext>,
) -> Size<f32> {
    // If taffy already knows both dimensions, no measurement needed.
    if let (Some(w), Some(h)) = (known_dimensions.width, known_dimensions.height) {
        return Size { width: w, height: h };
    }

    match node_context {
        Some(TaffyContext::Text(text_ctx)) => {
            let max_width = if text_ctx.no_wrap {
                // white-space: nowrap - measure at unlimited width so text never wraps
                MAX_CONTENT_WIDTH
            } else {
                match available_space.width {
                    AvailableSpace::Definite(width) => width as f64,
                    AvailableSpace::MaxContent => MAX_CONTENT_WIDTH,
                    // Min-content is the widest *word*, not the widest character.
                    // Laying the text out at zero width asks the shaper to break
                    // inside words, so taffy believed a text box could be as narrow
                    // as one grapheme - which is how a table header squeezed by the
                    // column algorithm came out as "Windo/ws".
                    AvailableSpace::MinContent => min_content_width(text_ctx, font_system, measure_cache),
                }
            };

            let cache_key: MeasureKey = (
                text_ctx.text.clone(),
                text_ctx.font_info.family.clone(),
                (text_ctx.font_info.size as f32).to_bits(),
                // `normal` (None) hashes as a bit pattern no real px value produces.
                text_ctx
                    .font_info
                    .line_height
                    .map_or(u32::MAX, |v| (v as f32).to_bits()),
                text_ctx.font_info.weight,
                (max_width as f32).to_bits(),
                (text_ctx.font_info.letter_spacing as f32).to_bits(),
                (text_ctx.font_info.word_break, text_ctx.font_info.overflow_wrap),
            );
            if let Some(&cached) = measure_cache.get(&cache_key) {
                return cached;
            }

            // Measure through the shared font system. The lock is released
            // immediately after the call so other callers (e.g. the
            // rasterizer) can interleave without contention.
            let text_layout = {
                let mut fs = font_system.lock();
                get_text_layout(text_ctx.text.as_str(), &text_ctx.font_info, max_width, &mut *fs)
            };
            match text_layout {
                Ok(text_layout) => {
                    // Ceil width to the nearest CSS pixel. Parley returns a fractional
                    // f64 width; when taffy truncates to f32 and feeds that back as
                    // available_width, parley re-measures with slightly less space than
                    // the text requires and wraps. Ceiling ensures allocated width >=
                    // natural text width, preventing spurious wrapping at the boundary.
                    let width = text_layout.width.ceil() as f32;

                    let result = Size {
                        width,
                        // Ceil height so the layout height matches the integer-pixel surface
                        // that pango creates (prevents descenders from overflowing the box).
                        height: text_layout.height.ceil() as f32,
                    };
                    measure_cache.insert(cache_key, result);
                    result
                }
                Err(_) => Size::ZERO,
            }
        }
        // Replaced elements: honour whichever dimension CSS has constrained and
        // derive the other from the intrinsic aspect ratio, so e.g. an
        // `height: 30px` logo keeps its shape instead of stretching to its full
        // intrinsic width.
        Some(TaffyContext::Image(image_ctx)) => clamp_replaced_to_max_height(
            measure_replaced(known_dimensions, image_ctx.dimension),
            known_dimensions,
            available_space,
            image_ctx.max_height,
            image_ctx.dimension,
        ),
        // SVG-backed <img> elements carry their intrinsic size the same way.
        // Without this arm they measured as 0x0 and collapsed (e.g. the HN logo).
        Some(TaffyContext::Svg(svg_ctx)) => clamp_replaced_to_max_height(
            measure_replaced(known_dimensions, svg_ctx.dimension),
            known_dimensions,
            available_space,
            svg_ctx.max_height,
            svg_ctx.dimension,
        ),
        // No aspect ratio: `width: 100%` on an input must not scale its height.
        Some(TaffyContext::FormControl(fc)) => Size {
            width: known_dimensions.width.unwrap_or(fc.dimension.width as f32),
            height: known_dimensions.height.unwrap_or(fc.dimension.height as f32),
        },
        _ => Size::ZERO,
    }
}

pub fn taffy_layout_to_boxmodel(layout: &Layout, offset: Coordinate) -> box_model::BoxModel {
    box_model::BoxModel::new(
        // Border box
        geo::Rect::new(
            offset.x + layout.location.x as f64,
            offset.y + layout.location.y as f64,
            layout.size.width as f64,
            layout.size.height as f64,
        ),
        Edges {
            top: layout.padding.top as f64,
            right: layout.padding.right as f64,
            bottom: layout.padding.bottom as f64,
            left: layout.padding.left as f64,
        },
        Edges {
            top: layout.border.top as f64,
            right: layout.border.right as f64,
            bottom: layout.border.bottom as f64,
            left: layout.border.left as f64,
        },
        Edges {
            top: layout.margin.top as f64,
            right: layout.margin.right as f64,
            bottom: layout.margin.bottom as f64,
            left: layout.margin.left as f64,
        },
    )
}

/// The last of layout: measure the page, which is what the window scrolls over - the root's box
/// and everything that overflows it, where the transforms put it (see `scroll_extent`).
fn measure_page(layout_tree: &mut LayoutTree) {
    layout_tree.root_dimension = super::scroll_extent::scrollable_extent(layout_tree);
}

impl TaffyLayouter {
    /// If a `<select>` is open, add its dropdown as a detached element under the select's box
    /// (above it when there is no room below), sized to the widest option.
    fn attach_select_popup(&self, layout_tree: &mut LayoutTree) {
        let doc = Arc::clone(&layout_tree.render_tree.doc);
        let Some(open) = doc.interaction().open_select() else {
            return;
        };
        let select_id = open.select;
        let Some(select_lei) = self.dom_to_layout_mapping.get(&select_id).copied() else {
            return;
        };
        let Some(select_el) = layout_tree.get_node_by_id(select_lei) else {
            return;
        };
        // Under the page's transforms the popup hangs off where the select shows.
        let b = select_el.box_model.border_box;
        let anchor = crate::layering::clip::page_transform(layout_tree, select_lei).map_or(b, |t| {
            let (x, y, width, height) = t.bounds(b.x, b.y, b.width, b.height);
            crate::common::geo::Rect::new(x, y, width, height)
        });
        let render_node_id = select_el.render_node_id;
        let Some(select_node) = doc.get_node_by_id(select_id) else {
            return;
        };

        let font_info = control_font_info(&*doc, select_id);
        let rows = collect_rows(&*doc, &select_node);
        if rows.is_empty() {
            return;
        }
        let row_height = SELECT_POPUP_ROW_HEIGHT;
        let pad_y = crate::layouter::SELECT_POPUP_PAD_Y;
        let widest = rows
            .iter()
            .map(|r| {
                let label = match r {
                    PopupRow::Option { label, .. } | PopupRow::Group { label } => label,
                };
                self.measure_control_text(label, &font_info).width
            })
            .fold(0.0, f64::max);

        let (sx, st, sb) = SELECT_POPUP_SHADOW;
        let chrome = pad_y * 2.0 + 2.0;
        let (open_above, visible_rows) = crate::layouter::popup_placement(anchor, open.viewport, rows.len());
        let scrolls = rows.len() > visible_rows;
        // Text inset 10px each side, room for the checkmark and the scrollbar.
        let width = anchor
            .width
            .max(widest + 20.0 + 24.0 + if scrolls { 10.0 } else { 0.0 });
        let height = row_height * visible_rows as f64 + chrome;
        // Tiles are only generated for the page box, and the popup's *margin* box carries the drop
        // shadow, so the whole thing has to fit inside it - anything outside silently never paints.
        // A long option label can make `width` exceed the page, and `popup_placement` floors the
        // height at two rows, so opening above a control near the top of the viewport can put `y`
        // below zero. Clamp the width first, then the position on both axes.
        let page_w = layout_tree.root_dimension.width;
        let width = width.min((page_w - sx * 2.0).max(1.0));
        let x = anchor.x.clamp(sx, (page_w - width - sx).max(sx));
        let y = if open_above {
            anchor.y - height - 2.0
        } else {
            anchor.y + anchor.height + 2.0
        };
        let y = y.max(st);
        let shadow = control_icons::drop_shadow(&self.media_store, width, height, 6.0);
        let check = control_icons::check(&self.media_store, false);

        let id = layout_tree.next_node_id();
        let edge = |v: f64| Edges {
            top: v,
            right: v,
            bottom: v,
            left: v,
        };
        layout_tree.arena.insert(
            id,
            LayoutElementNode {
                id,
                dom_node_id: select_id,
                render_node_id,
                parent: None,
                children: Vec::new(),
                // The shadow lives in the margin area so tiling and hit-testing cover it.
                box_model: box_model::BoxModel::new(
                    geo::Rect::new(x, y, width, height),
                    Edges {
                        top: pad_y,
                        right: 0.0,
                        bottom: pad_y,
                        left: 0.0,
                    },
                    edge(1.0),
                    Edges {
                        top: st,
                        right: sx,
                        bottom: sb,
                        left: sx,
                    },
                ),
                context: ElementContext::SelectPopup(ElementContextSelectPopup {
                    select: select_id,
                    rows,
                    font_info,
                    row_height,
                    visible_rows,
                    shadow,
                    check,
                    pad_y,
                }),
                background_media: None,
                collapsed_borders: None,
                table_layers: Vec::new(),
                collapsed_slots: Vec::new(),
                cell_clip: None,
            },
        );
        layout_tree.popup = Some(id);
        // Tiling covers the page box only; a popup hanging below a short page must be inside it.
        let bottom = y + height + sb;
        if bottom > layout_tree.root_dimension.height {
            layout_tree.root_dimension.height = bottom;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_text_transform, img_natural_size, to_absolute_url};
    use gosub_interface::style::TextTransform;

    /// A 4000x3000 image the decoder kept as a small buffer still lays out at
    /// 4000x3000, not at the buffer's size.
    #[test]
    fn a_downscaled_img_lays_out_at_its_intrinsic_size() {
        let image = crate::common::media::DecodedImage::from(image::RgbaImage::new(40, 30)).with_intrinsic(4000, 3000);
        assert_eq!(
            img_natural_size(&image),
            crate::common::geo::Dimension::new(4000.0, 3000.0)
        );
    }

    /// A maximum on the height is a maximum on the width too, through the intrinsic ratio.
    ///
    /// Taffy applies a *definite* cross size through `aspect_ratio` but not a maximum one, so a
    /// flex item took its intrinsic width: the 900x900 ingewikkeld.dev nav logo, under
    /// `max-height: 1.5rem`, laid out 900x24.
    #[test]
    fn a_maximum_height_transfers_to_the_width() {
        use super::{lpa_length, transferred_max_width};
        use taffy::style::LengthPercentageAuto as Lpa;

        let px = lpa_length;

        // A percentage `max-width` is left for taffy to resolve against the containing block,
        // which may be narrower than the transferred length.
        assert_eq!(
            transferred_max_width(Lpa::length(24.0), Lpa::percent(1.0), 1.0),
            Lpa::percent(1.0)
        );
        assert_eq!(
            px(transferred_max_width(Lpa::length(24.0), Lpa::auto(), 1.0)),
            Some(24.0)
        );

        // A wide image keeps its ratio: 24px tall at 4:1 is 96px wide.
        assert_eq!(
            px(transferred_max_width(Lpa::length(24.0), Lpa::auto(), 4.0)),
            Some(96.0)
        );

        // An author's own `max-width` is not widened by the transfer, only narrowed.
        assert_eq!(
            px(transferred_max_width(Lpa::length(24.0), Lpa::length(10.0), 1.0)),
            Some(10.0)
        );
        assert_eq!(
            px(transferred_max_width(Lpa::length(24.0), Lpa::length(80.0), 1.0)),
            Some(24.0)
        );

        // Nothing to transfer: the width's own maximum stands, whatever it is.
        assert!(transferred_max_width(Lpa::auto(), Lpa::auto(), 1.0).is_auto());
        assert_eq!(
            px(transferred_max_width(Lpa::auto(), Lpa::length(80.0), 1.0)),
            Some(80.0)
        );
    }

    #[test]
    fn text_transform_uppercase_lowercase() {
        assert_eq!(
            apply_text_transform("Working".to_string(), TextTransform::Uppercase),
            "WORKING"
        );
        assert_eq!(
            apply_text_transform("Working".to_string(), TextTransform::Lowercase),
            "working"
        );
    }

    #[test]
    fn text_transform_capitalize() {
        assert_eq!(
            apply_text_transform("early stage".to_string(), TextTransform::Capitalize),
            "Early Stage"
        );
    }

    /// `none`, and every keyword this engine does not act on (`full-width` and its kin, which
    /// the conversion reads as `none`), leave the text untouched.
    #[test]
    fn text_transform_none_passes_the_text_through() {
        assert_eq!(
            apply_text_transform("Working".to_string(), TextTransform::None),
            "Working"
        );
    }

    /// A `<br>` after text closes the line the text is on. Charging a whole line for it as well
    /// pushed later content below a finite float band before the band was actually full.
    #[test]
    fn a_break_after_text_does_not_consume_a_second_line() {
        use super::{BandCursor, FloatBand};

        // A band exactly three 20px lines tall, beside a float.
        let band = FloatBand {
            left_inset: 0.0,
            line_width: 400.0,
            height: Some(60.0),
        };

        let mut cursor = BandCursor::new(&[band, FloatBand { height: None, ..band }]);
        assert_eq!(cursor.lines_left(20.0), 3);

        // One line of text, then a break of the same line-height: one line used, two left.
        cursor.set_closing_extra(0.0);
        cursor.take_lines_tall_last(1, 20.0, 0.0);
        assert_eq!(cursor.lines_left(20.0), 2, "the break must not take a line of its own");

        // A break taller than the run it ends does make that line taller.
        cursor.take_lines_tall_last(1, 20.0, 10.0);
        assert_eq!(
            cursor.lines_left(20.0),
            0,
            "20 + 30 of 60 leaves 10px, less than a line"
        );
    }

    /// The tall closing line has to be charged *with* the run, not after it. A run that exactly
    /// fills its band advances the cursor as it is charged, so an afterwards-correction landed in
    /// the next band - stealing capacity from it, or vanishing when it was open-ended.
    #[test]
    fn a_tall_break_at_an_exact_band_fill_does_not_spill_into_the_next_band() {
        use super::{BandCursor, FloatBand};

        let narrow = FloatBand {
            left_inset: 0.0,
            line_width: 400.0,
            height: Some(60.0),
        };
        let below = FloatBand {
            height: Some(40.0),
            ..narrow
        };

        let mut cursor = BandCursor::new(&[narrow, below]);
        // Three 20px lines fill the 60px band exactly, and the run is closed by a 10px-taller
        // break.
        cursor.take_lines_tall_last(3, 20.0, 10.0);

        assert_eq!(
            cursor.lines_left(20.0),
            2,
            "the next band keeps its whole 40px: the closing line belongs to the band above it"
        );
    }

    #[test]
    fn relative_ref_replaces_base_last_segment() {
        // A relative reference resolves against the document, *replacing* the page file -
        // not appended after it (the bug this guards against).
        assert_eq!(
            to_absolute_url("assets/photo.jpg", "http://localhost:8765/image-test.html"),
            "http://localhost:8765/assets/photo.jpg"
        );
        assert_eq!(
            to_absolute_url("../up.png", "http://h/a/b/page.html"),
            "http://h/a/up.png"
        );
    }

    #[test]
    fn root_relative_and_protocol_relative() {
        assert_eq!(
            to_absolute_url("/img/y.png", "http://localhost:8765/deep/page.html"),
            "http://localhost:8765/img/y.png"
        );
        assert_eq!(
            to_absolute_url("//cdn.example.com/x.png", "https://site.test/page.html"),
            "https://cdn.example.com/x.png"
        );
    }

    #[test]
    fn absolute_and_data_uris_pass_through() {
        assert_eq!(
            to_absolute_url("https://other.test/a.png", "http://h/page.html"),
            "https://other.test/a.png"
        );
        let data = "data:image/png;base64,iVBORw0KGgo=";
        assert!(to_absolute_url(data, "http://h/page.html").starts_with("data:image/png;base64,"));
    }
}

#[cfg(test)]
mod band_cursor_tests {
    use super::{BandCursor, FloatBand};

    fn bands() -> Vec<FloatBand> {
        vec![
            FloatBand {
                left_inset: 0.0,
                line_width: 400.0,
                height: Some(100.0),
            },
            FloatBand {
                left_inset: 0.0,
                line_width: 600.0,
                height: None,
            },
        ]
    }

    #[test]
    fn a_band_holds_as_many_whole_lines_as_it_has_room_for() {
        let cursor = BandCursor::new(&bands());
        assert_eq!(cursor.lines_left(20.0), 5);
        // 4.5 lines' worth of room holds four whole ones; the fifth would cross the float.
        assert_eq!(cursor.lines_left(22.0), 4);
    }

    #[test]
    fn the_last_band_is_open_ended() {
        let mut cursor = BandCursor::new(&bands());
        cursor.take_lines(5, 20.0);
        assert_eq!(cursor.current().line_width, 600.0);
        assert_eq!(cursor.lines_left(20.0), usize::MAX);
    }

    #[test]
    fn the_unused_tail_of_a_band_is_owed_to_the_next_line() {
        // 100px of band at 22px per line: four lines fit and 12px are left over. The next line
        // must start below the float, not in the sliver - CSS moves a line box that would
        // intersect a float down until it clears.
        let mut cursor = BandCursor::new(&bands());
        assert_eq!(cursor.placement().offset_top, 0.0);
        cursor.take_lines(4, 22.0);
        assert!(cursor.advance() || cursor.current().height.is_none());
        let placement = cursor.placement();
        assert_eq!(placement.band.line_width, 600.0);
        assert_eq!(placement.offset_top, 12.0);
        // Only owed once.
        assert_eq!(cursor.placement().offset_top, 0.0);
    }

    #[test]
    fn filling_a_band_exactly_advances_without_a_gap() {
        let mut cursor = BandCursor::new(&bands());
        cursor.take_lines(5, 20.0);
        assert_eq!(cursor.placement().offset_top, 0.0);
    }

    #[test]
    fn exhausting_jumps_to_the_open_ended_band() {
        let mut cursor = BandCursor::new(&bands());
        cursor.exhaust();
        assert_eq!(cursor.current().line_width, 600.0);
        assert!(cursor.current().height.is_none());
    }
}

#[cfg(test)]
mod whitespace_tests {
    use super::{is_collapsible_whitespace, split_collapsible_whitespace};

    const NBSP: &str = "\u{a0}";

    #[test]
    fn source_formatting_is_collapsible() {
        assert!(is_collapsible_whitespace(" "));
        assert!(is_collapsible_whitespace("\n    "));
        assert!(is_collapsible_whitespace("\t\r\n"));
        assert!(is_collapsible_whitespace(""));
    }

    #[test]
    fn a_non_breaking_space_is_content() {
        // The bug in one line: `str::trim` and `char::is_whitespace` use the Unicode set, which
        // counts U+00A0, so a text node holding only an `&nbsp;` was discarded as indentation.
        // Parsoid gives every entity its own element, so Wikipedia's
        // `Designed<span>&nbsp;</span>by` lost its space and read "Designedby".
        assert!(!is_collapsible_whitespace(NBSP));
        assert!(!is_collapsible_whitespace(&format!(" {NBSP} ")));
        // The other fixed-width spaces are content too.
        assert!(!is_collapsible_whitespace("\u{2009}"));
        assert!(!is_collapsible_whitespace("\u{2007}"));
    }

    #[test]
    fn words_split_on_collapsible_whitespace_only() {
        assert_eq!(
            split_collapsible_whitespace("a b\n c").collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        // An nbsp binds its neighbours into one word - that is what it is for.
        let joined = format!("May{NBSP}1,");
        assert_eq!(
            split_collapsible_whitespace(&joined).collect::<Vec<_>>(),
            [joined.as_str()]
        );
        // And on its own it is a word, not a separator that vanishes.
        assert_eq!(split_collapsible_whitespace(NBSP).collect::<Vec<_>>(), [NBSP]);
        assert!(split_collapsible_whitespace("   ").next().is_none());
    }
}

#[cfg(test)]
mod leading_whitespace_tests {
    use gosub_interface::style::Display as CssDisplay;

    /// The rule the two call sites share, stated on its own: only a box that starts a line may
    /// trim whitespace at its start.
    fn starts_a_line(display: CssDisplay) -> bool {
        !matches!(display, CssDisplay::Inline)
    }

    #[test]
    fn a_block_starts_a_line_and_may_trim() {
        assert!(starts_a_line(CssDisplay::Block));
        assert!(starts_a_line(CssDisplay::TableCell));
        // An inline-block establishes its own formatting context, so its leading whitespace does
        // go - unlike an inline box, which merely continues the line it is on.
        assert!(starts_a_line(CssDisplay::InlineBlock));
    }

    #[test]
    fn an_inline_box_continues_a_line_and_must_not_trim() {
        // `1964<span>;</span><span> </span>62` - Parsoid gives every entity its own element, so a
        // lone space routinely *is* the whole content of one. Trimming it per element rather than
        // per line box rendered that as "1964;62", and cost every space between the tokens of a
        // syntax-highlighted code block, where each token is its own span.
        assert!(!starts_a_line(CssDisplay::Inline));
    }
}
