use std::pin::Pin;

use crate::convert::{clamp, enforce_range, finite, wrap_integer};
use crate::{
    Caught, Class, Ended, ErrorKind, InitError, JsResult, NativeFn, ProcessOptions, PropertyFlags, RawArgs, Realm,
    RealmOptions, Root, Runtime, Scope, ScriptOrigin, Terminator, Thrown, Traced, Tracer, ValueKind,
};

#[test]
fn wrap_integer_follows_convert_to_int() {
    // NaN, infinities and both zeros are 0
    assert_eq!(wrap_integer(f64::NAN, 32, true), 0.0);
    assert_eq!(wrap_integer(f64::INFINITY, 32, false), 0.0);
    assert_eq!(wrap_integer(f64::NEG_INFINITY, 16, true), 0.0);
    assert!(wrap_integer(-0.0, 32, true).is_sign_positive());
    // truncated toward zero
    assert_eq!(wrap_integer(3.9, 32, true), 3.0);
    assert_eq!(wrap_integer(-3.9, 32, true), -3.0);
    assert!(wrap_integer(-0.5, 32, true).is_sign_positive());
    // modulo 2^bits, into the signed range when signed
    assert_eq!(wrap_integer(-1.0, 32, false), 4_294_967_295.0);
    assert_eq!(wrap_integer(2_147_483_648.0, 32, true), -2_147_483_648.0);
    assert_eq!(wrap_integer(4_294_967_296.0, 32, false), 0.0);
    assert_eq!(wrap_integer(65_535.0, 16, true), -1.0);
    assert_eq!(wrap_integer(65_536.0, 16, false), 0.0);
    assert_eq!(wrap_integer(-32_769.0, 16, true), 32_767.0);
}

#[test]
fn clamp_rounds_ties_to_even() {
    assert_eq!(clamp(f64::NAN, 0.0, 255.0), 0.0);
    assert_eq!(clamp(0.5, 0.0, 255.0), 0.0);
    assert_eq!(clamp(1.5, 0.0, 255.0), 2.0);
    assert_eq!(clamp(2.5, 0.0, 255.0), 2.0);
    assert_eq!(clamp(2.6, 0.0, 255.0), 3.0);
    assert_eq!(clamp(-2.5, -128.0, 127.0), -2.0);
    assert!(clamp(-0.4, -128.0, 127.0).is_sign_positive());
    assert_eq!(clamp(300.0, 0.0, 255.0), 255.0);
    assert_eq!(clamp(f64::NEG_INFINITY, 0.0, 255.0), 0.0);
}

// A runtime with no engine behind it, for the conversions that only throw. It records what
// was thrown; any other call is a bug in the test.
struct Mock;

macro_rules! unused {
    () => {
        panic!("not used by the conversion tests")
    };
}

#[derive(Clone, Copy)]
struct Handle;

#[derive(Clone)]
struct Unused;

#[derive(Default)]
struct MockScope {
    thrown: Vec<ErrorKind>,
}

impl Runtime for Mock {
    type Value<'s> = Handle;
    type Object<'s> = Handle;
    type Function<'s> = Handle;
    type String<'s> = Handle;
    type Promise<'s> = Handle;
    type Resolver<'s> = Handle;
    type Args<'s> = Unused;
    type Scope<'s> = MockScope;
    type Realm = Unused;
    type Terminator = Unused;
    type Slot = ();
    type RootSlot = ();
    type Tracer<'t> = Unused;

    fn init(_: &ProcessOptions) -> bool {
        unused!()
    }
}

impl<'s> RawArgs<'s, Mock> for Unused {
    fn this(&self) -> Handle {
        unused!()
    }
    fn count(&self) -> usize {
        unused!()
    }
    fn get(&self, _: usize) -> Handle {
        unused!()
    }
    fn new_target(&self) -> Option<Handle> {
        unused!()
    }
}

impl Realm<Mock> for Unused {
    fn new(_: &RealmOptions) -> Result<Self, InitError> {
        unused!()
    }
    fn enter<T>(&mut self, _: impl FnOnce(&mut MockScope) -> T) -> T {
        unused!()
    }
    fn terminator(&self) -> Unused {
        unused!()
    }
    fn forget_termination(&mut self) {
        unused!()
    }
}

impl Terminator for Unused {
    fn terminate(&self) -> bool {
        unused!()
    }
}

impl Tracer<Mock> for Unused {
    fn trace(&mut self, _: &Traced<Mock>) {
        unused!()
    }
}

impl<'s> Scope<'s, Mock> for MockScope {
    fn undefined(&mut self) -> Handle {
        unused!()
    }
    fn null(&mut self) -> Handle {
        unused!()
    }
    fn boolean(&mut self, _: bool) -> Handle {
        unused!()
    }
    fn number(&mut self, _: f64) -> Handle {
        unused!()
    }
    fn string(&mut self, _: &str) -> JsResult<Handle> {
        unused!()
    }
    fn kind(&mut self, _: Handle) -> ValueKind {
        unused!()
    }
    fn number_value(&mut self, _: Handle) -> Option<f64> {
        unused!()
    }
    fn boolean_value(&mut self, _: Handle) -> Option<bool> {
        unused!()
    }
    fn as_object(&mut self, _: Handle) -> Option<Handle> {
        unused!()
    }
    fn as_function(&mut self, _: Handle) -> Option<Handle> {
        unused!()
    }
    fn as_string(&mut self, _: Handle) -> Option<Handle> {
        unused!()
    }
    fn to_boolean(&mut self, _: Handle) -> bool {
        unused!()
    }
    fn to_number(&mut self, _: Handle) -> JsResult<f64> {
        unused!()
    }
    fn to_string(&mut self, _: Handle) -> JsResult<String> {
        unused!()
    }
    fn string_text(&mut self, _: Handle) -> String {
        unused!()
    }
    fn strict_equals(&mut self, _: Handle, _: Handle) -> bool {
        unused!()
    }
    fn global(&mut self) -> Handle {
        unused!()
    }
    fn new_object(&mut self) -> JsResult<Handle> {
        unused!()
    }
    fn new_array(&mut self, _: &[Handle]) -> JsResult<Handle> {
        unused!()
    }
    fn get(&mut self, _: Handle, _: &str) -> JsResult<Handle> {
        unused!()
    }
    fn set(&mut self, _: Handle, _: &str, _: Handle) -> JsResult<()> {
        unused!()
    }
    fn get_index(&mut self, _: Handle, _: u32) -> JsResult<Handle> {
        unused!()
    }
    fn set_index(&mut self, _: Handle, _: u32, _: Handle) -> JsResult<()> {
        unused!()
    }
    fn has(&mut self, _: Handle, _: &str) -> JsResult<bool> {
        unused!()
    }
    fn delete(&mut self, _: Handle, _: &str) -> JsResult<bool> {
        unused!()
    }
    fn define(&mut self, _: Handle, _: &str, _: Handle, _: PropertyFlags) -> JsResult<()> {
        unused!()
    }
    fn new_function(&mut self, _: &str, _: u32, _: NativeFn<Mock>) -> JsResult<Handle> {
        unused!()
    }
    fn call(&mut self, _: Handle, _: Handle, _: &[Handle]) -> JsResult<Handle> {
        unused!()
    }
    fn construct(&mut self, _: Handle, _: &[Handle]) -> JsResult<Handle> {
        unused!()
    }
    fn evaluate(&mut self, _: &str, _: &ScriptOrigin) -> JsResult<Handle> {
        unused!()
    }
    fn throw(&mut self, _: Handle) -> Thrown {
        unused!()
    }
    fn throw_error(&mut self, kind: ErrorKind, _: &str) -> Thrown {
        self.thrown.push(kind);
        Thrown::pending()
    }
    fn try_catch<T>(&mut self, _: impl FnOnce(&mut Self) -> JsResult<T>) -> Result<T, Caught<'s, Mock>> {
        unused!()
    }
    fn nested<T>(&mut self, _: impl FnOnce(&mut MockScope) -> T) -> T {
        unused!()
    }
    fn new_instance<C: Class<Mock>>(&mut self, _: C::Data) -> JsResult<Handle> {
        unused!()
    }
    fn unwrap<C: Class<Mock>>(&mut self, _: Handle) -> Option<&'s C::Data> {
        unused!()
    }
    fn constructor<C: Class<Mock>>(&mut self) -> JsResult<Handle> {
        unused!()
    }
    fn store(&mut self, _: Pin<&Traced<Mock>>, _: Option<Handle>) {
        unused!()
    }
    fn load(&mut self, _: Pin<&Traced<Mock>>) -> Option<Handle> {
        unused!()
    }
    fn root(&mut self, _: Handle) -> Root<Mock> {
        unused!()
    }
    fn rooted(&mut self, _: &Root<Mock>) -> Option<Handle> {
        unused!()
    }
    fn enqueue_job(&mut self, _: Handle) {
        unused!()
    }
    fn run_jobs(&mut self) -> Result<(), Ended> {
        unused!()
    }
    fn new_promise(&mut self) -> JsResult<Handle> {
        unused!()
    }
    fn promise(&mut self, _: Handle) -> Handle {
        unused!()
    }
    fn resolve(&mut self, _: Handle, _: Handle) -> JsResult<()> {
        unused!()
    }
    fn reject(&mut self, _: Handle, _: Handle) -> JsResult<()> {
        unused!()
    }
}

// The value, or the kinds of error thrown on the way to `Err`.
fn converted(f: impl FnOnce(&mut MockScope) -> JsResult<f64>) -> Result<f64, Vec<ErrorKind>> {
    let mut s = MockScope::default();
    match f(&mut s) {
        Ok(x) => {
            assert!(s.thrown.is_empty(), "threw and returned Ok");
            Ok(x)
        }
        Err(_) => Err(s.thrown),
    }
}

#[test]
fn enforce_range_follows_convert_to_int() {
    let octet = |n| converted(|s| enforce_range::<Mock>(s, n, 0.0, 255.0));
    let byte = |n| converted(|s| enforce_range::<Mock>(s, n, -128.0, 127.0));
    let type_error = Err(vec![ErrorKind::TypeError]);
    // NaN and infinities are a TypeError
    assert_eq!(octet(f64::NAN), type_error);
    assert_eq!(octet(f64::INFINITY), type_error);
    assert_eq!(byte(f64::NEG_INFINITY), type_error);
    // both zeros are +0
    assert!(octet(-0.0).unwrap().is_sign_positive());
    assert!(byte(-0.5).unwrap().is_sign_positive());
    // truncated toward zero, then checked against the bounds, which are inclusive
    assert_eq!(octet(255.0), Ok(255.0));
    assert_eq!(octet(255.9), Ok(255.0));
    assert_eq!(octet(-0.9), Ok(0.0));
    assert_eq!(byte(-128.9), Ok(-128.0));
    assert_eq!(byte(3.7), Ok(3.0));
    assert_eq!(byte(-3.7), Ok(-3.0));
    // out of range is a TypeError, not wrapped or clamped
    assert_eq!(octet(256.0), type_error);
    assert_eq!(octet(-1.0), type_error);
    assert_eq!(byte(128.0), type_error);
    assert_eq!(byte(-129.0), type_error);
    assert_eq!(octet(f64::MAX), type_error);
}

#[test]
fn finite_rejects_nan_and_infinities() {
    let double = |n| converted(|s| finite::<Mock>(s, n));
    let type_error = Err(vec![ErrorKind::TypeError]);
    assert_eq!(double(f64::NAN), type_error);
    assert_eq!(double(f64::INFINITY), type_error);
    assert_eq!(double(f64::NEG_INFINITY), type_error);
    // any finite value comes through as it is: no rounding, and -0 stays -0
    assert_eq!(double(0.1), Ok(0.1));
    assert_eq!(double(f64::MAX), Ok(f64::MAX));
    assert_eq!(double(f64::MIN), Ok(f64::MIN));
    assert_eq!(double(f64::MIN_POSITIVE / 2.0), Ok(f64::MIN_POSITIVE / 2.0));
    assert!(double(-0.0).unwrap().is_sign_negative());
}
