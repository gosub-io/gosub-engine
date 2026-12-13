use crate::node::{Node, NodeType};
use crate::parser::block::BlockParseMode;
use crate::tokenizer::TokenType;
use crate::Css3;
use gosub_shared::errors::CssResult;

impl Css3<'_> {
    // Either the rule parsing succeeds as a whole, or not. When not a valid rule is found, we
    // return None if the config.ignore_errors is set to true, otherwise this will return an Err
    // and is handled by the caller
    pub fn parse_rule(&mut self) -> CssResult<Option<Node>> {
        log::trace!("parse_rule");

        match self.parse_rule_internal() {
            Ok(rule_node) => Ok(Some(rule_node)),
            Err(err) if self.config.ignore_errors => {
                self.recover_from_rule_error();
                log::warn!("Ignoring error in parse_rule: {err:?}");
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    fn parse_rule_internal(&mut self) -> CssResult<Node> {
        let loc = self.tokenizer.current_location();

        // A selector the parser refuses drops its rule like one the converter refuses, and is
        // reported the same way.
        let prelude = self.parse_selector_list().inspect_err(|err| {
            if self.config.ignore_errors {
                self.note_skipped(gosub_interface::css3::CssDroppedKind::InvalidSelector, err);
            }
        })?;

        self.consume(TokenType::LCurly)?;
        self.consume_whitespace_comments();

        let block = self.parse_block(BlockParseMode::StyleBlock)?;

        self.consume(TokenType::RCurly)?;

        Ok(Node::new(
            NodeType::Rule {
                prelude: Some(Box::new(prelude)),
                block: Some(Box::new(block)),
            },
            loc,
        ))
    }
}

#[cfg(test)]
mod tests {
    use crate::walker::Walker;
    use crate::{CssOrigin, ParserConfig};
    use gosub_shared::byte_stream::{ByteStream, Encoding};

    macro_rules! test {
        ($func:ident, $input:expr, $expected:expr) => {
            let mut stream = ByteStream::from_str($input, Encoding::UTF8);

            let mut parser = crate::Css3::new(&mut stream, ParserConfig::default(), CssOrigin::User, "");
            let result = parser.$func().unwrap().unwrap();

            let w = Walker::new(&result);
            assert_eq!(w.walk_to_string(), $expected);
        };
    }

    #[test]
    fn test_parse_rule() {
        test!(parse_rule, "body { color: red }", "[Rule]\n  [SelectorList (1)]\n    [Selector]\n      [Ident] body\n  [Block]\n    [Declaration] property: color important: false\n      [Ident] red\n");
        test!(
            parse_rule,
            "body { }",
            "[Rule]\n  [SelectorList (1)]\n    [Selector]\n      [Ident] body\n  [Block]\n"
        );
    }
}
