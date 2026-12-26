//! A fetched stylesheet before it is CSS: whether its `Content-Type` says it is one, and the
//! text its bytes are.

use crate::byte_stream::Encoding;

/// The whitespace HTTP allows around the parts of a header value.
const HTTP_WHITESPACE: [char; 4] = [' ', '\t', '\r', '\n'];

/// Whether a `Content-Type` is `text/css`, whatever its case and parameters.
#[must_use]
pub fn is_css_content_type(content_type: &str) -> bool {
    let essence = content_type.split(';').next().unwrap_or_default();
    essence.trim_matches(HTTP_WHITESPACE).eq_ignore_ascii_case("text/css")
}

/// The text of a stylesheet (css-syntax-3 §3.2, "The input byte stream").
///
/// A byte order mark says how `bytes` are encoded. Without one it is the `charset` of
/// `content_type`, then the `@charset` the sheet starts with, then `environment`, the encoding
/// of the document that refers to the sheet. What does not decode becomes U+FFFD.
#[must_use]
pub fn decode_stylesheet(bytes: &[u8], content_type: Option<&str>, environment: Encoding) -> String {
    let fallback = content_type
        .and_then(charset_parameter)
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .or_else(|| declared_encoding(bytes))
        .unwrap_or(match environment {
            // The Encoding Standard has no Latin-1 of its own: its labels name windows-1252.
            Encoding::Latin1 => encoding_rs::WINDOWS_1252,
            Encoding::UTF16LE => encoding_rs::UTF_16LE,
            Encoding::UTF16BE => encoding_rs::UTF_16BE,
            Encoding::UTF8 | Encoding::Unknown => encoding_rs::UTF_8,
        });
    // Looks for the byte order mark first, and takes it out.
    fallback.decode(bytes).0.into_owned()
}

/// The first `charset` parameter of a `Content-Type` that has a value, read as the MIME
/// Sniffing Standard's "parse a MIME type" does.
fn charset_parameter(content_type: &str) -> Option<String> {
    let (_, mut rest) = content_type.split_once(';')?;
    loop {
        rest = rest.trim_start_matches(HTTP_WHITESPACE);
        let end = rest.find([';', '='])?;
        let (name, after) = (&rest[..end], &rest[end + 1..]);
        if rest[end..].starts_with(';') {
            rest = after;
            continue;
        }

        let mut value = String::new();
        if let Some(quoted) = after.strip_prefix('"') {
            let mut chars = quoted.chars();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' => value.push(chars.next().unwrap_or('\\')),
                    c => value.push(c),
                }
            }
            rest = chars.as_str().split_once(';').map_or("", |(_, next)| next);
        } else {
            let (plain, next) = after.split_once(';').unwrap_or((after, ""));
            value.push_str(plain.trim_end_matches(HTTP_WHITESPACE));
            rest = next;
        }
        if name.eq_ignore_ascii_case("charset") && !value.is_empty() {
            return Some(value);
        }
    }
}

/// The encoding an `@charset "…";` at the very start names. These exact bytes only: it is not
/// a rule, and spelled in any other way it declares nothing.
fn declared_encoding(bytes: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    let head = &bytes[..bytes.len().min(1024)];
    let rest = head.strip_prefix(b"@charset \"")?;
    let end = rest.iter().position(|&b| b == b'"')?;
    let label = &rest[..end];
    if !label.is_ascii() || rest.get(end + 1) != Some(&b';') {
        return None;
    }
    let encoding = encoding_rs::Encoding::for_label(label)?;
    // Read as ASCII, so it is not the UTF-16 it says it is.
    if encoding == encoding_rs::UTF_16BE || encoding == encoding_rs::UTF_16LE {
        return Some(encoding_rs::UTF_8);
    }
    Some(encoding)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_content_type_of_a_stylesheet() {
        for css in [
            "text/css",
            "TEXT/css",
            " text/css ",
            "text/css;charset=x",
            "text/css ; a=b",
        ] {
            assert!(is_css_content_type(css), "{css:?}");
        }
        for other in [
            "",
            ";",
            "text/plain",
            "text/css-like",
            "text/cs",
            "x text/css",
            "text/plain;text/css",
        ] {
            assert!(!is_css_content_type(other), "{other:?}");
        }
    }

    #[test]
    fn the_charset_of_a_content_type() {
        let charset = |s| charset_parameter(s);
        for s in [
            "text/css; charset=koi8-r",
            "text/css;CHARSET=koi8-r ; a=b",
            "text/css; a=b;; charset=\"koi8-r\"",
            "text/css; a=\"; charset=utf-8\"; charset=koi8-r",
            "text/css; charset=\"ko\\i8-r\" junk; charset=utf-8",
            "text/css; charset; charset=; charset=koi8-r",
            "text/css; charset=\"koi8-r",
        ] {
            assert_eq!(charset(s).as_deref(), Some("koi8-r"), "{s}");
        }
        for s in [
            "",
            "text/css",
            "text/css;",
            "text/css; charset",
            "text/css; xcharset=a",
            "charset=a",
        ] {
            assert_eq!(charset(s), None, "{s}");
        }
    }

    /// The sheets of web-platform-tests `css/css-syntax/charset`, byte for byte, with what
    /// their selector has to read as there. `C8 20` is `И` in windows-1251, `Č` in
    /// windows-1250, `Θ` in windows-1253 and no character in UTF-8.
    #[test]
    fn the_wpt_charset_sheets() {
        const RULE: &[u8] = b"#\xC8 { visibility:hidden }";
        let with = |head: &[u8]| [head, RULE].concat();
        let utf16 = |s: &str, unit: fn(u16) -> [u8; 2]| s.encode_utf16().flat_map(unit).collect::<Vec<u8>>();
        let foo = "#foo { visibility:hidden }";
        // The encoding of the page. The parser does not know windows-1251, so where those
        // tests go by the page's encoding, this goes by Latin-1.
        let page = Encoding::Latin1;
        let (cyrillic, caron, from_page, bad) = ("#\u{418} ", "#\u{10C} ", "#\u{C8} ", "#\u{FFFD} ");

        for (name, bytes, content_type, page, selector) in [
            ("no-decl", with(b""), "text/css", page, from_page),
            ("no-decl, UTF-8 page", with(b""), "text/css", Encoding::UTF8, bad),
            (
                "at-charset-windows-1250",
                with(b"@charset \"windows-1250\";\n"),
                "text/css",
                page,
                caron,
            ),
            (
                "at-charset-bogus",
                with(b"@charset \"bogus\";\n"),
                "text/css",
                page,
                from_page,
            ),
            (
                "at-charset-utf16",
                with(b"@charset \"utf-16\";\n"),
                "text/css",
                page,
                bad,
            ),
            (
                "at-charset-utf16be",
                with(b"@charset \"utf-16be\";\n"),
                "text/css",
                page,
                bad,
            ),
            ("http-bogus", with(b""), "text/css; charset=bogus", page, from_page),
            (
                "http-bogus-at-charset-windows-1250",
                with(b"@charset \"windows-1250\";\n"),
                "text/css; charset=bogus",
                page,
                caron,
            ),
            (
                "http-windows-1250-at-charset-windows-1253",
                with(b"@charset \"windows-1253\";\n"),
                "text/css; charset=windows-1250",
                page,
                caron,
            ),
            (
                "http-windows-1251",
                with(b""),
                "text/css; charset=windows-1251",
                page,
                cyrillic,
            ),
            ("utf8-bom", with(b"\xEF\xBB\xBF"), "text/css", page, bad),
            (
                "utf8-bom-http-windows-1251",
                with(b"\xEF\xBB\xBF"),
                "text/css; charset=windows-1251",
                page,
                bad,
            ),
            (
                "bomless-utf16",
                utf16(foo, u16::to_le_bytes),
                "text/css",
                Encoding::UTF16LE,
                "#foo ",
            ),
            (
                "bomless-utf16be",
                utf16(foo, u16::to_be_bytes),
                "text/css",
                Encoding::UTF16BE,
                "#foo ",
            ),
        ] {
            let text = decode_stylesheet(&bytes, Some(content_type), page);
            assert!(text.contains(selector), "{name}: {text:?}");
        }

        // An @charset in UTF-16 is not one: those bytes are not the ones looked for.
        let mut sheet = utf16("@charset \"windows-1250\";", u16::to_le_bytes);
        sheet.extend(with(b"\nx{}\n"));
        assert!(decode_stylesheet(&sheet, Some("text/css"), page).contains(from_page));
    }

    #[test]
    fn a_byte_order_mark_goes_before_everything_and_is_taken_out() {
        for (bom, unit) in [
            ([0xFF, 0xFE], u16::to_le_bytes as fn(u16) -> [u8; 2]),
            ([0xFE, 0xFF], u16::to_be_bytes),
        ] {
            let mut sheet = bom.to_vec();
            sheet.extend("a{content:'é'}".encode_utf16().flat_map(unit));
            let text = decode_stylesheet(&sheet, Some("text/css; charset=windows-1252"), Encoding::Latin1);
            assert_eq!(text, "a{content:'é'}");
        }
        assert_eq!(decode_stylesheet("\u{FEFF}é".as_bytes(), None, Encoding::Latin1), "é");
    }

    /// Only the exact bytes `@charset "…";`, within the first 1024, declare an encoding.
    #[test]
    fn a_charset_written_in_any_other_way_declares_nothing() {
        let long = format!("@charset \"{}windows-1252\";", " ".repeat(1024));
        for head in [
            "@charset 'windows-1252';",
            "@charset  \"windows-1252\";",
            "@CHARSET \"windows-1252\";",
            "@charset \"windows-1252\" ;",
            " @charset \"windows-1252\";",
            "@charset \"windows-1252",
            long.as_str(),
        ] {
            let sheet = [head.as_bytes(), b"\xE9"].concat();
            assert!(
                decode_stylesheet(&sheet, None, Encoding::UTF8).ends_with('\u{FFFD}'),
                "{head}"
            );
        }
        let sheet = b"@charset \"windows-1252\";\xE9";
        assert!(decode_stylesheet(sheet, None, Encoding::UTF8).ends_with('é'));
    }
}
