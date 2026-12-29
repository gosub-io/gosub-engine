use crate::node::{Node, NodeType};
use crate::tokenizer::TokenType;
use crate::Css3;
use compact_str::CompactString;
use cow_utils::CowUtils;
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

        let value = self.consume_any_ident()?;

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
        let mut value = CompactString::default();

        if self.tokenizer.lookahead(0).token_type == TokenType::Delim('|') {
            self.tokenizer.consume();
            value.push('|');
            value.push_str(self.parse_type_selector_ident_or_asterisk()?.as_str());
        } else {
            value.push_str(self.parse_type_selector_ident_or_asterisk()?.as_str());

            if self.tokenizer.lookahead(0).token_type == TokenType::Delim('|') {
                self.tokenizer.consume();
                value.push('|');
                value.push_str(self.parse_type_selector_ident_or_asterisk()?.as_str());
            }
        }

        let (namespace, ident) = match value.split_once('|') {
            Some((namespace, ident)) => (Some(namespace.into()), ident.into()),
            None => (None, value),
        };

        Ok(Node::new(
            NodeType::TypeSelector {
                namespace,
                value: ident,
            },
            loc,
        ))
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

        let t = self.tokenizer.lookahead(0);
        if t.token_type != TokenType::RBracket {
            if !t.is_ident() {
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
            }

            self.consume_whitespace_comments();

            let t = self.tokenizer.lookahead(0);
            if t.is_ident() {
                flags = self.consume_any_ident()?;
                self.consume_whitespace_comments();
            }
        }

        // The space after it is left for the caller: it is a descendant combinator.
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
            TokenType::Ident(value) => value,
            TokenType::Function(name) => {
                // Functional pseudo-element, e.g. `::part(foo)`, `::slotted(span)`,
                // `::highlight(name)`. Parse and consume the arguments so the stream advances
                // past the `)`.
                let lower = name.cow_to_lowercase();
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
            TokenType::Ident(value) => Node::new(NodeType::Ident { value }, t.location),
            TokenType::Function(name) => {
                let name = name.cow_to_lowercase();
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

        let mut children = vec![];

        // When true, we have encountered a space which means we need to emit a descendant combinator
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
                TokenType::Hash(value) => Node::new(NodeType::IdSelector { value }, t.location),
                TokenType::Colon => {
                    if self.tokenizer.lookahead(0).token_type == TokenType::Colon {
                        self.tokenizer.reconsume(t);
                        self.parse_pseudo_element_selector()?
                    } else {
                        self.tokenizer.reconsume(t);
                        self.parse_pseudo_selector()?
                    }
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
                    // Nor is the space on either side of a comma a descendant combinator.
                    space = false;
                    skip_space = true;

                    Node::new(NodeType::Comma, t.location)
                }
                _ => {
                    self.tokenizer.reconsume(t);
                    break;
                }
            };

            if space {
                // Detected a space previously, so we need to emit a descendant combinator
                let node = Node::new(
                    NodeType::Combinator {
                        value: CompactString::const_new(" "),
                    },
                    whitespace_location,
                );
                // insert before the last added node
                children.push(node);
                space = false;
            }

            children.push(child);
        }

        Ok(Node::new(NodeType::Selector { children }, loc))
    }
}
