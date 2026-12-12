use crate::node::{Node, NodeType};
use crate::parser::pseudo::{is_known_pseudo_class, is_known_pseudo_element};
use crate::tokenizer::TokenType;
use crate::Css3;
use compact_str::CompactString;
use cow_utils::CowUtils;
use gosub_interface::css3::CssOrigin;
use gosub_shared::errors::CssError;
use gosub_shared::errors::CssResult;

impl Css3<'_> {
    fn parse_attribute_operator(&mut self) -> CssResult<Node> {
        log::trace!("parse_attribute_operator");

        let mut value = CompactString::default();
        let loc = self.tokenizer.current_location();

        let t = self.consume_any()?;
        let c = match t.token_type {
            TokenType::Delim(c) => c,
            _ => {
                return Err(CssError::with_location(
                    format!("Expected delimiter, got {t:?}").as_str(),
                    self.tokenizer.current_location(),
                ));
            }
        };
        match &c {
            '=' | '~' | '|' | '^' | '$' | '*' => {
                value.push(c);
            }
            _ => {
                self.tokenizer.reconsume(t);

                return Err(CssError::with_location(
                    format!("Expected attribute operator, got {c:?}").as_str(),
                    loc,
                ));
            }
        }

        if c != '=' {
            self.consume_delim('=')?;
            value.push('=');
        }

        Ok(Node::new(NodeType::operator(value), loc))
    }

    fn parse_class_selector(&mut self) -> CssResult<Node> {
        log::trace!("parse_class_selector");

        let loc = self.tokenizer.current_location();

        self.consume(TokenType::Delim('.'))?;

        // Only an identifier: `consume_any_ident` would take `..x` as the class `.x`.
        let t = self.tokenizer.consume();
        let TokenType::Ident(value) = t.token_type else {
            return Err(CssError::with_location(
                format!("Expected a class name, got {t:?}").as_str(),
                t.location,
            ));
        };

        Ok(Node::new(NodeType::ClassSelector { value }, loc))
    }

    fn parse_nesting_selector(&mut self) -> CssResult<Node> {
        log::trace!("parse_nesting_selector");

        let loc = self.tokenizer.current_location();

        self.consume(TokenType::Delim('&'))?;

        Ok(Node::new(NodeType::NestingSelector, loc))
    }

    fn parse_type_selector_ident_or_asterisk(&mut self) -> CssResult<CompactString> {
        let t = self.tokenizer.consume();
        match t.token_type {
            TokenType::Ident(value) => Ok(value),
            TokenType::Delim('*') => Ok(CompactString::const_new("*")),
            _ => {
                let message = format!("Unexpected token {t:?}");
                self.tokenizer.reconsume(t);
                Err(CssError::with_location(
                    message.as_str(),
                    self.tokenizer.current_location(),
                ))
            }
        }
    }

    fn parse_type_selector(&mut self) -> CssResult<Node> {
        log::trace!("parse_type_selector");

        let loc = self.tokenizer.current_location();

        // `|p` has the empty prefix. The prefix and the name are kept apart as they are read: an
        // escaped `\|` is part of an identifier, so the text cannot be split again afterwards.
        let (namespace, value) = if self.tokenizer.lookahead(0).token_type == TokenType::Delim('|') {
            self.tokenizer.consume();
            (
                Some(CompactString::default()),
                self.parse_type_selector_ident_or_asterisk()?,
            )
        } else {
            let first = self.parse_type_selector_ident_or_asterisk()?;
            if self.tokenizer.lookahead(0).token_type == TokenType::Delim('|') {
                self.tokenizer.consume();
                (Some(first), self.parse_type_selector_ident_or_asterisk()?)
            } else {
                (None, first)
            }
        };

        Ok(Node::new(NodeType::TypeSelector { namespace, value }, loc))
    }

    fn parse_attribute_selector(&mut self) -> CssResult<Node> {
        log::trace!("parse_attribute_selector");

        let loc = self.tokenizer.current_location();

        let mut flags = CompactString::default();
        let mut matcher = None;
        let mut value = CompactString::default();

        self.consume(TokenType::LBracket)?;
        self.consume_whitespace_comments();

        let name = self.consume_any_ident()?;
        self.consume_whitespace_comments();

        // `[a b]` is no attribute selector: after the name comes `]` or an operator.
        if self.tokenizer.lookahead(0).token_type != TokenType::RBracket {
            let op = self.parse_attribute_operator()?;
            matcher = Some(Box::new(op));

            self.consume_whitespace_comments();

            let t = self.tokenizer.lookahead(0);
            if t.is_string() {
                value = self.consume_any_string()?;
            } else if t.is_ident() {
                value = self.consume_any_ident()?;
            } else {
                return Err(CssError::with_location(
                    format!("Unexpected token {t:?}").as_str(),
                    self.tokenizer.current_location(),
                ));
            }

            self.consume_whitespace_comments();

            // The only modifiers are `i` and `s` (Selectors L4 §6.3); `[a=b x]` is invalid.
            let t = self.tokenizer.lookahead(0);
            if t.is_ident() {
                flags = self.consume_any_ident()?;
                if !flags.eq_ignore_ascii_case("i") && !flags.eq_ignore_ascii_case("s") {
                    return Err(CssError::with_location(
                        format!("Unknown attribute selector modifier {flags}").as_str(),
                        self.tokenizer.current_location(),
                    ));
                }
                self.consume_whitespace_comments();
            }
        }

        // The whitespace after `]` is left alone: in `[a] b` it is a descendant combinator.
        self.consume(TokenType::RBracket)?;

        Ok(Node::new(
            NodeType::AttributeSelector {
                name,
                matcher,
                value,
                flags,
            },
            loc,
        ))
    }

    fn parse_id_selector(&mut self) -> CssResult<Node> {
        log::trace!("parse_id_selector");

        let loc = self.tokenizer.current_location();

        self.consume(TokenType::Delim('#'))?;

        let t = self.consume_any()?;
        let value = match t.token_type {
            TokenType::Ident(s) => s,
            _ => {
                return Err(CssError::with_location(
                    format!("Unexpected token {t:?}").as_str(),
                    self.tokenizer.current_location(),
                ));
            }
        };

        Ok(Node::new(NodeType::IdSelector { value }, loc))
    }

    fn parse_pseudo_element_selector(&mut self) -> CssResult<Node> {
        log::trace!("parse_pseudo_element_selector");

        let loc = self.tokenizer.current_location();

        self.consume(TokenType::Colon)?;
        self.consume(TokenType::Colon)?;

        let t = self.tokenizer.consume();
        let value = match t.token_type {
            TokenType::Ident(value) => {
                if !self.pseudo_name_is_valid(is_known_pseudo_element(&value)) {
                    return Err(CssError::with_location(
                        format!("Unknown pseudo-element ::{value}").as_str(),
                        t.location,
                    ));
                }
                value
            }
            TokenType::Function(name) => {
                // Functional pseudo-element, e.g. `::part(foo)`, `::slotted(span)`,
                // `::highlight(name)`. Parse and consume the arguments so the stream advances
                // past the `)`.
                let lower = name.cow_to_lowercase();
                if !matches!(lower.as_ref(), "slotted" | "part" | "highlight") {
                    return Err(CssError::with_location(
                        format!("Unknown pseudo-element ::{name}()").as_str(),
                        t.location,
                    ));
                }
                let args = self.parse_pseudo_function(lower.as_ref())?;
                self.consume(TokenType::RParen)?;

                // `::slotted()` is the one functional pseudo-element whose argument is a real
                // selector the matcher has to evaluate, so it is kept. The others' arguments
                // are still dropped - nothing consumes them yet.
                if lower == "slotted" {
                    return Ok(Node::new(
                        NodeType::PseudoElementSelector {
                            value: name,
                            arguments: Some(Box::new(args)),
                        },
                        loc,
                    ));
                }
                name
            }
            _ => {
                return Err(CssError::with_location(
                    format!("Unexpected token {t:?}").as_str(),
                    self.tokenizer.current_location(),
                ));
            }
        };

        Ok(Node::new(
            NodeType::PseudoElementSelector { value, arguments: None },
            loc,
        ))
    }

    fn parse_pseudo_selector(&mut self) -> CssResult<Node> {
        log::trace!("parse_pseudo_selector");

        let loc = self.tokenizer.current_location();

        self.consume(TokenType::Colon)?;

        let t = self.tokenizer.consume();
        let value = match t.token_type {
            TokenType::Ident(value) => {
                if !self.pseudo_name_is_valid(is_known_pseudo_class(&value)) {
                    return Err(CssError::with_location(
                        format!("Unknown pseudo-class :{value}").as_str(),
                        t.location,
                    ));
                }
                Node::new(NodeType::Ident { value }, t.location)
            }
            TokenType::Function(name) => {
                let name = name.cow_to_lowercase();
                // These three are pseudo-elements; the parser below knows them for `::`.
                if matches!(name.as_ref(), "slotted" | "part" | "highlight") {
                    return Err(CssError::with_location(
                        format!("Unknown pseudo-class :{name}()").as_str(),
                        t.location,
                    ));
                }
                let args = self.parse_pseudo_function(name.as_ref())?;
                self.consume(TokenType::RParen)?;

                Node::new(
                    NodeType::Function {
                        name: CompactString::from(name.as_ref()),
                        arguments: vec![args],
                    },
                    t.location,
                )
            }
            _ => {
                return Err(CssError::with_location(
                    format!("Unexpected token {t:?}").as_str(),
                    self.tokenizer.current_location(),
                ));
            }
        };

        Ok(Node::new(NodeType::PseudoClassSelector { value: Box::new(value) }, loc))
    }

    /// Whether a pseudo-class or pseudo-element name may stand, given whether it is `known`. The
    /// user-agent sheet is the browser's own and names the `-internal-` pseudos it was written
    /// for; they match nothing here, but it is no reason to drop the rules that hold them.
    fn pseudo_name_is_valid(&self, known: bool) -> bool {
        known || self.origin == CssOrigin::UserAgent
    }

    /// Parses a selector, commas included: `a, b` comes back as one node with a comma in it.
    pub fn parse_selector(&mut self) -> CssResult<Node> {
        self.parse_selector_until(false)
    }

    /// Parses one complex selector, stopping before a comma, for lists that take their
    /// arguments one at a time.
    pub(crate) fn parse_complex_selector(&mut self) -> CssResult<Node> {
        self.parse_selector_until(true)
    }

    fn parse_selector_until(&mut self, stop_at_comma: bool) -> CssResult<Node> {
        log::trace!("parse_selector");

        let loc = self.tokenizer.current_location();
        log::trace!("loc: {loc:?}");

        let mut children: Vec<Node> = vec![];

        // When true, we have encountered a space which means we need to emit a descendant combinator
        // if a compound follows it. Whitespace at the start, at the end, or next to a comma or
        // another combinator is not one.
        let mut space = false;
        let mut whitespace_location = loc;

        let mut skip_space = false;

        while !self.tokenizer.eof() {
            let t = self.consume_any()?;
            if t.is_comment() {
                continue;
            }

            if skip_space {
                if t.is_whitespace() {
                    continue;
                }
                skip_space = false;
            }

            if t.is_whitespace() {
                // on whitespace for selector
                whitespace_location = t.location;
                space = true;
                continue;
            }

            let child = match t.token_type {
                TokenType::LBracket => {
                    self.tokenizer.reconsume(t);
                    self.parse_attribute_selector()?
                }
                TokenType::IdHash(value) => Node::new(NodeType::IdSelector { value }, t.location),
                // `#1a` is a hash, but not one an identifier could be, so it is no ID selector.
                TokenType::Hash(value) => {
                    return Err(CssError::with_location(
                        format!("#{value} is not a valid ID selector").as_str(),
                        t.location,
                    ));
                }
                TokenType::Colon => {
                    if self.tokenizer.lookahead(0).token_type == TokenType::Colon {
                        self.tokenizer.reconsume(t);
                        self.parse_pseudo_element_selector()?
                    } else {
                        self.tokenizer.reconsume(t);
                        self.parse_pseudo_selector()?
                    }
                }
                // `svg|rect`: the identifier is a namespace prefix.
                TokenType::Ident(_) if self.tokenizer.lookahead(0).token_type == TokenType::Delim('|') => {
                    self.tokenizer.reconsume(t);
                    self.parse_type_selector()?
                }
                TokenType::Ident(value) => Node::new(NodeType::Ident { value }, t.location),

                TokenType::Number(value, kind) => Node::new(NodeType::Number { value, kind }, t.location),

                TokenType::Percentage(value) => Node::new(NodeType::Percentage { value }, t.location),

                TokenType::Dimension { value, unit } => Node::new(NodeType::Dimension { value, unit }, t.location),

                TokenType::Delim('+' | '>' | '~' | '/') => {
                    // Dont add descendant combinator since we are now adding another one
                    space = false;

                    self.tokenizer.reconsume(t);
                    self.parse_combinator()?
                }

                TokenType::Delim('.') => {
                    self.tokenizer.reconsume(t);
                    self.parse_class_selector()?
                }
                TokenType::Delim('|' | '*') => {
                    self.tokenizer.reconsume(t);
                    self.parse_type_selector()?
                }
                TokenType::Delim('#') => {
                    self.tokenizer.reconsume(t);
                    self.parse_id_selector()?
                }
                TokenType::Delim('&') => {
                    self.tokenizer.reconsume(t);
                    self.parse_nesting_selector()?
                }
                TokenType::Comma if stop_at_comma => {
                    self.tokenizer.reconsume(t);
                    break;
                }
                TokenType::Comma => {
                    space = false;
                    skip_space = true;

                    Node::new(NodeType::Comma, t.location)
                }
                _ => {
                    self.tokenizer.reconsume(t);
                    break;
                }
            };

            let follows_compound = children
                .last()
                .is_some_and(|last| !matches!(last.node_type, NodeType::Comma | NodeType::Combinator { .. }));
            if space && follows_compound {
                // Detected a space previously, so we need to emit a descendant combinator
                let node = Node::new(
                    NodeType::Combinator {
                        value: CompactString::const_new(" "),
                    },
                    whitespace_location,
                );
                // insert before the last added node
                children.push(node);
            }
            space = false;

            children.push(child);
        }

        Ok(Node::new(NodeType::Selector { children }, loc))
    }
}
