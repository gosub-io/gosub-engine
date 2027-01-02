use cow_utils::CowUtils;
use std::fmt;
use std::slice;

/// Formatting structure
pub struct Formatter;

impl Formatter {
    /// Returns a new formatter
    #[must_use]
    pub fn new() -> Self {
        Self {}
    }

    /// Formats `args` as one text (spec section 2.2). When the first is a string and there are
    /// more, each format specifier in it takes the next argument; the ones left over follow it.
    /// The arguments come as text, `String(value)`, so `%o` and `%O` print that text. A text
    /// the host cut can be taken by a specifier, and its cut mark with it: `%c` prints nothing
    /// for it, `%d` the number of what is left.
    pub fn format(&self, args: &[&dyn fmt::Display], first_is_string: bool) -> String {
        let mut texts = Vec::with_capacity(args.len());
        let mut args = args.iter();
        if first_is_string && args.len() > 1 {
            if let Some(target) = args.next() {
                texts.push(substitute(&target.to_string(), &mut args));
            }
        }
        texts.extend(args.map(ToString::to_string));

        texts.join(" ")
    }
}

/// `target` with each format specifier replaced by the next of `args`, until they run out.
/// The text put in is not searched again: data does not decide the format, as in browsers.
fn substitute(target: &str, args: &mut slice::Iter<'_, &dyn fmt::Display>) -> String {
    let mut s = String::with_capacity(target.len());
    let mut rest = target;

    while let Some(at) = rest.find('%') {
        let specifier = rest[at + 1..].chars().next().filter(|c| "sdifoOc".contains(*c));
        let Some(specifier) = specifier else {
            s.push_str(&rest[..=at]);
            rest = &rest[at + 1..];
            continue;
        };
        let Some(arg) = args.next() else {
            break;
        };

        s.push_str(&rest[..at]);
        let text = arg.to_string();
        match specifier {
            // %parseInt% and %parseFloat% take ToString of the value first, which is the text
            'd' | 'i' => s.push_str(&number_to_string(parse_int(&text))),
            'f' => s.push_str(&number_to_string(parse_float(&text))),
            // CSS, which plain text has no use for
            'c' => {}
            _ => s.push_str(&text),
        }
        rest = &rest[at + 2..];
    }
    s.push_str(rest);

    s
}

/// `parseInt(text, 10)` (ECMA-262 section 21.1.2.13)
fn parse_int(text: &str) -> f64 {
    let (negative, text) = sign(text.trim_start_matches(is_js_whitespace));
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .map_or(text, |end| &text[..end]);
    if digits.is_empty() {
        return f64::NAN;
    }

    let value = digits.parse().unwrap_or(f64::NAN);
    if negative {
        -value
    } else {
        value
    }
}

/// `parseFloat(text)` (ECMA-262 section 21.1.2.12): the longest start of `text` that is a
/// StrDecimalLiteral.
fn parse_float(text: &str) -> f64 {
    let (negative, text) = sign(text.trim_start_matches(is_js_whitespace));
    let bytes = text.as_bytes();
    let digits = |from: usize| bytes.iter().skip(from).take_while(|b| b.is_ascii_digit()).count();

    let value = if text.starts_with("Infinity") {
        f64::INFINITY
    } else {
        let int = digits(0);
        let mut end = int;
        let mut fraction = 0;
        if bytes.get(end) == Some(&b'.') {
            fraction = digits(end + 1);
            end += 1 + fraction;
        }
        if int + fraction == 0 {
            return f64::NAN;
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let mut at = end + 1;
            if matches!(bytes.get(at), Some(b'+' | b'-')) {
                at += 1;
            }
            let exponent = digits(at);
            if exponent > 0 {
                end = at + exponent;
            }
        }
        text[..end].parse().unwrap_or(f64::NAN)
    };

    if negative {
        -value
    } else {
        value
    }
}

/// Whether `text` starts with a minus, and `text` without its sign.
fn sign(text: &str) -> (bool, &str) {
    match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    }
}

/// StrWhiteSpaceChar (ECMA-262 section 7.1.4.1): Rust's whitespace, but U+FEFF is in and
/// U+0085 is out.
fn is_js_whitespace(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

/// `x` as Number::toString writes it (ECMA-262 section 6.1.6.1.20)
fn number_to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".to_owned();
    }
    if x == 0.0 {
        return "0".to_owned();
    }
    if x < 0.0 {
        return format!("-{}", number_to_string(-x));
    }
    if x.is_infinite() {
        return "Infinity".to_owned();
    }

    // `{:e}` gives the shortest digits that read back as `x`
    let exponential = format!("{x:e}");
    let Some((mantissa, exponent)) = exponential.split_once('e') else {
        return x.to_string();
    };
    let Ok(exponent) = exponent.parse::<i32>() else {
        return x.to_string();
    };
    let digits = even_on_a_tie(x, &mantissa.cow_replace('.', ""), exponent);
    let k = digits.len() as i32;
    let n = exponent + 1;

    if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        let (int, fraction) = digits.split_at(n as usize);
        format!("{int}.{fraction}")
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat(-n as usize))
    } else {
        let sign = if n - 1 < 0 { '-' } else { '+' };
        let (first, rest) = digits.split_at(1);
        let dot = if rest.is_empty() { "" } else { "." };
        format!("{first}{dot}{rest}e{sign}{}", (n - 1).abs())
    }
}

/// The shortest `digits` of `x` (`d.ddd` times 10^`exponent`), with the even last digit when `x`
/// lies exactly halfway between two that read back as `x` (ECMA-262 section 6.1.6.1.20, Note 2).
/// `{:e}` rounds such a tie up, so the even one is the lower one.
fn even_on_a_tie(x: f64, digits: &str, exponent: i32) -> String {
    // rounded up from a tie, an even last digit has an odd one below it (9 below a carried 0)
    if digits.bytes().last().is_some_and(|d| d % 2 == 0) {
        return digits.to_owned();
    }
    // 767 digits after the point hold any f64 exactly
    let exact = format!("{x:.767e}");
    let Some((mantissa, exact_exponent)) = exact.split_once('e') else {
        return digits.to_owned();
    };
    let exact = mantissa.cow_replace('.', "");
    let Some((lower, rest)) = exact.split_at_checked(digits.len()) else {
        return digits.to_owned();
    };
    if exact_exponent.parse() != Ok(exponent) {
        return digits.to_owned();
    }

    let tie = rest
        .strip_prefix('5')
        .is_some_and(|zeros| zeros.bytes().all(|b| b == b'0'));
    let even = lower.bytes().last().is_some_and(|d| d % 2 == 0);
    if !tie || !even || lower == digits {
        return digits.to_owned();
    }

    // next to a power of two the lower neighbour is closer, and the lower digits can miss `x`
    let (first, fraction) = lower.split_at(1);
    if format!("{first}.{fraction}e{exponent}").parse() == Ok(x) {
        lower.to_owned()
    } else {
        digits.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(args: &[&dyn fmt::Display]) -> String {
        Formatter::new().format(args, true)
    }

    #[test]
    fn a_specifier_takes_the_next_argument() {
        assert_eq!(format(&[&"%s!", &"x"]), "x!");
        assert_eq!(format(&[&"%d", &4.7]), "4");
        assert_eq!(format(&[&"%i", &"42px"]), "42");
        assert_eq!(format(&[&"%f", &"1.5e3x"]), "1500");
        assert_eq!(format(&[&"%o|%O", &"[object Object]", &"1,2"]), "[object Object]|1,2");
        assert_eq!(format(&[&"\u{e9}%s\u{e9}", &"x"]), "\u{e9}x\u{e9}");
    }

    #[test]
    fn a_css_specifier_takes_its_argument_and_prints_nothing() {
        assert_eq!(format(&[&"a%cb", &"color: red"]), "ab");
        assert_eq!(format(&[&"%ca%s", &"color: red", &"x", &"y"]), "ax y");
    }

    #[test]
    fn arguments_left_over_follow_with_spaces() {
        assert_eq!(format(&[&"%s", &"a", &"b", &3]), "a b 3");
        assert_eq!(format(&[&"no specifier", &"a"]), "no specifier a");
    }

    #[test]
    fn whitespace_at_the_end_is_kept() {
        let f = Formatter::new();
        assert_eq!(format(&[&"%s ", &"a"]), "a ");
        assert_eq!(format(&[&"%s\n", &"x"]), "x\n");
        assert_eq!(format(&[&"a%c ", &"color: red"]), "a ");
        assert_eq!(format(&[&"%s", &"a", &"b  "]), "a b  ");
        assert_eq!(f.format(&[&"a", &"b  "], false), "a b  ");
        assert_eq!(f.format(&[&"a", &""], false), "a ");
    }

    #[test]
    fn specifiers_left_over_stay() {
        assert_eq!(format(&[&"%s %s %d", &"a"]), "a %s %d");
    }

    #[test]
    fn only_a_string_first_is_formatted() {
        let f = Formatter::new();
        assert_eq!(f.format(&[&"%s", &"x"], true), "x");
        assert_eq!(f.format(&[&"%s", &"x"], false), "%s x");
        assert_eq!(f.format(&[&"%s"], true), "%s");
    }

    #[test]
    fn what_is_not_a_specifier_is_copied() {
        assert_eq!(format(&[&"%x %", &"y"]), "%x % y");
        assert_eq!(format(&[&"100%", &"y"]), "100% y");
        // the spec has no %%: the first specifier from the left is %s
        assert_eq!(format(&[&"%%s", &"x"]), "%x");
        assert_eq!(format(&[&"%\u{e9}%s", &"x"]), "%\u{e9}x");
    }

    #[test]
    fn text_put_in_is_not_searched_again() {
        assert_eq!(format(&[&"%s", &"%s", &"x"]), "%s x");
        assert_eq!(format(&[&"%s%d", &"%", &"4"]), "%4");
    }

    #[test]
    fn integers_are_parsed_as_parse_int_does() {
        assert_eq!(parse_int("42"), 42.0);
        assert_eq!(parse_int(" \n\t\u{feff}\u{a0}-12.9"), -12.0);
        assert_eq!(parse_int("+7e3"), 7.0);
        assert_eq!(parse_int("0x10"), 0.0);
        assert!(parse_int("\u{85}1").is_nan());
        assert!(parse_int("abc").is_nan());
        assert!(parse_int("").is_nan());
        assert!(parse_int("-").is_nan());
        assert!(parse_int("Symbol(x)").is_nan());
        assert!(parse_int("-0").is_sign_negative());
        assert_eq!(parse_int(&"9".repeat(400)), f64::INFINITY);
    }

    #[test]
    fn floats_are_parsed_as_parse_float_does() {
        assert_eq!(parse_float("4.7"), 4.7);
        assert_eq!(parse_float(".5"), 0.5);
        assert_eq!(parse_float("5."), 5.0);
        assert_eq!(parse_float("5.e2"), 500.0);
        assert_eq!(parse_float("1e"), 1.0);
        assert_eq!(parse_float("1e+"), 1.0);
        assert_eq!(parse_float("1E-2x"), 0.01);
        assert_eq!(parse_float("  -Infinityx"), f64::NEG_INFINITY);
        assert_eq!(parse_float("1e999"), f64::INFINITY);
        assert!(parse_float(".").is_nan());
        assert!(parse_float(".e1").is_nan());
        assert!(parse_float("infinity").is_nan());
        assert!(parse_float("Symbol(x)").is_nan());
    }

    #[test]
    fn numbers_are_written_as_number_to_string_does() {
        let cases = [
            (4.0, "4"),
            (-0.0, "0"),
            (f64::NAN, "NaN"),
            (f64::NEG_INFINITY, "-Infinity"),
            (0.1 + 0.2, "0.30000000000000004"),
            (123.456, "123.456"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (1.5e21, "1.5e+21"),
            (0.000001, "0.000001"),
            (1e-7, "1e-7"),
            (-1.25e-7, "-1.25e-7"),
            (5e-324, "5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (123_456_789_012_345_680_000.0, "123456789012345680000"),
        ];
        for (x, text) in cases {
            assert_eq!(number_to_string(x), text, "{x:?}");
        }
    }

    #[test]
    fn a_tie_between_two_last_digits_takes_the_even_one() {
        // each double lies exactly halfway between two last digits (the first is ...079.625)
        let cases = [
            ("246126055832079.62", "246126055832079.62"),
            ("-76260901156.76562", "-76260901156.76562"),
            ("1186511275380864.2", "1186511275380864.2"),
            ("26829767983277.312", "26829767983277.312"),
            ("239151396479516.88", "239151396479516.88"),
            // 2^-24: the even `...062` reads back as the double below it
            ("5.9604644775390625e-8", "5.960464477539063e-8"),
        ];
        for (literal, text) in cases {
            assert_eq!(number_to_string(literal.parse().unwrap()), text, "{literal}");
        }
        assert_eq!(format(&[&"%f", &"246126055832079.62"]), "246126055832079.62");
    }
}
