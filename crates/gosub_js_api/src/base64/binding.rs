//! `atob` and `btoa` on the global (HTML 8.3), over [`super::atob`] and [`super::btoa`].

use gosub_js::{Args, DomString, ErrorKind, FromJs, JsResult, PropertyFlags, Runtime, Scope};

use crate::dom_exception::{self, DomException, ErrorName};

/// Puts `atob` and `btoa` on the global.
pub fn install<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    let global = s.global();
    let atob = s.new_function("atob", 1, atob::<R>)?;
    s.define(global, "atob", atob.into(), PropertyFlags::DEFAULT)?;
    let btoa = s.new_function("btoa", 1, btoa::<R>)?;
    s.define(global, "btoa", btoa.into(), PropertyFlags::DEFAULT)
}

/// `atob(data)`: the bytes `data` encodes in base64, as a binary string. Data that is no
/// base64 is an `InvalidCharacterError`.
fn atob<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = argument::<R>(s, args, "atob")?;
    match super::atob(&data.to_string_lossy()) {
        Ok(text) => Ok(s.string(&text)?.into()),
        Err(e) => Err(throw::<R>(s, &e)),
    }
}

/// `btoa(data)`: the base64 of `data`, a binary string. A code point above U+00FF is an
/// `InvalidCharacterError`.
fn btoa<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = argument::<R>(s, args, "btoa")?;
    // a lone surrogate is above U+00FF as U+FFFD too
    match super::btoa(&data.to_string_lossy()) {
        Ok(text) => Ok(s.string(&text)?.into()),
        Err(e) => Err(throw::<R>(s, &e)),
    }
}

fn argument<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, name: &str) -> JsResult<DomString> {
    if args.is_empty() {
        return Err(s.throw_error(
            ErrorKind::TypeError,
            &format!("{name}: 1 argument required, but only 0 present"),
        ));
    }
    <DomString as FromJs<R>>::from_js(s, args.get(0))
}

fn throw<'s, R: Runtime>(s: &mut R::Scope<'s>, e: &DomException) -> gosub_js::Thrown {
    let name = ErrorName::from_name(e.name()).unwrap_or(ErrorName::InvalidCharacterError);
    dom_exception::throw::<R>(s, name, e.message())
}
