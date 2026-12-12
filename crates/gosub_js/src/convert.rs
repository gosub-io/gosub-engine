//! WebIDL conversions between JS values and Rust.
//!
//! Written once, over [`Scope`]'s ECMAScript operations, so every engine converts the same
//! way. The Rust type says which IDL type is meant:
//!
//! | Rust | WebIDL | from JS |
//! |---|---|---|
//! | `bool` | `boolean` | ToBoolean |
//! | `f64` | `unrestricted double` | ToNumber |
//! | `i32` | `long` | ToNumber, then modulo 2^32 |
//! | `u32` | `unsigned long` | ToNumber, then modulo 2^32 |
//! | `i16`, `u16` | `short`, `unsigned short` | ToNumber, then modulo 2^16 |
//! | `DomString` | `DOMString` | ToString, code units kept |
//! | `String` | `USVString` | ToString, then each lone surrogate becomes U+FFFD |
//! | `Option<T>` | `T?` (nullable) | `null` and `undefined` are `None` |
//! | `Vec<T>` | `sequence<T>` | the iterator protocol, each element as `T` |
//!
//! Conversions from JS can run JS (`valueOf`, `toString`) and so can throw. The `[Clamp]`
//! and `[EnforceRange]` variants and `double` (finite only) are [`clamp`],
//! [`enforce_range`] and [`finite`]. IDL `any` is the value itself, `R::Value<'s>`, with no
//! conversion; it has no `FromJs` (an associated type cannot be an impl's self type).
//!
//! A Rust `String` cannot hold a lone surrogate, so a `DOMString` is a [`DomString`]; a
//! `String` for one would turn `'\uD800'` into U+FFFD.
//!
//! A `Vec<T>` holds the whole sequence. A binding that keeps only part of a long one reads
//! it with [`sequence`] instead.

use crate::error::{ErrorKind, JsResult};
use crate::{DomString, Runtime, Scope, ValueKind, WellKnownSymbol};

/// A Rust value from a JS value, by WebIDL's rules for the IDL type the Rust type stands for.
pub trait FromJs<'s, R: Runtime>: Sized {
    fn from_js(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<Self>;
}

/// A JS value from a Rust value.
pub trait IntoJs<'s, R: Runtime> {
    fn into_js(self, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>>;
}

impl<'s, R: Runtime> FromJs<'s, R> for bool {
    fn from_js(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<Self> {
        Ok(s.to_boolean(value))
    }
}

impl<'s, R: Runtime> FromJs<'s, R> for f64 {
    fn from_js(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<Self> {
        s.to_number(value)
    }
}

/// WebIDL's `USVString` conversion: a lone surrogate becomes U+FFFD.
impl<'s, R: Runtime> FromJs<'s, R> for String {
    fn from_js(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<Self> {
        s.to_string(value)
    }
}

/// WebIDL's `DOMString` conversion: ToString, lone surrogates kept.
impl<'s, R: Runtime> FromJs<'s, R> for DomString {
    fn from_js(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<Self> {
        s.to_dom_string(value)
    }
}

macro_rules! integer_from_js {
    ($($t:ty: $bits:expr, $signed:expr;)*) => {
        $(impl<'s, R: Runtime> FromJs<'s, R> for $t {
            fn from_js(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<Self> {
                let n = s.to_number(value)?;
                // in range: `wrap_integer` returns a value of `$bits` bits
                Ok(wrap_integer(n, $bits, $signed) as $t)
            }
        })*
    };
}

integer_from_js! {
    i32: 32, true;
    u32: 32, false;
    i16: 16, true;
    u16: 16, false;
}

impl<'s, R: Runtime, T: FromJs<'s, R>> FromJs<'s, R> for Option<T> {
    fn from_js(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<Self> {
        match s.kind(value) {
            crate::ValueKind::Null | crate::ValueKind::Undefined => Ok(None),
            _ => T::from_js(s, value).map(Some),
        }
    }
}

/// WebIDL's `sequence<T>`: the iterable's elements, each converted to `T` (WebIDL 3.2.21).
/// A `TypeError` for a value that is no object or has no `Symbol.iterator`.
impl<'s, R: Runtime, T: FromJs<'s, R>> FromJs<'s, R> for Vec<T> {
    fn from_js(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<Self> {
        let (iterator, next) = open::<R>(s, value, "value")?;
        let mut items = Vec::new();
        loop {
            // each step in a scope of its own, so its iterator result is let go of
            let mut done = false;
            let item = s.nested_escape([iterator, next], |s, [iterator, next]| {
                match step::<R>(s, iterator, next)? {
                    Some(item) => Ok(item),
                    None => {
                        done = true;
                        Ok(s.undefined())
                    }
                }
            })?;
            if done {
                return Ok(items);
            }
            items.push(T::from_js(s, item)?);
        }
    }
}

/// Reads `value` as a WebIDL sequence (3.2.21) and gives `each` its elements, in order, each
/// in a scope of its own, so the handles of one step are released before the next. For a
/// binding that keeps only part of a sequence; `each` still sees every element, as the
/// conversion of each one can run JS and throw.
///
/// A `TypeError` "`what` is not a sequence" for a value that is no object or has no
/// `Symbol.iterator`. An error from `each` is passed on, and the iterator is not closed:
/// the spec does not close it either.
pub fn sequence<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: R::Value<'s>,
    what: &str,
    mut each: impl for<'t> FnMut(&mut R::Scope<'t>, R::Value<'t>) -> JsResult<()>,
) -> JsResult<()> {
    let (iterator, next) = open::<R>(s, value, what)?;
    loop {
        let more = s.nested_with([iterator, next], |s, [iterator, next]| {
            match step::<R>(s, iterator, next)? {
                Some(item) => each(s, item).map(|()| true),
                None => Ok(false),
            }
        })?;
        if !more {
            return Ok(());
        }
    }
}

/// The iterator of `value` and its `next` method: sequence conversion steps 1 to 3, then
/// GetIteratorFromMethod.
fn open<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: R::Value<'s>,
    what: &str,
) -> JsResult<(R::Value<'s>, R::Value<'s>)> {
    let not_a_sequence = format!("{what} is not a sequence");
    let Some(object) = s.as_object(value) else {
        return Err(s.throw_error(ErrorKind::TypeError, &not_a_sequence));
    };
    // GetMethod: undefined and null are no method, anything else is called
    let key = s.symbol(WellKnownSymbol::Iterator);
    let method = s.get_key(object, key)?;
    if matches!(s.kind(method), ValueKind::Undefined | ValueKind::Null) {
        return Err(s.throw_error(ErrorKind::TypeError, &not_a_sequence));
    }
    let Some(method) = s.as_function(method) else {
        return Err(s.throw_error(ErrorKind::TypeError, "Symbol.iterator is not a function"));
    };
    let iterator = s.call(method, value, &[])?;
    let Some(object) = s.as_object(iterator) else {
        return Err(s.throw_error(ErrorKind::TypeError, "the iterator is not an object"));
    };
    let next = s.get(object, "next")?;
    Ok((iterator, next))
}

/// IteratorStepValue: the next element, `None` once the iterator is done.
fn step<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    iterator: R::Value<'s>,
    next: R::Value<'s>,
) -> JsResult<Option<R::Value<'s>>> {
    // `next` is not checked when it is read, but when it is called
    let Some(next) = s.as_function(next) else {
        return Err(s.throw_error(ErrorKind::TypeError, "the iterator's next is not a function"));
    };
    let result = s.call(next, iterator, &[])?;
    let Some(result) = s.as_object(result) else {
        return Err(s.throw_error(ErrorKind::TypeError, "the iterator result is not an object"));
    };
    let done = s.get(result, "done")?;
    if s.to_boolean(done) {
        return Ok(None);
    }
    s.get(result, "value").map(Some)
}

/// WebIDL's ConvertToInt for a plain (not `[Clamp]`, not `[EnforceRange]`) integer type of
/// `bits` bits: NaN, infinities and zero are 0, the rest is truncated and taken modulo
/// 2^bits, into the signed range when `signed`.
///
/// `bits` is at most 32. An `f64` does not hold every 64-bit integer, so `long long` needs
/// its own conversion.
pub fn wrap_integer(n: f64, bits: u32, signed: bool) -> f64 {
    debug_assert!(bits <= 32, "wrap_integer is for at most 32 bits");
    if !n.is_finite() || n == 0.0 {
        return 0.0;
    }
    let modulus = 2f64.powi(bits as i32);
    let mut x = n.trunc() % modulus;
    if x < 0.0 {
        x += modulus;
    }
    if signed && x >= modulus / 2.0 {
        x -= modulus;
    }
    // -0 is +0 in IDL integers
    x + 0.0
}

/// `[Clamp]` ConvertToInt: rounds to the nearest integer (ties to even) and clamps to
/// `min..=max`. NaN is 0.
pub fn clamp(n: f64, min: f64, max: f64) -> f64 {
    if n.is_nan() {
        return 0.0;
    }
    n.clamp(min, max).round_ties_even() + 0.0
}

/// `[EnforceRange]` ConvertToInt: a `TypeError` for NaN, infinities and values outside
/// `min..=max` after truncation.
pub fn enforce_range<'s, R: Runtime>(s: &mut R::Scope<'s>, n: f64, min: f64, max: f64) -> JsResult<f64> {
    if !n.is_finite() {
        return Err(s.throw_error(ErrorKind::TypeError, "value is not a finite number"));
    }
    let x = n.trunc() + 0.0;
    if x < min || x > max {
        return Err(s.throw_error(ErrorKind::TypeError, "value is out of range"));
    }
    Ok(x)
}

/// IDL `double`: a `TypeError` for NaN and infinities.
pub fn finite<'s, R: Runtime>(s: &mut R::Scope<'s>, n: f64) -> JsResult<f64> {
    if n.is_finite() {
        Ok(n)
    } else {
        Err(s.throw_error(ErrorKind::TypeError, "value is not a finite number"))
    }
}

impl<'s, R: Runtime> IntoJs<'s, R> for () {
    fn into_js(self, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        Ok(s.undefined())
    }
}

impl<'s, R: Runtime> IntoJs<'s, R> for bool {
    fn into_js(self, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        Ok(s.boolean(self))
    }
}

macro_rules! number_into_js {
    ($($t:ty),*) => {
        $(impl<'s, R: Runtime> IntoJs<'s, R> for $t {
            fn into_js(self, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
                Ok(s.number(f64::from(self)))
            }
        })*
    };
}

number_into_js!(f64, f32, i32, u32, i16, u16, i8, u8);

impl<'s, R: Runtime> IntoJs<'s, R> for &str {
    fn into_js(self, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        Ok(s.string(self)?.into())
    }
}

impl<'s, R: Runtime> IntoJs<'s, R> for String {
    fn into_js(self, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        <&str as IntoJs<'s, R>>::into_js(self.as_str(), s)
    }
}

impl<'s, R: Runtime> IntoJs<'s, R> for &DomString {
    fn into_js(self, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        Ok(s.dom_string(self)?.into())
    }
}

impl<'s, R: Runtime> IntoJs<'s, R> for DomString {
    fn into_js(self, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        <&DomString as IntoJs<'s, R>>::into_js(&self, s)
    }
}

/// `None` is `null`, as for an IDL nullable type.
impl<'s, R: Runtime, T: IntoJs<'s, R>> IntoJs<'s, R> for Option<T> {
    fn into_js(self, s: &mut R::Scope<'s>) -> JsResult<R::Value<'s>> {
        match self {
            Some(value) => value.into_js(s),
            None => Ok(s.null()),
        }
    }
}
