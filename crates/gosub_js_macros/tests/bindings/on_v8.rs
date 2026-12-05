//! The hierarchy of `main.rs` and `gosub_js_api`'s `console` on V8, driven from scripts.
//! As in `gosub_js_v8`'s trait tests, each check is generic over the runtime and called
//! here with V8.

use std::cell::RefCell;
use std::rc::Rc;

use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_api::console::ConsoleObject;
use gosub_js_v8::V8;

use crate::console::Lines;
use crate::{tally_data, Element, Node, NodeData, Tally};

fn realm<R: Runtime>() -> R::Realm {
    R::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: vec!["--expose-gc".to_owned()],
    });
    match R::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    }
}

fn origin() -> ScriptOrigin {
    ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    }
}

fn yes<R: Runtime>(s: &mut R::Scope<'_>, code: &str) -> bool {
    match s.try_catch(|s| s.evaluate(code, &origin())) {
        Ok(value) => s.to_boolean(value),
        Err(Caught::Exception { message, .. }) => panic!("{code}: {message}"),
        Err(Caught::Terminated(ended)) => panic!("{code}: {ended}"),
    }
}

/// The message of the exception `code` throws, as `TypeError: ...`.
fn thrown<R: Runtime>(s: &mut R::Scope<'_>, code: &str) -> String {
    match s.try_catch(|s| s.evaluate(code, &origin())) {
        Ok(_) => panic!("{code}: did not throw"),
        Err(Caught::Exception { message, .. }) => message.trim_start_matches("Uncaught ").to_owned(),
        Err(Caught::Terminated(ended)) => panic!("{code}: {ended}"),
    }
}

macro_rules! check {
    ($s:expr, $($code:expr),+ $(,)?) => {{
        $(assert!(yes::<R>($s, $code), "{}", $code);)+
    }};
}

macro_rules! throws {
    ($s:expr, $($code:expr => $message:expr),+ $(,)?) => {{
        $(assert_eq!(thrown::<R>($s, $code), $message, "{}", $code);)+
    }};
}

fn put<'s, R: Runtime>(s: &mut R::Scope<'s>, name: &str, value: R::Value<'s>) {
    let global = s.global();
    if s.set(global, name, value).is_err() {
        panic!("could not set {name}");
    }
}

/// Puts `Node`, `Element`, an element `e` named `div` and a node `n` on the global.
fn dom<R: Runtime>(s: &mut R::Scope<'_>) {
    let (Ok(node), Ok(element)) = (s.constructor::<Node>(), s.constructor::<Element>()) else {
        panic!("no interface objects");
    };
    put::<R>(s, "Node", node.into());
    put::<R>(s, "Element", element.into());
    let (Ok(e), Ok(n)) = (
        s.new_instance::<Element>(NodeData::new("div")),
        s.new_instance::<Node>(NodeData::new("text")),
    ) else {
        panic!("no instances");
    };
    put::<R>(s, "e", e.into());
    put::<R>(s, "n", n.into());
}

fn check_inheritance<R: Runtime>() {
    realm::<R>().enter(|s| {
        dom::<R>(s);
        check!(
            s,
            "Object.getPrototypeOf(Element.prototype) === Node.prototype",
            "Object.getPrototypeOf(Element) === Node",
            "e instanceof Element && e instanceof Node",
            "n instanceof Node && !(n instanceof Element)",
            // an inherited member is on the parent's prototype only, and works on the child
            "!Element.prototype.hasOwnProperty('nodeName') && e.nodeName === 'div'",
            "e.hasAttributes() === false && n.hasAttributes() === false",
            "Object.prototype.toString.call(e) === '[object Element]'",
            // constants, on the interface object and the prototype, and inherited
            "Node.ELEMENT_NODE === 1 && Node.prototype.ELEMENT_NODE === 1 && Node.LEGACY === true",
            "Element.ELEMENT_NODE === 1 && e.ELEMENT_NODE === 1 && !Element.hasOwnProperty('ELEMENT_NODE')",
            "!Object.getOwnPropertyDescriptor(Node, 'ELEMENT_NODE').writable",
            "(Node.ELEMENT_NODE = 5, Node.ELEMENT_NODE === 1)",
        );
        // Node has no constructor
        throws!(
            s,
            "new Node()" => "TypeError: Illegal constructor",
        );
    });
}

fn check_attributes<R: Runtime>() {
    realm::<R>().enter(|s| {
        dom::<R>(s);
        check!(
            s,
            "e.id === '' && (e.id = 'main', e.id === 'main')",
            "e.id = 7, e.id === '7'",
            // readonly: no setter, sloppy writes are ignored
            "Object.getOwnPropertyDescriptor(Node.prototype, 'nodeName').set === undefined",
            "(e.nodeName = 'x', e.nodeName === 'div')",
            "(e.tagName = 'x', e.tagName === 'div')",
            // [LegacyUnforgeable] is on the instance
            "e.hasOwnProperty('tagName') && !Element.prototype.hasOwnProperty('tagName')",
            // nullable
            "e.type === null && (e.type = 'button', e.type === 'button')",
            "(e.type = null, e.type === 'button')",
            // and strict ones throw
            "(() => { 'use strict'; try { e.nodeName = 'x' } catch (x) { return x instanceof TypeError } })()",
        );
        throws!(
            s,
            "e.type = ''" => "TypeError: empty type",
            "Object.getOwnPropertyDescriptor(Element.prototype, 'id').set.call({})" => "TypeError: Illegal invocation",
            "Object.getOwnPropertyDescriptor(Element.prototype, 'id').set.call({}, 'x')" =>
                "TypeError: Illegal invocation",
        );
        // a setter without its value sets undefined
        check!(
            s,
            "(Object.getOwnPropertyDescriptor(Element.prototype, 'id').set.call(e), e.id === 'undefined')",
        );
    });
}

fn check_receivers<R: Runtime>() {
    realm::<R>().enter(|s| {
        dom::<R>(s);
        check!(
            s,
            "Object.getOwnPropertyDescriptor(Node.prototype, 'nodeName').get.call(e) === 'div'",
        );
        throws!(
            s,
            "Object.getOwnPropertyDescriptor(Element.prototype, 'id').get.call(n)" => "TypeError: Illegal invocation",
            "Object.getOwnPropertyDescriptor(Element.prototype, 'id').get.call({})" => "TypeError: Illegal invocation",
            "Element.prototype.setAttribute.call(undefined, 'a', 'b')" => "TypeError: Illegal invocation",
            "Object.create(Element.prototype).id" => "TypeError: Illegal invocation",
            "Node.prototype.hasAttributes.call(1)" => "TypeError: Illegal invocation",
        );
    });
}

fn check_arguments<R: Runtime>() {
    realm::<R>().enter(|s| {
        dom::<R>(s);
        check!(
            s,
            // length counts the required arguments
            "Element.prototype.setAttribute.length === 2 && Element.prototype.toggleAttribute.length === 1",
            "Element.prototype.cloneNode.length === 0 && Element.prototype.append.length === 0",
            "Element.prototype.before.length === 1 && Element.prototype.insertBefore.length === 2",
            // DOMString from a number and from an object; a nullable result
            "(e.setAttribute('x', 4), e.getAttribute('x') === '4')",
            "(e.setAttribute('o', { toString() { return 'made' } }), e.getAttribute('o') === 'made')",
            "e.getAttribute('y') === null",
            // optional: missing and undefined are None
            "e.toggleAttribute('hidden') === true && e.toggleAttribute('hidden', undefined) === false",
            "e.toggleAttribute('hidden', 1) === true && e.toggleAttribute('hidden', null) === false",
            // optional with a default
            "e.cloneNode() === 'div deep=false' && e.cloneNode(undefined) === 'div deep=false'",
            "e.cloneNode(1) === 'div deep=true'",
            "e.describe() === 'none 3' && e.describe('x', 7) === 'x 7'",
            // variadic
            "e.append() === 0 && e.append(null, 'x', e) === 3",
            "e.before('x') === 'x' && e.before('x', 2, true) === 'x,2,true'",
            // object and callback handles, and a nullable object
            "e.adopt(e) === e",
            "(() => { const f = () => {}; return e.addListener(f) === f })()",
            "e.insertBefore(e, null) === null && e.insertBefore(e, undefined) === null",
            "e.insertBefore(e, e) === e",
        );
        throws!(
            s,
            "e.setAttribute('x')" => "TypeError: Element.setAttribute: at least 2 arguments required",
            "e.adopt('x')" => "TypeError: Element.adopt: argument 1 is not an object",
            "e.addListener({})" => "TypeError: Element.addListener: argument 1 is not a function",
            "e.insertBefore(e, 1)" => "TypeError: Element.insertBefore: argument 2 is not an object",
            // ToString throws: the exception is the script's
            "e.before('x', { toString() { throw new RangeError('no') } })" => "RangeError: no",
        );
        check!(
            s,
            "(() => { try { e.setAttribute('x', Symbol()) } catch (x) { return x instanceof TypeError } })()",
        );
    });
}

fn check_errors_statics_and_same_object<R: Runtime>() {
    realm::<R>().enter(|s| {
        dom::<R>(s);
        // an `Err` is the exception
        check!(
            s,
            "(() => { try { e.closest('>') } catch (x) { return x instanceof SyntaxError } })()",
        );
        throws!(s, "e.closest('>')" => "SyntaxError: not a selector");

        // statics are on the interface object, and need no receiver
        check!(
            s,
            "Element.isValidName('a') === true && Element.isValidName('') === false",
            "(() => { const f = Element.isValidName; return f('a') })()",
            "!('isValidName' in Element.prototype) && !('isValidName' in e)",
            "(Element.defaultName = 'span', Element.defaultName === 'span')",
            "(() => { const c = Element.created; Element.created = 99; return Element.created === c })()",
            "Object.getOwnPropertyDescriptor(Element, 'created').set === undefined",
        );
        throws!(
            s,
            "Element.isValidName()" => "TypeError: Element.isValidName: at least 1 argument required",
        );

        // [SameObject]: one object per instance, kept by the instance across a collection
        check!(
            s,
            "typeof e.style === 'object' && e.style === e.style",
            "e.style !== new Element('a').style",
            "(e.style.mark = 1, gc(), e.style.mark === 1)",
        );
    });
}

fn check_constructor<R: Runtime>() {
    realm::<R>().enter(|s| {
        dom::<R>(s);
        check!(
            s,
            "Element.length === 1 && Element.name === 'Element'",
            "(() => { const c = Element.created; const x = new Element('section'); \
               return x.tagName === 'section' && Element.created === c + 1 })()",
            "Object.getPrototypeOf(new Element('a')) === Element.prototype",
            // new.target: a JS subclass gets its own prototype
            "(() => { class Custom extends Element { hi() { return 'hi ' + this.tagName } } \
               const c = new Custom('p'); \
               return Object.getPrototypeOf(c) === Custom.prototype && c instanceof Element && c.hi() === 'hi p' })()",
            "Object.getPrototypeOf(Reflect.construct(Element, ['a'], Object)) === Object.prototype",
            "(() => { try { Element('x') } catch (x) { return x instanceof TypeError } })()",
        );
        throws!(
            s,
            "new Element()" => "TypeError: Element constructor: at least 1 argument required",
        );
    });
}

/// Puts a `console` printing to the lines it returns on the global.
fn console<R: Runtime>(s: &mut R::Scope<'_>) -> Rc<RefCell<Vec<String>>> {
    let lines = Rc::new(RefCell::new(Vec::new()));
    let Ok(console) = s.new_namespace::<ConsoleObject>(ConsoleObject::new(Box::new(Lines(Rc::clone(&lines))))) else {
        panic!("no console");
    };
    put::<R>(s, "console", console.into());
    lines
}

fn check_console<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);

        check!(
            s,
            "['log', 'warn', 'error', 'info', 'debug'].forEach(level => console[level]('hello', 2, true)), true",
            "console.log(), console.log({ toString() { return 'obj' } }), true",
            "console.count(), console.count(undefined), console.count('x'), true",
            // assert() is assert(false); one that holds does not look at its data
            "console.assert(), console.assert(true, 'x'), console.assert(0, 'x'), true",
            "console.assert(true, Symbol()), true",
            "console.log.length === 0 && console.assert.length === 0",
            // data never makes the call throw: a symbol is its description, a toString that
            // throws is empty text
            "console.assert(false, Symbol('y')), true",
            // all data is printed; the message is a prefix to a string, an item before anything else
            "console.assert(false, 'a', 'b'), console.assert(false, 1, 2), true",
            "console.assert(false, new String('s')), console.assert(false, { toString() { return 'obj' } }, 'b'), true",
            "console.log(Symbol('x'), Symbol(), Symbol.iterator), true",
            "console.log('a', { toString() { throw new RangeError('no') } }, 'b'), true",
            // an undefined that was passed prints, a missing one does not
            "console.table(), console.dir(), console.table(undefined), console.dir(undefined), true",
            // a label is a DOMString, which ToString gives
            "(() => { try { console.count(Symbol()) } catch (x) { return x instanceof TypeError } })()",
        );
        assert_eq!(
            *lines.borrow(),
            [
                "[log] hello 2 true",
                "[warn] hello 2 true",
                "[error] hello 2 true",
                "[info] hello 2 true",
                "[debug] hello 2 true",
                "[log] obj",
                "[count] default: 1",
                "[count] default: 2",
                "[count] x: 1",
                "[assert] Assertion failed",
                "[assert] Assertion failed: x",
                "[assert] Assertion failed Symbol(y)",
                "[assert] Assertion failed: a b",
                "[assert] Assertion failed 1 2",
                "[assert] Assertion failed s",
                "[assert] Assertion failed obj b",
                "[log] Symbol(x) Symbol() Symbol(Symbol.iterator)",
                "[log] a  b",
                "[log] undefined",
                "[dir] undefined",
            ]
        );
    });
}

fn check_console_format<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);

        check!(
            s,
            "console.log('%s!', 'x'), console.log('%d|%i|%f', 4.7, '42px', '1.5e3x'), true",
            "console.log('a%cb', 'color: red'), console.log('%o %O', {}, [1, 2]), true",
            "console.log('%d %f %s', Symbol('x'), Symbol('y'), Symbol('z')), true",
            "console.log('%s %s', 'a'), console.log('%s', '%s', 'x'), true",
            "console.assert(false, '%s', 'x'), console.group('%s', 'g'), true",
            // only a string is formatted
            "console.log(new String('%s'), 'x'), console.log({ toString() { return '%s' } }, 'x'), true",
        );
        assert_eq!(
            *lines.borrow(),
            [
                "[log] x!",
                "[log] 4|42|1500",
                "[log] ab",
                "[log] [object Object] 1,2",
                "[log] NaN NaN Symbol(z)",
                "[log] a %s",
                "[log] %s x",
                "[assert] Assertion failed: x",
                "[group] g",
                "[log] %s x",
                "[log] %s x",
            ]
        );
    });
}

fn check_console_detached<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);
        check!(
            s,
            "(() => { const log = console.log; log('detached'); return true })()",
            "[1, 2].forEach(console.log), true",
            "console.log.call({}, 'object'), console.warn.call(42, 'number'), true",
            "Reflect.apply(console.error, null, ['null']), true",
            "globalThis.p = Promise.resolve('job').then(console.info), true",
            // the realm keeps the data, not the global
            "globalThis.held = console.debug, delete globalThis.console",
            "typeof console === 'undefined' && (held('deleted'), true)",
        );
        if s.run_jobs().is_err() {
            panic!("the jobs did not run");
        }
        assert_eq!(
            *lines.borrow(),
            [
                "[log] detached",
                "[log] 1 0 1,2",
                "[log] 2 1 1,2",
                "[log] object",
                "[warn] number",
                "[error] null",
                "[debug] deleted",
                "[info] job",
            ]
        );
    });
}

fn check_console_is_a_namespace_object<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);
        check!(
            s,
            // Console Standard: an empty object between console and Object.prototype
            "Object.getPrototypeOf(console) !== Object.prototype",
            "Object.getPrototypeOf(Object.getPrototypeOf(console)) === Object.prototype",
            "Reflect.ownKeys(Object.getPrototypeOf(console)).length === 0",
            "Object.prototype.toString.call(console) === '[object console]'",
            "(() => { const d = Object.getOwnPropertyDescriptor(console, Symbol.toStringTag); \
               return d.value === 'console' && !d.writable && !d.enumerable && d.configurable })()",
            // WebIDL operations: own, writable, enumerable, configurable
            "(() => { const d = Object.getOwnPropertyDescriptor(console, 'log'); \
               return typeof d.value === 'function' && d.writable && d.enumerable && d.configurable })()",
            "Object.keys(console).includes('timeEnd') && Object.keys(console).includes('countReset')",
            "console.log.name === 'log' && console.log.length === 0 && console.groupEnd.name === 'groupEnd'",
            "!('prototype' in console.log)",
            // a page may replace a method
            "(() => { const log = console.log; console.log = () => 'mine'; \
               const r = console.log() === 'mine'; console.log = log; return r })()",
        );
        throws!(
            s,
            "new console.log('x')" => "TypeError: console.log is not a constructor",
        );
        assert!(lines.borrow().is_empty(), "{:?}", lines.borrow());
    });
}

fn check_console_per_realm<R: Runtime>() {
    let (mut first, mut second) = (realm::<R>(), realm::<R>());
    let one = first.enter(|s| {
        let lines = console::<R>(s);
        check!(s, "console.log('one'), true");
        lines
    });
    let two = second.enter(|s| {
        let lines = console::<R>(s);
        check!(s, "(() => { const log = console.log; log('two'); return true })()");
        lines
    });
    first.enter(|s| {
        check!(
            s,
            "(() => { const log = console.log; log('one again'); return true })()"
        )
    });
    assert_eq!(*one.borrow(), ["[log] one", "[log] one again"]);
    assert_eq!(*two.borrow(), ["[log] two"]);
}

fn check_console_long_labels<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);
        // a label is kept cut, as the data of a call is printed: two that differ only past
        // the cut are one counter and one timer
        check!(
            s,
            "globalThis.long = 'a'.repeat(64 * 1024), true",
            "console.count(long + '1'), console.countReset(long + '2'), true",
            "console.time(long + '1'), console.timeLog(long + '2'), console.timeEnd(long + '3'), true",
            // short labels are kept whole
            "console.time('x1'), console.timeEnd('x2'), true",
        );
        let levels: Vec<String> = lines
            .borrow()
            .iter()
            .map(|line| line.split(' ').next().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(levels, ["[count]", "[timelog]", "[timeend]", "[warn]"]);
    });
}

fn check_console_string_of_another_realm<R: Runtime>() {
    let mut first = realm::<R>();
    let string = first.enter(|s| {
        let global = s.global();
        let Ok(string) = s.get(global, "String") else {
            panic!("no String");
        };
        s.root(string)
    });

    // the root is no use in this realm: a symbol prints through the global `String`
    let mut second = realm::<R>();
    let lines = second.enter(|s| {
        let lines = Rc::new(RefCell::new(Vec::new()));
        let console = ConsoleObject::new(Box::new(Lines(Rc::clone(&lines)))).with_string(string);
        let Ok(console) = s.new_namespace::<ConsoleObject>(console) else {
            panic!("no console");
        };
        put::<R>(s, "console", console.into());
        check!(s, "console.log(Symbol('x')), true");
        lines
    });
    assert_eq!(*lines.borrow(), ["[log] Symbol(x)"]);
}

fn check_namespace_members<R: Runtime>() {
    realm::<R>().enter(|s| {
        let Ok(tally) = s.new_namespace::<Tally>(tally_data()) else {
            panic!("no tally");
        };
        put::<R>(s, "tally", tally.into());
        check!(
            s,
            "(() => { const add = tally.add; return add() === 2 && add(3) === 5 })()",
            "tally.count === 5",
            "Object.getOwnPropertyDescriptor(tally, 'count').get.call(undefined) === 5",
            // readonly: no setter, so a sloppy assignment does nothing
            "(() => { const d = Object.getOwnPropertyDescriptor(tally, 'count'); \
               return d.set === undefined && d.enumerable && d.configurable })()",
            "(tally.count = 9, tally.count === 5)",
            "tally.STEP === 2 && (tally.STEP = 7, tally.STEP === 2)",
            "(() => { const d = Object.getOwnPropertyDescriptor(tally, 'STEP'); \
               return !d.writable && d.enumerable && !d.configurable })()",
            "Object.prototype.toString.call(tally) === '[object tally]'",
            "Object.getPrototypeOf(tally) === Object.prototype",
        );
    });
}

fn check_console_time_log<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);

        // the timer is looked up before the data turns into text: the time it reports is at
        // most the timer's age when toString starts, which then takes 50 ms more
        check!(
            s,
            "console.timeLog('a', { toString() { console.time('a'); return 'x' } }), true",
            "globalThis.t0 = Date.now(), console.time('b'), true",
            "console.timeLog('b', { toString() { globalThis.age = Date.now() - t0; \
             const t = Date.now(); while (Date.now() - t < 50); return 'y' } }), true",
            "console.log(age), true",
        );
        let lines = lines.borrow();
        assert_eq!(lines[0], "[warn] Timer 'a' does not exist");
        let ms = lines[1]
            .strip_prefix("[timelog] b: ")
            .and_then(|rest| rest.strip_suffix("ms y"))
            .and_then(|ms| ms.parse::<u32>().ok());
        let age = lines[2].strip_prefix("[log] ").and_then(|age| age.parse::<u32>().ok());
        // 1 ms for the two clocks rounding apart
        assert!(
            ms.zip(age).is_some_and(|(ms, age)| ms <= age + 1),
            "{} after {}",
            lines[1],
            lines[2]
        );
        assert_eq!(lines.len(), 3);
    });
}

#[test]
fn v8_inheritance_and_constants() {
    check_inheritance::<V8>();
}

#[test]
fn v8_attributes() {
    check_attributes::<V8>();
}

#[test]
fn v8_wrong_receiver_throws() {
    check_receivers::<V8>();
}

#[test]
fn v8_arguments_convert_as_webidl_says() {
    check_arguments::<V8>();
}

#[test]
fn v8_errors_statics_and_same_object() {
    check_errors_statics_and_same_object::<V8>();
}

#[test]
fn v8_constructor() {
    check_constructor::<V8>();
}

#[test]
fn v8_console() {
    check_console::<V8>();
}

#[test]
fn v8_namespace_members() {
    check_namespace_members::<V8>();
}

#[test]
fn v8_console_methods_work_detached() {
    check_console_detached::<V8>();
}

#[test]
fn v8_console_is_a_namespace_object() {
    check_console_is_a_namespace_object::<V8>();
}

#[test]
fn v8_console_data_is_per_realm() {
    check_console_per_realm::<V8>();
}

#[test]
fn v8_console_labels_are_kept_cut() {
    check_console_long_labels::<V8>();
}

#[test]
fn v8_console_string_of_another_realm_falls_back_to_the_global() {
    check_console_string_of_another_realm::<V8>();
}

#[test]
fn v8_console_time_log_takes_the_timer_before_the_data() {
    check_console_time_log::<V8>();
}

#[test]
fn v8_console_format() {
    check_console_format::<V8>();
}
