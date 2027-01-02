//! The `CSS` namespace (CSSOM 8.1, css-conditional-3 7.1): `CSS.supports()` and `CSS.escape()`.
//!
//! `CSS.supports` asks what an `@supports` rule asks, and gets the same answer:
//! [`gosub_css3::supports`] decides both. The two-argument form also asks that the value is one
//! declaration's, as `element.style` does.

use gosub_css3::supports::{supports_declaration, SupportsCondition};
use gosub_js::{Args, ErrorKind, JsResult, PropertyFlags, Runtime, Scope};

use crate::window::shim;

/// Puts `CSS` on `global`.
pub(crate) fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    let namespace = s.new_object()?;
    let supports = s.new_function("supports", 1, supports::<R>)?;
    s.define(namespace, "supports", supports.into(), PropertyFlags::DEFAULT)?;
    let escape = s.new_function("escape", 1, escape::<R>)?;
    s.define(namespace, "escape", escape.into(), PropertyFlags::DEFAULT)?;
    shim::<R>(s, TO_STRING_TAG, &[namespace.into()])?;
    // a namespace object is writable, not enumerable and configurable on the global (WebIDL 3.13)
    s.define(global, "CSS", namespace.into(), crate::INTERFACE)
}

/// `gosub_js` has no symbol keys, so `@@toStringTag` is defined by a script.
const TO_STRING_TAG: &str = "(function (css) {
    Object.defineProperty(css, Symbol.toStringTag, { value: 'CSS', configurable: true });
})";

/// `CSS.supports(property, value)`, or `CSS.supports(conditionText)` with one argument: a
/// condition as written after `@supports`, such as `(display: grid)`, or one declaration
/// without its brackets (`display: grid`). The two-argument form is not spliced into a
/// condition, so a `)` in the value cannot close a bracket.
fn supports<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    if args.is_empty() {
        return Err(s.throw_error(ErrorKind::TypeError, "CSS.supports: 1 argument required"));
    }
    let first = s.to_string(args.get(0))?;
    let supported = if args.len() >= 2 {
        let value = s.to_string(args.get(1))?;
        supports_property(&first, &value)
    } else {
        // text that is no condition is false, not read as far as it goes
        let matches = |text: &str| SupportsCondition::parse_condition_text(text).is_some_and(|c| c.matches());
        matches(&first) || matches(&format!("({first})"))
    };
    Ok(s.boolean(supported))
}

/// Whether `value` is a value of `property` (css-conditional-3 7.1): the name matched without
/// regard to ASCII case, a custom property's case as written. A value that is not exactly one
/// declaration's (`1px; color: red`, `1px !important`) is not one.
fn supports_property(property: &str, value: &str) -> bool {
    // any name after `--` is a custom property's (`--a:b` too), so the value is parsed under
    // one that reads back as written
    if property.starts_with("--") {
        return value.trim().is_empty() || crate::style::parse_value("--x", value).is_some();
    }
    let property = crate::style::property_name(property);
    crate::style::parse_value(&property, value).is_some() && supports_declaration(&property, value)
}

/// `CSS.escape(ident)`: `ident` serialized as a CSS identifier (CSSOM 2.1).
fn escape<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    if args.is_empty() {
        return Err(s.throw_error(ErrorKind::TypeError, "CSS.escape: 1 argument required"));
    }
    let ident = s.to_string(args.get(0))?;
    Ok(s.string(&serialize_identifier(&ident))?.into())
}

/// "Serialize an identifier" (CSSOM 2.1).
fn serialize_identifier(ident: &str) -> String {
    let mut out = String::with_capacity(ident.len());
    let only_dash = ident == "-";
    let starts_with_dash = ident.starts_with('-');
    for (index, c) in ident.chars().enumerate() {
        match c {
            '\0' => out.push('\u{FFFD}'),
            '\u{1}'..='\u{1f}' | '\u{7f}' => out.push_str(&format!("\\{:x} ", c as u32)),
            // a digit that would start a number
            '0'..='9' if index == 0 || (index == 1 && starts_with_dash) => {
                out.push_str(&format!("\\{:x} ", c as u32));
            }
            '-' if only_dash => out.push_str("\\-"),
            c if c >= '\u{80}' || c == '-' || c == '_' || c.is_ascii_alphanumeric() => out.push(c),
            c => {
                out.push('\\');
                out.push(c);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::serialize_identifier;

    #[test]
    fn an_identifier_escapes_what_would_not_read_back_as_one() {
        assert_eq!(serialize_identifier("a-b_c"), "a-b_c");
        assert_eq!(serialize_identifier("1a"), "\\31 a");
        assert_eq!(serialize_identifier("-1a"), "-\\31 a");
        assert_eq!(serialize_identifier("-"), "\\-");
        assert_eq!(serialize_identifier("--"), "--");
        assert_eq!(serialize_identifier("a b#c"), "a\\ b\\#c");
        assert_eq!(serialize_identifier("\0\u{7f}\u{1}"), "\u{FFFD}\\7f \\1 ");
        assert_eq!(serialize_identifier("\u{e9}"), "\u{e9}");
    }
}
