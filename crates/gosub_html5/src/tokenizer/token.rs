use crate::tokenizer::CHAR_NUL;
use gosub_shared::attributes::Attributes;
use gosub_shared::byte_stream::Location;

/// The character at byte `index` of a text token's text is at `location` in the source.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceMark {
    pub index: usize,
    pub location: Location,
}

/// The different token structures that can be emitted by the tokenizer
#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    DocType {
        name: Option<String>,
        force_quirks: bool,
        pub_identifier: Option<String>,
        sys_identifier: Option<String>,
        location: Location,
    },
    StartTag {
        name: String,
        is_self_closing: bool,
        attributes: Attributes,
        location: Location,
    },
    EndTag {
        name: String,
        location: Location,
    },
    Comment {
        comment: String,
        location: Location,
    },
    Text {
        text: String,
        location: Location,
        /// Where counting through `text` from `location` stops giving the source location:
        /// after a character reference, CDATA markup, a dropped `</>` or a NUL replaced by
        /// U+FFFD. Empty when the text matches its source. In script data escaped states a
        /// replaced NUL is marked only once the tokenizer is back in script data; until then
        /// only the offset is off, as U+FFFD is one column.
        marks: Vec<SourceMark>,
    },
    Eof {
        location: Location,
    },
}

impl Token {
    /// Returns true when there is a mixture of white and non-white and \0 characters in the token
    pub(crate) fn is_mixed(&self) -> bool {
        if let Token::Text { text: value, .. } = self {
            // One pass over the bytes, stopping at the second kind found. Whitespace and \0
            // are ASCII; every byte of a non-ASCII character is "other", like the character.
            let (mut white, mut null, mut other) = (false, false, false);
            for &b in value.as_bytes() {
                match b {
                    b'\t' | b'\n' | 0x0C | b'\r' | b' ' => white = true,
                    0 => null = true,
                    _ => other = true,
                }
                if u8::from(white) + u8::from(null) + u8::from(other) > 1 {
                    return true;
                }
            }
            false
        } else {
            false
        }
    }

    /// Returns true when there is a mixture of \0 and non-\0 characters in the token
    pub(crate) fn is_mixed_null(&self) -> bool {
        if let Token::Text { text: value, .. } = self {
            let bytes = value.as_bytes();
            bytes.contains(&0) && bytes.iter().any(|&b| b != 0)
        } else {
            false
        }
    }

    #[must_use]
    pub fn get_location(&self) -> Location {
        match self {
            Token::DocType { location, .. } => *location,
            Token::StartTag { location, .. } => *location,
            Token::EndTag { location, .. } => *location,
            Token::Comment { location, .. } => *location,
            Token::Text { location, .. } => *location,
            Token::Eof { location, .. } => *location,
        }
    }

    pub fn set_location(&mut self, location: Location) {
        match self {
            Token::DocType { location: loc, .. } => loc.clone_from(&location),
            Token::StartTag { location: loc, .. } => loc.clone_from(&location),
            Token::EndTag { location: loc, .. } => loc.clone_from(&location),
            Token::Comment { location: loc, .. } => loc.clone_from(&location),
            Token::Text { location: loc, .. } => loc.clone_from(&location),
            Token::Eof { location: loc, .. } => loc.clone_from(&location),
        }
    }

    /// Returns true when any of the characters in the token are null
    #[must_use]
    pub fn is_null(&self) -> bool {
        if let Token::Text { text: value, .. } = self {
            value.as_bytes().contains(&(CHAR_NUL as u8))
        } else {
            false
        }
    }

    /// Returns true when the token is an EOF token
    #[must_use]
    pub fn is_eof(&self) -> bool {
        matches!(self, Token::Eof { .. })
    }

    /// Returns true if the text token is empty or only contains whitespace
    #[must_use]
    pub fn is_empty_or_white(&self) -> bool {
        if let Token::Text { text: value, .. } = self {
            value.bytes().all(|b| b.is_ascii_whitespace())
        } else {
            false
        }
    }

    pub(crate) fn is_start_tag(&self, wanted_name: &str) -> bool {
        if let Token::StartTag { name, .. } = self {
            name == wanted_name
        } else {
            false
        }
    }

    pub(crate) fn is_any_start_tag(&self) -> bool {
        matches!(self, Token::StartTag { .. })
    }

    pub(crate) fn is_text_token(&self) -> bool {
        matches!(self, Token::Text { .. })
    }
}

// Each token can be displayed as a string
impl std::fmt::Display for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Token::DocType {
                name,
                pub_identifier,
                sys_identifier,
                ..
            } => {
                let mut result = format!("<!DOCTYPE {}", name.clone().unwrap_or_default());
                if let Some(pub_id) = pub_identifier {
                    result.push_str(&format!(r#" PUBLIC "{pub_id}""#));
                }
                if let Some(sys_id) = sys_identifier {
                    result.push_str(&format!(r#" SYSTEM "{sys_id}""#));
                }
                result.push_str(" />");
                write!(f, "{result}")
            }
            Token::Comment { comment: value, .. } => write!(f, "<!-- {value} -->"),
            Token::Text { text: value, .. } => write!(f, "{value}"),
            Token::StartTag {
                name,
                is_self_closing,
                attributes,
                ..
            } => {
                let mut result = format!("<{name}");
                for (key, value) in attributes {
                    result.push_str(&format!(r#" {key}="{value}""#));
                }
                if *is_self_closing {
                    result.push_str(" /");
                }
                result.push('>');
                write!(f, "{result}")
            }
            Token::EndTag { name, .. } => write!(f, "</{name}>"),
            Token::Eof { .. } => write!(f, "EOF"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_mixed() {
        let token = Token::Text {
            text: "foo\0".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        assert!(token.is_mixed());
        let token = Token::Text {
            text: "foo ".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        assert!(token.is_mixed());
        let token = Token::Text {
            text: "foo".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        assert!(!token.is_mixed());
        let token = Token::Eof {
            location: Location::default(),
        };
        assert!(!token.is_mixed());
    }

    #[test]
    fn test_is_mixed_null() {
        let token = Token::Text {
            text: "foo\0".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        assert!(token.is_mixed_null());
        let token = Token::Text {
            text: "foo".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        assert!(!token.is_mixed_null());
        let token = Token::Text {
            text: "\0".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        assert!(!token.is_mixed_null());
        let token = Token::Eof {
            location: Location::default(),
        };
        assert!(!token.is_mixed_null());
    }

    #[test]
    fn test_text_checks_match_char_definitions() {
        let texts = [
            "",
            "\0",
            "\0\0",
            " \t\n\r\x0C",
            "\r\nx",
            "x\r\n",
            "\u{e9}\u{3000}",
            "\u{a0}\0",
            "\0\u{a0}",
            "a \0",
            "\x0B",
            "abc",
            "  \0",
            "\0  ",
        ];
        for text in texts {
            let token = Token::Text {
                text: text.to_string(),
                location: Location::default(),
                marks: Vec::new(),
            };
            let white = text.chars().any(|ch| ch.is_ascii_whitespace());
            let null = text.contains('\0');
            let other = text.chars().any(|ch| !ch.is_ascii_whitespace() && ch != '\0');
            let kinds = u8::from(white) + u8::from(null) + u8::from(other);

            assert_eq!(token.is_mixed(), kinds > 1, "{text:?}");
            assert_eq!(
                token.is_mixed_null(),
                null && text.chars().any(|ch| ch != '\0'),
                "{text:?}"
            );
            assert_eq!(token.is_null(), null, "{text:?}");
            assert_eq!(
                token.is_empty_or_white(),
                text.chars().all(|ch| ch.is_ascii_whitespace()),
                "{text:?}"
            );
        }
    }

    #[test]
    fn test_get_location() {
        let token = Token::DocType {
            name: None,
            force_quirks: false,
            pub_identifier: None,
            sys_identifier: None,
            location: Location::new(1, 2, 1),
        };
        assert_eq!(token.get_location(), Location::new(1, 2, 1));
        let token = Token::StartTag {
            name: "html".to_string(),
            is_self_closing: false,
            attributes: Attributes::new(),
            location: Location::new(2, 4, 10),
        };
        assert_eq!(token.get_location(), Location::new(2, 4, 10));
        let token = Token::EndTag {
            name: "html".to_string(),
            location: Location::new(3, 6, 17),
        };
        assert_eq!(token.get_location(), Location::new(3, 6, 17));
        let token = Token::Comment {
            comment: "foo".to_string(),
            location: Location::new(4, 3, 11),
        };
        assert_eq!(token.get_location(), Location::new(4, 3, 11));
        let token = Token::Text {
            text: "foo".to_string(),
            location: Location::new(5, 8, 20),
            marks: Vec::new(),
        };
        assert_eq!(token.get_location(), Location::new(5, 8, 20));
        let token = Token::Eof {
            location: Location::new(6, 2, 10),
        };
        assert_eq!(token.get_location(), Location::new(6, 2, 10));
    }

    #[test]
    fn test_set_location() {
        let mut token = Token::DocType {
            name: None,
            force_quirks: false,
            pub_identifier: None,
            sys_identifier: None,
            location: Location::default(),
        };
        token.set_location(Location::new(1, 2, 1));
        assert_eq!(token.get_location(), Location::new(1, 2, 1));
        let mut token = Token::StartTag {
            name: "html".to_string(),
            is_self_closing: false,
            attributes: Attributes::new(),
            location: Location::default(),
        };
        token.set_location(Location::new(2, 4, 10));
        assert_eq!(token.get_location(), Location::new(2, 4, 10));
        let mut token = Token::EndTag {
            name: "html".to_string(),
            location: Location::default(),
        };
        token.set_location(Location::new(3, 6, 17));
        assert_eq!(token.get_location(), Location::new(3, 6, 17));
        let mut token = Token::Comment {
            comment: "foo".to_string(),
            location: Location::default(),
        };
        token.set_location(Location::new(4, 3, 11));
        assert_eq!(token.get_location(), Location::new(4, 3, 11));
        let mut token = Token::Text {
            text: "foo".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        token.set_location(Location::new(5, 8, 20));
        assert_eq!(token.get_location(), Location::new(5, 8, 20));
        let mut token = Token::Eof {
            location: Location::default(),
        };
        token.set_location(Location::new(6, 2, 10));
        assert_eq!(token.get_location(), Location::new(6, 2, 10));
    }

    #[test]
    fn test_token_is_null() {
        let token = Token::Text {
            text: "Hello\0World".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        assert!(token.is_null());
    }

    #[test]
    fn test_token_is_eof() {
        let token = Token::Eof {
            location: Location::default(),
        };
        assert!(token.is_eof());
    }

    #[test]
    fn test_token_is_empty_or_white() {
        let token = Token::Text {
            text: " ".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        assert!(token.is_empty_or_white());
    }

    #[test]
    fn test_token_display() {
        let token = Token::DocType {
            name: Some("html".to_string()),
            force_quirks: false,
            pub_identifier: None,
            sys_identifier: None,
            location: Location::default(),
        };
        assert_eq!(format!("{token}"), "<!DOCTYPE html />");

        let token = Token::DocType {
            name: Some("html".to_string()),
            force_quirks: false,
            pub_identifier: Some("foo".to_string()),
            sys_identifier: Some("bar".to_string()),
            location: Location::default(),
        };
        assert_eq!(format!("{token}"), r#"<!DOCTYPE html PUBLIC "foo" SYSTEM "bar" />"#);
    }

    #[test]
    fn test_token_display_comment() {
        let token = Token::Comment {
            comment: "Hello World".to_string(),
            location: Location::default(),
        };
        assert_eq!(format!("{token}"), "<!-- Hello World -->");
    }

    #[test]
    fn test_token_display_comment_with_html() {
        let token = Token::Comment {
            comment: "<p>Hello world</p>".to_string(),
            location: Location::default(),
        };
        assert_eq!(format!("{token}"), "<!-- <p>Hello world</p> -->");
    }

    #[test]
    fn test_token_display_text() {
        let token = Token::Text {
            text: "Hello World".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        assert_eq!(format!("{token}"), "Hello World");
    }

    #[test]
    fn test_token_display_start_tag() {
        let token = Token::StartTag {
            name: "html".to_string(),
            is_self_closing: false,
            attributes: Attributes::new(),
            location: Location::default(),
        };
        assert_eq!(format!("{token}"), "<html>");

        let mut attributes = Attributes::new();
        attributes.insert("foo".to_string(), "bar".to_string());

        let token = Token::StartTag {
            name: "html".to_string(),
            is_self_closing: false,
            attributes,
            location: Location::default(),
        };
        assert_eq!(format!("{token}"), r#"<html foo="bar">"#);

        let token = Token::StartTag {
            name: "br".to_string(),
            is_self_closing: true,
            attributes: Attributes::new(),
            location: Location::default(),
        };
        assert_eq!(format!("{token}"), "<br />");
    }

    #[test]
    fn test_token_display_end_tag() {
        let token = Token::EndTag {
            name: "html".to_string(),
            location: Location::default(),
        };
        assert_eq!(format!("{token}"), "</html>");
    }

    #[test]
    fn test_token_display_eof() {
        let token = Token::Eof {
            location: Location::default(),
        };
        assert_eq!(format!("{token}"), "EOF");
    }

    #[test]
    fn test_is_start_tag() {
        let token = Token::StartTag {
            name: "div".to_string(),
            is_self_closing: false,
            attributes: Attributes::new(),
            location: Location::default(),
        };
        assert!(token.is_start_tag("div"));
        assert!(!token.is_start_tag("span"));
    }

    #[test]
    fn test_is_any_start_tag() {
        let start_tag = Token::StartTag {
            name: "div".to_string(),
            is_self_closing: false,
            attributes: Attributes::new(),
            location: Location::default(),
        };
        let other_tag = Token::Text {
            text: "TestingText".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        assert!(start_tag.is_any_start_tag());
        assert!(!other_tag.is_any_start_tag());
    }

    #[test]
    fn test_is_text_token() {
        let text_token = Token::Text {
            text: "TestingText".to_string(),
            location: Location::default(),
            marks: Vec::new(),
        };
        let other_token = Token::StartTag {
            name: "div".to_string(),
            is_self_closing: false,
            attributes: Attributes::new(),
            location: Location::default(),
        };
        assert!(text_token.is_text_token());
        assert!(!other_token.is_text_token());
    }
}
