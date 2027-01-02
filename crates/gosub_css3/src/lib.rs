//! CSS3 parser for Gosub.
//!
//! This parser is heavily based on the MIT-licensed `CssTree` parser written by Roman Dvornov
//! (<https://github.com/lahmatiy>). The original can be found at <https://github.com/csstree/csstree>.

use crate::ast::{convert_node_into, note_viewport_units, NestingBudget, SelectorContext};
use crate::stylesheet::CssStylesheet;
use crate::tokenizer::Tokenizer;
use crate::value_pool::ValuePool;

use gosub_interface::css3::CssOrigin;
use gosub_shared::byte_stream::{ByteStream, Encoding, Location};
use gosub_shared::config::Context;
use gosub_shared::config::ParserConfig;
use gosub_shared::errors::{CssError, CssResult};
use gosub_shared::{timing_start, timing_stop};

pub mod ast;
pub mod colors;
pub mod computed;
mod functions;
pub mod imports;
pub mod layers;
pub mod matcher;
pub mod media_query;
pub mod memory;
pub mod node;
pub mod parser;
pub mod property_registry;
pub mod stylesheet;
pub mod supports;
pub mod system;
pub mod tokenizer;
mod unicode;
pub(crate) mod value_pool;
pub mod walker;

/// Cap on recursive-descent depth, shared by every recursive cycle in the parser.
///
/// Each level costs a stack frame, so unbounded input (`@media screen{` or `:is(` repeated) would
/// overflow the stack and abort the process -- an abort no `Result` or `catch_unwind` can
/// intercept. A debug frame measures ~9 KiB and a 2 MiB stack (what the threads we parse on get)
/// overflows between 192 and 256 levels, so the cap has to leave room for a stack the callers above
/// us have already partly consumed. 64 levels is far beyond the handful real stylesheets nest.
const MAX_RECURSION_DEPTH: usize = 64;

pub struct Css3<'stream> {
    /// The tokenizer is responsible for reading the input stream and
    pub tokenizer: Tokenizer<'stream>,
    /// When true, we allow values in argument lists.
    allow_values_in_argument_list: Vec<bool>,
    /// The parser configuration as given
    config: ParserConfig,
    /// Origin of the stream (useragent, inline etc.)
    origin: CssOrigin,
    /// Source of the stream (filename, url, etc.)
    source: String,
    /// Current recursive-descent depth; capped to prevent stack overflow on adversarial input.
    recursion_depth: usize,
    /// Set when a block was too deep to parse and was skipped up to its closing `}`. The rule
    /// that owns the block then consumes that `}` and is dropped, instead of resynchronising.
    skipped_deep_block: bool,
    /// Declarations and at-rules the parser could not read and skipped, for the sheet's
    /// [`CssStylesheet::dropped`].
    dropped: Vec<gosub_interface::css3::CssDropped>,
}

impl<'stream> Css3<'stream> {
    /// Creates a new parser with the given byte stream so only `parse()` needs to be called.
    fn new(stream: &'stream mut ByteStream, config: ParserConfig, origin: CssOrigin, source: &str) -> Self {
        Self {
            tokenizer: Tokenizer::new(stream, Location::default()),
            allow_values_in_argument_list: Vec::new(),
            config,
            origin,
            source: source.to_string(),
            recursion_depth: 0,
            skipped_deep_block: false,
            dropped: Vec::new(),
        }
    }

    /// Runs `f` one level deeper, refusing to descend past [`MAX_RECURSION_DEPTH`].
    ///
    /// Every recursive cycle in the parser (blocks, functions, `calc()` parentheses, selector
    /// lists inside `:is()` and friends) routes through here, so a document that mixes them cannot
    /// sum their individual depths into an overflow.
    fn recurse<T>(&mut self, f: impl FnOnce(&mut Self) -> CssResult<T>) -> CssResult<T> {
        if self.recursion_depth >= MAX_RECURSION_DEPTH {
            return Err(CssError::with_location(
                "nesting too deep",
                self.tokenizer.current_location(),
            ));
        }

        self.recursion_depth += 1;
        let result = f(self);
        self.recursion_depth -= 1;

        result
    }

    /// Parses a direct string to a `CssStyleSheet`
    pub fn parse_str(
        data: &str,
        config: ParserConfig,
        origin: CssOrigin,
        source_url: &str,
    ) -> CssResult<CssStylesheet> {
        let mut stream = ByteStream::from_str(data, Encoding::UTF8);

        Css3::parse_stream(&mut stream, config, origin, source_url)
    }

    /// Parses a direct stream to a `CssStyleSheet`
    pub fn parse_stream(
        stream: &mut ByteStream,
        config: ParserConfig,
        origin: CssOrigin,
        source_url: &str,
    ) -> CssResult<CssStylesheet> {
        Css3::new(stream, config, origin, source_url).parse()
    }

    fn parse(&mut self) -> CssResult<CssStylesheet> {
        if self.config.context != Context::Stylesheet {
            return Err(CssError::new("Expected a stylesheet context"));
        }

        let t_id = timing_start!(
            gosub_shared::timing::Timing::DecodeCss,
            self.config.source.as_deref().unwrap_or("")
        );

        // Converted rule by rule rather than whole tree and then whole sheet. The parser hands
        // over each top-level rule as it finishes it, it becomes the sheet's rules here, and its
        // nodes are dropped before the next rule is parsed - so the AST never exists in full.
        // On a 2.2 MB sheet the tree is ~460,000 nodes at 104 bytes each, and holding it was
        // most of the ~72 MB that parsing cost.
        let url = self.source.clone();
        let mut sheet = CssStylesheet::new(self.origin, url.as_str());
        let mut layers = Vec::new();
        // One pool for the sheet: a value written by fifty rules is allocated once. It is
        // dropped when the parse ends; what it handed out lives on in the sheet.
        let mut pool = ValuePool::default();
        let mut selectors = SelectorContext::new(self.origin);
        let mut nesting_budget = NestingBudget::new(self.tokenizer.remaining_len());
        let emitted = self.parse_stylesheet_streaming(|node| {
            convert_node_into(
                node,
                &mut sheet,
                &mut layers,
                &mut pool,
                &mut selectors,
                &mut nesting_budget,
            );
        });

        timing_stop!(t_id);

        if !emitted? {
            return Err(CssError::new("No node tree found"));
        }
        sheet.layers = layers;
        // What the parser skipped never reached the converter; merged in source order, and
        // only then cut to the cap, so the earliest drops are the ones kept whichever pass
        // found them.
        sheet.dropped.append(&mut self.dropped);
        sheet.dropped.sort_by_key(|dropped| dropped.line);
        sheet.dropped.truncate(stylesheet::MAX_DROPPED);
        note_viewport_units(&mut sheet);
        sheet.shrink_to_fit();
        Ok(sheet)
    }

    /// Record that the parser skipped something because of `err`: where the error says it
    /// was, or else where the parser is now.
    pub(crate) fn note_skipped(&mut self, kind: gosub_interface::css3::CssDroppedKind, err: &CssError) {
        let location = err.location.unwrap_or_else(|| self.tokenizer.current_location());
        let line = u32::try_from(location.line).unwrap_or(u32::MAX);
        stylesheet::note_dropped(
            &mut self.dropped,
            gosub_interface::css3::CssDropped {
                kind,
                subject: err.message.clone(),
                line,
                stylesheet: None,
            },
        );
    }
}

/// A length written outside a stylesheet, in px: a `sizes` attribute's source size. There is no
/// element to resolve against, so `em` and `rem` are the initial 16px (HTML says a source size
/// resolves like a media query's length) and the viewport units are the current layout viewport.
/// `calc()` and the other math functions are evaluated.
///
/// `None` for anything that is not one non-negative length, a percentage included: HTML forbids
/// them in a source size.
#[must_use]
pub fn parse_length_px(text: &str) -> Option<f32> {
    use crate::functions::calc::{evaluate_call, to_canonical, Units};
    use crate::stylesheet::CssValue;

    let mut stream = ByteStream::from_str(text, Encoding::UTF8);
    let mut parser = Css3::new(&mut stream, ParserConfig::default(), CssOrigin::Author, "length");
    let mut nodes = parser.parse_value_sequence().ok()?;
    if nodes.len() != 1 {
        return None;
    }
    let units = Units {
        em_px: Some(16.0),
        rem_px: Some(16.0),
        viewport: true,
        ..Units::default()
    };
    let value = match CssValue::parse_ast_node(nodes.remove(0)).ok()? {
        CssValue::Function(name, args) => evaluate_call(&name, &args, &units, true)?,
        value => value,
    };
    let px = match value {
        CssValue::Zero => 0.0,
        CssValue::Unit(value, unit) => match to_canonical(value, &unit, &units)? {
            (canonical, px) if canonical == "px" => px,
            _ => return None,
        },
        _ => return None,
    };
    (px.is_finite() && px >= 0.0).then_some(px as f32)
}

/// `text` as one selector list, as `querySelector` takes it (DOM 4.2.6, "parse a
/// selector"): the whole string, converted as a style rule's prelude is.
///
/// `None` when it is not a valid selector list, which the DOM turns into a `SyntaxError`.
#[must_use]
pub fn parse_selector_list(text: &str) -> Option<stylesheet::CssSelector> {
    use crate::node::NodeType;

    let mut stream = ByteStream::from_str(text, Encoding::UTF8);
    let mut parser = Css3::new(&mut stream, ParserConfig::default(), CssOrigin::Author, "selector");
    parser.tokenizer.keep_leading_bom();
    parser.consume_whitespace_comments();
    let list = parser.parse_selector_list().ok()?;
    parser.consume_whitespace_comments();
    if parser.tokenizer.consume().token_type != tokenizer::TokenType::Eof {
        return None;
    }
    let NodeType::SelectorList { selectors } = list.node_type else {
        return None;
    };
    // a selector string has no `@namespace` rules, so it declares no prefix
    ast::convert_selectors(selectors, &ast::SelectorContext::new(CssOrigin::Author)).ok()?
}

/// Parse the body of a `calc()` from text into the values it is made of.
///
/// This is the one way to get from CSS text to a math expression, and it goes through the real
/// tokenizer and the real `calc()` token parser - there is no second lexer to disagree with them.
/// Tests use it so they can be written against the text an author types while still exercising
/// the path a stylesheet takes.
///
/// `None` when the body holds something that is not a math token at all.
#[cfg(test)]
pub(crate) fn parse_calc_body(text: &str) -> Option<Vec<stylesheet::CssValue>> {
    let mut stream = ByteStream::from_str(text, Encoding::UTF8);
    let mut parser = Css3::new(&mut stream, ParserConfig::default(), CssOrigin::Author, "calc");
    let tokens = parser.parse_calc_tokens().ok()?;

    tokens
        .into_iter()
        .map(|token| stylesheet::CssValue::parse_ast_node(token).ok())
        .collect()
}

/// Loads the default user agent stylesheet
#[must_use]
pub fn load_default_useragent_stylesheet() -> CssStylesheet {
    // @todo: we should be able to browse to gosub:useragent.css and see the actual useragent css file
    let url = "gosub:useragent.css";

    let config = ParserConfig {
        ignore_errors: true,
        match_values: true,
        ..Default::default()
    };

    let css_data = include_str!("../resources/useragent.css");
    // A compiled-in sheet that will not parse is a bug in this repository, not in any page - but
    // it used to be an `expect`, so that bug reached a user as a browser that would not start. An
    // empty user-agent sheet renders every page unstyled, which is bad and visible and
    // recoverable; the error says why.
    Css3::parse_str(css_data, config, CssOrigin::UserAgent, url).unwrap_or_else(|e| {
        log::error!("Could not parse the built-in user-agent stylesheet, continuing without it: {e:?}");
        CssStylesheet::empty(CssOrigin::UserAgent, url)
    })
}

/// The rules the HTML spec adds for documents in quirks mode; attached after the default sheet.
#[must_use]
pub fn load_quirks_useragent_stylesheet() -> CssStylesheet {
    let config = ParserConfig {
        ignore_errors: true,
        match_values: true,
        ..Default::default()
    };
    let css_data = include_str!("../resources/useragent-quirks.css");
    #[allow(clippy::expect_used)] // PANIC-SAFE: compiled-in stylesheet, exercised by the parser tests
    Css3::parse_str(css_data, config, CssOrigin::UserAgent, "gosub:useragent-quirks.css")
        .expect("Could not parse quirks useragent stylesheet")
}

#[cfg(test)]
mod tests {
    use super::*;
    use simple_logger::SimpleLogger;

    #[test]
    fn a_selector_string_is_the_whole_text_as_one_list() {
        let plain = parse_selector_list("p,div").expect("valid");
        assert_eq!(parse_selector_list(" p , div "), Some(plain));
        for text in ["", " ", "p {}", "p)", "<p>", "p, {}"] {
            assert_eq!(parse_selector_list(text), None, "{text:?}");
        }
    }

    /// A U+FEFF at the start of a selector string is part of the type name, not a byte order
    /// mark to drop.
    #[test]
    fn a_selector_string_keeps_a_leading_feff() {
        let with_feff = parse_selector_list("\u{FEFF}p").expect("valid");
        assert_ne!(Some(with_feff), parse_selector_list("p"));
    }

    #[test]
    fn a_source_size_resolves_to_px() {
        crate::media_query::set_media_environment(crate::media_query::MediaEnvironment {
            width: 1000.0,
            ..Default::default()
        });
        assert_eq!(parse_length_px("300px"), Some(300.0));
        assert_eq!(parse_length_px("2em"), Some(32.0));
        assert_eq!(parse_length_px("50vw"), Some(500.0));
        assert_eq!(parse_length_px("calc(100vw - 200px)"), Some(800.0));
        assert_eq!(parse_length_px("0"), Some(0.0));
        assert_eq!(parse_length_px("50%"), None);
        assert_eq!(parse_length_px("-1px"), None);
        assert_eq!(parse_length_px("1px 2px"), None);
        assert_eq!(parse_length_px("auto"), None);
    }

    #[test]
    #[ignore]
    fn parser() {
        let filename = "../tests/data/css3-data/data.css";

        SimpleLogger::new().init().unwrap();

        let config = ParserConfig {
            source: Some(filename.to_string()),
            ignore_errors: true,
            ..Default::default()
        };

        let css = std::fs::read_to_string(filename).unwrap();
        let res = Css3::parse_str(css.as_str(), config, CssOrigin::Author, filename);
        if res.is_err() {
            println!("{:?}", res.err().unwrap());
        }
    }
}
