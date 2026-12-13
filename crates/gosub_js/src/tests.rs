use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::pin::Pin;
use std::rc::Rc;

use crate::convert::{clamp, enforce_range, finite, wrap_integer};
use crate::{
    Accessor, Caught, Class, DomString, Ended, ErrorKind, InitError, JsResult, Namespace, NativeFn, ObjectClass,
    ProcessOptions, PropertyFlags, RawArgs, Realm, RealmOptions, ResolverRoot, Root, Runtime, Scope, ScriptOrigin,
    Terminator, Thrown, Trace, Traced, TracedList, TracedMap, Tracer, ValueKind, Weak, WellKnownSymbol,
};
use crate::{FromJs, IntoJs};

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

// A runtime with no engine behind it, for the conversions. Its values are primitives and
// it records what was thrown; any other call is a bug in the test.
struct Mock;

macro_rules! unused {
    () => {
        panic!("not used by the conversion tests")
    };
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Handle {
    Undefined,
    Null,
    Boolean(bool),
    Number(f64),
}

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
    type WeakSlot = ();
    type Tracer<'t> = Unused;

    fn init(_: &ProcessOptions) -> bool {
        unused!()
    }
    fn process_options() -> Option<ProcessOptions> {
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
    fn drop_jobs(&mut self) {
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
        Handle::Undefined
    }
    fn null(&mut self) -> Handle {
        Handle::Null
    }
    fn boolean(&mut self, value: bool) -> Handle {
        Handle::Boolean(value)
    }
    fn number(&mut self, value: f64) -> Handle {
        Handle::Number(value)
    }
    fn string(&mut self, _: &str) -> JsResult<Handle> {
        unused!()
    }
    fn dom_string(&mut self, _: &DomString) -> JsResult<Handle> {
        unused!()
    }
    fn kind(&mut self, value: Handle) -> ValueKind {
        match value {
            Handle::Undefined => ValueKind::Undefined,
            Handle::Null => ValueKind::Null,
            Handle::Boolean(_) => ValueKind::Boolean,
            Handle::Number(_) => ValueKind::Number,
        }
    }
    fn number_value(&mut self, _: Handle) -> Option<f64> {
        unused!()
    }
    fn boolean_value(&mut self, _: Handle) -> Option<bool> {
        unused!()
    }
    fn symbol_description(&mut self, _: Handle) -> Option<Handle> {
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
    fn class(&mut self, _: Handle) -> ObjectClass {
        unused!()
    }
    fn proxy_target(&mut self, _: Handle) -> Option<Handle> {
        unused!()
    }
    fn boxed_primitive(&mut self, _: Handle) -> JsResult<Option<Handle>> {
        unused!()
    }
    fn prototype(&mut self, _: Handle) -> Option<Handle> {
        unused!()
    }
    fn is_class_constructor(&mut self, _: Handle) -> bool {
        unused!()
    }
    fn to_boolean(&mut self, value: Handle) -> bool {
        match value {
            Handle::Undefined | Handle::Null => false,
            Handle::Boolean(b) => b,
            Handle::Number(n) => !(n == 0.0 || n.is_nan()),
        }
    }
    fn to_number(&mut self, value: Handle) -> JsResult<f64> {
        Ok(match value {
            Handle::Undefined => f64::NAN,
            Handle::Null => 0.0,
            Handle::Boolean(b) => f64::from(u8::from(b)),
            Handle::Number(n) => n,
        })
    }
    fn to_string(&mut self, _: Handle) -> JsResult<String> {
        unused!()
    }
    fn to_dom_string(&mut self, _: Handle) -> JsResult<DomString> {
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
    fn symbol(&mut self, _: WellKnownSymbol) -> Handle {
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
    fn try_set(&mut self, _: Handle, _: &str, _: Handle) -> JsResult<bool> {
        unused!()
    }
    fn get_index(&mut self, _: Handle, _: u32) -> JsResult<Handle> {
        unused!()
    }
    fn set_index(&mut self, _: Handle, _: u32, _: Handle) -> JsResult<()> {
        unused!()
    }
    fn keys(&mut self, _: Handle) -> JsResult<Handle> {
        unused!()
    }
    fn symbol_keys(&mut self, _: Handle) -> JsResult<Handle> {
        unused!()
    }
    fn entries(&mut self, _: Handle, _: usize) -> JsResult<Vec<(Handle, Handle)>> {
        unused!()
    }
    fn get_key(&mut self, _: Handle, _: Handle) -> JsResult<Handle> {
        unused!()
    }
    fn has_own_key(&mut self, _: Handle, _: Handle) -> JsResult<bool> {
        unused!()
    }
    fn own_value(&mut self, _: Handle, _: Handle) -> JsResult<Option<Handle>> {
        unused!()
    }
    fn own_accessor(&mut self, _: Handle, _: Handle) -> JsResult<Option<Accessor>> {
        unused!()
    }
    fn is_own_enumerable(&mut self, _: Handle, _: Handle) -> JsResult<bool> {
        unused!()
    }
    fn has(&mut self, _: Handle, _: &str) -> JsResult<bool> {
        unused!()
    }
    fn has_own(&mut self, _: Handle, _: &str) -> JsResult<bool> {
        unused!()
    }
    fn delete(&mut self, _: Handle, _: &str) -> JsResult<bool> {
        unused!()
    }
    fn define(&mut self, _: Handle, _: &str, _: Handle, _: PropertyFlags) -> JsResult<()> {
        unused!()
    }
    fn set_prototype(&mut self, _: Handle, _: Option<Handle>) -> JsResult<bool> {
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
    fn nested_with<T, const N: usize>(
        &mut self,
        _: [Handle; N],
        _: impl FnOnce(&mut MockScope, [Handle; N]) -> T,
    ) -> T {
        unused!()
    }
    fn nested_escape<const N: usize>(
        &mut self,
        _: [Handle; N],
        _: impl FnOnce(&mut MockScope, [Handle; N]) -> JsResult<Handle>,
    ) -> JsResult<Handle> {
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
    fn new_namespace<N: Namespace<Mock>>(&mut self, _: N::Data) -> JsResult<Handle> {
        unused!()
    }
    fn namespace<N: Namespace<Mock>>(&mut self) -> Option<&'s N::Data> {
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
    fn weak(&mut self, _: Handle, _: Box<dyn FnOnce()>) -> Weak<Mock> {
        unused!()
    }
    fn weak_value(&mut self, _: &Weak<Mock>) -> Option<Handle> {
        unused!()
    }
    fn root_resolver(&mut self, _: Handle) -> ResolverRoot<Mock> {
        unused!()
    }
    fn rooted_resolver(&mut self, _: &ResolverRoot<Mock>) -> Option<Handle> {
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

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "at most 32 bits")]
fn wrap_integer_is_for_at_most_32_bits() {
    wrap_integer(-1.0, 64, false);
}

fn from_js<T: for<'s> FromJs<'s, Mock>>(value: Handle) -> T {
    let mut s = MockScope::default();
    let x = T::from_js(&mut s, value).expect("conversion threw");
    assert!(s.thrown.is_empty());
    x
}

fn into_js<T: for<'s> IntoJs<'s, Mock>>(value: T) -> Handle {
    value.into_js(&mut MockScope::default()).expect("conversion threw")
}

#[test]
fn integers_from_js_wrap_to_their_type() {
    use Handle::*;
    assert_eq!(from_js::<i32>(Number(2_147_483_648.0)), i32::MIN);
    assert_eq!(from_js::<i32>(Number(-3.9)), -3);
    assert_eq!(from_js::<u32>(Number(-1.0)), u32::MAX);
    assert_eq!(from_js::<i16>(Number(65_535.0)), -1);
    assert_eq!(from_js::<u16>(Number(70_000.0)), 4_464);
    assert_eq!(from_js::<u16>(Number(-1.0)), u16::MAX);
    // through ToNumber: undefined is NaN, so 0; null is 0; true is 1
    assert_eq!(from_js::<u32>(Undefined), 0);
    assert_eq!(from_js::<i16>(Null), 0);
    assert_eq!(from_js::<u16>(Boolean(true)), 1);
}

#[test]
fn nullable_from_js_is_none_for_null_and_undefined() {
    use Handle::*;
    assert_eq!(from_js::<Option<i32>>(Null), None);
    assert_eq!(from_js::<Option<i32>>(Undefined), None);
    // any other value converts as `T`, falsy ones too
    assert_eq!(from_js::<Option<i32>>(Number(0.0)), Some(0));
    assert_eq!(from_js::<Option<bool>>(Boolean(false)), Some(false));
    assert_eq!(from_js::<Option<bool>>(Number(f64::NAN)), Some(false));
    assert_eq!(from_js::<Option<f64>>(Boolean(true)), Some(1.0));
}

#[test]
fn values_into_js() {
    use Handle::*;
    assert_eq!(into_js(()), Undefined);
    assert_eq!(into_js(true), Boolean(true));
    assert_eq!(into_js(-1i32), Number(-1.0));
    assert_eq!(into_js(u32::MAX), Number(4_294_967_295.0));
    assert_eq!(into_js(255u8), Number(255.0));
    assert_eq!(into_js(0.5f32), Number(0.5));
    assert_eq!(into_js(None::<i32>), Null);
    assert_eq!(into_js(Some(3u16)), Number(3.0));
}

#[test]
fn a_caught_termination_passes_on_as_thrown() {
    // what a binding does with `Caught::Terminated` from `try_catch`
    fn pass_on(ended: Ended) -> JsResult<()> {
        Err(ended.into())
    }
    assert!(pass_on(Ended::Requested).is_err());
    assert!(pass_on(Ended::OutOfMemory).is_err());
}

#[test]
fn slots_are_known_through_the_types_that_hold_them() {
    fn slots<T: Trace<Mock>>() -> bool {
        T::SLOTS
    }
    assert!(slots::<Traced<Mock>>());
    assert!(slots::<Option<Pin<Box<Traced<Mock>>>>>());
    assert!(slots::<Vec<Traced<Mock>>>());
    assert!(slots::<HashMap<String, Traced<Mock>>>());
    assert!(slots::<BTreeMap<u32, Traced<Mock>>>());
    assert!(slots::<(u32, Traced<Mock>)>());
    assert!(slots::<TracedList<Mock>>());
    assert!(slots::<TracedMap<u32, Mock>>());
    // a map key is not reported, so it does not count
    assert!(!slots::<HashMap<u32, String>>());
    assert!(!slots::<Option<Vec<(String, u32)>>>());
    assert!(!slots::<Cell<u32>>());
    // the cells hold none, by their const check
    assert!(!slots::<RefCell<Vec<String>>>());
    assert!(!slots::<Rc<RefCell<String>>>());
}

#[test]
fn dom_string_code_units_survive_a_round_trip() {
    let cases: &[&[u16]] = &[
        &[],
        &[0x61],
        &[0xD800],
        &[0xDC00],
        &[0xDBFF],
        &[0xDFFF],
        // a reversed pair is two lone surrogates
        &[0xDC00, 0xD800],
        &[0x61, 0xD800, 0x62],
        &[0xD800, 0xD800],
        // a pair, then a lone high one at the end
        &[0xD83D, 0xDE00, 0xD83D],
        &[0x7F, 0x80, 0x7FF, 0x800, 0xFFFF, 0xD800],
    ];
    for &units in cases {
        assert_eq!(DomString::from_utf16(units).to_utf16(), units, "{units:x?}");
    }
}

#[test]
fn dom_string_without_a_lone_surrogate_is_a_str() {
    let pair = DomString::from_utf16(&[0x61, 0xD83D, 0xDE00]);
    assert_eq!(pair.as_str(), Some("a\u{1F600}"));
    assert_eq!(DomString::from_utf16(&[]).as_str(), Some(""));
    assert_eq!(DomString::from_utf16(&[0x61, 0xD800]).as_str(), None);
    assert_eq!(DomString::from("abc").to_utf16(), [0x61, 0x62, 0x63]);
}

#[test]
fn dom_string_lossy_text_is_the_usvstring_conversion() {
    let cases: &[&[u16]] = &[
        &[0x61, 0xD800, 0x62],
        &[0xDC00, 0xD800],
        &[0xD83D, 0xDE00, 0xDFFF],
        &[0x20AC],
    ];
    for &units in cases {
        let usv = String::from_utf16_lossy(units);
        assert_eq!(DomString::from_utf16(units).to_string_lossy(), usv, "{units:x?}");
    }
}

#[test]
fn dom_strings_are_equal_by_code_units() {
    let lone = DomString::from_utf16(&[0xD800]);
    let replaced = DomString::from_utf16(&[0xFFFD]);
    assert_ne!(lone, replaced);
    assert_eq!(lone, DomString::from_utf16(&[0xD800]));
    assert_eq!(replaced, DomString::from("\u{FFFD}"));
    assert_eq!(DomString::from_utf16(&[0x61]), DomString::from(String::from("a")));
    assert!(replaced == "\u{FFFD}" && lone != "\u{FFFD}");
    let set: HashSet<DomString> = [lone.clone(), replaced, DomString::from_utf16(&[0xD800])].into();
    assert_eq!(set.len(), 2);
    assert!(set.contains(&lone));
}

#[test]
fn dom_string_debug_shows_lone_surrogates() {
    assert_eq!(
        format!("{:?}", DomString::from_utf16(&[0x61, 0xD800, 0x22])),
        "\"a\\u{d800}\\\"\""
    );
    assert_eq!(format!("{:?}", DomString::from("a\"")), "\"a\\\"\"");
    // escaped as `str` escapes it, with or without a lone surrogate
    let text = DomString::from_utf16(&[0x27, 0x0A, 0x5C]);
    assert_eq!(format!("{text:?}"), format!("{:?}", "'\n\\"));
    let lone = DomString::from_utf16(&[0x27, 0x0A, 0x5C, 0xD800]);
    assert_eq!(format!("{lone:?}"), r#""'\n\\\u{d800}""#);
}
