//! The `gosub_js` traits, tested through `gosub_js` only. Each test body is a function
//! generic over the runtime, called here with V8, so that another engine can run the same
//! checks.
//!
//! One process, started once: jitless and without worker threads, as a renderer is, and
//! with `--expose-gc` for the collector tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use gosub_js::{
    class_info, upcast, Accessor, Args, Caught, Class, Constant, Constructor, DomString, Embeds, Ended, ErrorKind,
    FromJs, IndexedProps, IntoJs, Intrinsic, JsResult, Member, MemberFlags, NamedProps, Namespace, NativeFn,
    ObjectClass, ProcessOptions, Realm, RealmOptions, ResolverRoot, Root, Runtime, Scope, ScriptOrigin, Terminator,
    Thrown, Trace, Traced, TracedList, TracedMap, ValueKind, Weak, WellKnownSymbol,
};
use gosub_js_macros::Trace;
use gosub_js_v8::V8;

/// What the tests need of an engine beyond `gosub_js`: a full, precise collection.
trait Collect: Runtime {
    fn collect(s: &mut Self::Scope<'_>);
}

impl Collect for V8 {
    fn collect(s: &mut Self::Scope<'_>) {
        assert!(s.collect_garbage_for_testing(), "V8 was started without --expose-gc");
    }
}

fn start<R: Runtime>() {
    R::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: vec!["--expose-gc".to_owned()],
    });
}

fn realm<R: Runtime>() -> R::Realm {
    start::<R>();
    R::Realm::new(&RealmOptions::default()).unwrap()
}

fn origin(url: &str, line: u32) -> ScriptOrigin {
    ScriptOrigin {
        url: url.to_owned(),
        line,
        ..Default::default()
    }
}

fn describe<R: Runtime>(caught: &Caught<'_, R>) -> String {
    match caught {
        Caught::Exception { message, .. } => message.clone(),
        Caught::Terminated(ended) => ended.to_string(),
    }
}

fn eval<'s, R: Runtime>(s: &mut R::Scope<'s>, code: &str) -> R::Value<'s> {
    match s.try_catch(|s| s.evaluate(code, &origin("test.js", 0))) {
        Ok(value) => value,
        Err(caught) => panic!("{code}: {}", describe(&caught)),
    }
}

fn eval_err<'s, R: Runtime>(s: &mut R::Scope<'s>, code: &str) -> Caught<'s, R> {
    match s.try_catch(|s| s.evaluate(code, &origin("test.js", 0))) {
        Ok(_) => panic!("{code}: did not throw"),
        Err(caught) => caught,
    }
}

/// The message of the exception `code` throws.
fn thrown<R: Runtime>(s: &mut R::Scope<'_>, code: &str) -> String {
    match eval_err::<R>(s, code) {
        Caught::Exception { message, .. } => message,
        Caught::Terminated(ended) => panic!("{code}: {ended}"),
    }
}

fn text<R: Runtime>(s: &mut R::Scope<'_>, code: &str) -> String {
    let value = eval::<R>(s, code);
    s.to_string(value).unwrap()
}

fn yes<R: Runtime>(s: &mut R::Scope<'_>, code: &str) -> bool {
    let value = eval::<R>(s, code);
    s.to_boolean(value)
}

macro_rules! check {
    ($s:expr, $($code:expr),+ $(,)?) => {{
        $(assert!(yes::<R>($s, $code), "{}", $code);)+
    }};
}

fn install<R: Runtime>(s: &mut R::Scope<'_>, name: &str, length: u32, call: NativeFn<R>) {
    let function = s.new_function(name, length, call).unwrap();
    let global = s.global();
    s.set(global, name, function.into()).unwrap();
}

fn put<'s, R: Runtime>(s: &mut R::Scope<'s>, name: &str, value: R::Value<'s>) {
    let global = s.global();
    s.set(global, name, value).unwrap();
}

fn check_values<R: Runtime>() {
    realm::<R>().enter(|s| {
        let kinds = [
            ("undefined", ValueKind::Undefined),
            ("null", ValueKind::Null),
            ("true", ValueKind::Boolean),
            ("1.5", ValueKind::Number),
            ("10n", ValueKind::BigInt),
            ("'x'", ValueKind::String),
            ("Symbol('s')", ValueKind::Symbol),
            ("(function () {})", ValueKind::Function),
            ("({})", ValueKind::Object),
            ("[]", ValueKind::Object),
            ("new Number(1)", ValueKind::Object),
        ];
        for (code, kind) in kinds {
            let value = eval::<R>(s, code);
            assert_eq!(s.kind(value), kind, "{code}");
        }

        let made = [s.undefined(), s.null(), s.boolean(false), s.number(2.5)];
        let kinds: Vec<ValueKind> = made.iter().map(|value| s.kind(*value)).collect();
        assert_eq!(
            kinds,
            [
                ValueKind::Undefined,
                ValueKind::Null,
                ValueKind::Boolean,
                ValueKind::Number
            ]
        );
        let string = s.string("héllo").unwrap();
        assert_eq!(s.string_text(string), "héllo");

        // no conversion
        let one = eval::<R>(s, "'1'");
        assert_eq!(s.number_value(one), None);
        assert_eq!(s.boolean_value(one), None);
        let n = s.number(3.0);
        assert_eq!(s.number_value(n), Some(3.0));
        let t = s.boolean(true);
        assert_eq!(s.boolean_value(t), Some(true));
        let boxed = eval::<R>(s, "new Boolean(false)");
        assert_eq!(s.boolean_value(boxed), None);

        // checked casts
        let object = eval::<R>(s, "({})");
        let function = eval::<R>(s, "(function () {})");
        assert!(s.as_object(object).is_some() && s.as_function(object).is_none());
        assert!(s.as_object(function).is_some() && s.as_function(function).is_some());
        assert!(s.as_string(one).is_some() && s.as_string(n).is_none() && s.as_object(n).is_none());

        // ToBoolean
        for (code, truth) in [
            ("0", false),
            ("''", false),
            ("NaN", false),
            ("'0'", true),
            ("({})", true),
        ] {
            let value = eval::<R>(s, code);
            assert_eq!(s.to_boolean(value), truth, "{code}");
        }

        // ToNumber and ToString run JS, and can throw
        let value = eval::<R>(s, "({ valueOf() { return 41 + 1 } })");
        assert_eq!(s.to_number(value).unwrap(), 42.0);
        let value = eval::<R>(s, "({ toString() { return 'made' } })");
        assert_eq!(s.to_string(value).unwrap(), "made");
        let value = eval::<R>(s, "({ valueOf() { throw new Error('no') } })");
        assert!(matches!(
            s.try_catch(|s| s.to_number(value)),
            Err(Caught::Exception { .. })
        ));
        let value = eval::<R>(s, "Symbol('s')");
        assert!(matches!(
            s.try_catch(|s| s.to_string(value)),
            Err(Caught::Exception { .. })
        ));
        let value = eval::<R>(s, "' 12 '");
        assert_eq!(s.to_number(value).unwrap(), 12.0);

        // a lone surrogate becomes U+FFFD
        let value = eval::<R>(s, "'a\\uD800b'");
        assert_eq!(s.to_string(value).unwrap(), "a\u{FFFD}b");

        // ===
        let nan = eval::<R>(s, "NaN");
        assert!(!s.strict_equals(nan, nan));
        let a = eval::<R>(s, "globalThis.o = {}");
        let b = eval::<R>(s, "o");
        let c = eval::<R>(s, "({})");
        assert!(s.strict_equals(a, b) && !s.strict_equals(a, c));
        let one_number = s.number(1.0);
        assert!(!s.strict_equals(one, one_number));
    });
}

fn check_symbol_descriptions<R: Runtime>() {
    realm::<R>().enter(|s| {
        // read from the symbol: a page's getter does not run
        assert!(yes::<R>(
            s,
            "Object.defineProperty(Symbol.prototype, 'description', { get() { throw new RangeError('no') } }), true"
        ));
        let described = [
            ("Symbol('x')", Some("x")),
            ("Symbol('')", Some("")),
            ("Symbol()", None),
            ("Symbol.iterator", Some("Symbol.iterator")),
            ("Symbol.for('k')", Some("k")),
        ];
        for (code, expected) in described {
            let symbol = eval::<R>(s, code);
            let Some(description) = s.symbol_description(symbol) else {
                panic!("{code} has no description");
            };
            let text = s.as_string(description).map(|description| s.string_text(description));
            assert_eq!(text.as_deref(), expected, "{code}");
            if expected.is_none() {
                assert_eq!(s.kind(description), ValueKind::Undefined, "{code}");
            }
        }

        // no symbol, a boxed one neither
        for code in ["'x'", "undefined", "1", "({ description: 'x' })", "Object(Symbol('x'))"] {
            let value = eval::<R>(s, code);
            assert!(s.symbol_description(value).is_none(), "{code}");
        }
    });
}

fn check_conversions<R: Runtime>() {
    realm::<R>().enter(|s| {
        fn from<'s, R: Runtime, T: FromJs<'s, R>>(s: &mut R::Scope<'s>, code: &str) -> T {
            let value = eval::<R>(s, code);
            T::from_js(s, value).unwrap()
        }

        // WebIDL ConvertToInt: truncated, modulo 2^bits
        assert_eq!(from::<R, i32>(s, "2147483648"), i32::MIN);
        assert_eq!(from::<R, i32>(s, "-2147483649"), i32::MAX);
        assert_eq!(from::<R, i32>(s, "-3.9"), -3);
        assert_eq!(from::<R, i32>(s, "NaN"), 0);
        assert_eq!(from::<R, i32>(s, "Infinity"), 0);
        assert_eq!(from::<R, u32>(s, "-1"), u32::MAX);
        assert_eq!(from::<R, u32>(s, "4294967297"), 1);
        assert_eq!(from::<R, i16>(s, "32768"), i16::MIN);
        assert_eq!(from::<R, u16>(s, "65539"), 3);
        assert_eq!(from::<R, u16>(s, "'70000'"), 4464);
        assert_eq!(from::<R, i32>(s, "({ valueOf() { return 7.5 } })"), 7);
        assert!(from::<R, f64>(s, "'x'").is_nan());
        assert!(from::<R, bool>(s, "'false'"));
        assert_eq!(from::<R, String>(s, "12"), "12");
        assert_eq!(from::<R, Option<i32>>(s, "null"), None);
        assert_eq!(from::<R, Option<i32>>(s, "undefined"), None);
        assert_eq!(from::<R, Option<i32>>(s, "0"), Some(0));
        assert_eq!(from::<R, Option<String>>(s, "'a'"), Some("a".to_owned()));

        // a conversion that runs JS can throw
        let value = eval::<R>(s, "({ valueOf() { throw new TypeError('nope') } })");
        let result = s.try_catch(|s| <i32 as FromJs<'_, R>>::from_js(s, value));
        assert!(matches!(result, Err(Caught::Exception { message, .. }) if message.contains("nope")));

        // and back
        fn js<'s, R: Runtime, T: IntoJs<'s, R>>(s: &mut R::Scope<'s>, value: T) -> R::Value<'s> {
            value.into_js(s).unwrap()
        }
        let values = [
            js::<R, _>(s, ()),
            js::<R, _>(s, true),
            js::<R, _>(s, 7u8),
            js::<R, _>(s, -2i32),
            js::<R, _>(s, "text"),
            js::<R, _>(s, String::from("owned")),
            js::<R, _>(s, None::<i32>),
            js::<R, _>(s, Some(1.5f64)),
        ];
        let array = s.new_array(&values).unwrap();
        put::<R>(s, "values", array.into());
        assert_eq!(
            text::<R>(s, "JSON.stringify(values.map(v => v === undefined ? 'u' : v))"),
            r#"["u",true,7,-2,"text","owned",null,1.5]"#
        );
    });
}

fn check_dom_strings<R: Runtime>() {
    realm::<R>().enter(|s| {
        fn from<'s, R: Runtime, T: FromJs<'s, R>>(s: &mut R::Scope<'s>, code: &str) -> T {
            let value = eval::<R>(s, code);
            T::from_js(s, value).unwrap()
        }

        // DOMString keeps the code units, USVString replaces a lone surrogate
        let cases: &[(&str, &[u16])] = &[
            ("'\\uD800'", &[0xD800]),
            ("'\\uDC00'", &[0xDC00]),
            ("'\\uDC00\\uD800'", &[0xDC00, 0xD800]),
            ("'a\\uD800b'", &[0x61, 0xD800, 0x62]),
            ("'\\uD83D\\uDE00'", &[0xD83D, 0xDE00]),
            ("''", &[]),
            ("12", &[0x31, 0x32]),
            ("({ toString() { return '\\uD800' } })", &[0xD800]),
        ];
        for &(code, units) in cases {
            assert_eq!(from::<R, DomString>(s, code), DomString::from_utf16(units), "{code}");
            assert_eq!(from::<R, String>(s, code), String::from_utf16_lossy(units), "{code}");
        }
        assert_eq!(from::<R, DomString>(s, "'text'").as_str(), Some("text"));
        assert_eq!(from::<R, Option<DomString>>(s, "null"), None);

        // ToString can throw
        let value = eval::<R>(s, "Symbol('s')");
        assert!(matches!(
            s.try_catch(|s| s.to_dom_string(value)),
            Err(Caught::Exception { .. })
        ));
        let value = eval::<R>(s, "({ toString() { throw new Error('no') } })");
        assert!(matches!(
            s.try_catch(|s| <DomString as FromJs<'_, R>>::from_js(s, value)),
            Err(Caught::Exception { message, .. }) if message.contains("no")
        ));

        // and back, with the same code units
        let lone = DomString::from_utf16(&[0x61, 0xD800]);
        let value = <&DomString as IntoJs<'_, R>>::into_js(&lone, s).unwrap();
        put::<R>(s, "lone", value);
        let pair = <DomString as IntoJs<'_, R>>::into_js(DomString::from_utf16(&[0xD83D, 0xDE00]), s).unwrap();
        put::<R>(s, "pair", pair);
        let made = s.dom_string(&DomString::from_utf16(&[0xDC00])).unwrap();
        put::<R>(s, "made", made.into());
        check!(
            s,
            "lone === 'a\\uD800' && lone.length === 2",
            "pair === '\\uD83D\\uDE00' && made === '\\uDC00'",
        );
    });
}

fn check_sequences<R: Runtime>() {
    realm::<R>().enter(|s| {
        fn from<'s, R: Runtime, T: FromJs<'s, R>>(s: &mut R::Scope<'s>, code: &str) -> Result<T, String> {
            let value = eval::<R>(s, code);
            s.try_catch(|s| T::from_js(s, value)).map_err(|caught| describe(&caught))
        }
        fn strings(items: &[&str]) -> Vec<String> {
            items.iter().map(|item| item.to_string()).collect()
        }

        // Symbol.iterator, through a getter and a proxy's trap
        let iterator = s.symbol(WellKnownSymbol::Iterator);
        let object = eval::<R>(s, "({ get [Symbol.iterator]() { return 'getter' } })");
        let object = s.as_object(object).unwrap();
        let value = s.get_key(object, iterator).unwrap();
        assert_eq!(s.to_string(value).unwrap(), "getter");
        let proxy = eval::<R>(s, "new Proxy({}, { get: (_, key) => key === Symbol.iterator ? 'trap' : 'other' })");
        let proxy = s.as_object(proxy).unwrap();
        let value = s.get_key(proxy, iterator).unwrap();
        assert_eq!(s.to_string(value).unwrap(), "trap");
        let object = eval::<R>(s, "({ get [Symbol.iterator]() { throw new RangeError('no') } })");
        let object = s.as_object(object).unwrap();
        let result = s.try_catch(|s| s.get_key(object, iterator));
        assert!(matches!(result, Err(Caught::Exception { message, .. }) if message.contains("RangeError: no")));

        // sequence<T>: any iterable, each element converted
        assert_eq!(from::<R, Vec<String>>(s, "['a', 1]"), Ok(strings(&["a", "1"])));
        assert_eq!(from::<R, Vec<String>>(s, "new Set(['s', 't'])"), Ok(strings(&["s", "t"])));
        assert_eq!(
            from::<R, Vec<String>>(s, "(function* () { yield 'g' })()"),
            Ok(strings(&["g"]))
        );
        assert_eq!(from::<R, Vec<String>>(s, "new Proxy(['p'], {})"), Ok(strings(&["p"])));
        assert_eq!(from::<R, Vec<String>>(s, "new String('ab')"), Ok(strings(&["a", "b"])));
        assert_eq!(
            from::<R, Vec<Vec<String>>>(s, "new Map([['k', 1]])"),
            Ok(vec![strings(&["k", "1"])])
        );
        assert_eq!(from::<R, Vec<Option<u32>>>(s, "[null, -1]"), Ok(vec![None, Some(u32::MAX)]));
        assert_eq!(from::<R, Option<Vec<u32>>>(s, "null"), Ok(None));
        assert_eq!(from::<R, Vec<u32>>(s, "[]"), Ok(vec![]));
        // a holey array reads undefined for a hole, through Array.prototype[Symbol.iterator]
        assert_eq!(from::<R, Vec<String>>(s, "[, 'x']"), Ok(strings(&["undefined", "x"])));

        // `next` is read once, `done` before `value`, and `value` not once done
        assert_eq!(
            from::<R, Vec<u32>>(
                s,
                "var reads = []; \
                 ({ [Symbol.iterator]() { let i = 0; return { get next() { reads.push('next'); \
                     return () => ({ get done() { reads.push('done'); return i >= 2 }, \
                                     get value() { reads.push('value'); return i++ } }) } } } })",
            ),
            Ok(vec![0, 1])
        );
        assert_eq!(text::<R>(s, "reads.join()"), "next,done,value,done,value,done");

        // not a sequence, and the protocol's own TypeErrors
        for (code, message) in [
            ("1", "TypeError: value is not a sequence"),
            ("'ab'", "TypeError: value is not a sequence"),
            ("undefined", "TypeError: value is not a sequence"),
            ("({})", "TypeError: value is not a sequence"),
            ("() => 1", "TypeError: value is not a sequence"),
            ("({ [Symbol.iterator]: null })", "TypeError: value is not a sequence"),
            ("({ [Symbol.iterator]: 1 })", "TypeError: Symbol.iterator is not a function"),
            ("({ [Symbol.iterator]() { return 1 } })", "TypeError: the iterator is not an object"),
            ("({ [Symbol.iterator]() { return { next: 1 } } })", "TypeError: the iterator's next is not a function"),
            (
                "({ [Symbol.iterator]() { return { next() { return 1 } } } })",
                "TypeError: the iterator result is not an object",
            ),
            ("({ [Symbol.iterator]() { throw new RangeError('get') } })", "RangeError: get"),
            ("[Symbol()]", "TypeError: Cannot convert a Symbol value to a string"),
        ] {
            let err = from::<R, Vec<String>>(s, code).unwrap_err();
            assert!(err.contains(message), "{code}: {err}");
        }

        // `sequence` gives each element in turn, stops at the first error of `each` and
        // leaves the iterator open
        let value = eval::<R>(
            s,
            "var closed = false; \
             (function* () { try { yield 1; yield 2; yield 3 } finally { closed = true } })()",
        );
        let mut seen = Vec::new();
        let result = s.try_catch(|s| {
            gosub_js::convert::sequence::<R>(s, value, "it", |s, item| {
                let n = s.to_number(item)?;
                seen.push(n);
                if n == 2.0 {
                    return Err(s.throw_error(ErrorKind::RangeError, "two"));
                }
                Ok(())
            })
        });
        assert!(matches!(result, Err(Caught::Exception { message, .. }) if message.contains("RangeError: two")));
        assert_eq!(seen, [1.0, 2.0]);
        check!(s, "!closed");
        let value = eval::<R>(s, "new Set(['x', 'y'])");
        let mut seen = Vec::new();
        gosub_js::convert::sequence::<R>(s, value, "it", |s, item| {
            seen.push(s.to_string(item)?);
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, ["x", "y"]);
        let value = s.number(1.0);
        let result = s.try_catch(|s| gosub_js::convert::sequence::<R>(s, value, "f: argument 1", |_, _| Ok(())));
        assert!(matches!(result, Err(Caught::Exception { message, .. }) if message.contains("TypeError: f: argument 1 is not a sequence")));
    });
}

fn check_objects<R: Runtime>() {
    realm::<R>().enter(|s| {
        let global = s.global();
        let object = s.new_object().unwrap();
        put::<R>(s, "obj", object.into());
        let this = eval::<R>(s, "globalThis");
        assert!(s.strict_equals(global.into(), this));

        let one = s.number(1.0);
        s.set(object, "a", one).unwrap();
        assert!(s.has(object, "a").unwrap() && !s.has(object, "b").unwrap());
        assert!(s.has(object, "toString").unwrap(), "`in` looks at the prototype chain");
        let a = s.get(object, "a").unwrap();
        assert_eq!(s.number_value(a), Some(1.0));
        let missing = s.get(object, "b").unwrap();
        assert_eq!(s.kind(missing), ValueKind::Undefined);

        // getters and setters run
        eval::<R>(
            s,
            "Object.defineProperty(obj, 'g', { get() { return 5 }, set(v) { this.seen = v }, configurable: true })",
        );
        let g = s.get(object, "g").unwrap();
        assert_eq!(s.number_value(g), Some(5.0));
        let nine = s.number(9.0);
        s.set(object, "g", nine).unwrap();
        check!(s, "obj.seen === 9");

        // a getter that throws
        eval::<R>(
            s,
            "Object.defineProperty(obj, 'bad', { get() { throw new Error('getter') } })",
        );
        assert!(matches!(
            s.try_catch(|s| s.get(object, "bad")),
            Err(Caught::Exception { .. })
        ));

        // define, with flags
        let two = s.number(2.0);
        s.define(object, "fixed", two, gosub_js::PropertyFlags::CONSTANT)
            .unwrap();
        assert_eq!(
            text::<R>(s, "JSON.stringify(Object.getOwnPropertyDescriptor(obj, 'fixed'))"),
            r#"{"value":2,"writable":false,"enumerable":true,"configurable":false}"#
        );
        // `set` fails where strict code would throw
        let result = s.try_catch(|s| s.set(object, "fixed", one));
        assert!(matches!(result, Err(Caught::Exception { message, .. }) if message.contains("TypeError")));
        // `try_set` says so instead, and fails only where a setter throws
        assert!(matches!(s.try_set(object, "fixed", one), Ok(false)));
        check!(s, "obj.fixed === 2");
        assert!(matches!(s.try_set(object, "c", one), Ok(true)));
        check!(s, "obj.c === 1");
        assert!(matches!(s.try_set(object, "bad", one), Ok(false)), "a getter without a setter");
        eval::<R>(
            s,
            "Object.defineProperty(obj, 'thrower', { set(v) { throw new RangeError('setter') } })",
        );
        let result = s.try_catch(|s| s.try_set(object, "thrower", one));
        assert!(matches!(result, Err(Caught::Exception { message, .. }) if message.contains("RangeError")));
        // redefining a constant fails as Object.defineProperty does
        let result = s.try_catch(|s| s.define(object, "fixed", one, gosub_js::PropertyFlags::DEFAULT));
        assert!(matches!(result, Err(Caught::Exception { message, .. }) if message.contains("TypeError")));
        let hidden = gosub_js::PropertyFlags {
            writable: true,
            enumerable: false,
            configurable: true,
        };
        s.define(object, "hidden", one, hidden).unwrap();
        check!(s, "!Object.keys(obj).includes('hidden') && obj.hidden === 1");

        // has_own: an own property, enumerable or not, and not the prototype's
        assert!(s.has_own(object, "a").unwrap() && s.has_own(object, "hidden").unwrap());
        assert!(!s.has_own(object, "toString").unwrap() && !s.has_own(object, "b").unwrap());
        let trap = eval::<R>(
            s,
            "new Proxy({}, { getOwnPropertyDescriptor() { throw new RangeError('trap') } })",
        );
        let trap = s.as_object(trap).unwrap();
        let result = s.try_catch(|s| s.has_own(trap, "a"));
        assert!(matches!(result, Err(Caught::Exception { message, .. }) if message.contains("RangeError")));

        // delete
        assert!(s.delete(object, "a").unwrap());
        assert!(!s.has(object, "a").unwrap());
        assert!(s.delete(object, "never").unwrap());
        assert!(!s.delete(object, "fixed").unwrap(), "a non-configurable property stays");

        // a frozen object
        eval::<R>(s, "Object.freeze(obj)");
        assert!(s.try_catch(|s| s.set(object, "new", one)).is_err());

        // indices and arrays
        let items = [s.number(10.0), s.null()];
        let array = s.new_array(&items).unwrap();
        let length = s.get(array, "length").unwrap();
        assert_eq!(s.number_value(length), Some(2.0));
        let first = s.get_index(array, 0).unwrap();
        assert_eq!(s.number_value(first), Some(10.0));
        let three = s.number(3.0);
        s.set_index(array, 4, three).unwrap();
        put::<R>(s, "arr", array.into());
        check!(s, "arr.length === 5 && arr[4] === 3 && Array.isArray(arr)");
        eval::<R>(s, "Object.freeze(arr)");
        assert!(s.try_catch(|s| s.set_index(array, 0, three)).is_err());

        // a proxy's traps run
        let proxy = eval::<R>(s, "new Proxy({}, { get(t, k) { return 'trap:' + k } })");
        let proxy = s.as_object(proxy).unwrap();
        let got = s.get(proxy, "x").unwrap();
        assert_eq!(s.to_string(got).unwrap(), "trap:x");

        // keys: own, enumerable, strings, in property order
        let keyed = eval::<R>(
            s,
            "(() => { const o = Object.create({ inherited: 1 }); o.b = 1; o.a = 2; o[2] = 3; o[Symbol()] = 4; \
               Object.defineProperty(o, 'hidden', { value: 5, enumerable: false }); return o })()",
        );
        let keyed = s.as_object(keyed).unwrap();
        let keys = s.keys(keyed).unwrap();
        put::<R>(s, "keys", keys.into());
        check!(
            s,
            "Array.isArray(keys) && keys.join() === '2,b,a' && typeof keys[0] === 'string'"
        );
        let trapped = eval::<R>(s, "new Proxy({}, { ownKeys() { throw new Error('keys') } })");
        let trapped = s.as_object(trapped).unwrap();
        assert!(matches!(
            s.try_catch(|s| s.keys(trapped)),
            Err(Caught::Exception { .. })
        ));

        // class: the built-in by its slots, not by its prototype or toStringTag
        let cases = [
            ("[]", ObjectClass::Array),
            ("new Array(3)", ObjectClass::Array),
            ("new Error('e')", ObjectClass::Error),
            ("new TypeError('e')", ObjectClass::Error),
            ("new Date(5)", ObjectClass::Date(5.0)),
            ("/a/g", ObjectClass::RegExp),
            ("new Number(1)", ObjectClass::Boxed(ValueKind::Number)),
            ("new String('s')", ObjectClass::Boxed(ValueKind::String)),
            ("new Boolean(false)", ObjectClass::Boxed(ValueKind::Boolean)),
            ("Object(1n)", ObjectClass::Boxed(ValueKind::BigInt)),
            ("Object(Symbol())", ObjectClass::Boxed(ValueKind::Symbol)),
            ("new Map([[1, 2], [3, 4]])", ObjectClass::Map { size: 2 }),
            ("new Set([1])", ObjectClass::Set { size: 1 }),
            ("Promise.resolve()", ObjectClass::Promise),
            ("new Uint8Array(2)", ObjectClass::Other),
            ("new DataView(new ArrayBuffer(2))", ObjectClass::Other),
            ("new ArrayBuffer(8)", ObjectClass::Other),
            ("new WeakMap()", ObjectClass::Other),
            ("new WeakSet()", ObjectClass::Other),
            ("(function* () {})()", ObjectClass::Other),
            ("new Map().keys()", ObjectClass::Other),
            ("({ length: 0 })", ObjectClass::Ordinary),
            ("new Proxy([], {})", ObjectClass::Ordinary),
            ("(function () { return arguments })()", ObjectClass::Ordinary),
            ("Object.setPrototypeOf({}, Array.prototype)", ObjectClass::Ordinary),
            ("({ [Symbol.toStringTag]: 'Date' })", ObjectClass::Ordinary),
            ("(() => 1)", ObjectClass::Ordinary),
        ];
        for (code, class) in cases {
            let value = eval::<R>(s, code);
            let object = s.as_object(value).unwrap();
            assert_eq!(s.class(object), class, "{code}");
        }
        let invalid = eval::<R>(s, "new Date(NaN)");
        let invalid = s.as_object(invalid).unwrap();
        assert!(matches!(s.class(invalid), ObjectClass::Date(time) if time.is_nan()));

        // boxed_primitive: the slot, whatever the page put on the prototype or the box
        let code = "globalThis.ran = false; globalThis.saved = []; \
                    for (const C of [Number, String, Boolean, BigInt, Symbol]) for (const k of ['valueOf', 'toString', Symbol.toPrimitive]) \
                      saved.push([C.prototype, k, Object.getOwnPropertyDescriptor(C.prototype, k)]), Object.defineProperty(C.prototype, k, { get() { ran = true; return () => 'fake' }, configurable: true }); \
                    globalThis.sym = Symbol('y'); \
                    [new Number(-0), new String('ab'), new Boolean(false), Object(10n), Object(sym), \
                     Object.defineProperty(new Number(1), 'valueOf', { value: () => { ran = true; return 2 } }), \
                     Object.setPrototypeOf(new Number(3), null), \
                     new Proxy(new Number(1), {}), new Date(5), { valueOf: () => 1 }]";
        let boxes = eval::<R>(s, code);
        let boxes = s.as_object(boxes).unwrap();
        let mut primitives = Vec::new();
        for index in 0..10 {
            let boxed = s.get_index(boxes, index).unwrap();
            let boxed = s.as_object(boxed).unwrap();
            primitives.push(s.boxed_primitive(boxed).unwrap());
        }
        assert_eq!(primitives[0].and_then(|n| s.number_value(n)).map(f64::to_bits), Some((-0.0f64).to_bits()));
        let text = primitives[1].and_then(|t| s.as_string(t)).map(|t| s.string_text(t));
        assert_eq!(text.as_deref(), Some("ab"));
        assert_eq!(primitives[2].and_then(|b| s.boolean_value(b)), Some(false));
        assert_eq!(primitives[3].map(|b| s.kind(b)), Some(ValueKind::BigInt));
        put::<R>(s, "big", primitives[3].unwrap());
        check!(s, "big === 10n");
        let sym = eval::<R>(s, "sym");
        assert!(primitives[4].is_some_and(|y| s.strict_equals(y, sym)));
        assert_eq!(primitives[5].and_then(|n| s.number_value(n)), Some(1.0));
        assert_eq!(primitives[6].and_then(|n| s.number_value(n)), Some(3.0));
        assert!(primitives[7..].iter().all(Option::is_none));
        check!(s, "!ran");
        eval::<R>(s, "for (const [p, k, d] of saved) if (d) Object.defineProperty(p, k, d); else delete p[k]");

        // entries: a map's and a set's in insertion order, the first `max`; nothing the page
        // replaced runs, and anything else has none
        let code = "globalThis.ran = false; globalThis.saved = []; \
                    for (const C of [Map, Set]) for (const k of ['entries', 'values', 'keys', 'forEach', Symbol.iterator]) { \
                      saved.push([C.prototype, k, C.prototype[k]]); \
                      C.prototype[k] = () => { ran = true; return [][Symbol.iterator]() } } \
                    class M extends Map {} \
                    const m = new M([['a', 1], ['gone', 0], ['b', 2], ['c', 3]]); m.delete('gone'); \
                    m.entries = () => { ran = true }; m";
        let map = eval::<R>(s, code);
        let map = s.as_object(map).unwrap();
        let entries = s.entries(map, 10).unwrap();
        let texts: Vec<String> = entries
            .iter()
            .map(|&(k, v)| format!("{}={}", s.to_string(k).unwrap(), s.to_string(v).unwrap()))
            .collect();
        assert_eq!(texts, ["a=1", "b=2", "c=3"]);
        assert_eq!(s.entries(map, 2).unwrap().len(), 2);
        assert!(s.entries(map, 0).unwrap().is_empty());
        let set = eval::<R>(s, "new Set(['x', 'y'])");
        let set = s.as_object(set).unwrap();
        let entries = s.entries(set, 10).unwrap();
        let texts: Vec<String> = entries
            .iter()
            .map(|&(k, v)| format!("{}={}", s.to_string(k).unwrap(), s.to_string(v).unwrap()))
            .collect();
        assert_eq!(texts, ["x=x", "y=y"]);
        check!(s, "ran === false");
        eval::<R>(s, "for (const [p, k, f] of saved) p[k] = f");
        for code in [
            "new Proxy(new Map([[1, 2]]), {})",
            "new WeakMap()",
            "new Map([[1, 2]]).entries()",
            "[[1, 2]]",
            "({ 0: 1 })",
        ] {
            let other = eval::<R>(s, code);
            let other = s.as_object(other).unwrap();
            assert!(s.entries(other, 10).unwrap().is_empty(), "{code}");
        }

        // proxy_target and prototype: no trap runs
        let target = eval::<R>(s, "globalThis.target = {}");
        let proxy = eval::<R>(
            s,
            "globalThis.trapped = 0; new Proxy(target, { getPrototypeOf() { trapped++; return null } })",
        );
        let proxy = s.as_object(proxy).unwrap();
        let got = s.proxy_target(proxy).unwrap();
        assert!(s.strict_equals(got, target));
        assert!(s.prototype(proxy).is_none());
        let target = s.as_object(target).unwrap();
        assert!(s.proxy_target(target).is_none());
        let prototype = s.prototype(target).unwrap();
        put::<R>(s, "proto", prototype.into());
        check!(s, "proto === Object.prototype && trapped === 0");
        let revoked = eval::<R>(s, "(() => { const r = Proxy.revocable({}, {}); r.revoke(); return r.proxy })()");
        let revoked = s.as_object(revoked).unwrap();
        let got = s.proxy_target(revoked).unwrap();
        assert_eq!(s.kind(got), ValueKind::Null);
        let bare = eval::<R>(s, "Object.create(null)");
        let bare = s.as_object(bare).unwrap();
        assert!(s.prototype(bare).is_none());

        // symbol and get_key: a symbol key, getters run
        let tag = s.symbol(WellKnownSymbol::ToStringTag);
        put::<R>(s, "tag", tag);
        check!(s, "tag === Symbol.toStringTag");
        let math = eval::<R>(s, "Math");
        let math = s.as_object(math).unwrap();
        let got = s.get_key(math, tag).unwrap();
        assert_eq!(s.to_string(got).unwrap(), "Math");
        let getter = eval::<R>(s, "({ get [Symbol.toStringTag]() { return 'G' }, 1: 'one' })");
        let getter = s.as_object(getter).unwrap();
        let got = s.get_key(getter, tag).unwrap();
        assert_eq!(s.to_string(got).unwrap(), "G");
        let one = s.number(1.0);
        let got = s.get_key(getter, one).unwrap();
        assert_eq!(s.to_string(got).unwrap(), "one");

        // has_own_key: own properties only, enumerable or not, symbols too; a proxy's trap runs
        let owner = eval::<R>(
            s,
            "Object.defineProperty(Object.create({ inherited: 1 }), 'hidden', { value: 1 })",
        );
        let owner = s.as_object(owner).unwrap();
        for (name, own) in [("hidden", true), ("inherited", false), ("missing", false)] {
            let key = s.string(name).unwrap();
            assert_eq!(s.has_own_key(owner, key.into()).unwrap(), own, "{name}");
        }
        assert!(s.has_own_key(math, tag).unwrap());
        let array = eval::<R>(s, "[5]");
        let array = s.as_object(array).unwrap();
        let zero = s.number(0.0);
        assert!(s.has_own_key(array, zero).unwrap() && !s.has_own_key(array, one).unwrap());
        let trapped = eval::<R>(
            s,
            "new Proxy({}, { getOwnPropertyDescriptor() { throw new Error('own') } })",
        );
        let trapped = s.as_object(trapped).unwrap();
        let key = s.string("a").unwrap();
        assert!(matches!(
            s.try_catch(|s| s.has_own_key(trapped, key.into())),
            Err(Caught::Exception { .. })
        ));

        // is_own_enumerable: own and enumerable only
        let tagged = eval::<R>(
            s,
            "Object.defineProperty(Object.create({ up: 1, [Symbol.toStringTag]: 'U' }), 'hidden', { value: 1 })",
        );
        let tagged = s.as_object(tagged).unwrap();
        for (name, enumerable) in [("hidden", false), ("up", false), ("missing", false)] {
            let key = s.string(name).unwrap();
            assert_eq!(s.is_own_enumerable(tagged, key.into()).unwrap(), enumerable, "{name}");
        }
        assert!(!s.is_own_enumerable(tagged, tag).unwrap());
        let own = eval::<R>(s, "({ a: 1, [Symbol.toStringTag]: 'T' })");
        let own = s.as_object(own).unwrap();
        assert!(s.is_own_enumerable(own, tag).unwrap() && !s.is_own_enumerable(math, tag).unwrap());
        let key = s.string("a").unwrap();
        assert!(s.is_own_enumerable(own, key.into()).unwrap());

        // own_value: an own data property's value; no getter runs, nothing inherited
        let held = eval::<R>(
            s,
            "globalThis.ran = false; Object.defineProperties(Object.create({ up: 1 }), { d: { value: 7 }, \
               g: { get() { ran = true; return 1 } } })",
        );
        let held = s.as_object(held).unwrap();
        // a descriptor of g inherits this; it is no data property
        eval::<R>(s, "Object.prototype.value = 'inherited'");
        let key = s.string("d").unwrap();
        let got = s.own_value(held, key.into()).unwrap().unwrap();
        assert_eq!(s.number_value(got), Some(7.0));
        for name in ["g", "up", "missing"] {
            let key = s.string(name).unwrap();
            assert!(s.own_value(held, key.into()).unwrap().is_none(), "{name}");
        }
        check!(s, "!ran");
        eval::<R>(s, "delete Object.prototype.value");

        // symbol_keys: own enumerable symbol keys only
        let symbols = eval::<R>(
            s,
            "globalThis.own = Symbol('own'); Object.defineProperty(Object.assign(Object.create({ [Symbol('up')]: 1 }), \
               { a: 1, [own]: 2 }), Symbol('hidden'), { value: 3 })",
        );
        let symbols = s.as_object(symbols).unwrap();
        let keys = s.symbol_keys(symbols).unwrap();
        let length = s.get(keys, "length").unwrap();
        assert_eq!(s.number_value(length), Some(1.0));
        let first = s.get_index(keys, 0).unwrap();
        let own = eval::<R>(s, "own");
        assert!(s.strict_equals(first, own));
        let plain = eval::<R>(s, "({ a: 1 })");
        let plain = s.as_object(plain).unwrap();
        let keys = s.symbol_keys(plain).unwrap();
        let length = s.get(keys, "length").unwrap();
        assert_eq!(s.number_value(length), Some(0.0));

        // own_accessor: what an own accessor has; no getter runs, nothing inherited, and a
        // descriptor's inherited `get` does not count
        let held = eval::<R>(
            s,
            "Object.defineProperties(Object.create({ get up() { ran = true } }), { d: { value: 7 }, \
               g: { get() { ran = true } }, s: { set(v) {} }, b: { get() { ran = true }, set(v) {} }, \
               n: { get: undefined }, [Symbol.iterator]: { get() { ran = true } } })",
        );
        let held = s.as_object(held).unwrap();
        eval::<R>(s, "Object.prototype.get = () => 1");
        let cases = [
            ("g", Some(Accessor::Getter)),
            ("s", Some(Accessor::Setter)),
            ("b", Some(Accessor::Both)),
            ("n", None),
            ("d", None),
            ("up", None),
            ("missing", None),
        ];
        for (name, accessor) in cases {
            let key = s.string(name).unwrap();
            assert_eq!(s.own_accessor(held, key.into()).unwrap(), accessor, "{name}");
        }
        let iterator = s.symbol(WellKnownSymbol::Iterator);
        assert_eq!(s.own_accessor(held, iterator).unwrap(), Some(Accessor::Getter));
        check!(s, "!ran");
        eval::<R>(s, "delete Object.prototype.get");
        let key = s.string("a").unwrap();
        assert!(matches!(
            s.try_catch(|s| s.own_accessor(trapped, key.into())),
            Err(Caught::Exception { .. })
        ));

        // is_class_constructor: by the source text, which no toString a page sets changes
        let cases = [
            ("(class K {})", true),
            ("(class extends Array {})", true),
            ("(class K { static toString() { return 'function () {}' } })", true),
            ("(class /* ( */ K {})", true),
            ("(class K { m() { return [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27] } })", true),
            ("(function classy() {})", false),
            ("(classy => {})", false),
            ("(class_ => ({}))", false),
            ("(class$ => {})", false),
            ("(class1 => {})", false),
            ("(async classes => {})", false),
            ("({ class() {} }).class", false),
            ("({ class /* c */ () {} }).class", false),
            ("(class\u{feff}/* ( */ K {})", true),
            // a combining mark, a connector and a joiner continue an identifier
            ("(class\u{301} => {})", false),
            ("(class\u{203f}x => {})", false),
            ("(class\u{200d} => {})", false),
            ("(class{})", true),
            ("(class\nK {})", true),
            ("(class/**/K {})", true),
            ("(class\u{feff}K {})", true),
            ("(() => 1)", false),
            ("Array", false),
            ("(class K {}).bind(null)", false),
        ];
        for (code, class) in cases {
            let value = eval::<R>(s, code);
            let function = s.as_function(value).unwrap();
            assert_eq!(s.is_class_constructor(function), class, "{code}");
        }
    });
}

fn check_prototypes<R: Runtime>() {
    realm::<R>().enter(|s| {
        let object = s.new_object().unwrap();
        put::<R>(s, "obj", object.into());
        let proto = eval::<R>(s, "globalThis.proto = { inherited: 1 }");
        let proto = s.as_object(proto).unwrap();
        assert!(s.set_prototype(object, Some(proto)).unwrap());
        check!(s, "Object.getPrototypeOf(obj) === proto && obj.inherited === 1");
        assert!(s.set_prototype(object, None).unwrap());
        check!(s, "Object.getPrototypeOf(obj) === null && !('toString' in obj)");

        // what a page put on the globals is not called
        eval::<R>(
            s,
            "Object.setPrototypeOf = Reflect.setPrototypeOf = () => { throw new Error('replaced') }; \
             Object.defineProperty(Object.prototype, '__proto__', { set() { throw new Error('replaced') } })",
        );
        assert!(s.set_prototype(object, Some(proto)).unwrap());
        check!(s, "Object.getPrototypeOf(obj) === proto");

        // refused: false, nothing thrown, nothing changed
        let other = eval::<R>(s, "globalThis.other = {}");
        let other = s.as_object(other).unwrap();
        eval::<R>(s, "Object.preventExtensions(obj)");
        assert!(
            !s.set_prototype(object, Some(other)).unwrap(),
            "a non-extensible object"
        );
        assert!(s.set_prototype(object, Some(proto)).unwrap(), "the prototype it has");
        check!(s, "Object.getPrototypeOf(obj) === proto");
        let cycle = eval::<R>(s, "globalThis.child = Object.create(other)");
        let cycle = s.as_object(cycle).unwrap();
        assert!(!s.set_prototype(other, Some(cycle)).unwrap(), "a cycle");
        check!(s, "Object.getPrototypeOf(other) === Object.prototype");
        let object_prototype = eval::<R>(s, "Object.prototype");
        let object_prototype = s.as_object(object_prototype).unwrap();
        assert!(
            !s.set_prototype(object_prototype, Some(other)).unwrap(),
            "Object.prototype's is immutable"
        );

        // a proxy's trap runs: its answer, or its exception
        let refusing = eval::<R>(s, "new Proxy({}, { setPrototypeOf() { return false } })");
        let refusing = s.as_object(refusing).unwrap();
        assert!(!s.set_prototype(refusing, Some(other)).unwrap());
        let seen = eval::<R>(
            s,
            "new Proxy({}, { setPrototypeOf(t, p) { globalThis.seen = p; return true } })",
        );
        let seen = s.as_object(seen).unwrap();
        assert!(s.set_prototype(seen, Some(other)).unwrap());
        check!(s, "globalThis.seen === other");
        let throwing = eval::<R>(
            s,
            "new Proxy({}, { setPrototypeOf() { throw new RangeError('trap') } })",
        );
        let throwing = s.as_object(throwing).unwrap();
        let result = s.try_catch(|s| s.set_prototype(throwing, Some(other)));
        assert!(matches!(result, Err(Caught::Exception { message, .. }) if message.contains("RangeError")));

        // a class's prototype chained to a built-in's, as DOMException's is to Error's
        let constructor = s.constructor::<Unrelated>().unwrap();
        put::<R>(s, "Unrelated", constructor.into());
        let prototype = s.get(constructor.into(), "prototype").unwrap();
        let prototype = s.as_object(prototype).unwrap();
        let error_prototype = eval::<R>(s, "Error.prototype");
        let error_prototype = s.as_object(error_prototype).unwrap();
        assert!(s.set_prototype(prototype, Some(error_prototype)).unwrap());
        let instance = s.new_instance::<Unrelated>(Count::default()).unwrap();
        put::<R>(s, "instance", instance.into());
        check!(
            s,
            "instance instanceof Unrelated && instance instanceof Error",
            "Object.getPrototypeOf(Unrelated.prototype) === Error.prototype",
        );
        assert!(
            s.unwrap::<Unrelated>(instance).is_some(),
            "still an instance of its class"
        );
    });
}

fn check_intrinsic_parents<R: Runtime>() {
    realm::<R>().enter(|s| {
        // before any class is set up, the page hides `Error`; the class still gets the
        // realm's own prototype
        eval::<R>(
            s,
            "globalThis.original = Error; \
             Object.defineProperty(globalThis, 'Error', { get() { throw new TypeError('read') } })",
        );
        // first use through a subclass instance: the parent is set up on the way
        let sub = s.new_instance::<SubFaulty>(Count::default()).unwrap();
        put::<R>(s, "sub", sub.into());
        let faulty = s.constructor::<Faulty>().unwrap();
        put::<R>(s, "Faulty", faulty.into());
        let sub_faulty = s.constructor::<SubFaulty>().unwrap();
        put::<R>(s, "SubFaulty", sub_faulty.into());
        let instance = s.new_instance::<Faulty>(Count::default()).unwrap();
        put::<R>(s, "instance", instance.into());
        check!(
            s,
            "Object.getPrototypeOf(Faulty.prototype) === original.prototype",
            "Object.getPrototypeOf(SubFaulty.prototype) === Faulty.prototype",
            "instance instanceof original && instance instanceof Faulty",
            "sub instanceof original && sub instanceof Faulty && sub instanceof SubFaulty",
            "Object.getPrototypeOf(Faulty) === Function.prototype",
            "Object.getPrototypeOf(SubFaulty) === Faulty",
            "Object.prototype.toString.call(instance) === '[object Faulty]'",
        );
        assert!(s.unwrap::<Faulty>(instance).is_some());
        assert!(s.unwrap::<Faulty>(sub).is_some());

        let torn = s.constructor::<Torn>().unwrap();
        put::<R>(s, "Torn", torn.into());
        let base = s.constructor::<Base>().unwrap();
        put::<R>(s, "Base", base.into());
        let unrelated = s.constructor::<Unrelated>().unwrap();
        put::<R>(s, "Unrelated", unrelated.into());
        check!(
            s,
            "Object.getPrototypeOf(Torn.prototype) === Base.prototype",
            "Object.getPrototypeOf(Base.prototype) === Object.prototype",
            "Object.getPrototypeOf(Unrelated.prototype) === Object.prototype",
        );
    });

    // another realm: its own Error.prototype, the class set up again there
    realm::<R>().enter(|s| {
        let faulty = s.constructor::<Faulty>().unwrap();
        put::<R>(s, "Faulty", faulty.into());
        check!(
            s,
            "Object.getPrototypeOf(Faulty.prototype) === Error.prototype",
            "(() => { try { throw Reflect.construct(Object, [], Faulty) } catch (x) { return x instanceof Error } })()",
        );
    });
}

fn add<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let a = <f64 as FromJs<'_, R>>::from_js(s, args.get(0))?;
    let b = <f64 as FromJs<'_, R>>::from_js(s, args.get(1))?;
    Ok(s.number(a + b))
}

/// What the call saw: `[this, argument count, argument 5 is undefined, new.target given]`.
fn describe_call<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let past_end = args.get(5);
    let values = [
        args.this(),
        s.number(args.len() as f64),
        {
            let undefined = s.kind(past_end) == ValueKind::Undefined;
            s.boolean(undefined && !args.is_empty())
        },
        s.boolean(args.new_target().is_some()),
    ];
    Ok(s.new_array(&values)?.into())
}

fn fail<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    Err(s.throw_error(ErrorKind::RangeError, "out of range"))
}

/// Calls its argument, passing on what it throws.
fn call_it<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let Some(f) = s.as_function(args.get(0)) else {
        return Err(s.throw_error(ErrorKind::TypeError, "not a function"));
    };
    let this = s.undefined();
    s.call(f, this, &[])
}

fn check_functions<R: Runtime>() {
    realm::<R>().enter(|s| {
        install::<R>(s, "add", 2, add::<R>);
        install::<R>(s, "describeCall", 0, describe_call::<R>);
        install::<R>(s, "fail", 0, fail::<R>);
        install::<R>(s, "callIt", 1, call_it::<R>);

        check!(
            s,
            "add(2, 3) === 5",
            "add.name === 'add' && add.length === 2",
            "typeof add === 'function'",
            "Number.isNaN(add())",
        );

        // the receiver, the arguments, undefined past the end, no new.target in a call
        check!(
            s,
            "(() => { const o = {}; const r = describeCall.call(o, 1, 2); \
               return r[0] === o && r[1] === 2 && r[2] === true && r[3] === false })()",
        );
        // natives are not constructors
        assert!(thrown::<R>(s, "new add(1, 2)").contains("TypeError"));

        // an exception thrown in Rust reaches JS
        assert_eq!(
            text::<R>(s, "try { fail() } catch (e) { e instanceof RangeError && e.message }"),
            "out of range"
        );
        // a JS exception passes through Rust with `?`, unchanged
        check!(
            s,
            "(() => { const e = new Error('inner'); try { callIt(() => { throw e }) } catch (c) { return c === e } })()",
        );

        // calling and constructing JS functions from Rust
        let f = eval::<R>(s, "(function (a, b) { return this.base + a * b })");
        let f = s.as_function(f).unwrap();
        let this = eval::<R>(s, "({ base: 100 })");
        let args = [s.number(6.0), s.number(7.0)];
        let result = s.call(f, this, &args).unwrap();
        assert_eq!(s.number_value(result), Some(142.0));

        let class = eval::<R>(s, "(class { constructor(x) { this.x = x } })");
        let class = s.as_function(class).unwrap();
        let x = s.string("made").unwrap();
        let made = s.construct(class, &[x.into()]).unwrap();
        let got = s.get(made, "x").unwrap();
        assert_eq!(s.to_string(got).unwrap(), "made");

        // a throwing call from Rust is `Err`
        let thrower = eval::<R>(s, "(function () { throw 1 })");
        let thrower = s.as_function(thrower).unwrap();
        let undefined = s.undefined();
        assert!(s.try_catch(|s| s.call(thrower, undefined, &[])).is_err());
    });
}

fn rethrow<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let f = s.as_function(args.get(0)).unwrap();
    let this = s.undefined();
    match s.try_catch(|s| s.call(f, this, &[])) {
        Ok(value) => Ok(value),
        Err(Caught::Exception { value, .. }) => Err(s.throw(value)),
        // passed on, never handled
        Err(Caught::Terminated(_)) => Err(Thrown::pending()),
    }
}

fn check_exceptions<R: Runtime>() {
    realm::<R>().enter(|s| {
        // what was thrown, as a console shows it, and where
        let Caught::Exception {
            value,
            message,
            position,
        } = s
            .try_catch(|s| s.evaluate("var a = 1;\n  missing()", &origin("https://example.org/a.js", 10)))
            .err()
            .unwrap()
        else {
            panic!("not an exception");
        };
        assert_eq!(message, "Uncaught ReferenceError: missing is not defined");
        assert_eq!(position.url.as_deref(), Some("https://example.org/a.js"));
        assert_eq!((position.line, position.column), (Some(12), Some(3)));
        put::<R>(s, "caught", value);
        check!(s, "caught instanceof ReferenceError");

        let message = thrown::<R>(s, "var = 1");
        assert!(message.starts_with("Uncaught SyntaxError"), "{message}");
        assert_eq!(thrown::<R>(s, "throw 'plain'"), "Uncaught plain");

        // throw and throw_error, caught by try_catch
        for (kind, name) in [
            (ErrorKind::Error, "Error"),
            (ErrorKind::TypeError, "TypeError"),
            (ErrorKind::RangeError, "RangeError"),
            (ErrorKind::ReferenceError, "ReferenceError"),
            (ErrorKind::SyntaxError, "SyntaxError"),
        ] {
            let caught = s.try_catch(|s| -> JsResult<()> { Err(s.throw_error(kind, "made in Rust")) });
            let Err(Caught::Exception { value, message, .. }) = caught else {
                panic!("{name} not caught");
            };
            assert_eq!(message, format!("Uncaught {name}: made in Rust"));
            put::<R>(s, "caught", value);
            assert!(yes::<R>(s, &format!("caught instanceof {name}")), "{name}");
        }
        let value = eval::<R>(s, "globalThis.token = { t: 1 }");
        let Err(Caught::Exception { value: caught, .. }) = s.try_catch(|s| -> JsResult<()> { Err(s.throw(value)) })
        else {
            panic!("not caught");
        };
        assert!(s.strict_equals(value, caught));

        // nothing thrown, nothing caught; and the realm goes on after a catch
        assert!(s.try_catch(|s| s.evaluate("1", &origin("a.js", 0))).is_ok());
        check!(s, "1 + 1 === 2");

        // a binding that catches and rethrows hands JS the same value
        install::<R>(s, "rethrow", 1, rethrow::<R>);
        check!(
            s,
            "(() => { const e = {}; try { rethrow(() => { throw e }) } catch (c) { return c === e } })()",
        );

        // try_catch nests: the inner one catches, the outer sees nothing
        let outer = s.try_catch(|s| {
            let inner = s.try_catch(|s| s.evaluate("throw 1", &origin("a.js", 0)));
            assert!(inner.is_err());
            s.evaluate("2", &origin("a.js", 0))
        });
        assert!(outer.is_ok());
    });
}

/// Sums its arguments in a nested scope per argument.
fn sum_nested<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let mut sum = 0.0;
    for i in 0..args.len() {
        sum += s.nested_with([args.get(i)], |inner, [value]| inner.to_number(value))?;
    }
    Ok(s.number(sum))
}

/// `{ inner: argument }`, made in a child scope.
fn wrap_nested<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    s.nested_escape([args.get(0)], |inner, [value]| {
        let wrapper = inner.new_object()?;
        inner.set(wrapper, "inner", value)?;
        Ok(wrapper.into())
    })
}

/// ToBoolean of an outer value, in a child scope.
fn truthy_nested<'s, R: Runtime>(s: &mut R::Scope<'s>, value: R::Value<'s>) -> bool {
    s.nested_with([value], |inner, [value]| inner.to_boolean(value))
}

/// Calls each listener with `event`, in a scope per listener. A listener that throws is
/// reported and the next one runs. Returns what was reported.
fn dispatch<'s, R: Runtime>(s: &mut R::Scope<'s>, listeners: &[R::Value<'s>], event: R::Value<'s>) -> Vec<String> {
    let mut reported = Vec::new();
    for &listener in listeners {
        let caught = s.nested_with([listener, event], |inner, [listener, event]| {
            let listener = inner.as_function(listener).unwrap();
            let this = inner.undefined();
            let result = inner.try_catch(|inner| inner.call(listener, this, &[event]));
            result.err().map(|caught| describe::<R>(&caught))
        });
        reported.extend(caught);
    }
    reported
}

fn check_nested<R: Runtime>() {
    realm::<R>().enter(|s| {
        // plain data out, many times over
        let mut total = 0.0;
        for i in 0..10_000 {
            total += s.nested(|inner| {
                let object = inner.new_object().unwrap();
                let n = inner.number(f64::from(i));
                inner.set(object, "n", n).unwrap();
                let n = inner.get(object, "n").unwrap();
                inner.number_value(n).unwrap()
            });
        }
        assert_eq!(total, 49_995_000.0);

        // scopes nest, and the outer one's handles stay good
        let kept = s.string("kept").unwrap();
        let depth = s.nested(|a| a.nested(|b| b.nested(|c| c.evaluate("3", &origin("a.js", 0)).is_ok())));
        assert!(depth);
        assert_eq!(s.string_text(kept), "kept");

        // in a native
        install::<R>(s, "sumNested", 0, sum_nested::<R>);
        check!(s, "sumNested(1, '2', 3.5) === 6.5");
    });
}

fn check_nested_handles<R: Runtime + Collect>() {
    realm::<R>().enter(|s| {
        // an outer value used in a child scope
        let object = s.new_object().unwrap();
        assert!(truthy_nested::<R>(s, object.into()));
        let zero = s.number(0.0);
        assert!(!truthy_nested::<R>(s, zero));
        let none = s.nested_with([], |inner, []| inner.evaluate("1", &origin("a.js", 0)).is_ok());
        assert!(none);

        // one event object for every listener
        eval::<R>(
            s,
            "var seen = []; var listeners = [\
                e => { seen.push(e) },\
                e => { seen.push(e); throw new TypeError('second') },\
                e => { seen.push(e) }]",
        );
        let mut listeners = Vec::new();
        for i in 0..3 {
            listeners.push(eval::<R>(s, &format!("listeners[{i}]")));
        }
        let event = s.new_object().unwrap();
        put::<R>(s, "event", event.into());
        let reported = dispatch::<R>(s, &listeners, event.into());
        assert_eq!(reported.len(), 1, "{reported:?}");
        assert!(reported[0].contains("TypeError: second"), "{reported:?}");
        check!(s, "seen.length === 3", "seen.every(e => e === event)");

        // an outer array filled in child scopes
        let array = s.new_array(&[]).unwrap();
        for i in 0..10_000 {
            s.nested_with([array.into()], |inner, [array]| {
                let array = inner.as_object(array).unwrap();
                let item = inner.new_object().unwrap();
                let n = inner.number(f64::from(i));
                inner.set(item, "i", n).unwrap();
                inner.set_index(array, i, item.into()).unwrap();
            });
        }
        put::<R>(s, "filled", array.into());
        check!(s, "filled.length === 10000", "filled.every((item, i) => item.i === i)");

        // ... or with values made in child scopes and set here
        let array = s.new_array(&[]).unwrap();
        for i in 0..10_000 {
            let item = s
                .nested_escape([], |inner, []| {
                    let item = inner.new_object()?;
                    let n = inner.number(f64::from(i));
                    inner.set(item, "i", n)?;
                    Ok(item.into())
                })
                .unwrap();
            s.set_index(array, i, item).unwrap();
        }
        put::<R>(s, "escaped", array.into());
        check!(
            s,
            "escaped.length === 10000",
            "escaped.every((item, i) => item.i === i)"
        );

        // an escaped value is held by this scope through a collection
        let kept = s
            .nested_escape([], |inner, []| Ok(eval::<R>(inner, "({ kept: 'yes' })")))
            .unwrap();
        R::collect(s);
        eval::<R>(s, "{ const a = []; for (let i = 0; i < 100000; i++) a.push({ i }) }");
        R::collect(s);
        put::<R>(s, "kept", kept);
        check!(s, "kept.kept === 'yes'");

        // a wrapper made around an outer value
        let target = eval::<R>(s, "({ name: 'target' })");
        let wrapper = s
            .nested_escape([target], |inner, [target]| {
                let wrapper = inner.new_object()?;
                inner.set(wrapper, "target", target)?;
                Ok(wrapper.into())
            })
            .unwrap();
        put::<R>(s, "wrapper", wrapper);
        put::<R>(s, "target", target);
        check!(s, "wrapper.target === target");

        // nothing comes out of a child that threw, and the exception is pending here
        let caught =
            s.try_catch(|s| s.nested_escape([], |inner, []| Err(inner.throw_error(ErrorKind::RangeError, "inside"))));
        match caught {
            Ok(_) => panic!("nested_escape: did not throw"),
            Err(caught) => assert!(describe::<R>(&caught).contains("RangeError: inside")),
        }

        // two levels down and back up
        let word = s.string("deep").unwrap();
        let length = s.nested_with([word.into()], |a, [word]| {
            a.nested_with([word], |b, [word]| b.to_string(word).unwrap().len())
        });
        assert_eq!(length, 4);
        let deeper = s
            .nested_escape([word.into()], |a, [word]| {
                a.nested_escape([word], |b, [word]| {
                    let text = b.to_string(word)?;
                    Ok(b.string(&format!("{text}er"))?.into())
                })
            })
            .unwrap();
        assert_eq!(s.to_string(deeper).unwrap(), "deeper");

        // an outer value given back as it is
        let same = s.nested_escape([target], |_, [target]| Ok(target)).unwrap();
        assert!(s.strict_equals(same, target));

        // one value out of a round that catches, inside a round that took it in
        let first = s.nested_with([target], |a, [target]| {
            let caught = a
                .nested_escape([target], |b, [target]| {
                    match b.try_catch(|b| b.evaluate("throw 1", &origin("a.js", 0))) {
                        Ok(_) => panic!("throw 1: did not throw"),
                        Err(Caught::Exception { value, .. }) => {
                            let pair = b.new_array(&[value, target])?;
                            Ok(pair.into())
                        }
                        Err(Caught::Terminated(ended)) => panic!("{ended}"),
                    }
                })
                .unwrap();
            let pair = a.as_object(caught).unwrap();
            let first = a.get_index(pair, 0).unwrap();
            let second = a.get_index(pair, 1).unwrap();
            assert!(a.strict_equals(second, target));
            a.number_value(first)
        });
        assert_eq!(first, Some(1.0));

        // in a native, many calls from one script
        install::<R>(s, "wrapNested", 1, wrap_nested::<R>);
        check!(
            s,
            "const wraps = []; for (let i = 0; i < 1000; i++) wraps.push(wrapNested({ i }));\
             wraps.every((w, i) => w.inner.i === i)",
        );
    });
}

/// The data of the test classes that hold no JS value.
#[derive(Default, Trace)]
struct Count {
    count: Cell<u32>,
    step: Cell<u32>,
}

fn this_as<'s, R: Runtime, C: Class<R>>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<&'s C::Data> {
    match s.as_object(args.this()).and_then(|this| s.unwrap::<C>(this)) {
        Some(data) => Ok(data),
        None => Err(s.throw_error(ErrorKind::TypeError, "Illegal invocation")),
    }
}

fn increment<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = this_as::<R, Counter>(s, args)?;
    let by = <Option<u32> as FromJs<'_, R>>::from_js(s, args.get(0))?.unwrap_or(data.step.get().max(1));
    data.count.set(data.count.get() + by);
    Ok(s.undefined())
}

fn count<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = this_as::<R, Counter>(s, args)?;
    Ok(s.number(f64::from(data.count.get())))
}

fn step<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = this_as::<R, Counter>(s, args)?;
    Ok(s.number(f64::from(data.step.get())))
}

fn set_step<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = this_as::<R, Counter>(s, args)?;
    data.step.set(<u32 as FromJs<'_, R>>::from_js(s, args.get(0))?);
    Ok(s.undefined())
}

fn create_counter<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    Ok(s.new_instance::<Counter>(Count::default())?.into())
}

fn kind<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    // a static's receiver is the constructor
    let this = args.this();
    let name = match s.as_object(this) {
        Some(this) => s.get(this, "name")?,
        None => s.undefined(),
    };
    let name = s.to_string(name)?;
    Ok(s.string(&format!("kind of {name}"))?.into())
}

struct Counter;

impl<R: Runtime> Class<R> for Counter {
    type Data = Count;
    const NAME: &'static str = "Counter";
    const MEMBERS: &'static [Member<R>] = &[
        Member::operation("increment", 0, increment::<R>),
        Member::readonly_attribute("count", count::<R>),
        Member::attribute("step", step::<R>, set_step::<R>),
        Member::constant("ONE", Constant::Number(1.0)),
        Member::constant("YES", Constant::Bool(true)),
        Member::Operation {
            name: "secret",
            length: 0,
            call: count::<R>,
            flags: MemberFlags {
                hidden: true,
                unforgeable: false,
            },
            fast: None,
        },
        Member::Attribute {
            name: "id",
            get: count::<R>,
            set: None,
            flags: MemberFlags {
                hidden: false,
                unforgeable: true,
            },
            fast: None,
        },
        Member::Operation {
            name: "idOf",
            length: 0,
            call: count::<R>,
            flags: MemberFlags {
                hidden: false,
                unforgeable: true,
            },
            fast: None,
        },
    ];
    const STATICS: &'static [Member<R>] = &[
        Member::operation("create", 0, create_counter::<R>),
        Member::readonly_attribute("kind", kind::<R>),
        Member::constant("LIMIT", Constant::Number(10.0)),
    ];
}

/// A subclass of `Counter` with an unforgeable member of its own.
struct SubCounter;

impl<R: Runtime> Class<R> for SubCounter {
    type Data = Count;
    const NAME: &'static str = "SubCounter";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Counter>);
    const MEMBERS: &'static [Member<R>] = &[Member::Attribute {
        name: "subId",
        get: count::<R>,
        set: None,
        flags: MemberFlags {
            hidden: false,
            unforgeable: true,
        },
        fast: None,
    }];
}

/// Two levels below `Counter`, with no members.
struct LeafCounter;

impl<R: Runtime> Class<R> for LeafCounter {
    type Data = Count;
    const NAME: &'static str = "LeafCounter";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, SubCounter>);
}

/// Whether argument 0 unwraps as `C`.
fn is<'s, R: Runtime, C: Class<R>>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let is = s
        .as_object(args.get(0))
        .and_then(|object| s.unwrap::<C>(object))
        .is_some();
    Ok(s.boolean(is))
}

fn base_only<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = this_as::<R, Base>(s, args)?;
    data.count.set(data.count.get() + 1);
    Ok(s.number(f64::from(data.count.get())))
}

fn derived_only<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = this_as::<R, Derived>(s, args)?;
    Ok(s.number(f64::from(data.count.get()) * 100.0))
}

struct Base;

impl<R: Runtime> Class<R> for Base {
    type Data = Count;
    const NAME: &'static str = "Base";
    const MEMBERS: &'static [Member<R>] = &[Member::operation("baseOnly", 0, base_only::<R>)];
    const STATICS: &'static [Member<R>] = &[Member::constant("BASE", Constant::Number(3.0))];
}

struct Derived;

impl<R: Runtime> Class<R> for Derived {
    type Data = Count;
    const NAME: &'static str = "Derived";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Base>);
    const MEMBERS: &'static [Member<R>] = &[Member::operation("derivedOnly", 0, derived_only::<R>)];
}

/// Two levels down, for the class chain.
struct Leaf;

impl<R: Runtime> Class<R> for Leaf {
    type Data = Count;
    const NAME: &'static str = "Leaf";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Derived>);
}

/// Same data as `Base`, not related to it.
struct Unrelated;

impl<R: Runtime> Class<R> for Unrelated {
    type Data = Count;
    const NAME: &'static str = "Unrelated";
}

/// Its prototype inherits from `Error.prototype`, as DOMException's does.
struct Faulty;

impl<R: Runtime> Class<R> for Faulty {
    type Data = Count;
    const NAME: &'static str = "Faulty";
    const INTRINSIC_PARENT: Option<Intrinsic> = Some(Intrinsic::Error);
}

/// A subclass of `Faulty`: reaches `Error.prototype` through it.
struct SubFaulty;

impl<R: Runtime> Class<R> for SubFaulty {
    type Data = Count;
    const NAME: &'static str = "SubFaulty";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Faulty>);
}

/// A parent and a built-in prototype both: the parent wins.
struct Torn;

impl<R: Runtime> Class<R> for Torn {
    type Data = Count;
    const NAME: &'static str = "Torn";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Base>);
    const INTRINSIC_PARENT: Option<Intrinsic> = Some(Intrinsic::Error);
}

/// Claims `Base` as its parent but carries other data, with no `UPCAST`: refused at setup.
struct Mismatched;

impl<R: Runtime> Class<R> for Mismatched {
    type Data = Pt;
    const NAME: &'static str = "Mismatched";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Base>);
}

#[derive(Trace)]
struct Pt {
    x: f64,
    y: f64,
}

fn point_new<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    assert!(args.new_target().is_some(), "a constructor is called with new.target");
    let x = <f64 as FromJs<'_, R>>::from_js(s, args.get(0))?;
    let y = <f64 as FromJs<'_, R>>::from_js(s, args.get(1))?;
    Ok(s.new_instance::<Point>(Pt { x, y })?.into())
}

fn point_sum<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = this_as::<R, Point>(s, args)?;
    Ok(s.number(data.x + data.y))
}

struct Point;

impl<R: Runtime> Class<R> for Point {
    type Data = Pt;
    const NAME: &'static str = "Point";
    const CONSTRUCTOR: Constructor<R> = Constructor::Native {
        length: 2,
        call: point_new::<R>,
    };
    const MEMBERS: &'static [Member<R>] = &[Member::readonly_attribute("sum", point_sum::<R>)];
}

/// Returns its argument when given one, and a new instance otherwise.
fn echo_new<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    if !args.is_empty() {
        return Ok(args.get(0));
    }
    Ok(s.new_instance::<Echo>(Pt { x: 0.0, y: 0.0 })?.into())
}

struct Echo;

impl<R: Runtime> Class<R> for Echo {
    type Data = Pt;
    const NAME: &'static str = "Echo";
    const CONSTRUCTOR: Constructor<R> = Constructor::Native {
        length: 1,
        call: echo_new::<R>,
    };
}

/// Makes an instance, then calls its argument: constructor steps that run JS.
fn calling_new<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let instance = s.new_instance::<Calling>(Pt { x: 0.0, y: 0.0 })?;
    if let Some(f) = s.as_function(args.get(0)) {
        let this = s.undefined();
        s.call(f, this, &[])?;
    }
    Ok(instance.into())
}

struct Calling;

impl<R: Runtime> Class<R> for Calling {
    type Data = Pt;
    const NAME: &'static str = "Calling";
    const CONSTRUCTOR: Constructor<R> = Constructor::Native {
        length: 1,
        call: calling_new::<R>,
    };
}

/// Calls its argument, then makes its instance: constructor steps that run JS first.
fn late_new<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    if let Some(f) = s.as_function(args.get(0)) {
        let this = s.undefined();
        s.call(f, this, &[])?;
    }
    Ok(s.new_instance::<Late>(Pt { x: 0.0, y: 0.0 })?.into())
}

/// A `Late` made by a plain native, not by the constructor.
fn make_late<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    Ok(s.new_instance::<Late>(Pt { x: 0.0, y: 0.0 })?.into())
}

struct Late;

impl<R: Runtime> Class<R> for Late {
    type Data = Pt;
    const NAME: &'static str = "Late";
    const CONSTRUCTOR: Constructor<R> = Constructor::Native {
        length: 1,
        call: late_new::<R>,
    };
}

fn check_classes<R: Runtime>() {
    realm::<R>().enter(|s| {
        for (name, constructor) in [
            ("Counter", s.constructor::<Counter>().unwrap()),
            ("Base", s.constructor::<Base>().unwrap()),
            ("Derived", s.constructor::<Derived>().unwrap()),
            ("Leaf", s.constructor::<Leaf>().unwrap()),
            ("Unrelated", s.constructor::<Unrelated>().unwrap()),
            ("Point", s.constructor::<Point>().unwrap()),
            ("Echo", s.constructor::<Echo>().unwrap()),
            ("Calling", s.constructor::<Calling>().unwrap()),
            ("Late", s.constructor::<Late>().unwrap()),
        ] {
            put::<R>(s, name, constructor.into());
        }
        install::<R>(s, "isBase", 1, is::<R, Base>);
        install::<R>(s, "isDerived", 1, is::<R, Derived>);
        install::<R>(s, "isLeaf", 1, is::<R, Leaf>);
        install::<R>(s, "isUnrelated", 1, is::<R, Unrelated>);
        install::<R>(s, "isCounter", 1, is::<R, Counter>);
        install::<R>(s, "isPoint", 1, is::<R, Point>);
        install::<R>(s, "makeLate", 0, make_late::<R>);

        // members, on the prototype once
        let a = s.new_instance::<Counter>(Count::default()).unwrap();
        let b = s.new_instance::<Counter>(Count::default()).unwrap();
        put::<R>(s, "a", a.into());
        put::<R>(s, "b", b.into());
        check!(
            s,
            "a.increment(), a.increment(), a.count === 2 && b.count === 0",
            "a.increment === b.increment && Object.getPrototypeOf(a) === Counter.prototype",
            "a instanceof Counter",
            "(a.step = 5, a.increment(), a.count === 7 && a.step === 5)",
            "Object.prototype.toString.call(a) === '[object Counter]'",
            "JSON.stringify(Object.getOwnPropertyDescriptor(Counter.prototype, Symbol.toStringTag)) === \
             '{\"value\":\"Counter\",\"writable\":false,\"enumerable\":false,\"configurable\":true}'",
            "Counter.name === 'Counter' && Counter.prototype.increment.name === 'increment'",
            "Counter.prototype.increment.length === 0",
            "typeof Object.getOwnPropertyDescriptor(Counter.prototype, 'count').get === 'function'",
            "Object.getOwnPropertyDescriptor(Counter.prototype, 'count').set === undefined",
        );
        // a readonly attribute ignores sloppy writes and throws on strict ones
        check!(s, "(a.count = 99, a.count === 7)");
        assert!(thrown::<R>(s, "'use strict'; a.count = 1").contains("TypeError"));
        // methods are not constructors
        assert!(thrown::<R>(s, "new a.increment()").contains("TypeError"));
        // the data is the same object every time
        let first = s.unwrap::<Counter>(a).unwrap() as *const Count;
        let again = s.unwrap::<Counter>(a).unwrap() as *const Count;
        assert_eq!(first, again);
        assert_eq!(s.unwrap::<Counter>(a).unwrap().count.get(), 7);

        // constants, on the prototype and the constructor
        for code in [
            "Object.getOwnPropertyDescriptor(Counter.prototype, 'ONE')",
            "Object.getOwnPropertyDescriptor(Counter, 'ONE')",
            "Object.getOwnPropertyDescriptor(Counter, 'LIMIT')",
        ] {
            let json = text::<R>(s, &format!("JSON.stringify({code})"));
            let value = if code.contains("LIMIT") { 10 } else { 1 };
            assert_eq!(
                json,
                format!(r#"{{"value":{value},"writable":false,"enumerable":true,"configurable":false}}"#),
                "{code}"
            );
        }
        check!(s, "a.ONE === 1 && a.YES === true && Counter.YES === true");

        // statics
        check!(
            s,
            "isCounter(Counter.create()) && Counter.create() instanceof Counter",
            "Counter.kind === 'kind of Counter'",
            "Counter.create !== Counter.create() && !('create' in a)",
        );

        // hidden and unforgeable members
        check!(
            s,
            "!Object.keys(Counter.prototype).includes('secret') && a.secret() === 7",
            "Object.keys(Counter.prototype).includes('increment')",
            "Object.getOwnPropertyNames(a).includes('id') && a.id === 7",
            "Object.getOwnPropertyDescriptor(a, 'id').configurable === false",
            "!Object.getOwnPropertyNames(a).includes('count')",
        );
        // a subclass's instances have the unforgeable members of every class above it
        let sub = s.new_instance::<SubCounter>(Count::default()).unwrap();
        let leaf = s.new_instance::<LeafCounter>(Count::default()).unwrap();
        put::<R>(s, "subCounter", sub.into());
        put::<R>(s, "leafCounter", leaf.into());
        check!(
            s,
            "Object.getOwnPropertyDescriptor(subCounter, 'id').configurable === false",
            "Object.hasOwn(subCounter, 'subId') && !Object.hasOwn(subCounter, 'increment')",
            "Object.getOwnPropertyDescriptor(leafCounter, 'id').configurable === false",
            "Object.getOwnPropertyDescriptor(leafCounter, 'subId').configurable === false",
            "(d => !d.configurable && !d.writable)(Object.getOwnPropertyDescriptor(leafCounter, 'idOf'))",
            // each once
            "Object.getOwnPropertyNames(leafCounter).length === 3",
        );

        // Illegal constructor: the interface object is there, `new` throws
        let message = thrown::<R>(s, "new Counter()");
        assert!(
            message.contains("TypeError") && message.contains("Illegal constructor"),
            "{message}"
        );
        assert!(thrown::<R>(s, "Counter()").contains("TypeError"));
        check!(
            s,
            "typeof Counter === 'function'",
            "Object.getOwnPropertyDescriptor(Counter, 'prototype').writable === false",
        );

        // a native constructor
        check!(
            s,
            "new Point(2, 3).sum === 5 && new Point(1, 1) instanceof Point",
            "isPoint(new Point(0, 0)) && Point.length === 2",
            "Object.getPrototypeOf(new Point(1, 1)) === Point.prototype",
            // a JS subclass gets its own prototype, with the native data under it
            "(() => { class Sub extends Point { twice() { return this.sum * 2 } } \
               const p = new Sub(1, 2); \
               return Object.getPrototypeOf(p) === Sub.prototype && p.twice() === 6 && isPoint(p) })()",
            "Object.getPrototypeOf(Reflect.construct(Point, [1, 1], Object)) === Object.prototype",
        );
        assert!(thrown::<R>(s, "Point(1, 2)").contains("TypeError"));
        // what a constructor returns that it did not make keeps its prototype
        check!(
            s,
            "(() => { const o = {}; return new Echo(o) === o && Object.getPrototypeOf(o) === Object.prototype })()",
            "(() => { class Sub extends Echo {} \
               const e = new Echo(), o = {}; \
               return Object.getPrototypeOf(e) === Echo.prototype && new Sub(e) === e \
                 && Object.getPrototypeOf(e) === Echo.prototype && new Sub(o) === o \
                 && Object.getPrototypeOf(o) === Object.prototype \
                 && Object.getPrototypeOf(new Sub()) === Sub.prototype })()",
            "(() => { const e = new Echo(); \
               return Reflect.construct(Echo, [e], Object) === e && Object.getPrototypeOf(e) === Echo.prototype \
                 && Object.getPrototypeOf(Reflect.construct(Echo, [], Object)) === Object.prototype })()",
        );

        // a constructor that returns no object throws, instead of handing out the receiver,
        // which wraps no data
        for code in [
            "new Echo(1)",
            "new Echo(undefined)",
            "new Echo(null)",
            "new Echo('s')",
            "new (class extends Echo {})(1)",
            "Reflect.construct(Echo, [1], Object)",
        ] {
            let message = thrown::<R>(s, code);
            assert!(message.contains("TypeError"), "{code}: {message}");
        }

        // new.target's prototype is read once, before the constructor runs: V8 reads it
        // for the call's receiver
        check!(
            s,
            "(() => { const log = []; \
               const target = new Proxy(function () {}, { get(t, key) { \
                 if (key === 'prototype') log.push('prototype'); return Reflect.get(t, key) } }); \
               const c = Reflect.construct(Calling, [() => log.push('steps')], target); \
               return log.join() === 'prototype,steps' \
                 && Object.getPrototypeOf(c) === Reflect.get(target, 'prototype') })()",
            "(() => { let ran = false; \
               const target = new Proxy(function () {}, { get() { throw new RangeError('no') } }); \
               try { Reflect.construct(Calling, [() => { ran = true }], target) } \
               catch (e) { return e instanceof RangeError && !ran } \
               return false })()",
        );

        // an instance a native other than the constructor makes, while the constructor
        // runs, keeps the class's prototype
        check!(
            s,
            "(() => { class Sub extends Late {} \
               let inner; const outer = new Sub(() => { inner = makeLate() }); \
               return Object.getPrototypeOf(inner) === Late.prototype \
                 && Object.getPrototypeOf(outer) === Sub.prototype && outer instanceof Sub })()",
            "(() => { let inner; const outer = Reflect.construct(Late, [() => { inner = makeLate() }], Object); \
               return Object.getPrototypeOf(inner) === Late.prototype \
                 && Object.getPrototypeOf(outer) === Object.prototype })()",
            // nor does one a nested `new` makes take the outer new.target's
            "(() => { class Sub extends Late {} \
               let inner; const outer = new Sub(() => { inner = new Late() }); \
               return Object.getPrototypeOf(inner) === Late.prototype \
                 && Object.getPrototypeOf(outer) === Sub.prototype })()",
        );

        // new.target's prototype is not an object: the class's
        check!(
            s,
            "(() => { function F() {} F.prototype = 1; \
               return Object.getPrototypeOf(Reflect.construct(Echo, [], F)) === Echo.prototype })()",
            "(() => { function F() {} F.prototype = null; \
               return Object.getPrototypeOf(Reflect.construct(Point, [1, 2], F)) === Point.prototype })()",
            "Object.getPrototypeOf(Reflect.construct(Echo, [], function () {}.bind(null))) === Echo.prototype",
            // and Object.prototype when that is what it is
            "Object.getPrototypeOf(Reflect.construct(Point, [1, 2], Object)) === Object.prototype",
        );

        // new.target's prototype is the one it had when `new` started, and no JS reads it
        // twice
        check!(
            s,
            "(() => { let reads = 0; \
               const target = new Proxy(function () {}, { get(t, key) { \
                 if (key !== 'prototype') return Reflect.get(t, key); \
                 if (reads++) throw new Error('second read'); return Object.prototype } }); \
               return Object.getPrototypeOf(Reflect.construct(Late, [], target)) === Object.prototype \
                 && reads === 1 })()",
            "(() => { let reads = 0; \
               Object.defineProperty(Function.prototype, 'prototype', \
                 { get() { reads++; return Object.prototype }, configurable: true }); \
               try { \
                 const late = Reflect.construct(Late, [], function () {}.bind(null)); \
                 return Object.getPrototypeOf(late) === Object.prototype && reads === 1 \
               } finally { delete Function.prototype.prototype } })()",
            "(() => { function F() {} F.prototype = Object.prototype; \
               const late = Reflect.construct(Late, [() => { F.prototype = 1 }], F); \
               return Object.getPrototypeOf(late) === Object.prototype })()",
            "(() => { function F() {} F.prototype = 1; \
               const late = Reflect.construct(Late, [() => { F.prototype = Object.prototype }], F); \
               return Object.getPrototypeOf(late) === Late.prototype })()",
            "(() => { function F() {} Object.defineProperty(F, 'prototype', { value: Object.prototype }); \
               const late = Reflect.construct(Late, [() => { F.prototype = 1 }], F); \
               return Object.getPrototypeOf(late) === Object.prototype })()",
            // a constructor without a `prototype` of its own
            "Object.getPrototypeOf(Reflect.construct(Late, [], Proxy)) === Late.prototype",
        );

        // inheritance: the prototype chain, and unwrap through it
        let base = s.new_instance::<Base>(Count::default()).unwrap();
        let derived = s.new_instance::<Derived>(Count::default()).unwrap();
        let leaf = s.new_instance::<Leaf>(Count::default()).unwrap();
        let unrelated = s.new_instance::<Unrelated>(Count::default()).unwrap();
        put::<R>(s, "base", base.into());
        put::<R>(s, "derived", derived.into());
        put::<R>(s, "leaf", leaf.into());
        put::<R>(s, "unrelated", unrelated.into());
        check!(
            s,
            "Object.getPrototypeOf(Derived.prototype) === Base.prototype",
            "Object.getPrototypeOf(Leaf.prototype) === Derived.prototype",
            // the interface objects too, so statics are inherited
            "Object.getPrototypeOf(Derived) === Base && Object.getPrototypeOf(Leaf) === Derived",
            "Object.getPrototypeOf(Base) === Function.prototype",
            "Leaf.BASE === 3 && !Object.hasOwn(Leaf, 'BASE')",
            "derived instanceof Base && leaf instanceof Base && leaf instanceof Derived",
            "!(base instanceof Derived)",
            "derived.baseOnly() === 1 && derived.derivedOnly() === 100 && leaf.baseOnly() === 1",
            "isBase(base) && isBase(derived) && isBase(leaf)",
            "!isDerived(base) && isDerived(derived) && isDerived(leaf)",
            "!isLeaf(derived) && isLeaf(leaf)",
            // same data type, other class
            "!isUnrelated(base) && !isBase(unrelated) && !isCounter(base) && isUnrelated(unrelated)",
            // other data type
            "!isPoint(base) && !isBase(new Point(1, 2))",
            // not native at all
            "!isBase({}) && !isBase(globalThis) && !isBase(Base) && !isBase([]) && !isBase(Base.prototype)",
            "!isBase(new Proxy(base, {})) && !isBase(Object.create(Base.prototype))",
            // `class extends` gets a prototype, not data
            "!isBase(new (class extends Object {})())",
        );
        let plain = s.new_object().unwrap();
        assert!(s.unwrap::<Base>(plain).is_none());
        let global = s.global();
        assert!(s.unwrap::<Counter>(global).is_none());
        // a method on the wrong receiver
        for code in [
            "Base.prototype.baseOnly.call({})",
            "Derived.prototype.derivedOnly.call(base)",
            "Base.prototype.baseOnly.call(unrelated)",
            "Counter.prototype.increment.call(1)",
            "Object.getOwnPropertyDescriptor(Counter.prototype, 'count').get.call(base)",
        ] {
            let message = thrown::<R>(s, code);
            assert!(message.contains("Illegal invocation"), "{code}: {message}");
        }

        // a class whose data is not its parent's, and does not say it holds it, is refused at setup
        let result = s.try_catch(|s| s.new_instance::<Mismatched>(Pt { x: 0.0, y: 0.0 }));
        assert!(matches!(result, Err(Caught::Exception { message, .. }) if message.contains("TypeError")));
        assert!(s.try_catch(|s| s.constructor::<Mismatched>()).is_err());
    });
}

#[derive(Trace)]
struct Items {
    items: RefCell<Vec<f64>>,
}

fn items<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<&'s Items> {
    match s.as_object(args.this()).and_then(|this| s.unwrap::<List>(this)) {
        Some(items) => Ok(items),
        None => Err(s.throw_error(ErrorKind::TypeError, "Illegal invocation")),
    }
}

fn list_len<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<u32> {
    Ok(items::<R>(s, args)?.items.borrow().len() as u32)
}

fn list_get<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, index: u32) -> JsResult<Option<R::Value<'s>>> {
    let value = items::<R>(s, args)?.items.borrow().get(index as usize).copied();
    Ok(value.map(|value| s.number(value)))
}

fn list_set<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, index: u32) -> JsResult<()> {
    let value = <f64 as FromJs<'_, R>>::from_js(s, args.get(0))?;
    let items = items::<R>(s, args)?;
    let mut items = items.items.borrow_mut();
    if index as usize >= items.len() {
        items.resize(index as usize + 1, 0.0);
    }
    items[index as usize] = value;
    Ok(())
}

fn list_length<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let len = list_len::<R>(s, args)?;
    Ok(s.number(f64::from(len)))
}

/// A read-only list.
struct List;

impl<R: Runtime> Class<R> for List {
    type Data = Items;
    const NAME: &'static str = "List";
    const MEMBERS: &'static [Member<R>] = &[Member::readonly_attribute("length", list_length::<R>)];
    const INDEXED: Option<IndexedProps<R>> = Some(IndexedProps {
        len: list_len::<R>,
        get: list_get::<R>,
        set: None,
    });
}

/// A list with an indexed setter, and its parent's data.
struct WritableList;

impl<R: Runtime> Class<R> for WritableList {
    type Data = Items;
    const NAME: &'static str = "WritableList";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, List>);
    const INDEXED: Option<IndexedProps<R>> = Some(IndexedProps {
        len: list_len::<R>,
        get: list_get::<R>,
        set: Some(list_set::<R>),
    });
}

/// A subclass that inherits its parent's indexed properties.
struct SubList;

impl<R: Runtime> Class<R> for SubList {
    type Data = Items;
    const NAME: &'static str = "SubList";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, List>);
}

fn list<'s, R: Runtime, C: Class<R, Data = Items>>(s: &mut R::Scope<'s>, values: &[f64]) -> R::Object<'s> {
    s.new_instance::<C>(Items {
        items: RefCell::new(values.to_vec()),
    })
    .unwrap()
}

fn check_indexed<R: Runtime>() {
    realm::<R>().enter(|s| {
        let read_only = list::<R, List>(s, &[10.0, 20.0]);
        put::<R>(s, "list", read_only.into());
        check!(
            s,
            "list[0] === 10 && list[1] === 20 && list[2] === undefined && list.length === 2",
            "0 in list && 1 in list && !(2 in list) && list.hasOwnProperty(1)",
            "JSON.stringify(Object.getOwnPropertyDescriptor(list, 0)) === \
             '{\"value\":10,\"writable\":false,\"enumerable\":true,\"configurable\":true}'",
            "Object.getOwnPropertyDescriptor(list, 2) === undefined",
            "JSON.stringify(Object.keys(list)) === '[\"0\",\"1\"]'",
            "JSON.stringify(Array.prototype.slice.call(list)) === '[10,20]'",
            // no setter: sloppy writes do nothing, at any index
            "(list[0] = 5, list[0] === 10) && (list[7] = 1, list[7] === undefined)",
            // nor can they be defined
            "!Reflect.defineProperty(list, 0, { value: 1 }) && !Reflect.defineProperty(list, 5, { value: 1 })",
            "!Reflect.set(list, 0, 1)",
            // a supported index cannot be deleted; another one can, as there is nothing
            "!Reflect.deleteProperty(list, 0) && delete list[9] && list[0] === 10",
            // other properties are ordinary
            "(list.extra = 1, list.extra === 1)",
        );
        for code in [
            "'use strict'; list[0] = 1",
            "'use strict'; list[5] = 1",
            "Object.defineProperty(list, 0, { value: 1 })",
            "'use strict'; delete list[0]",
        ] {
            assert!(thrown::<R>(s, code).contains("TypeError"), "{code}");
        }

        let writable = list::<R, WritableList>(s, &[1.0]);
        put::<R>(s, "wlist", writable.into());
        check!(
            s,
            "(wlist[0] = 4, wlist[0] === 4) && (wlist[2] = 9, wlist.length === 3 && wlist[2] === 9)",
            "Object.getOwnPropertyDescriptor(wlist, 0).writable === true",
            "Reflect.defineProperty(wlist, 1, { value: 7 }) && wlist[1] === 7",
            // an accessor descriptor is refused
            "!Reflect.defineProperty(wlist, 0, { get() { return 1 } })",
            "(() => { 'use strict'; wlist[0] = 8; return wlist[0] === 8 })()",
            // a value that does not convert is the setter's exception
            "(() => { try { wlist[0] = { valueOf() { throw 'v' } }; } catch (e) { return e === 'v' } })()",
        );
        assert_eq!(
            s.unwrap::<WritableList>(writable).unwrap().items.borrow().as_slice(),
            &[8.0, 7.0, 9.0]
        );

        let sub = list::<R, SubList>(s, &[3.0]);
        put::<R>(s, "sub", sub.into());
        check!(s, "sub[0] === 3 && sub.length === 1 && !(1 in sub)");

        // [[Set]] at an index that is not supported is ordinary: a setter on the prototype
        // runs, and without one [[DefineOwnProperty]] refuses the expando
        let short = list::<R, List>(s, &[1.0]);
        put::<R>(s, "short", short.into());
        check!(
            s,
            "(() => { \
               let seen; \
               Object.defineProperty(Object.getPrototypeOf(short), 5, { set(v) { seen = v }, configurable: true }); \
               const set = Reflect.set(short, '5', 'v'); \
               delete Object.getPrototypeOf(short)[5]; \
               return set && seen === 'v' && !short.hasOwnProperty(5) })()",
            "(() => { \
               const proto = Object.getPrototypeOf(short); \
               Object.defineProperty(proto, 5, { get() { return 1 }, configurable: true }); \
               const getter = Reflect.set(short, 5, 2); \
               Object.defineProperty(proto, 5, { value: 1, writable: true, configurable: true }); \
               const data = Reflect.set(short, 5, 2); \
               delete proto[5]; \
               return !getter && !data && proto[5] === undefined && !short.hasOwnProperty(5) })()",
            "(() => { \
               let seen; \
               const proto = Object.getPrototypeOf(short); \
               Object.setPrototypeOf(short, new Proxy(proto, { set(t, k, v) { seen = v; return true } })); \
               const set = Reflect.set(short, 5, 'p'); \
               Object.setPrototypeOf(short, proto); \
               return set && seen === 'p' && !short.hasOwnProperty(5) })()",
            "!Reflect.set(short, 0, 2) && short[0] === 1",
            "!Reflect.set(short, 5, 2) && !(5 in short)",
            "(short[6] = 2, !(6 in short))",
        );
        assert!(thrown::<R>(s, "'use strict'; short[0] = 2").contains("TypeError"));
    });
}

#[derive(Trace)]
struct Entries {
    entries: RefCell<Vec<(DomString, f64)>>,
}

fn entries<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<&'s Entries> {
    match s.as_object(args.this()).and_then(|this| s.unwrap::<Bag>(this)) {
        Some(entries) => Ok(entries),
        None => Err(s.throw_error(ErrorKind::TypeError, "Illegal invocation")),
    }
}

fn bag_names<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<Vec<DomString>> {
    Ok(entries::<R>(s, args)?
        .entries
        .borrow()
        .iter()
        .map(|(name, _)| name.clone())
        .collect())
}

fn bag_supports<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, name: &DomString) -> JsResult<bool> {
    Ok(entries::<R>(s, args)?.entries.borrow().iter().any(|(n, _)| n == name))
}

fn bag_get<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    args: &Args<'s, R>,
    name: &DomString,
) -> JsResult<Option<R::Value<'s>>> {
    let entries = entries::<R>(s, args)?;
    let value = entries
        .entries
        .borrow()
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| *v);
    Ok(value.map(|value| s.number(value)))
}

fn bag_set<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, name: &DomString) -> JsResult<()> {
    let value = <f64 as FromJs<'_, R>>::from_js(s, args.get(0))?;
    let entries = entries::<R>(s, args)?;
    let mut entries = entries.entries.borrow_mut();
    match entries.iter_mut().find(|(n, _)| n == name) {
        Some(entry) => entry.1 = value,
        None => entries.push((name.clone(), value)),
    }
    Ok(())
}

/// Deletes every name but "kept".
fn bag_delete<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, name: &DomString) -> JsResult<bool> {
    if name == "kept" {
        return Ok(false);
    }
    entries::<R>(s, args)?.entries.borrow_mut().retain(|(n, _)| n != name);
    Ok(true)
}

fn bag_item<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    Ok(s.string("the method")?.into())
}

/// Named properties without a setter, with a deleter.
struct Bag;

impl<R: Runtime> Class<R> for Bag {
    type Data = Entries;
    const NAME: &'static str = "Bag";
    const MEMBERS: &'static [Member<R>] = &[Member::operation("item", 0, bag_item::<R>)];
    const NAMED: Option<NamedProps<R>> = Some(NamedProps {
        names: bag_names::<R>,
        supports: Some(bag_supports::<R>),
        get: bag_get::<R>,
        set: None,
        delete: Some(bag_delete::<R>),
        override_builtins: false,
        unenumerable: false,
    });
}

/// Named properties with a setter, and no deleter.
struct WritableBag;

impl<R: Runtime> Class<R> for WritableBag {
    type Data = Entries;
    const NAME: &'static str = "WritableBag";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Bag>);
    const NAMED: Option<NamedProps<R>> = Some(NamedProps {
        names: bag_names::<R>,
        supports: None,
        get: bag_get::<R>,
        set: Some(bag_set::<R>),
        delete: None,
        override_builtins: false,
        unenumerable: false,
    });
}

/// [LegacyUnenumerableNamedProperties].
struct HiddenBag;

impl<R: Runtime> Class<R> for HiddenBag {
    type Data = Entries;
    const NAME: &'static str = "HiddenBag";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Bag>);
    const NAMED: Option<NamedProps<R>> = Some(NamedProps {
        names: bag_names::<R>,
        supports: None,
        get: bag_get::<R>,
        set: None,
        delete: None,
        override_builtins: false,
        unenumerable: true,
    });
}

/// [LegacyOverrideBuiltIns].
struct OverridingBag;

impl<R: Runtime> Class<R> for OverridingBag {
    type Data = Entries;
    const NAME: &'static str = "OverridingBag";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Bag>);
    const MEMBERS: &'static [Member<R>] = &[Member::Attribute {
        name: "own",
        get: bag_item::<R>,
        set: None,
        flags: MemberFlags {
            hidden: false,
            unforgeable: true,
        },
        fast: None,
    }];
    const NAMED: Option<NamedProps<R>> = Some(NamedProps {
        names: bag_names::<R>,
        supports: None,
        get: bag_get::<R>,
        set: None,
        delete: None,
        override_builtins: true,
        unenumerable: false,
    });
}

/// Inherits an unforgeable member and [LegacyOverrideBuiltIns].
struct SubOverridingBag;

impl<R: Runtime> Class<R> for SubOverridingBag {
    type Data = Entries;
    const NAME: &'static str = "SubOverridingBag";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, OverridingBag>);
}

thread_local! {
    static NAMES_CALLS: Cell<usize> = const { Cell::new(0) };
}

fn counted_names<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<Vec<DomString>> {
    NAMES_CALLS.with(|calls| calls.set(calls.get() + 1));
    bag_names::<R>(s, args)
}

/// Counts the calls of `names`.
struct Counted;

impl<R: Runtime> Class<R> for Counted {
    type Data = Entries;
    const NAME: &'static str = "Counted";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Bag>);
    const NAMED: Option<NamedProps<R>> = Some(NamedProps {
        names: counted_names::<R>,
        supports: None,
        get: bag_get::<R>,
        set: None,
        delete: None,
        override_builtins: false,
        unenumerable: false,
    });
}

fn bag<'s, R: Runtime, C: Class<R, Data = Entries>>(s: &mut R::Scope<'s>, entries: &[(&str, f64)]) -> R::Object<'s> {
    let entries = entries.iter().map(|(name, value)| ((*name).into(), *value)).collect();
    bag_of::<R, C>(s, entries)
}

fn bag_of<'s, R: Runtime, C: Class<R, Data = Entries>>(
    s: &mut R::Scope<'s>,
    entries: Vec<(DomString, f64)>,
) -> R::Object<'s> {
    s.new_instance::<C>(Entries {
        entries: RefCell::new(entries),
    })
    .unwrap()
}

fn mixed_len<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<u32> {
    let entries = this_as::<R, Mixed>(s, args)?;
    Ok(entries.entries.borrow().len() as u32)
}

fn mixed_get<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>, index: u32) -> JsResult<Option<R::Value<'s>>> {
    let entries = this_as::<R, Mixed>(s, args)?;
    let value = entries.entries.borrow().get(index as usize).map(|(_, value)| *value);
    Ok(value.map(|value| s.number(value)))
}

/// Indexed properties without a setter, named ones with one.
struct Mixed;

impl<R: Runtime> Class<R> for Mixed {
    type Data = Entries;
    const NAME: &'static str = "Mixed";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Bag>);
    const INDEXED: Option<IndexedProps<R>> = Some(IndexedProps {
        len: mixed_len::<R>,
        get: mixed_get::<R>,
        set: None,
    });
    const NAMED: Option<NamedProps<R>> = Some(NamedProps {
        names: bag_names::<R>,
        supports: None,
        get: bag_get::<R>,
        set: Some(bag_set::<R>),
        delete: None,
        override_builtins: false,
        unenumerable: false,
    });
}

fn check_mixed<R: Runtime>() {
    realm::<R>().enter(|s| {
        let mixed = bag::<R, Mixed>(s, &[("a", 1.0)]);
        put::<R>(s, "mixed", mixed.into());
        check!(
            s,
            "mixed[0] === 1 && mixed.a === 1",
            // [[Set]]: no indexed setter, so the named one takes the index, but an array
            // index is never a named property to read back
            "Reflect.set(mixed, 5, 9) && mixed[5] === undefined",
            "!(5 in mixed) && Object.getOwnPropertyDescriptor(mixed, 5) === undefined",
            // a supported index still is not definable
            "!Reflect.defineProperty(mixed, 0, { value: 2 }) && mixed[0] === 1",
        );
        let names: Vec<DomString> = s
            .unwrap::<Mixed>(mixed)
            .unwrap()
            .entries
            .borrow()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(names, ["a", "5"]);

        // a name that is a supported index is listed once, as the index
        let mixed = bag::<R, Mixed>(s, &[("a", 1.0), ("1", 2.0), ("01", 3.0)]);
        put::<R>(s, "mixed", mixed.into());
        check!(
            s,
            "mixed[1] === 2 && mixed['01'] === 3",
            "JSON.stringify(Reflect.ownKeys(mixed)) === '[\"0\",\"1\",\"2\",\"a\",\"01\"]'",
            "JSON.stringify(Object.entries(mixed)) === '[[\"0\",1],[\"1\",2],[\"2\",3],[\"a\",1],[\"01\",3]]'",
        );

        // a name that is an array index past the length
        let mixed = bag::<R, Mixed>(s, &[("a", 1.0), ("7", 2.0)]);
        put::<R>(s, "mixed", mixed.into());
        check!(
            s,
            "mixed[1] === 2",
            "mixed[7] === undefined && !(7 in mixed)",
            "Object.getOwnPropertyDescriptor(mixed, 7) === undefined",
        );
    });
}

fn check_named<R: Runtime>() {
    realm::<R>().enter(|s| {
        let entries = [("a", 1.0), ("item", 2.0), ("kept", 3.0), ("toString", 4.0)];
        let plain = bag::<R, Bag>(s, &entries);
        put::<R>(s, "bag", plain.into());
        check!(
            s,
            "bag.a === 1 && bag.kept === 3 && bag.missing === undefined",
            "'a' in bag && !('missing' in bag) && bag.hasOwnProperty('a')",
            // the prototype's members win over named properties
            "bag.item() === 'the method' && typeof bag.toString === 'function'",
            "JSON.stringify(Object.getOwnPropertyDescriptor(bag, 'a')) === \
             '{\"value\":1,\"writable\":false,\"enumerable\":true,\"configurable\":true}'",
            "Object.getOwnPropertyDescriptor(bag, 'missing') === undefined",
            "Object.keys(bag).includes('a') && Object.keys(bag).includes('kept')",
            // symbols are not named properties
            "bag[Symbol.iterator] === undefined",
            // no setter: a supported name is read-only, another one is an expando
            "(bag.a = 10, bag.a === 1) && !Reflect.set(bag, 'a', 10)",
            "(bag.fresh = 5, bag.fresh === 5 && Object.getOwnPropertyDescriptor(bag, 'fresh').writable)",
            "!Reflect.defineProperty(bag, 'a', { value: 2 })",
            "Reflect.defineProperty(bag, 'other', { value: 2 }) && bag.other === 2",
            // the deleter
            "delete bag.a && !('a' in bag) && bag.a === undefined",
            "!Reflect.deleteProperty(bag, 'kept') && bag.kept === 3",
            "delete bag.missing",
        );
        for code in [
            "'use strict'; bag.kept = 1",
            "Object.defineProperty(bag, 'kept', { value: 1 })",
            "'use strict'; delete bag.kept",
        ] {
            assert!(thrown::<R>(s, code).contains("TypeError"), "{code}");
        }
        // an own property wins over a named one
        let shadowed = bag::<R, Bag>(s, &[("b", 1.0)]);
        put::<R>(s, "shadowed", shadowed.into());
        check!(
            s,
            "(Object.defineProperty(shadowed, 'own', { value: 'mine', configurable: true }), shadowed.own === 'mine')"
        );
        // also once `own` is a supported name
        s.unwrap::<Bag>(shadowed)
            .unwrap()
            .entries
            .borrow_mut()
            .push(("own".into(), 2.0));
        check!(s, "shadowed.own === 'mine'");
        // the prototype chain hides a name it owns, not one a proxy's `has` claims
        let proxied = bag::<R, Bag>(s, &[("a", 1.0), ("deep", 2.0)]);
        put::<R>(s, "pbag", proxied.into());
        check!(
            s,
            "(() => { \
               const proto = Object.getPrototypeOf(pbag); \
               const middle = Object.create(new Proxy(proto, { has() { return true } })); \
               middle.deep = 'middle'; \
               Object.setPrototypeOf(pbag, middle); \
               return pbag.a === 1 && 'a' in pbag && Object.keys(pbag).includes('a') \
                 && pbag.deep === 'middle' && !Object.keys(pbag).includes('deep') })()",
        );
        // support is asked before the prototype chain, which is not walked for a name that
        // is not supported
        let trapped = bag::<R, Bag>(s, &[("a", 1.0), ("b", 2.0)]);
        put::<R>(s, "tbag", trapped.into());
        check!(
            s,
            "(() => { \
               const proto = Object.getPrototypeOf(tbag); \
               const trap = (target, key) => { if (key === 'a') return undefined; throw new Error('trap ' + key) }; \
               Object.setPrototypeOf(tbag, new Proxy(proto, { getOwnPropertyDescriptor: trap })); \
               return true })()",
            "Object.getOwnPropertyDescriptor(tbag, 'missing') === undefined",
            "!('missing' in tbag)",
            "tbag.missing === undefined",
            "tbag.a === 1 && 'a' in tbag",
        );
        assert!(thrown::<R>(s, "tbag.b").contains("trap b"));

        let writable = bag::<R, WritableBag>(s, &[("a", 1.0)]);
        put::<R>(s, "wbag", writable.into());
        check!(
            s,
            "(wbag.a = 7, wbag.a === 7) && (wbag.b = 8, wbag.b === 8 && 'b' in wbag)",
            "Object.getOwnPropertyDescriptor(wbag, 'b').writable === true",
            "Reflect.defineProperty(wbag, 'c', { value: 9 }) && wbag.c === 9",
            "!Reflect.defineProperty(wbag, 'a', { get() { return 1 } })",
            // no deleter: a supported name stays
            "!Reflect.deleteProperty(wbag, 'a') && wbag.a === 7",
        );
        let names: Vec<DomString> = s
            .unwrap::<WritableBag>(writable)
            .unwrap()
            .entries
            .borrow()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(names, ["a", "b", "c"]);

        let hidden = bag::<R, HiddenBag>(s, &[("a", 1.0)]);
        put::<R>(s, "hbag", hidden.into());
        check!(
            s,
            "hbag.a === 1 && !Object.keys(hbag).includes('a')",
            "Object.getOwnPropertyNames(hbag).includes('a')",
            "Object.getOwnPropertyDescriptor(hbag, 'a').enumerable === false",
        );

        let overriding = bag::<R, OverridingBag>(s, &[("item", 1.0), ("own", 2.0)]);
        put::<R>(s, "obag", overriding.into());
        check!(
            s,
            "obag.item === 1 && Object.keys(obag).includes('item')",
            // an own property still wins
            "obag.own === 'the method' && Object.keys(obag).filter(key => key === 'own').length === 1",
            "(obag.x = 1, obag.x === 1)",
            // an unforgeable name is defined as an ordinary property
            "Reflect.defineProperty(obag, 'own', {}) && obag.own === 'the method'",
            "!Reflect.defineProperty(obag, 'own', { value: 1 }) && obag.own === 'the method'",
        );
        let sub_overriding = bag::<R, SubOverridingBag>(s, &[("item", 1.0), ("own", 2.0)]);
        put::<R>(s, "sobag", sub_overriding.into());
        check!(
            s,
            // the parent's named properties, which shadow the prototype's
            "sobag.item === 1 && Object.keys(sobag).includes('item')",
            "Reflect.defineProperty(sobag, 'own', {}) && sobag.own === 'the method'",
        );

        // the named setter runs for a name the prototype has, which still wins on reads
        check!(
            s,
            "(wbag.valueOf = 3, typeof wbag.valueOf === 'function' && !wbag.hasOwnProperty('valueOf'))",
            // array indices are names, as there are no indexed properties
            "(wbag[7] = 4, wbag[7] === 4 && '7' in wbag && Object.keys(wbag).includes('7'))",
            "!('7' in bag) && (bag[7] = 1, bag[7] === 1)",
        );
        let names: Vec<DomString> = s
            .unwrap::<WritableBag>(writable)
            .unwrap()
            .entries
            .borrow()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(names, ["a", "b", "c", "valueOf", "7"]);
        let indexed = bag::<R, Bag>(s, &[("0", 5.0)]);
        put::<R>(s, "ibag", indexed.into());
        check!(
            s,
            "ibag[0] === 5 && Object.getOwnPropertyDescriptor(ibag, 0).value === 5 && delete ibag[0] && !(0 in ibag)"
        );

        // a name is its code units: one with a lone surrogate is not U+FFFD's
        let lone = || DomString::from_utf16(&[0xD800]);
        let surrogates = bag_of::<R, Bag>(s, vec![(lone(), 1.0), ("\u{FFFD}".into(), 2.0)]);
        put::<R>(s, "sbag", surrogates.into());
        check!(
            s,
            "sbag['\\uD800'] === 1 && sbag['\\uFFFD'] === 2",
            "'\\uD800' in sbag && !('\\uDC00' in sbag) && sbag['\\uDC00'] === undefined",
            "Object.getOwnPropertyDescriptor(sbag, '\\uD800').value === 1",
            "JSON.stringify(Object.keys(sbag).sort()) === JSON.stringify(['\\uD800', '\\uFFFD'])",
            "delete sbag['\\uD800'] && !('\\uD800' in sbag) && sbag['\\uFFFD'] === 2",
            // without a setter, an unsupported one is an ordinary property
            "(sbag['\\uDBFF'] = 5, Object.getOwnPropertyDescriptor(sbag, '\\uDBFF').writable && sbag['\\uFFFD'] === 2)",
        );
        // the setter gets such a key, where an expando would be made otherwise
        let wsurrogates = bag::<R, WritableBag>(s, &[("\u{FFFD}", 1.0)]);
        put::<R>(s, "swbag", wsurrogates.into());
        check!(
            s,
            "(swbag['\\uD800'] = 2, swbag['\\uFFFD'] === 1 && swbag['\\uD800'] === 2)",
            "Reflect.defineProperty(swbag, '\\uDC00', { value: 3 }) && swbag['\\uDC00'] === 3",
            "(swbag['\\uDC00\\uD800'] = 4, swbag['\\uDC00\\uD800'] === 4)",
        );
        let names: Vec<DomString> = s
            .unwrap::<WritableBag>(wsurrogates)
            .unwrap()
            .entries
            .borrow()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let expected = [
            "\u{FFFD}".into(),
            lone(),
            DomString::from_utf16(&[0xDC00]),
            DomString::from_utf16(&[0xDC00, 0xD800]),
        ];
        assert_eq!(names, expected);

        // each key once; the order is the engine's (`named_keys_in_v8_order`)
        let ordered = bag::<R, Bag>(s, &[("n1", 1.0), ("n2", 2.0)]);
        put::<R>(s, "ordered", ordered.into());
        let numbered = bag::<R, Bag>(s, &[("a", 1.0)]);
        put::<R>(s, "numbered", numbered.into());
        check!(
            s,
            "(ordered.own1 = 1, JSON.stringify(Reflect.ownKeys(ordered).sort()) === '[\"n1\",\"n2\",\"own1\"]')",
            "(numbered.x = 1, numbered[7] = 1, \
             JSON.stringify(Reflect.ownKeys(numbered).sort()) === '[\"7\",\"a\",\"x\"]')",
        );

        // `names` once for `Object.keys`, not once per name
        let entries: Vec<(DomString, f64)> = (0..1000).map(|i| (format!("k{i}").into(), 1.0)).collect();
        let counted = s
            .new_instance::<Counted>(Entries {
                entries: RefCell::new(entries),
            })
            .unwrap();
        put::<R>(s, "counted", counted.into());
        NAMES_CALLS.with(|calls| calls.set(0));
        check!(s, "Object.keys(counted).length === 1000");
        assert_eq!(NAMES_CALLS.with(Cell::get), 1);
        check!(s, "counted.k999 === 1");
    });
}

thread_local! {
    static TARGETS_DROPPED: Cell<usize> = const { Cell::new(0) };
}

fn targets_dropped() -> usize {
    TARGETS_DROPPED.with(Cell::get)
}

/// The data of an event target: its listeners, which JS does not see otherwise.
#[derive(Trace)]
struct Listeners<R: Runtime> {
    list: TracedList<R>,
    #[trace(skip)]
    _dropped: CountDrop,
}

/// Counts the targets dropped; a type that derives `Trace` has no `Drop` of its own.
struct CountDrop;

impl Drop for CountDrop {
    fn drop(&mut self) {
        // a thread-local: a drop on another thread would not count
        TARGETS_DROPPED.with(|dropped| dropped.set(dropped.get() + 1));
    }
}

struct Target;

impl<R: Runtime> Class<R> for Target {
    type Data = Listeners<R>;
    const NAME: &'static str = "Target";
}

fn make_target<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let target = s.new_instance::<Target>(Listeners {
        list: TracedList::new(),
        _dropped: CountDrop,
    })?;
    Ok(target.into())
}

fn target_of<'s, R: Runtime>(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<&'s Listeners<R>> {
    match s.as_object(value).and_then(|object| s.unwrap::<Target>(object)) {
        Some(target) => Ok(target),
        None => Err(s.throw_error(ErrorKind::TypeError, "not a Target")),
    }
}

fn add_listener<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let target = target_of::<R>(s, args.get(0))?;
    if s.as_function(args.get(1)).is_none() {
        return Err(s.throw_error(ErrorKind::TypeError, "not a function"));
    }
    target.list.push(s, args.get(1));
    Ok(s.undefined())
}

/// Calls every listener; returns the sum of what they return.
fn fire<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let target = target_of::<R>(s, args.get(0))?;
    let mut sum = 0.0;
    for i in 0..target.list.len() {
        let listener = target.list.load(s, i);
        let Some(listener) = listener.and_then(|value| s.as_function(value)) else {
            continue;
        };
        let this = s.undefined();
        let result = s.call(listener, this, &[])?;
        sum += s.to_number(result)?;
    }
    Ok(s.number(sum))
}

/// Empties every slot of a target.
fn clear<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let target = target_of::<R>(s, args.get(0))?;
    for i in 0..target.list.len() {
        target.list.set(s, i, None);
        assert!(target.list.load(s, i).is_none());
    }
    Ok(s.undefined())
}

/// Drops a target's first slot, with what it holds.
fn remove_first<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let target = target_of::<R>(s, args.get(0))?;
    target.list.remove(0);
    Ok(s.undefined())
}

/// Stores over a target's first slot.
fn replace_first<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let target = target_of::<R>(s, args.get(0))?;
    target.list.set(s, 0, Some(args.get(1)));
    Ok(s.undefined())
}

fn check_traced<R: Runtime + Collect>() {
    realm::<R>().enter(|s| {
        install::<R>(s, "makeTarget", 0, make_target::<R>);
        install::<R>(s, "addListener", 2, add_listener::<R>);
        install::<R>(s, "fire", 1, fire::<R>);
        install::<R>(s, "clear", 1, clear::<R>);
        check!(s, "{ const t = makeTarget(); addListener(t, () => 40); addListener(t, () => 2); fire(t) === 42 }");
        R::collect(s);

        // a listener, reachable only through its target's data, survives a full collection
        eval::<R>(s, "globalThis.kept = makeTarget(); addListener(kept, () => 7)");
        let before = targets_dropped();
        R::collect(s);
        R::collect(s);
        check!(s, "fire(kept) === 7");
        assert_eq!(targets_dropped(), before, "a reachable target was dropped");

        // a target -> listener -> target cycle is collected
        s.nested(|s| {
            eval::<R>(s, "{ const c = makeTarget(); addListener(c, () => c); }");
        });
        let before = targets_dropped();
        R::collect(s);
        assert_eq!(targets_dropped(), before + 1, "the cycle was not collected");

        // the last reference to a kept target goes
        eval::<R>(s, "globalThis.kept = undefined");
        let before = targets_dropped();
        R::collect(s);
        assert_eq!(targets_dropped(), before + 1, "an unreferenced target was not collected");

        // a listener kept alive by a slot only: its weak ref stays set across a collection,
        // and is cleared once the slot is emptied
        s.nested(|s| {
            eval::<R>(
                s,
                "globalThis.held = makeTarget(); { const l = () => 1; addListener(held, l); globalThis.weak = new WeakRef(l) }",
            );
        });
        // a job ends with the checkpoint, and with it what WeakRef keeps for the job
        s.run_jobs().unwrap();
        R::collect(s);
        check!(s, "weak.deref() !== undefined");
        eval::<R>(s, "clear(held)");
        s.run_jobs().unwrap();
        R::collect(s);
        check!(s, "weak.deref() === undefined && fire(held) === 0");
    });
}

/// A namespace whose listeners are the realm's: its operations have no receiver.
struct Bus;

impl<R: Runtime> Namespace<R> for Bus {
    type Data = Listeners<R>;
    const NAME: &'static str = "bus";
    const MEMBERS: &'static [Member<R>] = &[
        Member::operation("listen", 1, bus_listen::<R>),
        Member::operation("fire", 0, bus_fire::<R>),
    ];
}

fn bus<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<&'s Listeners<R>> {
    match s.namespace::<Bus>() {
        Some(bus) => Ok(bus),
        None => Err(s.throw_error(ErrorKind::TypeError, "no bus in this realm")),
    }
}

fn bus_listen<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let bus = bus::<R>(s)?;
    bus.list.push(s, args.get(0));
    Ok(s.undefined())
}

fn bus_fire<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let bus = bus::<R>(s)?;
    let mut sum = 0.0;
    for i in 0..bus.list.len() {
        let listener = bus.list.load(s, i);
        let Some(listener) = listener.and_then(|value| s.as_function(value)) else {
            continue;
        };
        let this = s.undefined();
        let result = s.call(listener, this, &[])?;
        sum += s.to_number(result)?;
    }
    Ok(s.number(sum))
}

/// A namespace attribute with a setter, which WebIDL does not have.
struct Writable;

impl<R: Runtime> Namespace<R> for Writable {
    type Data = ();
    const NAME: &'static str = "writable";
    const MEMBERS: &'static [Member<R>] = &[Member::attribute("x", fail::<R>, fail::<R>)];
}

/// A `[LegacyUnforgeable]` namespace operation, which WebIDL does not have.
struct Unforgeable;

impl<R: Runtime> Namespace<R> for Unforgeable {
    type Data = ();
    const NAME: &'static str = "unforgeable";
    const MEMBERS: &'static [Member<R>] = &[Member::Operation {
        name: "f",
        length: 0,
        call: fail::<R>,
        flags: MemberFlags {
            unforgeable: true,
            hidden: false,
        },
        fast: None,
    }];
}

fn check_namespaces<R: Runtime + Collect>() {
    realm::<R>().enter(|s| {
        // in a child scope: a handle left in this one would keep the namespace object alive
        s.nested(|s| {
            assert!(s.namespace::<Bus>().is_none());
            let bus = s
                .new_namespace::<Bus>(Listeners {
                    list: TracedList::new(),
                    _dropped: CountDrop,
                })
                .unwrap();
            assert!(s.namespace::<Bus>().is_some());
            // no instance of a class
            assert!(s.unwrap::<Target>(bus).is_none());
            put::<R>(s, "bus", bus.into());
            check!(
                s,
                "Object.getPrototypeOf(bus) === Object.prototype",
                "Object.prototype.toString.call(bus) === '[object bus]'",
                "bus.listen.length === 1 && bus.fire.name === 'fire'",
                "(() => { const listen = bus.listen; listen(() => 40); listen.call(7, () => 2); return true })()",
                "bus.fire() === 42",
            );
            eval::<R>(s, "globalThis.fire = bus.fire; delete globalThis.bus");
        });

        // the realm keeps the data, and what it traces, when no script reaches the object
        let before = targets_dropped();
        R::collect(s);
        R::collect(s);
        check!(s, "fire() === 42");
        assert_eq!(targets_dropped(), before, "the namespace data was dropped");

        // once per realm: the second data is dropped, the first stays
        let again = s.try_catch(|s| {
            s.new_namespace::<Bus>(Listeners {
                list: TracedList::new(),
                _dropped: CountDrop,
            })
        });
        match again {
            Err(Caught::Exception { message, .. }) => {
                assert_eq!(
                    message,
                    "Uncaught TypeError: namespace bus is already set up in this realm"
                );
            }
            _ => panic!("a second bus was made"),
        }
        assert_eq!(targets_dropped(), before + 1, "the refused data was not dropped");
        check!(s, "fire() === 42");

        for made in [
            s.try_catch(|s| s.new_namespace::<Writable>(()).map(|_| ())),
            s.try_catch(|s| s.new_namespace::<Unforgeable>(()).map(|_| ())),
        ] {
            match made {
                Err(Caught::Exception { message, .. }) => {
                    assert!(message.contains("unforgeable or has a setter"), "{message}");
                }
                _ => panic!("a namespace member WebIDL does not have was defined"),
            }
        }
    });

    // another realm has its own
    realm::<R>().enter(|s| {
        assert!(s.namespace::<Bus>().is_none());
    });
}

/// A key from somewhere else, with no `Trace` impl: a wrapper map's `NodeId`.
#[derive(PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Key(u32);

/// Wrappers by key, as a document keeps them for its nodes: added later, and in plain maps
/// filled before the data is handed over.
#[derive(Trace)]
struct Wrappers<R: Runtime> {
    later: TracedMap<Key, R>,
    by_hash: HashMap<Key, Pin<Box<Traced<R>>>>,
    by_order: BTreeMap<Key, Pin<Box<Traced<R>>>>,
}

struct Document;

impl<R: Runtime> Class<R> for Document {
    type Data = Wrappers<R>;
    const NAME: &'static str = "Document";
}

fn check_traced_maps<R: Runtime + Collect>() {
    realm::<R>().enter(|s| {
        let document = s
            .new_instance::<Document>(Wrappers {
                later: TracedMap::new(),
                by_hash: HashMap::from([(Key(1), Traced::boxed())]),
                by_order: BTreeMap::from([(Key(2), Traced::boxed())]),
            })
            .unwrap();
        put::<R>(s, "doc", document.into());
        let wrappers = s.unwrap::<Document>(document).unwrap();
        s.nested(|s| {
            let one = eval::<R>(s, "({ node: 1 })");
            let two = eval::<R>(s, "({ node: 2 })");
            let three = eval::<R>(s, "({ node: 3 })");
            let four = eval::<R>(s, "({ node: 4 })");
            s.store(wrappers.by_hash[&Key(1)].as_ref(), Some(one));
            s.store(wrappers.by_order[&Key(2)].as_ref(), Some(two));
            wrappers.later.insert(s, Key(3), three);
            wrappers.later.insert(s, Key(4), four);
        });
        R::collect(s);
        R::collect(s);
        // in a child scope: a handle left in this one would keep its value alive
        s.nested(|s| {
            let one = s.load(wrappers.by_hash[&Key(1)].as_ref()).unwrap();
            let two = s.load(wrappers.by_order[&Key(2)].as_ref()).unwrap();
            let three = wrappers.later.load(s, &Key(3)).unwrap();
            put::<R>(s, "one", one);
            put::<R>(s, "two", two);
            put::<R>(s, "three", three);
            check!(s, "one.node === 1 && two.node === 2 && three.node === 3");
        });

        // an insert over a key stores over its slot; a removed key lets its value go
        s.nested(|s| {
            eval::<R>(s, "globalThis.weakThree = new WeakRef(three); three = undefined");
            let five = eval::<R>(s, "({ node: 5 })");
            wrappers.later.insert(s, Key(3), five);
            let four = wrappers.later.load(s, &Key(4)).unwrap();
            put::<R>(s, "weakFour", four);
            eval::<R>(s, "weakFour = new WeakRef(weakFour)");
        });
        wrappers.later.remove(&Key(4));
        assert_eq!(wrappers.later.len(), 1);
        assert!(wrappers.later.load(s, &Key(4)).is_none());
        s.run_jobs().unwrap();
        R::collect(s);
        R::collect(s);
        let five = wrappers.later.load(s, &Key(3)).unwrap();
        put::<R>(s, "five", five);
        check!(
            s,
            "five.node === 5 && weakThree.deref() === undefined && weakFour.deref() === undefined"
        );
    });
}

/// Not `Trace`: a field of this type is skipped.
struct Opaque;

/// A slot in each place the derive reports from: a named field, tuple fields, an enum
/// variant, a field of a generic type, and a list, with skipped fields between them.
#[derive(Trace)]
struct Everywhere<R: Runtime> {
    #[trace(skip)]
    _before: Opaque,
    field: Pin<Box<Traced<R>>>,
    pair: Pair<R>,
    choice: Choice<R>,
    #[trace(skip)]
    _between: Opaque,
    generic: Holder<Pin<Box<Traced<R>>>>,
    list: Vec<Pin<Box<Traced<R>>>>,
}

#[derive(Trace)]
struct Pair<R: Runtime>(Pin<Box<Traced<R>>>, Pin<Box<Traced<R>>>);

#[derive(Trace)]
enum Choice<R: Runtime> {
    #[allow(dead_code)] // the arm the derive makes for it is what is tested, by compiling
    Empty,
    Full {
        slot: Pin<Box<Traced<R>>>,
    },
}

/// No runtime parameter: `Trace` for any runtime its content is `Trace` for.
#[derive(Trace)]
struct Holder<T>(T);

/// A parameter with the name the derive gives the runtime parameter it adds: it takes another.
#[derive(Trace)]
#[allow(dead_code)] // the impl the derive makes for it is what is tested, by compiling
struct Named<__R>(__R);

fn _named_is_trace<R: Runtime>(slot: Pin<Box<Traced<R>>>) -> impl Trace<R> {
    Named(slot)
}

impl<R: Runtime> Everywhere<R> {
    /// Calls `f` with each slot and its number.
    fn each_slot(&self, mut f: impl FnMut(usize, Pin<&Traced<R>>)) {
        let mut slots = vec![self.field.as_ref(), self.pair.0.as_ref(), self.pair.1.as_ref()];
        if let Choice::Full { slot } = &self.choice {
            slots.push(slot.as_ref());
        }
        slots.push(self.generic.0.as_ref());
        slots.extend(self.list.iter().map(|slot| slot.as_ref()));
        assert_eq!(slots.len(), 7);
        for (i, slot) in slots.into_iter().enumerate() {
            f(i, slot);
        }
    }
}

struct Spread;

impl<R: Runtime> Class<R> for Spread {
    type Data = Everywhere<R>;
    const NAME: &'static str = "Spread";
}

/// A value stored in each slot of derived data survives collections: the derive reports
/// every slot. One it left out would let its value go (and loading it is undefined).
fn check_derived_trace<R: Runtime + Collect>() {
    realm::<R>().enter(|s| {
        let data = Everywhere {
            _before: Opaque,
            field: Traced::boxed(),
            pair: Pair(Traced::boxed(), Traced::boxed()),
            choice: Choice::Full { slot: Traced::boxed() },
            _between: Opaque,
            generic: Holder(Traced::boxed()),
            list: vec![Traced::boxed(), Traced::boxed()],
        };
        let object = s.new_instance::<Spread>(data).unwrap();
        put::<R>(s, "spread", object.into());
        let data = s.unwrap::<Spread>(object).unwrap();
        s.nested(|s| {
            eval::<R>(s, "globalThis.weak = []");
            data.each_slot(|i, slot| {
                let value = eval::<R>(
                    s,
                    &format!("{{ const v = {{ n: {i} }}; weak.push(new WeakRef(v)); v }}"),
                );
                s.store(slot, Some(value));
            });
        });
        s.run_jobs().unwrap();
        R::collect(s);
        R::collect(s);
        // checked before any load: a slot that was left out is not read
        check!(s, "weak.length === 7 && weak.every(w => w.deref() !== undefined)");
        data.each_slot(|i, slot| {
            let value = s.load(slot).unwrap();
            put::<R>(s, "value", value);
            check!(s, &format!("value.n === {i}"));
        });
    });
}

/// What an event target carries: the parent's data in the classes below.
#[derive(Trace)]
struct TargetData<R: Runtime> {
    #[trace(skip)]
    hits: Cell<u32>,
    slot: Pin<Box<Traced<R>>>,
}

impl<R: Runtime> TargetData<R> {
    fn new() -> Self {
        Self {
            hits: Cell::new(0),
            slot: Traced::boxed(),
        }
    }
}

/// Holds `TargetData`, the way a node's data holds its event target's.
#[derive(Trace)]
struct Tagged<R: Runtime> {
    #[trace(skip)]
    tag: u32,
    target: TargetData<R>,
}

impl<R: Runtime> Embeds<TargetData<R>> for Tagged<R> {
    fn parent_data(&self) -> &TargetData<R> {
        &self.target
    }
}

/// Holds `Tagged`: a second change of data down one chain.
#[derive(Trace)]
struct Wrapped<R: Runtime> {
    #[trace(skip)]
    _first: u64,
    tagged: Tagged<R>,
}

impl<R: Runtime> Embeds<Tagged<R>> for Wrapped<R> {
    fn parent_data(&self) -> &Tagged<R> {
        &self.tagged
    }
}

fn hit<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = this_as::<R, Listener>(s, args)?;
    data.hits.set(data.hits.get() + 1);
    Ok(s.number(f64::from(data.hits.get())))
}

fn tag<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let data = this_as::<R, TaggedTarget>(s, args)?;
    Ok(s.number(f64::from(data.tag)))
}

struct Listener;

impl<R: Runtime> Class<R> for Listener {
    type Data = TargetData<R>;
    const NAME: &'static str = "Listener";
    const MEMBERS: &'static [Member<R>] = &[Member::operation("hit", 0, hit::<R>)];
}

/// Extends `Listener` with data that holds `Listener`'s.
struct TaggedTarget;

impl<R: Runtime> Class<R> for TaggedTarget {
    type Data = Tagged<R>;
    const NAME: &'static str = "TaggedTarget";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, Listener>);
    const UPCAST: Option<gosub_js::Upcast> = Some(upcast::<R, TaggedTarget, Listener>);
    const MEMBERS: &'static [Member<R>] = &[Member::readonly_attribute("tag", tag::<R>)];
}

/// Below `TaggedTarget`, with its data.
struct SubTagged;

impl<R: Runtime> Class<R> for SubTagged {
    type Data = Tagged<R>;
    const NAME: &'static str = "SubTagged";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, TaggedTarget>);
}

/// Below `SubTagged`, with data that holds `Tagged`.
struct WrappedTarget;

impl<R: Runtime> Class<R> for WrappedTarget {
    type Data = Wrapped<R>;
    const NAME: &'static str = "WrappedTarget";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, SubTagged>);
    const UPCAST: Option<gosub_js::Upcast> = Some(upcast::<R, WrappedTarget, SubTagged>);
}

/// Claims to hold `TaggedTarget`'s data, but its `UPCAST` leads elsewhere: accepted at setup,
/// as nothing can tell before there is an instance.
struct Misled;

impl<R: Runtime> Class<R> for Misled {
    type Data = Wrapped<R>;
    const NAME: &'static str = "Misled";
    const PARENT: Option<fn() -> gosub_js::ClassInfo<R>> = Some(class_info::<R, TaggedTarget>);
    const UPCAST: Option<gosub_js::Upcast> = Some(upcast::<R, Listener, Listener>);
}

/// A class whose data holds its parent's: each class of the chain unwraps to its own part of
/// the instance's data, the parent's members work on it, and a slot in that part is traced.
fn check_embedded_data<R: Runtime + Collect>() {
    realm::<R>().enter(|s| {
        for (name, constructor) in [
            ("Listener", s.constructor::<Listener>().unwrap()),
            ("TaggedTarget", s.constructor::<TaggedTarget>().unwrap()),
            ("SubTagged", s.constructor::<SubTagged>().unwrap()),
            ("WrappedTarget", s.constructor::<WrappedTarget>().unwrap()),
        ] {
            put::<R>(s, name, constructor.into());
        }
        install::<R>(s, "isTarget", 1, is::<R, Listener>);
        install::<R>(s, "isTagged", 1, is::<R, TaggedTarget>);
        install::<R>(s, "isSubTagged", 1, is::<R, SubTagged>);
        install::<R>(s, "isWrapped", 1, is::<R, WrappedTarget>);

        let tagged = s
            .new_instance::<TaggedTarget>(Tagged {
                tag: 7,
                target: TargetData::new(),
            })
            .unwrap();
        let sub = s
            .new_instance::<SubTagged>(Tagged {
                tag: 8,
                target: TargetData::new(),
            })
            .unwrap();
        let wrapped = s
            .new_instance::<WrappedTarget>(Wrapped {
                _first: 1,
                tagged: Tagged {
                    tag: 9,
                    target: TargetData::new(),
                },
            })
            .unwrap();
        let target = s.new_instance::<Listener>(TargetData::new()).unwrap();
        put::<R>(s, "tagged", tagged.into());
        put::<R>(s, "sub", sub.into());
        put::<R>(s, "wrapped", wrapped.into());
        put::<R>(s, "target", target.into());

        // the parent's member finds its part of the data, the class's its own
        check!(
            s,
            "tagged.hit() === 1 && tagged.hit() === 2 && tagged.tag === 7",
            "sub.hit() === 1 && sub.tag === 8 && wrapped.hit() === 1 && wrapped.tag === 9",
            "target.hit() === 1 && target.tag === undefined",
            "tagged instanceof Listener && wrapped instanceof TaggedTarget && wrapped instanceof SubTagged",
            "isTarget(tagged) && isTagged(tagged) && !isSubTagged(tagged) && !isWrapped(tagged)",
            "isTarget(sub) && isTagged(sub) && isSubTagged(sub) && !isWrapped(sub)",
            "isTarget(wrapped) && isTagged(wrapped) && isSubTagged(wrapped) && isWrapped(wrapped)",
            "isTarget(target) && !isTagged(target)",
        );
        // and a parent instance has no child's part
        let message = thrown::<R>(
            s,
            "Object.getOwnPropertyDescriptor(TaggedTarget.prototype, 'tag').get.call(target)",
        );
        assert!(message.contains("Illegal invocation"), "{message}");

        // each class reaches the part of the one instance's data that is its own
        let own = s.unwrap::<WrappedTarget>(wrapped).unwrap();
        let tagged_part = s.unwrap::<SubTagged>(wrapped).unwrap();
        assert!(std::ptr::eq(tagged_part, &own.tagged));
        assert!(std::ptr::eq(s.unwrap::<TaggedTarget>(wrapped).unwrap(), &own.tagged));
        assert!(std::ptr::eq(s.unwrap::<Listener>(wrapped).unwrap(), &own.tagged.target));
        let own = s.unwrap::<SubTagged>(sub).unwrap();
        assert!(std::ptr::eq(s.unwrap::<Listener>(sub).unwrap(), &own.target));
        assert_eq!(own.target.hits.get(), 1);
        assert!(s.unwrap::<TaggedTarget>(target).is_none());

        // an UPCAST that leads elsewhere: the parent's part is not found, never cast to
        let misled = s
            .new_instance::<Misled>(Wrapped {
                _first: 2,
                tagged: Tagged {
                    tag: 10,
                    target: TargetData::new(),
                },
            })
            .unwrap();
        assert!(s.unwrap::<Misled>(misled).is_some());
        assert!(s.unwrap::<TaggedTarget>(misled).is_none());
        assert!(s.unwrap::<Listener>(misled).is_none());
        put::<R>(s, "misled", misled.into());
        check!(
            s,
            "misled instanceof TaggedTarget && !isTagged(misled) && !isTarget(misled)"
        );
        for code in ["misled.tag", "misled.hit()"] {
            let message = thrown::<R>(s, code);
            assert!(message.contains("Illegal invocation"), "{code}: {message}");
        }

        // a slot in the parent's part is reported with the rest of the data
        let part = s.unwrap::<Listener>(wrapped).unwrap();
        s.nested(|s| {
            let value = eval::<R>(
                s,
                "globalThis.weak = new WeakRef(globalThis.kept = { n: 3 }); delete globalThis.kept; weak.deref()",
            );
            s.store(part.slot.as_ref(), Some(value));
        });
        s.run_jobs().unwrap();
        R::collect(s);
        R::collect(s);
        check!(s, "weak.deref() !== undefined");
        let value = s.load(part.slot.as_ref()).unwrap();
        put::<R>(s, "value", value);
        check!(s, "value.n === 3");
    });
}

fn check_traced_changes<R: Runtime + Collect>() {
    realm::<R>().enter(|s| {
        install::<R>(s, "makeTarget", 0, make_target::<R>);
        install::<R>(s, "addListener", 2, add_listener::<R>);
        install::<R>(s, "fire", 1, fire::<R>);
        install::<R>(s, "removeFirst", 1, remove_first::<R>);
        install::<R>(s, "replaceFirst", 2, replace_first::<R>);

        // a slot dropped while it holds a value lets the value go, and the slots after it
        // are still reported
        s.nested(|s| {
            eval::<R>(
                s,
                "globalThis.t = makeTarget(); \
                 { const l = () => 1; addListener(t, l); globalThis.weak = new WeakRef(l) } \
                 addListener(t, () => 2)",
            );
        });
        eval::<R>(s, "removeFirst(t)");
        s.run_jobs().unwrap();
        R::collect(s);
        R::collect(s);
        check!(s, "weak.deref() === undefined && fire(t) === 2");

        // a store over a full slot: the old value is collectable, the new one kept
        s.nested(|s| {
            eval::<R>(
                s,
                "{ const old = () => 3; replaceFirst(t, old); globalThis.weak = new WeakRef(old) }",
            );
        });
        s.run_jobs().unwrap();
        R::collect(s);
        check!(s, "weak.deref() !== undefined && fire(t) === 3");
        s.nested(|s| {
            eval::<R>(
                s,
                "{ const kept = () => 4; replaceFirst(t, kept); globalThis.weakKept = new WeakRef(kept) }",
            );
        });
        s.run_jobs().unwrap();
        R::collect(s);
        R::collect(s);
        check!(
            s,
            "weak.deref() === undefined && weakKept.deref() !== undefined && fire(t) === 4"
        );
    });
}

fn check_roots<R: Runtime + Collect>() {
    let mut first = realm::<R>();
    let root: Root<R> = first.enter(|s| {
        install::<R>(s, "makeTarget", 0, make_target::<R>);
        let target = s.nested(|s| {
            let target = eval::<R>(s, "makeTarget()");
            s.root(target)
        });
        R::collect(s);
        target
    });

    let before = targets_dropped();
    first.enter(|s| {
        R::collect(s);
        let target = s.rooted(&root).expect("a root of this realm");
        assert!(s
            .as_object(target)
            .and_then(|object| s.unwrap::<Target>(object))
            .is_some());
    });
    assert_eq!(targets_dropped(), before, "a rooted target was dropped");

    // another realm does not get it
    let mut second = realm::<R>();
    second.enter(|s| assert!(s.rooted(&root).is_none()));

    drop(root);
    first.enter(|s| R::collect(s));
    assert_eq!(targets_dropped(), before + 1, "a dropped root kept its target");

    // a traced slot is loaded only in the realm that stored it: one in a rooted target's
    // data, so that it is traced
    let (kept, list) = first.enter(|s| {
        install::<R>(s, "addListener", 2, add_listener::<R>);
        let target = eval::<R>(s, "{ const t = makeTarget(); addListener(t, () => 1); t }");
        let data = target_of::<R>(s, target).unwrap();
        let list: *const TracedList<R> = &data.list;
        (s.root(target), list)
    });
    // SAFETY: the list is in the data of the target, which the root keeps alive until it is
    // dropped below
    let list = unsafe { &*list };
    second.enter(|s| assert!(list.load(s, 0).is_none()));
    first.enter(|s| {
        assert!(list.load(s, 0).and_then(|value| s.as_function(value)).is_some());
        list.set(s, 0, None);
    });
    second.enter(|s| assert!(list.load(s, 0).is_none()));
    drop(kept);

    // a root outlives its realm, and is dropped after it
    let mut third = realm::<R>();
    let orphan = third.enter(|s| {
        install::<R>(s, "makeTarget", 0, make_target::<R>);
        let target = eval::<R>(s, "makeTarget()");
        s.root(target)
    });
    let before = targets_dropped();
    drop(third);
    assert_eq!(targets_dropped(), before + 1, "the realm kept a rooted target");
    drop(orphan);
}

fn check_weaks<R: Runtime + Collect>() {
    let mut first = realm::<R>();
    let collected = Rc::new(Cell::new(0));
    let hook = |count: &Rc<Cell<u32>>| -> Box<dyn FnOnce()> {
        let count = Rc::clone(count);
        Box::new(move || count.set(count.get() + 1))
    };

    // a weak does not keep its value: it reads while something else holds the value, and
    // `collected` runs once after the collector took it
    let weak: Weak<R> = first.enter(|s| {
        install::<R>(s, "makeTarget", 0, make_target::<R>);
        let target = eval::<R>(s, "globalThis.held = makeTarget()");
        s.weak(target, hook(&collected))
    });
    first.enter(|s| {
        R::collect(s);
        let target = s.weak_value(&weak).expect("a held value");
        assert!(s
            .as_object(target)
            .and_then(|object| s.unwrap::<Target>(object))
            .is_some());
        let held = eval::<R>(s, "held");
        assert!(s.strict_equals(target, held));
    });
    assert_eq!(collected.get(), 0, "collected ran for a value still held");

    // another realm does not get it
    let mut second = realm::<R>();
    second.enter(|s| assert!(s.weak_value(&weak).is_none()));

    let before = targets_dropped();
    first.enter(|s| {
        eval::<R>(s, "delete globalThis.held");
        R::collect(s);
        assert!(s.weak_value(&weak).is_none(), "a weak kept its value");
    });
    assert_eq!(targets_dropped(), before + 1, "the target was not collected");
    assert_eq!(collected.get(), 1);

    // a weak dropped first runs nothing
    let dropped = Rc::new(Cell::new(0));
    first.enter(|s| {
        s.nested(|s| {
            let target = eval::<R>(s, "makeTarget()");
            drop(s.weak(target, hook(&dropped)));
        });
        R::collect(s);
    });
    assert_eq!(dropped.get(), 0, "collected ran for a dropped weak");

    // a weak outlives its realm, and is dropped after it
    let mut third = realm::<R>();
    let orphan = third.enter(|s| {
        install::<R>(s, "makeTarget", 0, make_target::<R>);
        let target = eval::<R>(s, "globalThis.kept = makeTarget()");
        s.weak(target, Box::new(|| {}))
    });
    drop(third);
    drop(orphan);
    drop(weak);
}

/// A pending promise whose resolver is rooted, and whose outcome script writes to
/// `globalThis[name]` once it settles. Nothing else holds the promise.
fn rooted_pending<R: Runtime>(s: &mut R::Scope<'_>, name: &str) -> ResolverRoot<R> {
    s.nested(|s| {
        let resolver = s.new_promise().unwrap();
        let promise = s.promise(resolver);
        let watch = eval::<R>(
            s,
            &format!(
                "globalThis.{name} = 'pending';
                 p => {{ p.then(v => {{ {name} = 'got ' + v }}, e => {{ {name} = 'refused ' + e }}) }}"
            ),
        );
        let watch = s.as_function(watch).unwrap();
        let undefined = s.undefined();
        s.call(watch, undefined, &[promise.into()]).unwrap();
        s.root_resolver(resolver)
    })
}

fn check_resolver_roots<R: Runtime + Collect>() {
    let mut first = realm::<R>();

    // settled from a later task: a later `enter`, as the host's task for a fetch or a timer
    let (fulfil, refuse) = first.enter(|s| {
        let roots = (rooted_pending::<R>(s, "a"), rooted_pending::<R>(s, "b"));
        R::collect(s);
        roots
    });
    first.enter(|s| {
        R::collect(s);
        let resolver = s.rooted_resolver(&fulfil).expect("a root of this realm");
        let value = s.number(5.0);
        s.resolve(resolver, value).unwrap();
        check!(s, "a === 'pending'");
        s.run_jobs().unwrap();
        check!(s, "a === 'got 5'", "b === 'pending'");
    });
    first.enter(|s| {
        let resolver = s.rooted_resolver(&refuse).unwrap();
        let reason = s.string("offline").unwrap();
        s.reject(resolver, reason.into()).unwrap();
        s.run_jobs().unwrap();
        check!(s, "b === 'refused offline'");
    });

    // another realm does not get it
    let mut second = realm::<R>();
    second.enter(|s| assert!(s.rooted_resolver(&fulfil).is_none()));
    drop((fulfil, refuse));

    // a root outlives its realm, and is dropped after it
    let mut third = realm::<R>();
    let orphan = third.enter(|s| rooted_pending::<R>(s, "c"));
    drop(third);
    drop(orphan);
}

fn check_jobs<R: Runtime>() {
    realm::<R>().enter(|s| {
        // jobs wait for the checkpoint
        eval::<R>(s, "globalThis.log = []; Promise.resolve().then(() => log.push('then'))");
        let job = eval::<R>(
            s,
            "() => { log.push('job'); Promise.resolve().then(() => log.push('queued by a job')) }",
        );
        let job = s.as_function(job).unwrap();
        s.enqueue_job(job);
        let failing = eval::<R>(s, "() => { log.push('throws'); throw new Error('in a job') }");
        let failing = s.as_function(failing).unwrap();
        s.enqueue_job(failing);
        let after = eval::<R>(s, "() => log.push('after')");
        let after = s.as_function(after).unwrap();
        s.enqueue_job(after);
        check!(s, "log.length === 0");
        s.run_jobs().unwrap();
        // an exception in a job does not stop the others
        assert_eq!(text::<R>(s, "log.join()"), "then,job,throws,after,queued by a job");

        // promises made and settled from Rust
        let resolver = s.new_promise().unwrap();
        let promise = s.promise(resolver);
        put::<R>(s, "p", promise.into());
        eval::<R>(s, "globalThis.got = 'pending'; p.then(v => { got = v })");
        let value = s.number(5.0);
        s.resolve(resolver, value).unwrap();
        check!(s, "got === 'pending'");
        s.run_jobs().unwrap();
        check!(s, "got === 5 && p instanceof Promise");

        let resolver = s.new_promise().unwrap();
        let promise = s.promise(resolver);
        put::<R>(s, "q", promise.into());
        eval::<R>(s, "globalThis.why = null; q.catch(e => { why = e })");
        let reason = s.string("refused").unwrap();
        s.reject(resolver, reason.into()).unwrap();
        s.run_jobs().unwrap();
        check!(s, "why === 'refused'");

        // nothing queued
        s.run_jobs().unwrap();
    });
}

fn check_dropped_jobs<R: Runtime>() {
    let mut realm = realm::<R>();
    realm.enter(|s| {
        eval::<R>(s, "globalThis.log = []; Promise.resolve().then(() => log.push('then'))");
        let job = eval::<R>(s, "() => log.push('job')");
        let job = s.as_function(job).unwrap();
        s.enqueue_job(job);
    });
    realm.drop_jobs();
    realm.enter(|s| {
        s.run_jobs().unwrap();
        check!(s, "log.length === 0");

        // what is queued after it runs
        eval::<R>(s, "Promise.resolve().then(() => log.push('after'))");
        let job = eval::<R>(s, "() => log.push('job after')");
        let job = s.as_function(job).unwrap();
        s.enqueue_job(job);
        s.run_jobs().unwrap();
        assert_eq!(text::<R>(s, "log.join()"), "after,job after");
    });
    // with nothing queued
    realm.drop_jobs();
    realm.enter(|s| s.run_jobs().unwrap());

    // a reaction to a promise still pending is not queued, so it stays: settled later, by a
    // host task, it runs
    let pending = realm.enter(|s| rooted_pending::<R>(s, "late"));
    realm.drop_jobs();
    realm.enter(|s| {
        let resolver = s.rooted_resolver(&pending).unwrap();
        let value = s.number(1.0);
        s.resolve(resolver, value).unwrap();
        s.run_jobs().unwrap();
        check!(s, "late === 'got 1'");
    });
}

/// Ends whatever the realm runs, shortly after it started.
fn terminate_soon<R: Runtime>(realm: &R::Realm) -> std::thread::JoinHandle<bool> {
    let terminator = realm.terminator();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        terminator.terminate()
    })
}

fn ended<'s, R: Runtime>(s: &mut R::Scope<'s>, code: &str) -> Option<Ended> {
    match s.try_catch(|s| s.evaluate(code, &origin("a.js", 0))) {
        Err(Caught::Terminated(ended)) => Some(ended),
        _ => None,
    }
}

/// How often `spin` or `started` was called, for `terminate_once_started`.
static STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Ends whatever the realm runs once it calls `spin` or `started`. False when that did
/// not happen within a few seconds; the request is made then anyway, so the realm stops.
fn terminate_once_started<R: Runtime>(realm: &R::Realm) -> std::thread::JoinHandle<bool> {
    use std::sync::atomic::Ordering;

    let terminator = realm.terminator();
    let before = STARTED.load(Ordering::SeqCst);
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while STARTED.load(Ordering::SeqCst) == before && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let started = STARTED.load(Ordering::SeqCst) != before;
        terminator.terminate() && started
    })
}

fn started<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    STARTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(s.undefined())
}

/// Runs a script that does not end, and passes its end on.
fn spin<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    STARTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    match s.try_catch(|s| s.evaluate("for (;;) {}", &origin("spin.js", 0))) {
        Err(Caught::Terminated(_)) => Err(Thrown::pending()),
        Err(Caught::Exception { value, .. }) => Err(s.throw(value)),
        Ok(value) => Ok(value),
    }
}

fn check_termination<R: Runtime>() {
    let mut realm = realm::<R>();

    // from another thread
    let stopper = terminate_soon::<R>(&realm);
    realm.enter(|s| assert_eq!(ended::<R>(s, "for (;;) {}"), Some(Ended::Requested)));
    assert!(stopper.join().unwrap());
    // and the realm runs again
    realm.enter(|s| check!(s, "1 + 1 === 2"));

    // a request made while nothing runs ends the next script
    assert!(realm.terminator().terminate());
    realm.enter(|s| {
        assert_eq!(
            ended::<R>(s, "for (let i = 0; i < 1e9; i++) {}"),
            Some(Ended::Requested)
        )
    });
    realm.enter(|s| check!(s, "1 + 1 === 2"));

    // unless the realm forgets it first
    assert!(realm.terminator().terminate());
    realm.forget_termination();
    realm.enter(|s| {
        check!(
            s,
            "(() => { let n = 0; for (let i = 0; i < 1e5; i++) n++; return n === 1e5 })()"
        )
    });

    // a native that ran a script that was ended passes it on, and its caller ends too:
    // its catch does not run, nor what follows. The request comes once the native runs:
    // made before, it ends the caller before the call.
    realm.enter(|s| {
        install::<R>(s, "spin", 0, spin::<R>);
        install::<R>(s, "started", 0, started::<R>);
    });
    let stopper = terminate_once_started::<R>(&realm);
    realm.enter(|s| {
        let code = "try { spin() } catch (e) { globalThis.caught = 1 } globalThis.after = 1";
        assert_eq!(ended::<R>(s, code), Some(Ended::Requested));
    });
    assert!(stopper.join().unwrap());
    realm.enter(|s| check!(s, "typeof caught === 'undefined' && typeof after === 'undefined'"));
    // also when the native's end is all there is
    let stopper = terminate_once_started::<R>(&realm);
    realm.enter(|s| assert_eq!(ended::<R>(s, "spin()"), Some(Ended::Requested)));
    assert!(stopper.join().unwrap());
    realm.enter(|s| check!(s, "1 + 1 === 2"));

    // a job that does not end; queued before the request can come
    realm.enter(|s| {
        eval::<R>(s, "Promise.resolve().then(() => { started(); for (;;) {} })");
    });
    let stopper = terminate_once_started::<R>(&realm);
    realm.enter(|s| assert_eq!(s.run_jobs(), Err(Ended::Requested)));
    assert!(stopper.join().unwrap());
    realm.enter(|s| {
        check!(s, "1 + 1 === 2");
        s.run_jobs().unwrap();
    });

    // a script ended outside any try_catch does not end the next one
    let stopper = terminate_soon::<R>(&realm);
    realm.enter(|s| assert!(s.evaluate("for (;;) {}", &origin("a.js", 0)).is_err()));
    assert!(stopper.join().unwrap());
    realm.enter(|s| check!(s, "1 + 1 === 2"));

    // the terminator says when its realm is gone
    let terminator = realm.terminator();
    drop(realm);
    assert!(!terminator.terminate());
}

fn check_heap_limit<R: Runtime>() {
    const HOARD: &str = "(function () { const a = []; for (;;) a.push(new Array(1000).fill(0)); })()";

    start::<R>();
    let mut realm = R::Realm::new(&RealmOptions {
        heap_limit: Some(32 * 1024 * 1024),
    })
    .unwrap();
    // a dictionary-mode fill runs in V8's runtime, which does not look at the request to end
    // it: it goes past the limit and returns. It is the one that ends, not what runs next.
    // Under 32 MiB, 1.3e6 entries stay below the limit and 2e6 go past it
    const FILL: &str = "new Array(4e7).fill(0, 0, 2e6); 1";
    // and throws after it: ended too, not reported as what it threw
    const FILL_THROW: &str = "new Array(4e7).fill(0, 0, 2e6); throw 1";
    for _ in 0..2 {
        for code in [FILL, FILL_THROW] {
            realm.enter(|s| {
                assert_eq!(ended::<R>(s, code), Some(Ended::OutOfMemory), "{code}");
                check!(s, "1 + 1 === 2");
            });
            realm.enter(|s| check!(s, "1 + 1 === 2"));
            // without a try-catch the call fails, and the next script still runs
            realm.enter(|s| assert!(s.evaluate(code, &origin("a.js", 0)).is_err()));
            realm.enter(|s| check!(s, "1 + 1 === 2"));
        }
        // a call into a function, and a promise job
        realm.enter(|s| {
            let fill = eval::<R>(s, &format!("(function () {{ return {FILL} }})"));
            let fill = s.as_function(fill).unwrap();
            let this = s.undefined();
            let result = s.try_catch(|s| s.call(fill, this, &[]).map(|_| ()));
            assert!(matches!(result, Err(Caught::Terminated(Ended::OutOfMemory))));
        });
        realm.enter(|s| {
            eval::<R>(s, &format!("Promise.resolve().then(() => {{ {FILL} }}), 0"));
            assert_eq!(s.run_jobs(), Err(Ended::OutOfMemory));
            check!(s, "1 + 1 === 2");
        });
    }
    // the limit is back before the next call in the same enter: a hoard after it ends as
    // usual, and so does each further fill
    realm.enter(|s| {
        assert_eq!(ended::<R>(s, FILL), Some(Ended::OutOfMemory));
        assert_eq!(ended::<R>(s, HOARD), Some(Ended::OutOfMemory));
        check!(s, "1 + 1 === 2");
    });
    realm.enter(|s| {
        assert!(s.evaluate(FILL, &origin("a.js", 0)).is_err());
        assert_eq!(ended::<R>(s, HOARD), Some(Ended::OutOfMemory));
        check!(s, "1 + 1 === 2");
    });
    realm.enter(|s| {
        for _ in 0..4 {
            assert_eq!(ended::<R>(s, FILL), Some(Ended::OutOfMemory));
        }
        check!(s, "1 + 1 === 2");
    });
    // a script V8 did end is reported as ended by the heap, also when the host calls into
    // V8 before it leaves the try-catch
    realm.enter(|s| {
        let caught = s.try_catch(|s| {
            let result = s.evaluate(HOARD, &origin("a.js", 0));
            let global = s.global();
            let _ = s.has_own(global, "Object");
            let _ = s.new_object();
            result.map(|_| ())
        });
        assert!(matches!(caught, Err(Caught::Terminated(Ended::OutOfMemory))));
        check!(s, "1 + 1 === 2");
    });
    // a termination the host catches inside its try-catch and drops is taken there: a fill
    // after it still fails, and the next script runs
    realm.enter(|s| {
        let caught = s.try_catch(|s| {
            let _ = s.evaluate(HOARD, &origin("a.js", 0));
            Ok(())
        });
        assert!(caught.is_ok());
        assert!(s.evaluate(FILL, &origin("a.js", 0)).is_err());
        check!(s, "1 + 1 === 2");
    });
    // a try-catch the host opens after V8 ended the script runs, and the outer one reports
    // the end as the heap's
    realm.enter(|s| {
        let caught = s.try_catch(|s| {
            let result = s.evaluate(HOARD, &origin("a.js", 0));
            assert!(yes::<R>(s, "1 + 1 === 2"));
            result.map(|_| ())
        });
        assert!(matches!(caught, Err(Caught::Terminated(Ended::OutOfMemory))));
        check!(s, "1 + 1 === 2");
    });
    // and a try-catch the host opens in between does not take the outer one's end
    realm.enter(|s| {
        let caught = s.try_catch(|s| {
            let result = s.evaluate(FILL, &origin("a.js", 0));
            assert!(yes::<R>(s, "1 + 1 === 2"));
            result.map(|_| ())
        });
        assert!(matches!(caught, Err(Caught::Terminated(Ended::OutOfMemory))));
        check!(s, "1 + 1 === 2");
    });
    // also when what runs next is a getter the host reads
    realm.enter(|s| {
        let hoarder = eval::<R>(s, &format!("({{ get x() {{ {HOARD} }} }})"));
        let hoarder = s.as_object(hoarder).unwrap();
        assert_eq!(ended::<R>(s, FILL), Some(Ended::OutOfMemory));
        let read = s.try_catch(|s| s.get(hoarder, "x").map(|_| ()));
        assert!(matches!(read, Err(Caught::Terminated(Ended::OutOfMemory))));
        check!(s, "1 + 1 === 2");
    });
    // three times: the limit is back in place after each
    for _ in 0..3 {
        realm.enter(|s| assert_eq!(ended::<R>(s, HOARD), Some(Ended::OutOfMemory)));
        realm.enter(|s| check!(s, "1 + 1 === 2"));
    }
    // also when no try_catch saw it end: the next end is not taken for running out
    for _ in 0..3 {
        realm.enter(|s| assert!(s.evaluate(HOARD, &origin("a.js", 0)).is_err()));
    }
    let stopper = terminate_soon::<R>(&realm);
    realm.enter(|s| assert_eq!(ended::<R>(s, "for (;;) {}"), Some(Ended::Requested)));
    assert!(stopper.join().unwrap());
    realm.enter(|s| assert_eq!(ended::<R>(s, HOARD), Some(Ended::OutOfMemory)));

    // and when the host's closure panics after it
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        realm.enter(|s| {
            assert!(s.evaluate(HOARD, &origin("a.js", 0)).is_err());
            panic!("the host gave up");
        })
    }));
    let payload = unwound.unwrap_err();
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"the host gave up"));
    let stopper = terminate_soon::<R>(&realm);
    realm.enter(|s| assert_eq!(ended::<R>(s, "for (;;) {}"), Some(Ended::Requested)));
    assert!(stopper.join().unwrap());

    // a limit below V8's smallest heap, which V8 rounds up
    let mut small = R::Realm::new(&RealmOptions {
        heap_limit: Some(64 * 1024),
    })
    .unwrap();
    for _ in 0..3 {
        small.enter(|s| assert_eq!(ended::<R>(s, HOARD), Some(Ended::OutOfMemory)));
        small.enter(|s| check!(s, "1 + 1 === 2"));
    }
}

/// Allocations that do not look at the request to end the script, each larger than half
/// the limit: the table a fill of a dictionary-mode array grows. Each ends the script, and
/// the realm stays usable.
fn check_allocations_past_the_limit<R: Runtime>() {
    start::<R>();
    let mut realm = R::Realm::new(&RealmOptions {
        heap_limit: Some(32 * 1024 * 1024),
    })
    .unwrap();
    let cases = [
        "new Array(4e7).fill(0); 1",
        "new Array(4e7).fill(0, 0, 3e6); 1",
        // a second one that starts past the limit, while the first is kept
        "const k = []; for (let i = 0; i < 2; i++) k.push(new Array(4e8).fill(0, 0, 2e7)); 1",
        // kept by the global after the script ended
        "globalThis.kept = new Array(4e7).fill(0); 1",
    ];
    for code in cases {
        realm.enter(|s| {
            assert_eq!(ended::<R>(s, code), Some(Ended::OutOfMemory), "{code}");
            check!(s, "1 + 1 === 2");
        });
        realm.enter(|s| check!(s, "1 + 1 === 2"));
    }
}

fn check_sequence_lets_go_of_each_result<R: Runtime>() {
    start::<R>();
    let mut realm = R::Realm::new(&RealmOptions {
        heap_limit: Some(32 * 1024 * 1024),
    })
    .unwrap();
    // each result carries 1 MiB it does not need: kept until the conversion is done, the 96
    // of them do not fit
    realm.enter(|s| {
        let value = eval::<R>(
            s,
            "({ [Symbol.iterator]() { let i = 0; return { next() { return i < 96 \
                 ? { done: false, value: i++, padding: new Array(131072).fill(1.5) } \
                 : { done: true } } } } })",
        );
        let items = s.try_catch(|s| <Vec<u32> as FromJs<'_, R>>::from_js(s, value)).ok();
        assert_eq!(items.map(|items| items.len()), Some(96));
    });
}

fn check_init<R: Runtime>() {
    start::<R>();
    // the first start won; this one changes nothing
    assert!(!R::init(&ProcessOptions::default()));
    // jitless: no WebAssembly
    realm::<R>().enter(|s| check!(s, "typeof WebAssembly === 'undefined'"));
}

fn check_realms<R: Runtime>() {
    let mut first = realm::<R>();
    let mut second = realm::<R>();
    first.enter(|s| check!(s, "(globalThis.mine = 1) === 1"));
    second.enter(|s| check!(s, "typeof mine === 'undefined'"));
    first.enter(|s| check!(s, "mine === 1"));
    // entering one after the other, and again, in any order
    second.enter(|s| check!(s, "(globalThis.theirs = 2) === 2"));
    first.enter(|s| check!(s, "typeof theirs === 'undefined'"));
    drop(first);
    second.enter(|s| check!(s, "theirs === 2"));

    // the data of objects still alive is dropped with the realm, also with values in its
    // slots: one held by nothing else, and one that leads back to its own target
    let before = targets_dropped();
    let mut third = realm::<R>();
    third.enter(|s| {
        install::<R>(s, "makeTarget", 0, make_target::<R>);
        install::<R>(s, "addListener", 2, add_listener::<R>);
        eval::<R>(
            s,
            "globalThis.a = makeTarget(); globalThis.b = makeTarget(); \
             addListener(a, () => 1); addListener(b, () => b); addListener(b, () => a)",
        );
    });
    drop(third);
    assert_eq!(targets_dropped(), before + 2);
}

/// Entering a realm inside a scope of another aborts the process. Run in a child process
/// (see `entering_a_realm_inside_another_aborts`).
fn check_enter_inside_another<R: Runtime>() {
    let mut first = realm::<R>();
    let mut second = realm::<R>();
    first.enter(|_| {
        eprintln!("{ENTERING}");
        second.enter(|_| ())
    });
}

/// What the child prints right before the nested `enter`.
const ENTERING: &str = "entering the second realm";

/// A slot its data's `trace` leaves out.
struct Unreported<R: Runtime> {
    slot: Pin<Box<Traced<R>>>,
}

// SAFETY: `slot` is never reported, so it is never marked, never holds a value, and the
// collector has nothing to keep up to date in it
unsafe impl<R: Runtime> Trace<R> for Unreported<R> {
    fn trace(&self, _tracer: &mut R::Tracer<'_>) {}
}

struct Forgetful;

impl<R: Runtime> Class<R> for Forgetful {
    type Data = Unreported<R>;
    const NAME: &'static str = "Forgetful";
}

/// A slot in a field the derive skips.
#[derive(Trace)]
struct Skipped<R: Runtime> {
    reported: Pin<Box<Traced<R>>>,
    #[trace(skip)]
    skipped: Pin<Box<Traced<R>>>,
    #[trace(skip)]
    list: TracedList<R>,
    #[trace(skip)]
    map: TracedMap<u32, R>,
}

struct Skipping;

impl<R: Runtime> Class<R> for Skipping {
    type Data = Skipped<R>;
    const NAME: &'static str = "Skipping";
}

/// Stores `value` in `slot`, collects, and checks the slot took nothing, before and after:
/// a slot the collector does not know of is never written, so never read after it went.
fn check_inert<R: Runtime + Collect>(s: &mut R::Scope<'_>, slot: Pin<&Traced<R>>) {
    s.nested(|s| {
        let value = eval::<R>(s, "({ lost: 1 })");
        s.store(slot, Some(value));
        assert!(s.load(slot).is_none(), "an inert slot took a value");
    });
    R::collect(s);
    R::collect(s);
    // what a load of a freed handle would find: allocate over it first
    eval::<R>(s, "{ const a = []; for (let i = 0; i < 100000; i++) a.push({ i }) }");
    R::collect(s);
    assert!(s.load(slot).is_none(), "an inert slot holds a value after collections");
}

/// A slot that no `trace` reports takes no value, so nothing is left to read once a
/// collection has gone by: one its data's `trace` leaves out, one in a skipped field, one
/// in no data at all, and one stored to before its data was handed over.
fn check_unreported_slots<R: Runtime + Collect>() {
    realm::<R>().enter(|s| {
        let object = s
            .new_instance::<Forgetful>(Unreported { slot: Traced::boxed() })
            .unwrap();
        put::<R>(s, "forgetful", object.into());
        let data = s.unwrap::<Forgetful>(object).unwrap();
        check_inert::<R>(s, data.slot.as_ref());

        let object = s
            .new_instance::<Skipping>(Skipped {
                reported: Traced::boxed(),
                skipped: Traced::boxed(),
                list: TracedList::new(),
                map: TracedMap::new(),
            })
            .unwrap();
        put::<R>(s, "skipping", object.into());
        let data = s.unwrap::<Skipping>(object).unwrap();
        check_inert::<R>(s, data.skipped.as_ref());
        // the reported one next to it takes values
        s.nested(|s| {
            let value = eval::<R>(s, "({ kept: 1 })");
            s.store(data.reported.as_ref(), Some(value));
        });
        R::collect(s);
        let kept = s.load(data.reported.as_ref()).unwrap();
        put::<R>(s, "kept", kept);
        check!(s, "kept.kept === 1");

        let alone = Traced::<R>::boxed();
        check_inert::<R>(s, alone.as_ref());

        let early = Traced::boxed();
        let value = eval::<R>(s, "({ early: 1 })");
        s.store(early.as_ref(), Some(value));
        let early = Skipped {
            reported: early,
            skipped: Traced::boxed(),
            list: TracedList::new(),
            map: TracedMap::new(),
        };
        let object = s.new_instance::<Skipping>(early).unwrap();
        let data = s.unwrap::<Skipping>(object).unwrap();
        assert!(
            s.load(data.reported.as_ref()).is_none(),
            "a store before new_instance was kept"
        );
    });
}

/// A list or map that no `trace` reports takes no slot: one alone, and one in a skipped field.
fn check_unreported_lists<R: Runtime + Collect>() {
    realm::<R>().enter(|s| {
        let list = TracedList::<R>::new();
        let map = TracedMap::<u32, R>::new();
        let value = eval::<R>(s, "({ lost: 1 })");
        list.push(s, value);
        map.insert(s, 1, value);
        assert!(list.is_empty() && list.load(s, 0).is_none());
        assert!(map.is_empty() && map.load(s, &1).is_none());

        let object = s
            .new_instance::<Skipping>(Skipped {
                reported: Traced::boxed(),
                skipped: Traced::boxed(),
                list: TracedList::new(),
                map: TracedMap::new(),
            })
            .unwrap();
        let data = s.unwrap::<Skipping>(object).unwrap();
        data.list.push(s, value);
        data.map.insert(s, 1, value);
        assert!(data.list.is_empty() && data.map.is_empty());
    });
}

/// Data with no slot, under `RefCell`s and an `Rc`, reported by the derive.
#[derive(Trace)]
struct Busy {
    text: RefCell<String>,
    shared: Rc<RefCell<Vec<u32>>>,
    maybe: Option<RefCell<u32>>,
}

struct Worker;

impl<R: Runtime> Class<R> for Worker {
    type Data = Busy;
    const NAME: &'static str = "Worker";
}

/// `whileBorrowed(worker, f)`: calls `f` while holding a mutable borrow of each `RefCell`
/// of the worker's data.
fn while_borrowed<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let Some(busy) = s.as_object(args.get(0)).and_then(|object| s.unwrap::<Worker>(object)) else {
        return Err(s.throw_error(ErrorKind::TypeError, "not a Worker"));
    };
    let Some(f) = s.as_function(args.get(1)) else {
        return Err(s.throw_error(ErrorKind::TypeError, "not a function"));
    };
    let mut text = busy.text.borrow_mut();
    let mut shared = busy.shared.borrow_mut();
    let mut maybe = busy.maybe.as_ref().map(RefCell::borrow_mut);
    let this = s.undefined();
    let result = s.call(f, this, &[])?;
    text.push('x');
    shared.push(1);
    if let Some(maybe) = maybe.as_mut() {
        **maybe += 1;
    }
    Ok(result)
}

/// A tree with no slot, which contains itself.
#[derive(Trace)]
#[trace(no_slots)]
struct Tree {
    name: String,
    children: Vec<Tree>,
}

/// A recursive type with no slot goes under a `RefCell`, and is not borrowed by a collection.
fn check_recursive_without_slots<R: Runtime + Collect>() {
    #[derive(Trace)]
    struct Forest {
        tree: RefCell<Tree>,
    }

    struct Woods;

    impl<R: Runtime> Class<R> for Woods {
        type Data = Forest;
        const NAME: &'static str = "Woods";
    }

    realm::<R>().enter(|s| {
        let object = s
            .new_instance::<Woods>(Forest {
                tree: RefCell::new(Tree {
                    name: "root".to_owned(),
                    children: Vec::new(),
                }),
            })
            .unwrap();
        let forest = s.unwrap::<Woods>(object).unwrap();
        {
            let mut tree = forest.tree.borrow_mut();
            R::collect(s);
            tree.children.push(Tree {
                name: "leaf".to_owned(),
                children: Vec::new(),
            });
        }
        let tree = forest.tree.borrow();
        assert_eq!(tree.name, "root");
        assert_eq!(tree.children[0].name, "leaf");
    });
}

/// A collection while a native holds a mutable borrow of data with no slot does not abort:
/// that data's `trace` borrows nothing.
fn check_collect_while_borrowed<R: Runtime + Collect>() {
    realm::<R>().enter(|s| {
        install::<R>(s, "whileBorrowed", 2, while_borrowed::<R>);
        let worker = s
            .new_instance::<Worker>(Busy {
                text: RefCell::new(String::new()),
                shared: Rc::new(RefCell::new(Vec::new())),
                maybe: Some(RefCell::new(0)),
            })
            .unwrap();
        put::<R>(s, "worker", worker.into());
        let busy = s.unwrap::<Worker>(worker).unwrap();

        // collected by the host, from inside the native's scope
        {
            let _text = busy.text.borrow_mut();
            let _shared = busy.shared.borrow_mut();
            R::collect(s);
        }
        // collected by script, called by the native while it holds the borrows
        check!(s, "whileBorrowed(worker, () => { gc(); return 1 }) === 1");
        assert_eq!(*busy.text.borrow(), "x");
        assert_eq!(*busy.shared.borrow(), [1]);
        assert_eq!(busy.maybe.as_ref().map(|maybe| *maybe.borrow()), Some(1));
    });
}

/// A slot stays with its realm, also once emptied: its data is traced by that realm's
/// collector only. A store from another realm aborts the process. Run in a child process
/// (see `storing_from_another_realm_aborts`).
fn check_store_from_another_realm<R: Runtime>() {
    let mut first = realm::<R>();
    let (_kept, list) = first.enter(|s| {
        install::<R>(s, "makeTarget", 0, make_target::<R>);
        install::<R>(s, "addListener", 2, add_listener::<R>);
        let target = eval::<R>(s, "{ const t = makeTarget(); addListener(t, () => 1); t }");
        let data = target_of::<R>(s, target).unwrap();
        let list: *const TracedList<R> = &data.list;
        (s.root(target), list)
    });
    // SAFETY: the list is in the data of the target, which the root keeps alive
    let list = unsafe { &*list };
    first.enter(|s| list.set(s, 0, None));
    let mut second = realm::<R>();
    second.enter(|s| {
        let value = eval::<R>(s, "() => 2");
        eprintln!("{STORING}");
        list.set(s, 0, Some(value));
    });
}

/// What the child prints right before the store.
const STORING: &str = "storing from the second realm";

/// Where `check_first_store_from_another_realm` stores from the second realm.
#[derive(Clone, Copy, Debug)]
enum FirstStore {
    /// A slot of instance data, as made.
    Slot,
    /// A new slot of an instance's `TracedList`.
    List,
    /// A new slot of an instance's `TracedMap`.
    Map,
    /// A new slot of a namespace's `TracedList`.
    Namespace,
}

const FIRST_STORES: [FirstStore; 4] = [
    FirstStore::Slot,
    FirstStore::List,
    FirstStore::Map,
    FirstStore::Namespace,
];

/// A slot belongs to the realm whose data holds it from the start, before anything is
/// stored in it: the first store from another realm aborts too. Run in a child process
/// (see `a_first_store_from_another_realm_aborts`).
fn check_first_store_from_another_realm<R: Runtime>(case: FirstStore) {
    let mut first = realm::<R>();
    let (_kept, document, target, bus) = first.enter(|s| {
        install::<R>(s, "makeTarget", 0, make_target::<R>);
        let document = s
            .new_instance::<Document>(Wrappers {
                later: TracedMap::new(),
                by_hash: HashMap::from([(Key(1), Traced::boxed())]),
                by_order: BTreeMap::new(),
            })
            .unwrap();
        let target = eval::<R>(s, "makeTarget()");
        let both = eval::<R>(s, "(a, b) => [a, b]");
        let both = s.as_function(both).unwrap();
        let undefined = s.undefined();
        let kept = s.call(both, undefined, &[document.into(), target]).unwrap();
        s.new_namespace::<Bus>(Listeners {
            list: TracedList::new(),
            _dropped: CountDrop,
        })
        .unwrap();
        let wrappers: *const Wrappers<R> = s.unwrap::<Document>(document).unwrap();
        let listeners: *const Listeners<R> = target_of::<R>(s, target).unwrap();
        let bus: *const Listeners<R> = s.namespace::<Bus>().unwrap();
        (s.root(kept), wrappers, listeners, bus)
    });
    // SAFETY: the document and the target are kept by the root, the namespace data by the
    // first realm, all of them until the end of this function
    let (document, target, bus) = unsafe { (&*document, &*target, &*bus) };
    let mut second = realm::<R>();
    second.enter(|s| {
        let value = eval::<R>(s, "() => 2");
        eprintln!("{STORING}");
        match case {
            FirstStore::Slot => s.store(document.by_hash[&Key(1)].as_ref(), Some(value)),
            FirstStore::List => target.list.push(s, value),
            FirstStore::Map => document.later.insert(s, Key(1), value),
            FirstStore::Namespace => bus.list.push(s, value),
        }
    });
}

/// Modules: imports linked by the keys the host resolved them to, `import.meta.url`, a throw
/// before the first `await`, and `import()` handed to the host.
fn check_modules<R: Runtime>() {
    let mut realm = realm::<R>();
    realm.enter(|s| {
        let none = |_: &str| None;
        let by_key = |specifier: &str| Some(format!("key:{specifier}"));
        let dep_source = "export const value = 2; globalThis.url = import.meta.url;";
        let dep = s
            .compile_module("key:dep", dep_source, &origin("https://example.test/dep.js", 0), &none)
            .unwrap();
        assert!(dep.is_empty());
        let main_source = "import { value } from 'dep'; import 'dep'; globalThis.got = value * 21;";
        let main = s
            .compile_module("main", main_source, &origin("https://example.test/main.js", 0), &by_key)
            .unwrap();
        assert_eq!(main, ["key:dep"]);
        s.evaluate_module("main").unwrap();
        assert_eq!(text::<R>(s, "got + ' ' + url"), "42 https://example.test/dep.js");
        let namespace = s.module_namespace("key:dep").unwrap();
        let value = s.get(namespace, "value").unwrap();
        assert_eq!(s.number_value(value), Some(2.0));

        let page = origin("https://example.test/page", 0);
        let caught = s
            .try_catch(|s| s.compile_module("bad", "export {", &page, &none))
            .err()
            .unwrap();
        assert!(
            describe::<R>(&caught).contains("SyntaxError"),
            "{}",
            describe::<R>(&caught)
        );
        let caught = s
            .try_catch(|s| s.compile_module("bad", "import 'x';", &page, &none))
            .err()
            .unwrap();
        assert!(
            describe::<R>(&caught).contains("TypeError"),
            "{}",
            describe::<R>(&caught)
        );
        let caught = s.try_catch(|s| s.module_namespace("bad")).err().unwrap();
        assert!(
            describe::<R>(&caught).contains("TypeError"),
            "{}",
            describe::<R>(&caught)
        );

        // thrown to the caller, and so not left as a rejection nobody handled
        s.compile_module("throws", "throw new RangeError('no');", &page, &none)
            .unwrap();
        let caught = s.try_catch(|s| s.evaluate_module("throws")).err().unwrap();
        assert!(
            describe::<R>(&caught).contains("RangeError: no"),
            "{}",
            describe::<R>(&caught)
        );
        let caught = s.try_catch(|s| s.evaluate_module("throws")).err().unwrap();
        assert!(
            describe::<R>(&caught).contains("RangeError: no"),
            "{}",
            describe::<R>(&caught)
        );
        s.run_jobs().unwrap();
        assert!(s.take_uncaught().is_empty());

        // pending until the host settles it
        s.compile_module("waits", "await null; globalThis.awaited = true;", &page, &none)
            .unwrap();
        let evaluation = s.evaluate_module("waits").unwrap();
        assert_eq!(text::<R>(s, "String(globalThis.awaited)"), "undefined");
        s.run_jobs().unwrap();
        assert_eq!(text::<R>(s, "String(globalThis.awaited)"), "true");
        let evaluation: R::Object<'_> = evaluation.into();
        assert_eq!(s.class(evaluation), ObjectClass::Promise);

        s.evaluate("globalThis.later = import('./later.js')", &page).unwrap();
        let imports = s.take_imports();
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].specifier, "./later.js");
        assert_eq!(imports[0].referrer, "https://example.test/page");
        assert!(s.take_imports().is_empty());

        // what the host has not taken yet is bounded: past it an `import()` is rejected
        s.evaluate(
            "globalThis.many = []; for (let i = 0; i < 5000; i++) many.push(import('./m.js'));",
            &page,
        )
        .unwrap();
        assert_eq!(s.take_imports().len(), 4096);
        s.evaluate("globalThis.long = import('x'.repeat(5 * 1024 * 1024))", &page).unwrap();
        assert!(s.take_imports().is_empty());
        s.evaluate(
            "globalThis.refused = ''; Promise.all([many[4096], long].map(p => p.catch(e => e.name))).then(n => refused = n.join());",
            &page,
        )
        .unwrap();
        s.run_jobs().unwrap();
        assert_eq!(text::<R>(s, "refused"), "TypeError,TypeError");
        // taking them makes room again
        s.evaluate("import('./again.js')", &page).unwrap();
        assert_eq!(s.take_imports().len(), 1);
    });
}

/// What the host has not taken yet is bounded, in entries and in text.
fn check_uncaught_cap<R: Runtime>() {
    realm::<R>().enter(|s| {
        let page = origin("https://example.test/page", 0);
        let throws = |s: &mut R::Scope<'_>, count: u32, text: &str| {
            let code = format!("for (let i = 0; i < {count}; i++) queueMicrotask(() => {{ throw {text} }})");
            s.evaluate(&code, &page).unwrap();
            s.run_jobs().unwrap();
        };
        install::<R>(s, "queueMicrotask", 1, |s, args| {
            let job = s.as_function(args.get(0)).unwrap();
            s.enqueue_job(job);
            Ok(s.undefined())
        });
        throws(s, 5000, "'short'");
        assert_eq!(s.take_uncaught().len(), 4096);
        throws(s, 5, "'x'.repeat(1024 * 1024)");
        assert_eq!(s.take_uncaught().len(), 3);
        s.evaluate("for (let i = 0; i < 5000; i++) Promise.reject(i)", &page)
            .unwrap();
        assert_eq!(s.take_uncaught().len(), 4096);
        // taking them makes room again
        throws(s, 1, "'again'");
        assert_eq!(s.take_uncaught().len(), 1);
    });
}

/// Its every native panics.
struct Broken;

impl<R: Runtime> Class<R> for Broken {
    type Data = Count;
    const NAME: &'static str = "Broken";
    const CONSTRUCTOR: Constructor<R> = Constructor::Native {
        length: 0,
        call: |_, _| panic!("constructor"),
    };
    const MEMBERS: &'static [Member<R>] = &[
        Member::readonly_attribute("attribute", |_, _| panic!("getter")),
        Member::operation("operation", 0, |_, _| panic!("operation")),
    ];
    const INDEXED: Option<IndexedProps<R>> = Some(IndexedProps {
        len: |_, _| panic!("length"),
        get: |_, _, _| panic!("indexed"),
        set: None,
    });
    const NAMED: Option<NamedProps<R>> = Some(NamedProps {
        names: |_, _| panic!("names"),
        supports: None,
        get: |_, _, _| panic!("named"),
        set: None,
        delete: None,
        override_builtins: false,
        unenumerable: false,
    });
}

/// [`spin`], with a native that panics once the script it ran is ended.
fn spin_and_panic<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    Ok(spin::<R>(s, args).unwrap())
}

thread_local! {
    /// What `runs` saw end the script it ran.
    static INNER: Cell<Option<Ended>> = const { Cell::new(None) };
}

/// A panic in a native ends the script that called it, and the process and the realm go on.
fn check_panicking_natives<R: Runtime>() {
    let mut realm = realm::<R>();
    realm.enter(|s| {
        install::<R>(s, "panics", 0, |_, _| panic!("function"));
        install::<R>(s, "spinAndPanic", 0, spin_and_panic::<R>);
        install::<R>(s, "runs", 1, |s, args| {
            let code = s.to_string(args.get(0))?;
            match s.try_catch(|s| s.evaluate(&code, &origin("inner.js", 0))) {
                Ok(value) => Ok(value),
                Err(Caught::Terminated(by)) => {
                    // an assertion here would itself be a panic in a native
                    INNER.set(Some(by));
                    Err(Thrown::pending())
                }
                Err(Caught::Exception { value, .. }) => Err(s.throw(value)),
            }
        });
        let class = s.constructor::<Broken>().unwrap();
        put::<R>(s, "Broken", class.into());
        let broken = s.new_instance::<Broken>(Count::default()).unwrap();
        put::<R>(s, "broken", broken.into());
        for code in [
            "panics()",
            "new Broken()",
            "broken.attribute",
            "broken.operation()",
            "broken[0]",
            "broken.name",
            "Object.keys(broken)",
            "[1].forEach(panics)",
            "runs('panics()')",
        ] {
            // without a call or a loop after it, where V8 would look for a request by itself
            let script = format!(
                "globalThis.after = 0; try {{ {code} }} catch (e) {{ after = 1 }} finally {{ after = 2 }} after = 3"
            );
            assert_eq!(ended::<R>(s, &script), Some(Ended::Panicked), "{code}");
            check!(s, "after === 0", "1 + 1 === 2");
        }

        assert_eq!(INNER.take(), Some(Ended::Panicked));

        // in a promise job
        eval::<R>(s, "Promise.resolve().then(panics).catch(() => { after = 4 }); 1");
        assert_eq!(s.run_jobs(), Err(Ended::Panicked));
        s.run_jobs().unwrap();
        check!(s, "after === 0");
    });

    // called by the host itself, with nothing that catches: the next script is not ended for it
    realm.enter(|s| {
        let panics = eval::<R>(s, "panics");
        let panics = s.as_function(panics).unwrap();
        let global = s.global();
        assert!(s.call(panics, global.into(), &[]).is_err());
    });
    realm.enter(|s| {
        check!(
            s,
            "(() => { let n = 0; for (let i = 0; i < 1e5; i++) n++; return n === 1e5 })()"
        )
    });

    // one in a script that is being ended already does not save it
    let stopper = terminate_once_started::<R>(&realm);
    realm.enter(|s| {
        let code = "try { spinAndPanic() } catch (e) { after = 5 } after = 6";
        assert!(ended::<R>(s, code).is_some());
        check!(s, "after === 0");
    });
    assert!(stopper.join().unwrap());
}

#[test]
fn uncaught_cap() {
    check_uncaught_cap::<V8>();
}

#[test]
fn panicking_natives() {
    check_panicking_natives::<V8>();
}

#[test]
fn values() {
    check_values::<V8>();
}

#[test]
fn modules() {
    check_modules::<V8>();
}

#[test]
fn symbol_descriptions() {
    check_symbol_descriptions::<V8>();
}

#[test]
fn conversions() {
    check_conversions::<V8>();
}

#[test]
fn dom_strings_keep_lone_surrogates() {
    check_dom_strings::<V8>();
}

#[test]
fn sequences() {
    check_sequences::<V8>();
}

#[test]
fn a_sequence_lets_go_of_each_result() {
    check_sequence_lets_go_of_each_result::<V8>();
}

#[test]
fn objects() {
    check_objects::<V8>();
}

#[test]
fn prototypes() {
    check_prototypes::<V8>();
}

#[test]
fn intrinsic_parents() {
    check_intrinsic_parents::<V8>();
}

#[test]
fn functions() {
    check_functions::<V8>();
}

#[test]
fn exceptions() {
    check_exceptions::<V8>();
}

#[test]
fn nested_scopes() {
    check_nested::<V8>();
}

#[test]
fn nested_scope_handles() {
    check_nested_handles::<V8>();
}

#[test]
fn classes() {
    check_classes::<V8>();
}

#[test]
fn embedded_parent_data() {
    check_embedded_data::<V8>();
}

#[test]
fn indexed_properties() {
    check_indexed::<V8>();
}

#[test]
fn named_properties() {
    check_named::<V8>();
}

/// Known deviation: V8 lists own keys before the supported names, where WebIDL wants the
/// names first. A fix changes these.
#[test]
fn named_keys_in_v8_order() {
    type R = V8;
    realm::<R>().enter(|s| {
        let ordered = bag::<R, Bag>(s, &[("n1", 1.0), ("n2", 2.0)]);
        put::<R>(s, "ordered", ordered.into());
        let numbered = bag::<R, Bag>(s, &[("a", 1.0)]);
        put::<R>(s, "numbered", numbered.into());
        check!(
            s,
            "(ordered.own1 = 1, JSON.stringify(Reflect.ownKeys(ordered)) === '[\"own1\",\"n1\",\"n2\"]')",
            "(numbered.x = 1, numbered[7] = 1, \
             JSON.stringify(Reflect.ownKeys(numbered)) === '[\"7\",\"x\",\"a\"]')",
        );
    });
}

#[test]
fn indexed_and_named_properties() {
    check_mixed::<V8>();
}

#[test]
fn traced_slots() {
    check_traced::<V8>();
}

#[test]
fn traced_slots_removed_and_stored_over() {
    check_traced_changes::<V8>();
}

#[test]
fn derived_trace_reports_every_slot() {
    check_derived_trace::<V8>();
}

#[test]
fn traced_slots_in_maps() {
    check_traced_maps::<V8>();
}

#[test]
fn roots() {
    check_roots::<V8>();
}

#[test]
fn weaks() {
    check_weaks::<V8>();
}

/// Makes garbage that lives a few calls, long enough to be moved to the old generation, so
/// that the engine runs a full collection of its own now and then.
const CHURN: &str = "{
    globalThis.kept ??= [];
    kept.push(Array.from({ length: 50000 }, (_, i) => ({ i })));
    if (kept.length > 4) kept.shift();
}";

#[test]
fn a_weak_hook_runs_when_enter_ends_without_a_forced_collection() {
    // a collection the engine starts on its own leaves the hooks for later; they must have
    // run once the `enter` it happened in returns, not one collection later
    let mut realm = realm::<V8>();
    let collected = Rc::new(Cell::new(0));
    let weak = realm.enter(|s| {
        let target = eval::<V8>(s, "globalThis.held = {}");
        let count = Rc::clone(&collected);
        s.weak(target, Box::new(move || count.set(count.get() + 1)))
    });
    // old enough to be left to a full collection
    for _ in 0..20 {
        realm.enter(|s| {
            eval::<V8>(s, CHURN);
        });
    }
    realm.enter(|s| {
        eval::<V8>(s, "delete globalThis.held");
    });
    for _ in 0..1000 {
        let gone = realm.enter(|s| {
            eval::<V8>(s, CHURN);
            s.weak_value(&weak).is_none()
        });
        if gone {
            assert_eq!(collected.get(), 1, "the hook did not run when enter ended");
            return;
        }
    }
    panic!("no collection took the value");
}

#[test]
fn a_finalization_registry_cleanup_runs_when_enter_ends() {
    // only that it runs: its order against promise jobs, and where a throw goes, are GOS-758
    let mut realm = realm::<V8>();
    realm.enter(|s| {
        eval::<V8>(
            s,
            "globalThis.cleaned = []; \
             globalThis.registry = new FinalizationRegistry(held => cleaned.push(held)); \
             registry.register({}, 'a'); true",
        );
    });
    for _ in 0..1000 {
        let cleaned = realm.enter(|s| {
            eval::<V8>(s, CHURN);
            let cleaned = eval::<V8>(s, "cleaned.join()");
            s.to_string(cleaned)
                .map(|cleaned| cleaned.to_string())
                .unwrap_or_default()
        });
        if !cleaned.is_empty() {
            assert_eq!(cleaned, "a");
            return;
        }
    }
    panic!("the cleanup did not run");
}

#[test]
fn resolver_roots() {
    check_resolver_roots::<V8>();
}

#[test]
fn jobs_and_promises() {
    check_jobs::<V8>();
}

#[test]
fn dropped_jobs() {
    check_dropped_jobs::<V8>();
}

#[test]
fn termination() {
    check_termination::<V8>();
}

#[test]
fn namespaces() {
    check_namespaces::<V8>();
}

#[test]
fn heap_limit() {
    check_heap_limit::<V8>();
}

const PAST_LIMIT_PROBE: &str = "GOSUB_JS_PAST_LIMIT_PROBE";

/// In its own process: on failure V8 aborts it.
#[test]
fn allocations_past_the_limit_end_the_script() {
    if std::env::var_os(PAST_LIMIT_PROBE).is_some() {
        check_allocations_past_the_limit::<V8>();
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "allocations_past_the_limit_end_the_script",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PAST_LIMIT_PROBE, "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
}

#[test]
fn init() {
    check_init::<V8>();
}

#[test]
fn realms() {
    check_realms::<V8>();
}

const ABORT_PROBE: &str = "GOSUB_JS_ENTER_PROBE";
const STORE_PROBE: &str = "GOSUB_JS_STORE_PROBE";
const FIRST_STORE_PROBE: &str = "GOSUB_JS_FIRST_STORE_PROBE";

#[test]
fn a_slot_no_trace_reports_takes_no_value() {
    check_unreported_slots::<V8>();
}

#[test]
fn a_list_or_map_no_trace_reports_takes_no_value() {
    check_unreported_lists::<V8>();
}

#[test]
fn a_recursive_type_without_slots_goes_under_a_refcell() {
    check_recursive_without_slots::<V8>();
}

#[test]
fn a_collection_while_data_without_slots_is_borrowed_does_not_abort() {
    check_collect_while_borrowed::<V8>();
}

#[test]
fn entering_a_realm_inside_another_aborts() {
    if std::env::var_os(ABORT_PROBE).is_some() {
        check_enter_inside_another::<V8>();
        // not reached
        std::process::exit(0);
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "entering_a_realm_inside_another_aborts",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ABORT_PROBE, "1")
        .output()
        .unwrap();
    let status = output.status;
    // it got as far as the nested `enter`, and no further
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(ENTERING), "{stderr}");
    assert!(!status.success());
    // a panic that unwound out of the nested `enter` is not an abort
    #[cfg(not(unix))]
    assert_ne!(status.code(), Some(101), "{stderr}");
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(6), "{status:?}");
    }
}

#[test]
fn a_first_store_from_another_realm_aborts() {
    if let Ok(case) = std::env::var(FIRST_STORE_PROBE) {
        let case = FIRST_STORES
            .into_iter()
            .find(|first| format!("{first:?}") == case)
            .unwrap();
        check_first_store_from_another_realm::<V8>(case);
        // not reached
        std::process::exit(0);
    }
    for case in FIRST_STORES {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_first_store_from_another_realm_aborts",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(FIRST_STORE_PROBE, format!("{case:?}"))
            .output()
            .unwrap();
        let status = output.status;
        // it got as far as the store, and no further
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(STORING), "{case:?}: {stderr}");
        assert!(!status.success(), "{case:?}: {stderr}");
        #[cfg(not(unix))]
        assert_ne!(status.code(), Some(101), "{case:?}: {stderr}");
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(status.signal(), Some(6), "{case:?}: {status:?}: {stderr}");
        }
    }
}

#[test]
fn storing_from_another_realm_aborts() {
    if std::env::var_os(STORE_PROBE).is_some() {
        check_store_from_another_realm::<V8>();
        // not reached
        std::process::exit(0);
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "storing_from_another_realm_aborts",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(STORE_PROBE, "1")
        .output()
        .unwrap();
    let status = output.status;
    // it got as far as the store, and no further
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(STORING), "{stderr}");
    assert!(!status.success(), "{stderr}");
    // a panic that unwound out of the store is not an abort
    #[cfg(not(unix))]
    assert_ne!(status.code(), Some(101), "{stderr}");
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(6), "{status:?}: {stderr}");
    }
}
