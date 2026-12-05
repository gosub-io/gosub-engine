//! The computed style of one element, as the render pipeline reads it.
//!
//! One typed field per property the pipeline consumes, and every field always holds a value -
//! the element's own computed value, the value it inherited, or the property's initial value.
//! There is no parent walk and no second initial-value table: whoever builds a `ComputedStyle`
//! resolves all three against the parent's struct once, and everything downstream is a field
//! read.
//!
//! The fields are grouped by what they inherit and what they belong to, and each group sits
//! behind an `Arc`. An element that declared nothing in a group does not build one: it points
//! at the group its parent already has, or at the one process-wide group holding that group's
//! initial values. Building all eleven for every element is what the struct used to cost, and
//! on a real page almost every element leaves almost every group alone.
//!
//! Percentages are deliberately still here. A percentage needs a containing block, which style
//! resolution does not have, so [`LengthPercentage`] and [`LengthPercentageAuto`] carry it
//! through to layout, and the functions in [`crate::used`] settle it there.

use std::sync::Arc;

// ── Value types ──────────────────────────────────────────────────────────────

/// An sRGB colour, one byte per channel. `a == 255` is fully opaque.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const BLACK: Color = Color {
        r: 0,
        g: 0,
        b: 0,
        a: 255,
    };
    pub const TRANSPARENT: Color = Color { r: 0, g: 0, b: 0, a: 0 };

    #[must_use]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

/// A length that may still be a percentage of something layout knows and style does not.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LengthPercentage {
    Px(f32),
    Percent(f32),
    /// A `calc()` that mixes the two, as `px + percent% of the basis` - what every linear
    /// expression over lengths and a percentage comes down to once the computed stage has turned
    /// its other units into px (`calc(100% - 2rem)`).
    Calc {
        px: f32,
        percent: f32,
    },
}

impl std::ops::Add for LengthPercentage {
    type Output = LengthPercentage;

    /// The sum, as one value: two lengths or two percentages stay what they are, and a length
    /// and a percentage become the `calc()` that adds them.
    fn add(self, other: LengthPercentage) -> LengthPercentage {
        let parts = |value| match value {
            LengthPercentage::Px(px) => (px, 0.0),
            LengthPercentage::Percent(percent) => (0.0, percent),
            LengthPercentage::Calc { px, percent } => (px, percent),
        };
        let (px, percent) = parts(self);
        let (other_px, other_percent) = parts(other);
        match (px + other_px, percent + other_percent) {
            (px, 0.0) => LengthPercentage::Px(px),
            (0.0, percent) => LengthPercentage::Percent(percent),
            (px, percent) => LengthPercentage::Calc { px, percent },
        }
    }
}

impl LengthPercentage {
    pub const ZERO: LengthPercentage = LengthPercentage::Px(0.0);

    /// The length in px when it is one; a percentage or a `calc()` needs its basis, through
    /// [`crate::used::length`].
    #[must_use]
    pub fn to_px(self) -> Option<f32> {
        match self {
            LengthPercentage::Px(px) => Some(px),
            LengthPercentage::Percent(_) | LengthPercentage::Calc { .. } => None,
        }
    }
}

/// A length, a percentage, or `auto` - the value space of `width`, `margin-*` and the insets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LengthPercentageAuto {
    Auto,
    Px(f32),
    Percent(f32),
    /// A `calc()` mixing a length and a percentage; see [`LengthPercentage::Calc`].
    Calc {
        px: f32,
        percent: f32,
    },
}

impl LengthPercentageAuto {
    pub const ZERO: LengthPercentageAuto = LengthPercentageAuto::Px(0.0);

    #[must_use]
    pub fn is_auto(self) -> bool {
        matches!(self, LengthPercentageAuto::Auto)
    }

    /// The length in px, or `None` for `auto` *and* for a percentage.
    #[must_use]
    pub fn to_px(self) -> Option<f32> {
        match self {
            LengthPercentageAuto::Px(px) => Some(px),
            LengthPercentageAuto::Auto | LengthPercentageAuto::Percent(_) | LengthPercentageAuto::Calc { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    Block,
    /// `block flow-root`: a block box that establishes a new block formatting context, so it
    /// contains its floats (css-display-3 §2.2).
    FlowRoot,
    /// Generates no box; its children (and `::before`/`::after`) take its place in the box
    /// tree, while it stays their parent for inheritance (css-display-3 §2.5).
    Contents,
    Inline,
    InlineBlock,
    None,
    Flex,
    InlineFlex,
    Grid,
    InlineGrid,
    Table,
    /// Table interior, but participates in its parent's inline formatting context
    /// (CSS 2.1 §17.4).
    InlineTable,
    TableCaption,
    TableCell,
    TableFooterGroup,
    TableHeaderGroup,
    TableRow,
    TableRowGroup,
    /// `<col>` - defines column properties, generates no box of its own.
    TableColumn,
    /// `<colgroup>` - groups `<col>` elements, generates no box of its own.
    TableColumnGroup,
}

impl Display {
    /// What `display: contents` computes to on an element where it cannot mean "no box", or
    /// `None` where it keeps its meaning.
    ///
    /// On the root element it computes to `block` (css-display-3 §2.8). An element whose box is
    /// more than a container for its children - a replaced element, a form control, `<br>`, an
    /// `<svg>` laid out by CSS, MathML - has nothing to splice, and there it computes to `none`
    /// (css-display-3 Appendix B). `button`, `details`, `fieldset` and `legend` behave normally.
    #[must_use]
    pub fn contents_computes_to(tag: &str, is_root: bool) -> Option<Display> {
        if is_root {
            return Some(Display::Block);
        }
        const UNUSUAL: &[&str] = &[
            "br", "wbr", "meter", "progress", "canvas", "embed", "object", "audio", "iframe", "img", "video", "frame",
            "frameset", "input", "textarea", "select", "svg", "math",
        ];
        UNUSUAL
            .iter()
            .any(|unusual| unusual.eq_ignore_ascii_case(tag))
            .then_some(Display::None)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Float {
    None,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clear {
    None,
    Left,
    Right,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoxSizing {
    ContentBox,
    BorderBox,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    Visible,
    Hidden,
    Clip,
    Scroll,
    Auto,
}

impl Overflow {
    /// Whether this value makes the box establish a block formatting context, and so grow to
    /// contain its floats (CSS 2.1 §10.6.7).
    #[must_use]
    pub fn establishes_bfc(self) -> bool {
        !matches!(self, Overflow::Visible | Overflow::Clip)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BorderStyle {
    None,
    Hidden,
    Solid,
    Dashed,
    Dotted,
    Double,
    Groove,
    Ridge,
    Inset,
    Outset,
}

impl BorderStyle {
    /// Whether a border with this style paints anything and takes up width.
    #[must_use]
    pub fn is_visible(self) -> bool {
        !matches!(self, BorderStyle::None | BorderStyle::Hidden)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FontWeight {
    Normal,
    Bold,
    Bolder,
    Lighter,
    Number(f32),
}

impl FontWeight {
    /// The numeric weight, which is what a font system asks for. `bolder` and `lighter` are
    /// relative to the inherited weight per the spec; they are answered as plain bold and light
    /// here, as they always have been.
    #[must_use]
    pub fn to_number(self) -> f32 {
        match self {
            FontWeight::Normal => 400.0,
            FontWeight::Bold | FontWeight::Bolder => 700.0,
            FontWeight::Lighter => 300.0,
            FontWeight::Number(n) => n,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontStyle {
    Normal,
    Italic,
    Oblique,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Right,
    Center,
    Justify,
    Start,
    End,
    /// `-webkit-left`, `-webkit-right` and `-webkit-center`: the HTML rendering section's
    /// alignment for `<center>` and the `align` attribute, which moves the element's block-level
    /// descendants as well as its text.
    WebkitLeft,
    WebkitRight,
    WebkitCenter,
}

impl TextAlign {
    /// How the element's line boxes align their content, with the `-webkit-` keywords folded
    /// onto the plain ones they align text like.
    #[must_use]
    pub fn for_inline_content(self) -> Self {
        match self {
            Self::WebkitLeft => Self::Left,
            Self::WebkitRight => Self::Right,
            Self::WebkitCenter => Self::Center,
            other => other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextWrap {
    Wrap,
    NoWrap,
    Balance,
    Pretty,
    Stable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhiteSpace {
    Normal,
    Pre,
    NoWrap,
    PreWrap,
    PreLine,
    BreakSpaces,
}

impl WhiteSpace {
    /// Whether the value preserves the source's spaces and newlines as content
    /// (css-text-4 §3.1: `pre`, `pre-wrap` and `break-spaces` do; the rest collapse).
    #[must_use]
    pub fn preserves_spaces(self) -> bool {
        matches!(self, WhiteSpace::Pre | WhiteSpace::PreWrap | WhiteSpace::BreakSpaces)
    }
}

/// `overflow-wrap`, which `word-wrap` is the legacy name of (css-text-3 §5.5): whether a word too
/// long for its line may be broken where there is no other way to fit it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OverflowWrap {
    #[default]
    Normal,
    /// Breaks as a last resort, but the breaks do not count towards the min-content size.
    BreakWord,
    /// Breaks as a last resort, and the breaks count towards the min-content size.
    Anywhere,
}

/// `word-break` (css-text-3 §5.2): where lines may break between letters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WordBreak {
    #[default]
    Normal,
    BreakAll,
    KeepAll,
    /// The legacy value: `normal`, with `overflow-wrap: anywhere` whatever that says.
    BreakWord,
}

/// `text-overflow` (css-overflow-3 §5.1): what marks inline content cut off at the end edge of a
/// box that does not let it show. The `<string>` form is not carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextOverflow {
    Clip,
    Ellipsis,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextTransform {
    None,
    Uppercase,
    Lowercase,
    Capitalize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptionSide {
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyCells {
    Show,
    Hide,
}

/// `list-style-type`: what a list item's marker shows.
///
/// The counter styles here are the predefined ones pages use; any other name computes to
/// `decimal`, which is what css-counter-styles-3 §3 makes of a name that refers to no style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListStyleType {
    None,
    Disc,
    Circle,
    Square,
    Decimal,
    DecimalLeadingZero,
    LowerRoman,
    UpperRoman,
    LowerAlpha,
    UpperAlpha,
    LowerGreek,
    DisclosureOpen,
    DisclosureClosed,
    /// A `<string>`: the marker is that text, with no counter in it.
    String(Arc<str>),
}

impl ListStyleType {
    /// The counter style a `<counter-style-name>` refers to. Names are ASCII case-insensitive,
    /// and one this engine does not define is `decimal`.
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        const NAMES: [(&str, ListStyleType); 14] = [
            ("none", ListStyleType::None),
            ("disc", ListStyleType::Disc),
            ("circle", ListStyleType::Circle),
            ("square", ListStyleType::Square),
            ("decimal-leading-zero", ListStyleType::DecimalLeadingZero),
            ("lower-roman", ListStyleType::LowerRoman),
            ("upper-roman", ListStyleType::UpperRoman),
            ("lower-alpha", ListStyleType::LowerAlpha),
            ("lower-latin", ListStyleType::LowerAlpha),
            ("upper-alpha", ListStyleType::UpperAlpha),
            ("upper-latin", ListStyleType::UpperAlpha),
            ("lower-greek", ListStyleType::LowerGreek),
            ("disclosure-open", ListStyleType::DisclosureOpen),
            ("disclosure-closed", ListStyleType::DisclosureClosed),
        ];
        NAMES
            .into_iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(name))
            .map_or(ListStyleType::Decimal, |(_, style)| style)
    }
}

/// `list-style-position`: whether the marker sits outside the item's box or starts its first
/// line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListStylePosition {
    Inside,
    Outside,
}

/// An SVG `<paint>`: what `fill` and `stroke` paint with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Paint {
    None,
    Color(Color),
    /// `currentColor`, kept as the keyword so a descendant with another `color` paints with its own.
    CurrentColor,
    /// A paint server in the SVG (`url(#gradient)`), by reference.
    Url(Arc<str>),
}

/// `visibility`: whether the box paints. A hidden box still takes its place in layout, and a
/// descendant that says `visible` paints inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    Visible,
    Hidden,
    /// Hides the box and everything inside it: a descendant's `visible` does not bring it back
    /// (css-display-4 §5).
    ForceHidden,
    /// Hides like `hidden`. On table rows, columns and their groups it also drops the track from
    /// the table's layout (CSS 2 §17.5.5).
    Collapse,
}

impl Visibility {
    #[must_use]
    pub fn is_visible(self) -> bool {
        matches!(self, Visibility::Visible)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BorderCollapse {
    Separate,
    Collapse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableLayout {
    Auto,
    Fixed,
}

/// `aspect-ratio` (css-sizing-4 §5.1). A degenerate ratio (a zero on either side) is `auto`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AspectRatio {
    /// Only a replaced element's natural ratio.
    Auto,
    /// `<ratio>`: this ratio, natural one or not.
    Ratio(f32),
    /// `auto <ratio>`: a replaced element's natural ratio when it has one, this otherwise.
    AutoRatio(f32),
}

impl AspectRatio {
    /// The declared ratio, natural ratio aside.
    #[must_use]
    pub fn ratio(self) -> Option<f32> {
        match self {
            Self::Auto => None,
            Self::Ratio(ratio) | Self::AutoRatio(ratio) => Some(ratio),
        }
    }
}

/// `object-fit`: how a replaced element's content is sized into its content box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectFit {
    Fill,
    Contain,
    Cover,
    None,
    ScaleDown,
}

/// One `<transform-function>` (css-transforms-1 §9, css-transforms-2 §12). The 2D ones keep their
/// shape; a 3D one with a z part is a `Translate3d` or a `Matrix3d`, and the list is composed in
/// 3D and flattened to the plane once, at the end (`used::transform`). `perspective()` changes
/// nothing on the plane. Lengths stay length-percentages, of the border box, until it is known;
/// angles are degrees.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TransformFunction {
    Translate(LengthPercentage, LengthPercentage),
    Scale(f32, f32),
    Rotate(f32),
    Skew(f32, f32),
    /// `matrix(a, b, c, d, e, f)`, e and f in px.
    Matrix([f32; 6]),
    /// A translation with a z part, in px: in 2D it shows only once a rotation about x or y
    /// turns it into the plane.
    Translate3d(LengthPercentage, LengthPercentage, f32),
    /// `matrix3d()` and the 3D functions, column by column as `matrix3d()` lists them. The list
    /// is composed in 3D and flattened to the plane at the end.
    Matrix3d([f32; 16]),
}

/// `vertical-align`, keyword form. `Other` is a keyword this engine does not act on; a table
/// cell with it is aligned on the baseline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerticalAlign {
    Baseline,
    Sub,
    Super,
    TextTop,
    TextBottom,
    Middle,
    Top,
    Bottom,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlexDirection {
    Row,
    RowReverse,
    Column,
    ColumnReverse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlexWrap {
    NoWrap,
    Wrap,
    WrapReverse,
}

/// The shared value space of `align-items`, `align-self`, `align-content`, `justify-items`,
/// `justify-self` and `justify-content`. Which of them a value is legal on is the cascade's
/// business; what each consumer does with it is the consumer's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlignValue {
    Normal,
    Auto,
    Stretch,
    Center,
    Start,
    End,
    FlexStart,
    FlexEnd,
    Baseline,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
    Legacy,
    /// A value none of the consumers act on, so they fall back to their own default.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridAutoFlow {
    Row,
    Column,
    RowDense,
    ColumnDense,
}

/// `line-height`. A number is a multiplier of the element's own font-size and stays one, so it
/// inherits as written (css-inline-3 §2.3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LineHeight {
    Normal,
    Px(f32),
    Number(f32),
}

impl LineHeight {
    /// The line height in px, or `None` for `normal` - which means the font metrics decide.
    #[must_use]
    pub fn to_px(self, font_size: f32) -> Option<f32> {
        match self {
            LineHeight::Normal => None,
            LineHeight::Px(px) => Some(px),
            LineHeight::Number(ratio) => Some(font_size * ratio),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ZIndex {
    Auto,
    Index(f32),
}

/// `letter-spacing`. A percentage is of the font size and is resolved at used-value time
/// (css-text-4 §8.2), so it survives the computed stage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LetterSpacing {
    Normal,
    Length(LengthPercentage),
}

/// `tab-size` (css-text-3 §8.3): the distance between tab stops.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TabSize {
    /// A multiple of the advance of a space, letter-spacing included.
    Spaces(f32),
    /// A length in px.
    Length(f32),
}

/// `text-indent` (css-text-3 §8.1): how far the first line of a block container starts in from
/// its start edge. A percentage is of the block's own width and is resolved at layout time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextIndent {
    pub length: LengthPercentage,
    /// `hanging`: every line but the first is indented instead.
    pub hanging: bool,
    /// `each-line`: a line after a forced break is indented as the first one is.
    pub each_line: bool,
}

impl TextIndent {
    pub const ZERO: TextIndent = TextIndent {
        length: LengthPercentage::Px(0.0),
        hanging: false,
        each_line: false,
    };

    /// Whether the indent moves any line, whatever the block's width.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        match self.length {
            LengthPercentage::Px(px) | LengthPercentage::Percent(px) => px == 0.0,
            LengthPercentage::Calc { px, percent } => px == 0.0 && percent == 0.0,
        }
    }
}

/// `text-decoration-line`, as the two lines this engine paints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextDecorationLine {
    pub underline: bool,
    pub line_through: bool,
}

impl TextDecorationLine {
    pub const NONE: TextDecorationLine = TextDecorationLine {
        underline: false,
        line_through: false,
    };
}

// ── Which properties the element's own cascade had a value for ───────────────

/// Declares [`Prop`] and [`Prop::ALL`] from one list of variants, so the list a test walks can
/// never leave one out.
macro_rules! declare_props {
    ($($variant:ident),* $(,)?) => {
        /// One property of a [`ComputedStyle`], for the `declared` set.
        ///
        /// Every field of a `ComputedStyle` always holds a value, so "the author said nothing" is not
        /// visible in the value itself - and a handful of readers need it: an element with no `display`
        /// of its own falls back to what its tag name means, and `z-index: auto` and an undeclared
        /// `z-index` put the box in different stacking branches.
        #[repr(u8)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Prop {
            $($variant),*
        }

        impl Prop {
            /// Every property, in declaration order.
            pub const ALL: &'static [Prop] = &[$(Prop::$variant),*];
        }
    };
}

declare_props! {
    Color,
    FontSize,
    FontFamily,
    FontStyle,
    FontWeight,
    LineHeight,
    TextAlign,
    TextTransform,
    TextDecorationLine,
    WhiteSpace,
    OverflowWrap,
    WordBreak,
    LetterSpacing,
    TabSize,
    TextIndent,
    CaptionSide,
    EmptyCells,
    ListStyleType,
    ListStylePosition,
    ListStyleImage,
    TextShadow,
    BorderSpacingX,
    BorderSpacingY,
    BorderCollapse,
    Visibility,
    Fill,
    Stroke,

    Display,
    Position,
    Float,
    Clear,
    BoxSizing,
    OverflowX,
    OverflowY,
    TextOverflow,
    ZIndex,
    Opacity,
    MixBlendMode,
    Resize,
    ScrollbarWidth,
    AspectRatio,
    TextWrap,
    TableLayout,
    ObjectFit,
    ObjectPosition,
    VerticalAlign,
    Transform,
    Translate,
    Rotate,
    Scale,
    TransformOrigin,
    Clip,
    ClipPath,

    Width,
    Height,
    MinWidth,
    MinHeight,
    MaxWidth,
    MaxHeight,

    MarginTop,
    MarginRight,
    MarginBottom,
    MarginLeft,

    PaddingTop,
    PaddingRight,
    PaddingBottom,
    PaddingLeft,

    BorderTopWidth,
    BorderRightWidth,
    BorderBottomWidth,
    BorderLeftWidth,
    BorderTopStyle,
    BorderRightStyle,
    BorderBottomStyle,
    BorderLeftStyle,
    BorderTopColor,
    BorderRightColor,
    BorderBottomColor,
    BorderLeftColor,
    BorderTopLeftRadius,
    BorderTopRightRadius,
    BorderBottomLeftRadius,
    BorderBottomRightRadius,

    OutlineWidth,
    OutlineStyle,
    OutlineColor,
    OutlineOffset,

    BackgroundColor,
    BackgroundImage,
    BoxShadow,

    InsetBlockStart,
    InsetBlockEnd,
    InsetInlineStart,
    InsetInlineEnd,

    FlexBasis,
    FlexDirection,
    FlexGrow,
    FlexShrink,
    FlexWrap,
    Order,
    RowGap,
    ColumnGap,
    AlignItems,
    AlignSelf,
    AlignContent,
    JustifyItems,
    JustifySelf,
    JustifyContent,

    GridRowStart,
    GridRowEnd,
    GridColumnStart,
    GridColumnEnd,
    GridTemplateRows,
    GridTemplateColumns,
    GridAutoRows,
    GridAutoColumns,
    GridTemplateAreas,
    GridAutoFlow,
}

/// How many `u64` words the `declared` set needs.
const DECLARED_WORDS: usize = 2;

/// The set of properties an element's own cascade produced a value for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeclaredSet([u64; DECLARED_WORDS]);

impl DeclaredSet {
    /// The set holding exactly `props`, for asking about a whole field group at once.
    #[must_use]
    pub const fn of(props: &[Prop]) -> Self {
        let mut words = [0u64; DECLARED_WORDS];
        let mut i = 0;
        while i < props.len() {
            #[expect(
                clippy::indexing_slicing,
                reason = "i is bounded by the slice and a Prop by DECLARED_WORDS"
            )]
            {
                let bit = props[i] as usize;
                words[bit / 64] |= 1u64 << (bit % 64);
            }
            i += 1;
        }
        Self(words)
    }

    /// Whether any property is in both sets.
    #[must_use]
    pub fn intersects(self, other: Self) -> bool {
        self.0.iter().zip(other.0).any(|(a, b)| a & b != 0)
    }

    #[must_use]
    pub fn has(self, prop: Prop) -> bool {
        let bit = prop as usize;
        self.0.get(bit / 64).copied().unwrap_or(0) & (1u64 << (bit % 64)) != 0
    }

    pub fn set(&mut self, prop: Prop) {
        let bit = prop as usize;
        if let Some(word) = self.0.get_mut(bit / 64) {
            *word |= 1u64 << (bit % 64);
        }
    }
}

// ── Field groups ─────────────────────────────────────────────────────────────

/// The properties that inherit. An element that declares none of them has exactly its parent's.
#[derive(Clone, Debug, PartialEq)]
pub struct InheritedGroup {
    pub color: Color,
    /// Computed `font-size` in px.
    pub font_size: f32,
    /// The family list as written, comma-separated, for the font system to resolve.
    pub font_family: Arc<str>,
    pub font_style: FontStyle,
    pub font_weight: FontWeight,
    pub line_height: LineHeight,
    pub text_align: TextAlign,
    pub text_transform: TextTransform,
    pub text_decoration_line: TextDecorationLine,
    /// `text-decoration-color` of the box the lines come from, which colours them whatever a
    /// descendant says (css-text-decor-4 §2.3). `currentcolor` is that box's `color`.
    pub text_decoration_color: Color,
    /// `text-decoration-thickness` of that box, in px. `None` for `auto` and `from-font`: the
    /// font's own thickness.
    pub text_decoration_thickness: Option<f32>,
    /// `text-underline-offset` of that box, in px below the alphabetic baseline to the top of the
    /// underline. `None` for `auto`: the font's own position.
    pub text_underline_offset: Option<f32>,
    pub white_space: WhiteSpace,
    /// `overflow-wrap`, or `word-wrap` where that was the stronger declaration.
    pub overflow_wrap: OverflowWrap,
    pub word_break: WordBreak,
    pub letter_spacing: LetterSpacing,
    pub tab_size: TabSize,
    pub text_indent: TextIndent,
    pub caption_side: CaptionSide,
    pub empty_cells: EmptyCells,
    pub list_style_type: ListStyleType,
    pub list_style_position: ListStylePosition,
    /// `list-style-image` as its `url()` target, unresolved against the document's base URL.
    /// `None` for `none`, and for the gradients, which no marker draws yet.
    pub list_style_image: Option<Arc<str>>,
    /// `text-shadow`, in the order written: the first is painted on top. Empty for `none`.
    pub text_shadows: Arc<[TextShadow]>,
    /// Horizontal component of `border-spacing`, in px.
    pub border_spacing_x: f32,
    /// Vertical component of `border-spacing`, in px.
    pub border_spacing_y: f32,
    pub border_collapse: BorderCollapse,
    pub visibility: Visibility,
    pub fill: Paint,
    pub stroke: Paint,
    /// Whether this element or any ancestor computes to `visibility: force-hidden`.
    ///
    /// A descendant that says `visible` under such a box still computes to `visible` (the
    /// computed value is as specified), but it does not paint: this carries the ancestor's
    /// effect down alongside the value.
    pub force_hidden_in_chain: bool,
    /// Whether this element or any ancestor declared a `font-size` at all.
    ///
    /// Only the monospace default-size quirk reads it: the 13px default applies when nothing
    /// up the chain ever said how big the text should be. It inherits like a property because
    /// that is the question it answers.
    pub font_size_declared_in_chain: bool,
}

impl InheritedGroup {
    /// `word-break` and `overflow-wrap` as they act on line breaking: the legacy `word-break:
    /// break-word` is `normal` with `overflow-wrap: anywhere`, whatever `overflow-wrap` says
    /// (css-text-3 §5.2).
    #[must_use]
    pub fn word_breaking(&self) -> (WordBreak, OverflowWrap) {
        match self.word_break {
            WordBreak::BreakWord => (WordBreak::Normal, OverflowWrap::Anywhere),
            word_break => (word_break, self.overflow_wrap),
        }
    }
}

/// The box's own nature: what kind of box it is, where it sits, how it composites.
#[derive(Clone, Debug, PartialEq)]
pub struct BoxGroup {
    pub display: Display,
    /// Whether `display` names `list-item`: the box gets a `::marker` as well as being what the
    /// rest of the value makes it (css-display-3 §2.3).
    pub list_item: bool,
    pub position: Position,
    pub float: Float,
    pub clear: Clear,
    pub box_sizing: BoxSizing,
    pub overflow_x: Overflow,
    pub overflow_y: Overflow,
    pub text_overflow: TextOverflow,
    pub z_index: ZIndex,
    pub opacity: f32,
    /// Kept as text: the blend-mode set is the painter's, not style's.
    pub mix_blend_mode: Arc<str>,
    /// Kept as text: the resize set is the layouter's control machinery's.
    pub resize: Arc<str>,
    /// `None` unless a plain number was given, which is the only form taffy takes.
    pub scrollbar_width: Option<f32>,
    pub aspect_ratio: AspectRatio,
    pub text_wrap: TextWrap,
    pub table_layout: TableLayout,
    pub object_fit: ObjectFit,
    /// Where the replaced content sits in its content box, once `object-fit` has sized it.
    pub object_position: (Anchor, Anchor),
    pub vertical_align: VerticalAlign,
    /// `transform`, its functions in list order; `None` for `none`.
    pub transform: Option<Arc<[TransformFunction]>>,
    /// The `translate`, `rotate` and `scale` properties, each one function; `None` for `none`
    /// (css-transforms-2 §5).
    pub translate: Option<TransformFunction>,
    pub rotate: Option<TransformFunction>,
    pub scale: Option<TransformFunction>,
    /// The point the transforms turn and scale about: x and y from the border box's top-left
    /// corner, and z in px.
    pub transform_origin: (LengthPercentage, LengthPercentage, f32),
    /// `clip: rect()` as its edges (top, right, bottom, left) in px from the border box's
    /// top-left corner, `None` for an `auto` edge; `None` for `auto`. It clips only an
    /// absolutely positioned box (CSS 2.1 §11.1.2).
    pub clip: Option<[Option<f32>; 4]>,
    /// `clip-path: inset()` as its insets (top, right, bottom, left) from the border box. The
    /// only shape carried: `round` is dropped, and any other value is `None`.
    pub clip_path: Option<[LengthPercentage; 4]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SizeGroup {
    pub width: LengthPercentageAuto,
    pub height: LengthPercentageAuto,
    pub min_width: LengthPercentageAuto,
    pub min_height: LengthPercentageAuto,
    pub max_width: LengthPercentageAuto,
    pub max_height: LengthPercentageAuto,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MarginGroup {
    pub top: LengthPercentageAuto,
    pub right: LengthPercentageAuto,
    pub bottom: LengthPercentageAuto,
    pub left: LengthPercentageAuto,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PaddingGroup {
    pub top: LengthPercentage,
    pub right: LengthPercentage,
    pub bottom: LengthPercentage,
    pub left: LengthPercentage,
}

/// Border widths are already zero where the matching style is `none` or `hidden`, so layout and
/// paint cannot disagree about the box.
#[derive(Clone, Debug, PartialEq)]
pub struct BorderGroup {
    pub top_width: f32,
    pub right_width: f32,
    pub bottom_width: f32,
    pub left_width: f32,
    pub top_style: BorderStyle,
    pub right_style: BorderStyle,
    pub bottom_style: BorderStyle,
    pub left_style: BorderStyle,
    pub top_color: Color,
    pub right_color: Color,
    pub bottom_color: Color,
    pub left_color: Color,
    pub top_left_radius: LengthPercentage,
    pub top_right_radius: LengthPercentage,
    pub bottom_left_radius: LengthPercentage,
    pub bottom_right_radius: LengthPercentage,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OutlineGroup {
    pub width: f32,
    pub style: BorderStyle,
    pub color: Color,
    pub offset: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundGroup {
    pub color: Color,
    /// One per `background-image` layer, in the order written: the first paints on top. Empty
    /// when no image is declared.
    pub layers: Arc<[BackgroundLayer]>,
    /// The box the colour is clipped to: the bottom layer's `background-clip`
    /// (css-backgrounds-3 §3.2).
    pub clip: BackgroundBox,
    /// `box-shadow`, in the order written: the first one paints on top. Empty for `none`, and
    /// a shadow whose colour is fully transparent is left out, since it paints nothing.
    pub shadows: Arc<[BoxShadow]>,
}

impl BackgroundGroup {
    /// The first layer whose image is a `url()`, and its target. This engine paints one raster
    /// background image per box.
    #[must_use]
    pub fn first_url(&self) -> Option<(&str, &BackgroundLayer)> {
        self.layers.iter().find_map(|layer| match &layer.image {
            BackgroundImage::Url(url) => Some((url.as_ref(), layer)),
            _ => None,
        })
    }
}

/// One axis of a `<position>`: an offset from the start edge or from the end edge
/// (css-values-4 §9.5).
///
/// `left 10px` is 10px from the start, `right 10%` is 10% from the end and `center` is 50% from
/// the start. A percentage is of the free space, the box's extent less the extent of what is
/// placed in it, so `100%` puts the far edge of an image on the far edge of its box. Where it
/// lands is a used value: [`crate::used::anchor`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchor {
    pub from_end: bool,
    pub offset: LengthPercentage,
}

impl Anchor {
    /// The start edge: `left`, `top`, `0%`.
    pub const START: Anchor = Anchor {
        from_end: false,
        offset: LengthPercentage::ZERO,
    };
    /// `center`, which is `50%`.
    pub const CENTER: Anchor = Anchor {
        from_end: false,
        offset: LengthPercentage::Percent(50.0),
    };
}

/// One `background-image` layer's image.
#[derive(Clone, Debug, PartialEq)]
pub enum BackgroundImage {
    /// `none`: the layer is there, and sizes and positions are counted against it, but nothing
    /// paints.
    None,
    /// A `url()` target, unresolved against the document's base URL.
    Url(Arc<str>),
    Linear(LinearGradient),
    /// An image this engine does not paint yet: the radial and conic gradients, `image-set()`,
    /// the repeating gradients.
    Other,
}

/// A `linear-gradient()`, its colours resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct LinearGradient {
    /// The direction of the gradient line in CSS degrees: `0` points up, `90` right. `to bottom`,
    /// the default, is `180`.
    pub angle_deg: f32,
    /// At least two. Interpolating the positions left out is a used-value question.
    pub stops: Arc<[GradientStop]>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GradientStop {
    pub color: Color,
    /// Where the stop sits along the gradient line, as a fraction, when it was given as a
    /// percentage. `None` when it was left out, or given as a length, which this does not
    /// resolve.
    pub position: Option<f32>,
}

/// One layer of `background-size`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BackgroundSize {
    /// Scale the image, keeping its ratio, until it covers the whole positioning area.
    Cover,
    /// Scale the image, keeping its ratio, until it fits inside the positioning area.
    Contain,
    /// A width and a height, either of which may be `auto` (css-backgrounds-3 §3.9).
    Explicit(LengthPercentageAuto, LengthPercentageAuto),
}

/// One axis of one layer of `background-repeat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundRepeat {
    Repeat,
    /// Repeat as many whole tiles as fit, spacing them out to fill the area.
    Space,
    /// Repeat, scaling the tile so a whole number of them fits.
    Round,
    NoRepeat,
}

/// One of a box's three edges, as `background-origin` and `background-clip` name them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundBox {
    BorderBox,
    PaddingBox,
    ContentBox,
}

/// How a background layer's image is sized, placed and tiled: the per-layer
/// `background-size`, `background-position`, `background-repeat`, `background-origin` and
/// `background-clip`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BackgroundTile {
    pub size: BackgroundSize,
    pub position: (Anchor, Anchor),
    pub repeat: (BackgroundRepeat, BackgroundRepeat),
    /// The positioning area: the box `size` and `position` are taken against (§3.8).
    pub origin: BackgroundBox,
    /// The painting area: the box the layer shows inside (§3.7).
    pub clip: BackgroundBox,
}

impl BackgroundTile {
    /// The initial values: `auto`, `0% 0%`, `repeat`, `padding-box`, `border-box`.
    pub const INITIAL: BackgroundTile = BackgroundTile {
        size: BackgroundSize::Explicit(LengthPercentageAuto::Auto, LengthPercentageAuto::Auto),
        position: (Anchor::START, Anchor::START),
        repeat: (BackgroundRepeat::Repeat, BackgroundRepeat::Repeat),
        origin: BackgroundBox::PaddingBox,
        clip: BackgroundBox::BorderBox,
    };
}

/// One background layer: an image and how it tiles.
#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundLayer {
    pub image: BackgroundImage,
    pub tile: BackgroundTile,
}

/// One `box-shadow`. The lengths are px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxShadow {
    pub inset: bool,
    pub offset_x: f32,
    pub offset_y: f32,
    /// Never negative.
    pub blur: f32,
    pub spread: f32,
    pub color: Color,
}

/// One `text-shadow`. The lengths are px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextShadow {
    pub offset_x: f32,
    pub offset_y: f32,
    /// Never negative.
    pub blur: f32,
    /// `None` is `currentColor`. The property inherits and `currentColor` computes to itself, so
    /// it stays unresolved here: an element whose `color` differs from the one that declared the
    /// shadow paints it in its own colour.
    pub color: Option<Color>,
}

/// The insets, named logically. The physical `top`/`right`/`bottom`/`left` map onto them
/// directly in the horizontal-tb, ltr writing mode this engine assumes.
#[derive(Clone, Debug, PartialEq)]
pub struct InsetGroup {
    pub block_start: LengthPercentageAuto,
    pub block_end: LengthPercentageAuto,
    pub inline_start: LengthPercentageAuto,
    pub inline_end: LengthPercentageAuto,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FlexGroup {
    pub basis: LengthPercentageAuto,
    pub direction: FlexDirection,
    pub grow: f32,
    pub shrink: f32,
    pub wrap: FlexWrap,
    /// `order`: where the box goes among its flex or grid siblings. Equal values keep document
    /// order.
    pub order: i32,
    pub row_gap: LengthPercentage,
    pub column_gap: LengthPercentage,
    pub align_items: AlignValue,
    pub align_self: AlignValue,
    pub align_content: AlignValue,
    pub justify_items: AlignValue,
    pub justify_self: AlignValue,
    pub justify_content: AlignValue,
}

/// One side of a grid track's size (css-grid-2 §7.2): what `minmax()` takes, and what a single
/// track size is on both sides at once.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TrackBreadth {
    Length(LengthPercentage),
    /// A share of the free space, `<flex>` (`1fr`). Only ever the maximum of a track.
    Fr(f32),
    Auto,
    MinContent,
    MaxContent,
}

/// One grid track's size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TrackSize {
    /// `200px`, `1fr`, `auto`: the same breadth on both sides.
    Single(TrackBreadth),
    /// `minmax(min, max)`.
    MinMax(TrackBreadth, TrackBreadth),
    /// `fit-content(limit)`.
    FitContent(LengthPercentage),
}

/// How many times a `repeat()` repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatCount {
    Count(u16),
    /// As many as fit.
    AutoFill,
    /// As many as fit, with the empty ones collapsed.
    AutoFit,
}

/// One entry of a track list.
#[derive(Clone, Debug, PartialEq)]
pub enum TrackListItem {
    Track(TrackSize),
    /// `repeat(count, tracks)`; the tracks may name lines of their own.
    Repeat(RepeatCount, Arc<[TrackListItem]>),
    /// `[name name]`: the names of the grid line between two tracks.
    LineNames(Arc<[Arc<str>]>),
}

/// A track list: `grid-template-rows` and `-columns` (empty for `none`), and the implicit track
/// sizes of `grid-auto-rows` and `-columns` (empty for the initial `auto`).
pub type TrackList = Arc<[TrackListItem]>;

/// Where an item starts or ends on one axis: a `<grid-line>` (css-grid-2 §8.3).
#[derive(Clone, Debug, PartialEq)]
pub enum GridLine {
    Auto,
    /// The nth line, counted from the end when negative. Never zero.
    Line(i16),
    /// Spanning this many tracks.
    Span(u16),
    /// The nth line of this name.
    Named(Arc<str>, i16),
    /// Spanning until the nth line of this name.
    NamedSpan(Arc<str>, u16),
}

/// `grid-template-areas`: its rows, each a cell per column, `None` for a null cell (`.`).
pub type GridAreas = Arc<[Arc<[Option<Arc<str>>]>]>;

/// The grid properties, parsed once by the computed stage into what the layouter reads.
#[derive(Clone, Debug, PartialEq)]
pub struct GridGroup {
    pub row_start: GridLine,
    pub row_end: GridLine,
    pub column_start: GridLine,
    pub column_end: GridLine,
    pub template_rows: TrackList,
    pub template_columns: TrackList,
    pub auto_rows: TrackList,
    pub auto_columns: TrackList,
    /// Empty for `none`.
    pub template_areas: GridAreas,
    pub auto_flow: GridAutoFlow,
}

// ── ComputedStyle ────────────────────────────────────────────────────────────

/// Everything the render pipeline reads about one element's style.
#[derive(Clone, Debug, PartialEq)]
pub struct ComputedStyle {
    pub inherited: Arc<InheritedGroup>,
    pub box_group: Arc<BoxGroup>,
    pub size: Arc<SizeGroup>,
    pub margin: Arc<MarginGroup>,
    pub padding: Arc<PaddingGroup>,
    pub border: Arc<BorderGroup>,
    pub outline: Arc<OutlineGroup>,
    pub background: Arc<BackgroundGroup>,
    pub inset: Arc<InsetGroup>,
    pub flex: Arc<FlexGroup>,
    pub grid: Arc<GridGroup>,
    /// Which properties this element's own cascade produced a value for.
    pub declared: DeclaredSet,
}

/// The border properties, for asking whether an element declared any of them.
///
/// A border group nothing declared holds the initial values with the border colours resolved
/// against this element's `color`, so a parent that declared none of them has a group its child
/// can point straight at.
pub const BORDER_PROPS: DeclaredSet = DeclaredSet::of(&[
    Prop::BorderTopWidth,
    Prop::BorderRightWidth,
    Prop::BorderBottomWidth,
    Prop::BorderLeftWidth,
    Prop::BorderTopStyle,
    Prop::BorderRightStyle,
    Prop::BorderBottomStyle,
    Prop::BorderLeftStyle,
    Prop::BorderTopColor,
    Prop::BorderRightColor,
    Prop::BorderBottomColor,
    Prop::BorderLeftColor,
    Prop::BorderTopLeftRadius,
    Prop::BorderTopRightRadius,
    Prop::BorderBottomLeftRadius,
    Prop::BorderBottomRightRadius,
]);

impl Default for ComputedStyle {
    fn default() -> Self {
        Self::initial()
    }
}

impl ComputedStyle {
    /// Every property at its initial value and nothing declared.
    ///
    /// Built once and cloned: the string-valued fields are `Arc`s, so a clone bumps refcounts
    /// rather than allocating.
    #[must_use]
    pub fn initial() -> Self {
        static INITIAL: std::sync::OnceLock<ComputedStyle> = std::sync::OnceLock::new();
        INITIAL.get_or_init(Self::build_initial).clone()
    }

    /// The style of an element that declares nothing: the parent's inherited group, every other
    /// group at its initial value. The starting point for a real conversion, and the whole
    /// answer for a text node and for an anonymous box.
    #[must_use]
    pub fn inherit_from(parent: Option<&ComputedStyle>) -> Self {
        let mut style = Self::initial();
        if let Some(parent) = parent {
            style.inherited = Arc::clone(&parent.inherited);
            // `currentColor` is the initial value of the border colours, and the colour it names
            // is this element's - which, with nothing declared, is the inherited one. A parent
            // that declared no border property of its own has already resolved them against
            // that same colour, so its group is this element's group too.
            if parent.declared.intersects(BORDER_PROPS) {
                style.default_border_colors();
            } else {
                style.border = Arc::clone(&parent.border);
            }
        }
        style
    }

    /// Resolve `currentColor` - the initial value of every border colour - against this
    /// element's own `color`.
    ///
    /// Checked before it writes, so a group that already says the right thing is left shared
    /// rather than cloned: on a page where the text is one colour throughout, that is every
    /// element.
    pub fn default_border_colors(&mut self) {
        let color = self.inherited.color;
        let border = &self.border;
        if border.top_color == color
            && border.right_color == color
            && border.bottom_color == color
            && border.left_color == color
        {
            return;
        }
        let border = self.border_mut();
        border.top_color = color;
        border.right_color = color;
        border.bottom_color = color;
        border.left_color = color;
    }

    /// Whether the box renders: its own `visibility` is `visible` and no `force-hidden` box
    /// holds it (css-display-4 §5).
    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.inherited.visibility.is_visible() && !self.inherited.force_hidden_in_chain
    }

    /// The element's own `display`, or `None` when the cascade assigned it none.
    ///
    /// The difference matters: an element with no `display` of its own falls back to what its
    /// tag name means, since the user-agent sheet does not name one for everything.
    #[must_use]
    pub fn declared_display(&self) -> Option<Display> {
        self.has(Prop::Display).then_some(self.box_group.display)
    }

    /// Whether this element's own cascade produced a value for `prop`.
    #[must_use]
    pub fn has(&self, prop: Prop) -> bool {
        self.declared.has(prop)
    }

    /// The groups, to write to. Each one clones the shared group on its first write and is a
    /// plain borrow after that, so a group this element leaves alone stays shared.
    pub fn inherited_mut(&mut self) -> &mut InheritedGroup {
        Arc::make_mut(&mut self.inherited)
    }
    pub fn box_mut(&mut self) -> &mut BoxGroup {
        Arc::make_mut(&mut self.box_group)
    }
    pub fn size_mut(&mut self) -> &mut SizeGroup {
        Arc::make_mut(&mut self.size)
    }
    pub fn margin_mut(&mut self) -> &mut MarginGroup {
        Arc::make_mut(&mut self.margin)
    }
    pub fn padding_mut(&mut self) -> &mut PaddingGroup {
        Arc::make_mut(&mut self.padding)
    }
    pub fn border_mut(&mut self) -> &mut BorderGroup {
        Arc::make_mut(&mut self.border)
    }
    pub fn outline_mut(&mut self) -> &mut OutlineGroup {
        Arc::make_mut(&mut self.outline)
    }
    pub fn background_mut(&mut self) -> &mut BackgroundGroup {
        Arc::make_mut(&mut self.background)
    }
    pub fn inset_mut(&mut self) -> &mut InsetGroup {
        Arc::make_mut(&mut self.inset)
    }
    pub fn flex_mut(&mut self) -> &mut FlexGroup {
        Arc::make_mut(&mut self.flex)
    }
    pub fn grid_mut(&mut self) -> &mut GridGroup {
        Arc::make_mut(&mut self.grid)
    }

    fn build_initial() -> Self {
        ComputedStyle {
            inherited: Arc::new(InheritedGroup {
                color: Color::BLACK,
                font_size: 16.0,
                font_family: Arc::from("serif"),
                font_style: FontStyle::Normal,
                font_weight: FontWeight::Normal,
                line_height: LineHeight::Normal,
                text_align: TextAlign::Start,
                text_transform: TextTransform::None,
                text_decoration_line: TextDecorationLine::NONE,
                text_decoration_color: Color::BLACK,
                text_decoration_thickness: None,
                text_underline_offset: None,
                white_space: WhiteSpace::Normal,
                overflow_wrap: OverflowWrap::Normal,
                word_break: WordBreak::Normal,
                letter_spacing: LetterSpacing::Normal,
                tab_size: TabSize::Spaces(8.0),
                text_indent: TextIndent::ZERO,
                caption_side: CaptionSide::Top,
                empty_cells: EmptyCells::Show,
                list_style_type: ListStyleType::Disc,
                list_style_position: ListStylePosition::Outside,
                list_style_image: None,
                text_shadows: Arc::new([]),
                border_spacing_x: 0.0,
                border_spacing_y: 0.0,
                border_collapse: BorderCollapse::Separate,
                visibility: Visibility::Visible,
                fill: Paint::Color(Color::BLACK),
                stroke: Paint::None,
                force_hidden_in_chain: false,
                font_size_declared_in_chain: false,
            }),
            box_group: Arc::new(BoxGroup {
                display: Display::Inline,
                list_item: false,
                position: Position::Static,
                float: Float::None,
                clear: Clear::None,
                box_sizing: BoxSizing::ContentBox,
                overflow_x: Overflow::Visible,
                overflow_y: Overflow::Visible,
                text_overflow: TextOverflow::Clip,
                z_index: ZIndex::Auto,
                opacity: 1.0,
                mix_blend_mode: Arc::from("normal"),
                resize: Arc::from("none"),
                scrollbar_width: None,
                aspect_ratio: AspectRatio::Auto,
                text_wrap: TextWrap::Wrap,
                table_layout: TableLayout::Auto,
                object_fit: ObjectFit::Fill,
                object_position: (Anchor::CENTER, Anchor::CENTER),
                vertical_align: VerticalAlign::Baseline,
                transform: None,
                translate: None,
                rotate: None,
                scale: None,
                transform_origin: (LengthPercentage::Percent(50.0), LengthPercentage::Percent(50.0), 0.0),
                clip: None,
                clip_path: None,
            }),
            size: Arc::new(SizeGroup {
                width: LengthPercentageAuto::Auto,
                height: LengthPercentageAuto::Auto,
                // Not the spec's `auto`: this engine has always treated the initial minimum as
                // zero, and the table layouter reads it as a real length.
                min_width: LengthPercentageAuto::ZERO,
                min_height: LengthPercentageAuto::ZERO,
                max_width: LengthPercentageAuto::Auto,
                max_height: LengthPercentageAuto::Auto,
            }),
            margin: Arc::new(MarginGroup {
                top: LengthPercentageAuto::ZERO,
                right: LengthPercentageAuto::ZERO,
                bottom: LengthPercentageAuto::ZERO,
                left: LengthPercentageAuto::ZERO,
            }),
            padding: Arc::new(PaddingGroup {
                top: LengthPercentage::ZERO,
                right: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
                left: LengthPercentage::ZERO,
            }),
            border: Arc::new(BorderGroup {
                // The initial `border-*-width` is `medium`, but the initial `border-*-style` is
                // `none`, which zeroes it.
                top_width: 0.0,
                right_width: 0.0,
                bottom_width: 0.0,
                left_width: 0.0,
                top_style: BorderStyle::None,
                right_style: BorderStyle::None,
                bottom_style: BorderStyle::None,
                left_style: BorderStyle::None,
                top_color: Color::BLACK,
                right_color: Color::BLACK,
                bottom_color: Color::BLACK,
                left_color: Color::BLACK,
                top_left_radius: LengthPercentage::ZERO,
                top_right_radius: LengthPercentage::ZERO,
                bottom_left_radius: LengthPercentage::ZERO,
                bottom_right_radius: LengthPercentage::ZERO,
            }),
            outline: Arc::new(OutlineGroup {
                width: 0.0,
                style: BorderStyle::None,
                color: Color::BLACK,
                offset: 0.0,
            }),
            background: Arc::new(BackgroundGroup {
                color: Color::TRANSPARENT,
                layers: Arc::new([]),
                clip: BackgroundBox::BorderBox,
                shadows: Arc::new([]),
            }),
            inset: Arc::new(InsetGroup {
                block_start: LengthPercentageAuto::Auto,
                block_end: LengthPercentageAuto::Auto,
                inline_start: LengthPercentageAuto::Auto,
                inline_end: LengthPercentageAuto::Auto,
            }),
            flex: Arc::new(FlexGroup {
                basis: LengthPercentageAuto::Auto,
                direction: FlexDirection::Row,
                grow: 0.0,
                shrink: 1.0,
                wrap: FlexWrap::NoWrap,
                order: 0,
                row_gap: LengthPercentage::ZERO,
                column_gap: LengthPercentage::ZERO,
                align_items: AlignValue::Normal,
                align_self: AlignValue::Auto,
                align_content: AlignValue::Normal,
                justify_items: AlignValue::Legacy,
                justify_self: AlignValue::Auto,
                justify_content: AlignValue::Normal,
            }),
            grid: Arc::new(GridGroup {
                row_start: GridLine::Auto,
                row_end: GridLine::Auto,
                column_start: GridLine::Auto,
                column_end: GridLine::Auto,
                template_rows: Arc::from([]),
                template_columns: Arc::from([]),
                auto_rows: Arc::from([]),
                auto_columns: Arc::from([]),
                template_areas: Arc::from([]),
                auto_flow: GridAutoFlow::Row,
            }),
            declared: DeclaredSet::default(),
        }
    }
}

// ── Memory reporting ─────────────────────────────────────────────────────────
//
// What a `ComputedStyle` costs is almost entirely a question of how much of it is shared, so
// these walk through the `Arc`s and let `gosub_shared::memory` count each group once. A group
// an element did not touch points at its parent's or at the one process-wide initial group, and
// so adds nothing on the second and later elements to reach it - which is the whole design.

use gosub_shared::memory::{HeapSize, Walk};

macro_rules! flat_group {
    ($($ty:ty),* $(,)?) => {
        $(impl HeapSize for $ty {
            fn heap_size(&self, _walk: &mut Walk) {}
        })*
    };
}

// Lengths, colours and keywords: everything inline in the group's own allocation.
flat_group!(
    SizeGroup,
    MarginGroup,
    PaddingGroup,
    BorderGroup,
    OutlineGroup,
    InsetGroup,
    FlexGroup,
);

impl HeapSize for InheritedGroup {
    fn heap_size(&self, walk: &mut Walk) {
        self.font_family.heap_size(walk);
        if let ListStyleType::String(text) = &self.list_style_type {
            text.heap_size(walk);
        }
        if let Some(url) = &self.list_style_image {
            url.heap_size(walk);
        }
        for paint in [&self.fill, &self.stroke] {
            if let Paint::Url(target) = paint {
                target.heap_size(walk);
            }
        }
    }
}

impl HeapSize for BoxGroup {
    fn heap_size(&self, walk: &mut Walk) {
        self.mix_blend_mode.heap_size(walk);
        self.resize.heap_size(walk);
    }
}

flat_group!(GradientStop, BoxShadow);

impl HeapSize for BackgroundLayer {
    fn heap_size(&self, walk: &mut Walk) {
        match &self.image {
            BackgroundImage::Url(url) => url.heap_size(walk),
            BackgroundImage::Linear(gradient) => gradient.stops.heap_size(walk),
            BackgroundImage::None | BackgroundImage::Other => {}
        }
    }
}

impl HeapSize for BackgroundGroup {
    fn heap_size(&self, walk: &mut Walk) {
        self.layers.heap_size(walk);
        self.shadows.heap_size(walk);
    }
}

impl HeapSize for TrackListItem {
    fn heap_size(&self, walk: &mut Walk) {
        match self {
            TrackListItem::Track(_) => {}
            TrackListItem::Repeat(_, items) => items.heap_size(walk),
            TrackListItem::LineNames(names) => names.heap_size(walk),
        }
    }
}

impl HeapSize for GridLine {
    fn heap_size(&self, walk: &mut Walk) {
        if let GridLine::Named(name, _) | GridLine::NamedSpan(name, _) = self {
            name.heap_size(walk);
        }
    }
}

impl HeapSize for GridGroup {
    fn heap_size(&self, walk: &mut Walk) {
        self.row_start.heap_size(walk);
        self.row_end.heap_size(walk);
        self.column_start.heap_size(walk);
        self.column_end.heap_size(walk);
        self.template_rows.heap_size(walk);
        self.template_columns.heap_size(walk);
        self.auto_rows.heap_size(walk);
        self.auto_columns.heap_size(walk);
        self.template_areas.heap_size(walk);
    }
}

impl HeapSize for ComputedStyle {
    fn heap_size(&self, walk: &mut Walk) {
        self.inherited.heap_size(walk);
        self.box_group.heap_size(walk);
        self.size.heap_size(walk);
        self.margin.heap_size(walk);
        self.padding.heap_size(walk);
        self.border.heap_size(walk);
        self.outline.heap_size(walk);
        self.background.heap_size(walk);
        self.inset.heap_size(walk);
        self.flex.heap_size(walk);
        self.grid.heap_size(walk);
    }
}
