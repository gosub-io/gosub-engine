//! The hierarchy of `main.rs` and `gosub_js_api`'s `console` on V8, driven from scripts.
//! As in `gosub_js_v8`'s trait tests, each check is generic over the runtime and called
//! here with V8.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use gosub_js::{Args, Caught, JsResult, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin, Terminator};
use gosub_js_api::console::{ConsoleObject, CUT, MAX_CALL_TEXT};
use gosub_js_v8::V8;

use crate::console::Lines;
use crate::texts::Texts;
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

fn check_domstrings<R: Runtime>() {
    realm::<R>().enter(|s| {
        let Ok(texts) = s.constructor::<Texts>() else {
            panic!("no interface object");
        };
        put::<R>(s, "Texts", texts.into());
        check!(
            s,
            "Texts.echo('\\uD800') === '\\uD800' && Texts.echo('a\\uDC00\\uD800').length === 3",
            "Texts.echo('\\uD83D\\uDE00') === '\\uD83D\\uDE00' && Texts.echo() === 'none'",
            "Texts.echo({ toString() { return '\\uDFFF' } }) === '\\uDFFF'",
            // constructor argument and attribute
            "new Texts('\\uD800').text === '\\uD800'",
            "(() => { const t = new Texts(''); t.text = 'a\\uDC00'; return t.text === 'a\\uDC00' })()",
            // nullable and variadic
            "new Texts('').orNull('\\uD800') === '\\uD800' && new Texts('').orNull(null) === null",
            "new Texts('').last('a', '\\uD83D\\uDE00', 'b\\uDC00') === 'b\\uDC00' && new Texts('').last() === null",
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
            // sequences, through the iterator protocol
            "Element.prototype.join.length === 1 && Element.prototype.counts.length === 1",
            "e.join([]) === '' && e.join(['a', 2, { toString() { return 'o' } }]) === 'a,2,o'",
            "e.join(new Set(['a', 'b'])) === 'a,b' && e.join(new Proxy(['p'], {})) === 'p'",
            "e.join((function* () { yield 'g'; yield 'h' })()) === 'g,h'",
            "e.join(new String('st')) === 's,t'",
            "e.join({ *[Symbol.iterator]() { yield 'own' } }) === 'own'",
            "e.counts(null) === 'None None' && e.counts(undefined, undefined) === 'None None'",
            "e.counts([1, -1, 2.5]) === 'Some([1, 4294967295, 2]) None'",
            "e.counts(null, new Set([7])) === 'None Some([7])'",
            "e.rows() === '' && e.rows(['a'], new Set(['b', 'c']), []) === 'a;b,c;'",
        );
        throws!(
            s,
            "e.join('ab')" => "TypeError: value is not a sequence",
            "e.join({})" => "TypeError: value is not a sequence",
            "e.join(() => 1)" => "TypeError: value is not a sequence",
            "e.join(undefined)" => "TypeError: value is not a sequence",
            "e.counts(null, null)" => "TypeError: value is not a sequence",
            "e.join([Symbol()])" => "TypeError: Cannot convert a Symbol value to a string",
            "e.join({ [Symbol.iterator]() { throw new RangeError('it') } })" => "RangeError: it",
            "e.rows(['a'], 1)" => "TypeError: value is not a sequence",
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

fn check_console_symbol_without_the_global_string<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);
        let replaced = [
            ("console.log(Symbol('x'))", "[log] Symbol(x)"),
            (
                "console.log(Symbol(), Symbol(''), Symbol.iterator, Symbol.for('k'))",
                "[log] Symbol() Symbol() Symbol(Symbol.iterator) Symbol(k)",
            ),
            ("console.log('%s!', Symbol('z'))", "[log] Symbol(z)!"),
            ("console.assert(false, Symbol('y'))", "[assert] Assertion failed Symbol(y)"),
            ("console.dir([Symbol('s')])", "[dir] [ Symbol(s) ]"),
            ("console.dir(Object(Symbol('y')))", "[dir] [Symbol: Symbol(y)]"),
            ("console.table(Symbol('t'))", "[log] Symbol(t)"),
        ];
        // a page's `String` is not asked, whatever it does
        for page in [
            "globalThis.String = () => 'fake'",
            "globalThis.String = () => { throw new RangeError('no') }",
            "delete globalThis.String",
        ] {
            check!(s, &format!("(() => {{ const string = String; {page}; globalThis.restore = () => {{ globalThis.String = string }} }})(), true"));
            for (code, expected) in replaced {
                assert_eq!(printed::<R>(s, &lines, code), [expected], "{page}: {code}");
            }
            check!(s, "restore(), true");
        }

        // nor `Symbol.prototype.description`; a lone surrogate prints as U+FFFD, as any text
        check!(
            s,
            "Object.defineProperty(Symbol.prototype, 'description', { get() { return 'fake' } }), true"
        );
        assert_eq!(printed::<R>(s, &lines, "console.log(Symbol('x'))"), ["[log] Symbol(x)"]);
        assert_eq!(
            printed::<R>(s, &lines, "console.log(Symbol('\\uD800'))"),
            ["[log] Symbol(\u{FFFD})"]
        );
    });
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

/// What `code` prints, one entry per call.
fn printed<R: Runtime>(s: &mut R::Scope<'_>, lines: &Rc<RefCell<Vec<String>>>, code: &str) -> Vec<String> {
    lines.borrow_mut().clear();
    let code = format!("{code}, true");
    assert!(yes::<R>(s, &code), "{code}");
    lines.borrow().clone()
}

fn check_console_dir<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);
        let cases = [
            ("console.dir({ x: 1, s: 'a' })", "{ x: 1, s: 'a' }"),
            (
                "console.dir([1, 'a', null, undefined, true, -1.5, 10n, Symbol('s')])",
                "[ 1, 'a', null, undefined, true, -1.5, 10n, Symbol(s) ]",
            ),
            ("console.dir('a')", "'a'"),
            ("console.dir(1)", "1"),
            ("console.dir({})", "{}"),
            ("console.dir([])", "[]"),
            (
                "console.dir({ a: { b: { c: { d: 1 } } }, e: [[[[1]]]] })",
                "{ a: { b: { c: [Object] } }, e: [ [ [Array] ] ] }",
            ),
            (
                "(() => { const o = { n: 1 }; o.self = o; o.list = [o]; console.dir(o) })()",
                "{ n: 1, self: [Circular], list: [ [Circular] ] }",
            ),
            // the same object twice is no circle
            ("(() => { const x = {}; console.dir({ a: x, b: [x] }) })()", "{ a: {}, b: [ {} ] }"),
            (
                "console.dir({ f() {}, g: () => 1, h: [function () {}], i: class K {} })",
                "{ f: [Function: f], g: [Function: g], h: [ [Function (anonymous)] ], i: [Function: K] }",
            ),
            ("console.dir(function named() {})", "[Function: named]"),
            ("console.dir({ 'a-b': 1, 2: 'x', $_: 3 })", "{ '2': 'x', 'a-b': 1, $_: 3 }"),
            ("console.dir({ s: \"it's\", n: 'a\\nb' })", r#"{ s: "it's", n: 'a\nb' }"#),
            // own enumerable string keys only; toString is not called
            (
                "console.dir(Object.assign(Object.create({ inherited: 1 }), { own: 2, [Symbol()]: 3, \
                  toString() { throw new Error('no') } }))",
                "{ own: 2, toString: [Function: toString] }",
            ),
            ("console.dir(new (class Foo { constructor() { this.a = 1 } })())", "{ a: 1 }"),
            // getters run; one that throws, or a proxy trap that does, is empty text
            ("console.dir({ get g() { return 2 } })", "{ g: 2 }"),
            ("console.dir({ get bad() { throw new Error('no') }, ok: 1 })", "{ bad: , ok: 1 }"),
            ("console.dir(new Proxy({}, { ownKeys() { throw new Error('no') } }))", "{}"),
            (
                "console.dir({ a: new Proxy({}, { get() { throw new Error('no') }, \
                  ownKeys() { return ['k'] }, getOwnPropertyDescriptor() { return { value: 1, enumerable: true, configurable: true } } }) })",
                "{ a: { k:  } }",
            ),
            // built-ins by their slots, as Node shows them
            ("console.dir(new Date(0))", "1970-01-01T00:00:00.000Z"),
            ("console.dir(new Date(NaN))", "Invalid Date"),
            ("console.dir(/re/g)", "/re/g"),
            ("console.dir(new Number(5))", "[Number: 5]"),
            ("console.dir(new String('s'))", "[String: 's']"),
            ("console.dir(new Boolean(false))", "[Boolean: false]"),
            ("console.dir(Object(10n))", "[BigInt: 10n]"),
            ("console.dir(Object(Symbol('y')))", "[Symbol: Symbol(y)]"),
            ("console.dir(new Map([[1, 2]]))", "Map(1) {}"),
            ("console.dir(new Set([1, 2]))", "Set(2) {}"),
            ("console.dir(Promise.resolve(1))", "Promise {}"),
            (
                "console.dir({ d: new Date(0), r: /x/, n: new Number(1) })",
                "{ d: 1970-01-01T00:00:00.000Z, r: /x/, n: [Number: 1] }",
            ),
            // a valueOf that boxes again is not followed
            (
                "(() => { const n = new Number(1); n.valueOf = () => new Number(2); console.dir(n) })()",
                "[Number: ]",
            ),
            // other built-ins with slots by their text
            ("console.dir(new WeakMap())", "[object WeakMap]"),
            ("console.dir(new Uint8Array([1, 2]))", "1,2"),
            ("console.dir((function* () {})())", "[object Generator]"),
            ("console.dir({ b: new ArrayBuffer(2) })", "{ b: [object ArrayBuffer] }"),
            ("console.dir([-0, 0, -1])", "[ -0, 0, -1 ]"),
            // a prototype or tag a page sets does not make a built-in
            ("console.dir(Object.setPrototypeOf({ a: 1 }, Date.prototype))", "{ a: 1 }"),
        ];
        for (code, text) in cases {
            let lines = printed::<R>(s, &lines, code);
            assert_eq!(lines, [format!("[dir] {text}")], "{code}");
        }

        // an error by its stack
        let error = printed::<R>(s, &lines, "console.dir({ e: new RangeError('boom') })");
        assert!(error[0].starts_with("[dir] { e: RangeError: boom\n    at "), "{}", error[0]);
        let error = printed::<R>(s, &lines, "(() => { const e = new Error('x'); e.stack = 5; console.dir(e) })()");
        assert_eq!(error, ["[dir] Error: x"]);

        // at most 100 entries of an array or object
        let many = printed::<R>(s, &lines, "console.dir(new Array(150).fill(0))");
        assert_eq!(many, [format!("[dir] [ {}, ... 50 more items ]", ["0"; 100].join(", "))]);
        let many = printed::<R>(
            s,
            &lines,
            "console.dir(Object.fromEntries(Array.from({ length: 101 }, (_, i) => ['k' + i, i])))",
        );
        assert!(many[0].ends_with(", k99: 99, ... 1 more item }"), "{}", many[0]);

        // the walk takes about MAX_CALL_TEXT of text and marks where it stopped; the printer
        // cuts what the quotes and commas add
        let long = printed::<R>(s, &lines, "console.dir(new Array(100).fill('x'.repeat(1000)))");
        assert!(long[0].len() <= "[dir] ".len() + MAX_CALL_TEXT, "{}", long[0].len());
        assert!(long[0].ends_with(CUT));
        let deep = printed::<R>(
            s,
            &lines,
            "console.dir(Array.from({ length: 100 }, () => Array.from({ length: 100 }, () => new Array(100).fill(1))))",
        );
        assert!(deep[0].len() <= "[dir] ".len() + MAX_CALL_TEXT, "{}", deep[0].len());
    });
}

fn check_console_table<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);
        let cases = [
            (
                "console.table([{ x: 1 }, { x: 2, y: 'b' }])",
                "\
+---------+---+-----+
| (index) | x | y   |
+---------+---+-----+
| 0       | 1 |     |
| 1       | 2 | 'b' |
+---------+---+-----+",
            ),
            (
                "console.table({ a: 1, b: { c: [1, 2] } })",
                "\
+---------+----------+--------+
| (index) | c        | Values |
+---------+----------+--------+
| a       |          | 1      |
| b       | [ 1, 2 ] |        |
+---------+----------+--------+",
            ),
            (
                "console.table([{ a: 1, b: 2 }, { a: 3 }], ['b'])",
                "\
+---------+---+
| (index) | b |
+---------+---+
| 0       | 2 |
| 1       |   |
+---------+---+",
            ),
            // the keys properties leaves out take no part of the limits: not the text...
            (
                "console.table([{ a: 'x'.repeat(65536), b: 2 }], ['b'])",
                "\
+---------+---+
| (index) | b |
+---------+---+
| 0       | 2 |
+---------+---+",
            ),
            // ... nor the entries
            (
                "console.table([Object.fromEntries(Array.from({ length: 150 }, (_, k) => ['k' + k, k]))], ['k120'])",
                "\
+---------+------+
| (index) | k120 |
+---------+------+
| 0       | 120  |
+---------+------+",
            ),
            // a row that is an array, also a sparse one of the longest length: its cells are its
            // own enumerable keys, as Node reads them, so a hole is an empty cell
            (
                "(() => { const a = []; a.length = 2 ** 32 - 1; a[200] = 7; \
                   console.table([a, [1, 2, 3]], ['2', '200', '02']) })()",
                "\
+---------+---+-----+----+
| (index) | 2 | 200 | 02 |
+---------+---+-----+----+
| 0       |   | 7   |    |
| 1       | 3 |     |    |
+---------+---+-----+----+",
            ),
            // ... and a named property of it is a cell too, selected or not
            (
                "console.table([Object.assign([1], { label: 7 })], ['label'])",
                "\
+---------+-------+
| (index) | label |
+---------+-------+
| 0       | 7     |
+---------+-------+",
            ),
            // with properties a row is read only at the keys it names that are its own, as
            // Node's hasOwnProperty: its keys are not listed, a key that is not enumerable is
            // a cell, one of its prototype is not
            (
                "console.table([new Proxy({ a: 1 }, { ownKeys() { throw new Error('keys') } }), \
                   [1, 2], Object.create({ a: 3 })], ['a', 'length', 'a'])",
                "\
+---------+---+--------+
| (index) | a | length |
+---------+---+--------+
| 0       | 1 |        |
| 1       |   | 2      |
| 2       |   |        |
+---------+---+--------+",
            ),
            // a row that is a built-in or a function is read by its own keys too, as Node does:
            // it is no value
            (
                "console.table([Object.assign(new Error('e'), { a: 7 }), new Date(0), \
                   Object.assign(new Map([[1, 2]]), { a: 8 }), Object.assign(function f() {}, { a: 9 })])",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 7 |
| 1       |   |
| 2       | 8 |
| 3       | 9 |
+---------+---+",
            ),
            (
                "console.table([Object.assign(new Error('e'), { a: 7 }), function f() {}], ['a'])",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 7 |
| 1       |   |
+---------+---+",
            ),
            // a key of a row is read only while it is still its own: a getter before it can
            // delete it, and the prototype's is not shown
            (
                "(() => { const proto = { label: 9 }; \
                   const rows = [Object.create(proto), Object.setPrototypeOf([], proto)].map(row => { \
                     Object.defineProperty(row, '0', { enumerable: true, get() { delete row.label; return 'g' } }); \
                     row.label = 7; return row }); \
                   console.table(rows) })()",
                "\
+---------+-----+-------+
| (index) | 0   | label |
+---------+-----+-------+
| 0       | 'g' |       |
| 1       | 'g' |       |
+---------+-----+-------+",
            ),
            (
                "console.table([Object.assign([1, , 3], { label: 7 }), [[1, 2]]])",
                "\
+---------+----------+---+-------+
| (index) | 0        | 2 | label |
+---------+----------+---+-------+
| 0       | 1        | 3 | 7     |
| 1       | [ 1, 2 ] |   |       |
+---------+----------+---+-------+",
            ),
            // any iterable is a sequence
            (
                "console.table([{ a: 1, b: 2 }], new Set(['a']))",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
            (
                "console.table([{ a: 1, b: 2 }], (function* () { yield 'a' })())",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
            (
                "console.table([{ a: 1, b: 2 }], new Proxy(['a'], {}))",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
            (
                "console.table([{ a: 1, b: 2 }], Object.assign(() => 1, { *[Symbol.iterator]() { yield 'a' } }))",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
            // an array is read through its iterator too
            (
                "(() => { const values = Array.prototype[Symbol.iterator]; \
                   Array.prototype[Symbol.iterator] = function* () { yield 'a' }; \
                   try { console.table([{ a: 1, b: 2 }], ['b']) } \
                   finally { Array.prototype[Symbol.iterator] = values } })()",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
            // the first MAX_ENTRIES are kept
            (
                "console.table([{ a: 1, x: 2 }], [...new Array(100).fill('a'), 'x'])",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
            (
                "console.table([{ a: 1, b: 2 }], new String('ba'))",
                "\
+---------+---+---+
| (index) | b | a |
+---------+---+---+
| 0       | 2 | 1 |
+---------+---+---+",
            ),
            (
                "console.table([[1, 2], { o: { y: 1 } }])",
                "\
+---------+---+---+----------+
| (index) | 0 | 1 | o        |
+---------+---+---+----------+
| 0       | 1 | 2 |          |
| 1       |   |   | { y: 1 } |
+---------+---+---+----------+",
            ),
            // the rows of an array are its own enumerable keys, as Node reads them: a hole is
            // no row, a named property is one
            (
                "(() => { const a = []; a[1000] = { x: 1 }; a.label = 'l'; console.table(a) })()",
                "\
+---------+---+--------+
| (index) | x | Values |
+---------+---+--------+
| 1000    | 1 |        |
| label   |   | 'l'    |
+---------+---+--------+",
            ),
            (
                "console.table([])",
                "\
+---------+
| (index) |
+---------+
+---------+",
            ),
            // a row is one line
            (
                "console.table({ 'a\\nb': 1 })",
                r"+---------+--------+
| (index) | Values |
+---------+--------+
| a\nb    | 1      |
+---------+--------+",
            ),
            // no table: logged as `log` would
            ("console.table(1)", "1"),
            ("console.table('s')", "s"),
            ("console.table(null)", "null"),
            ("console.table(function f() {})", "function f() {}"),
            ("console.table(Symbol('t'))", "Symbol(t)"),
            // a built-in that is no plain object or array is logged too
            ("console.table(new Error('boom'))", "Error: boom"),
            ("console.table(new Map([[1, 2]]))", "[object Map]"),
            ("console.table(/re/)", "/re/"),
            ("console.table(new Uint8Array([1, 2]))", "1,2"),
            // properties: an array's elements as DOMStrings
            (
                "console.table([{ 1: 'a', b: 2 }], [1, { toString() { return 'b' } }])",
                "\
+---------+-----+---+
| (index) | 1   | b |
+---------+-----+---+
| 0       | 'a' | 2 |
+---------+-----+---+",
            ),
            (
                "console.table([{ a: 1 }], undefined)",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
        ];
        for (code, text) in cases {
            let lines = printed::<R>(s, &lines, code);
            assert_eq!(lines, [format!("[log] {text}")], "{code}");
        }

        // properties is a sequence<DOMString>: converted before anything prints, as WebIDL does
        lines.borrow_mut().clear();
        throws!(
            s,
            "console.table([{ a: 1 }], 'a')" => "TypeError: console.table: argument 2 is not a sequence",
            "console.table(1, null)" => "TypeError: console.table: argument 2 is not a sequence",
            "console.table([{ a: 1 }], [Symbol('q')])" => "TypeError: Cannot convert a Symbol value to a string",
            "console.table([{ a: 1 }], [{ toString() { throw new RangeError('no') } }])" => "RangeError: no",
            // through the iterator protocol: no Symbol.iterator is no sequence
            "console.table([{ a: 1 }], {})" => "TypeError: console.table: argument 2 is not a sequence",
            "console.table([{ a: 1 }], () => 1)" => "TypeError: console.table: argument 2 is not a sequence",
            "console.table([{ a: 1 }], { [Symbol.iterator]: null })" =>
                "TypeError: console.table: argument 2 is not a sequence",
            "console.table([{ a: 1 }], { [Symbol.iterator]: 1 })" => "TypeError: Symbol.iterator is not a function",
            "console.table([{ a: 1 }], { [Symbol.iterator]() { return 1 } })" =>
                "TypeError: the iterator is not an object",
            "console.table([{ a: 1 }], { [Symbol.iterator]() { return {} } })" =>
                "TypeError: the iterator's next is not a function",
            "console.table([{ a: 1 }], { [Symbol.iterator]() { return { next() { return 1 } } } })" =>
                "TypeError: the iterator result is not an object",
            "console.table([{ a: 1 }], { [Symbol.iterator]() { throw new RangeError('get') } })" => "RangeError: get",
            "console.table([{ a: 1 }], { [Symbol.iterator]() { return { next() { throw new RangeError('next') } } } })" =>
                "RangeError: next",
            // every element is converted, not only the ones kept
            "console.table([{ a: 1 }], [...new Array(100).fill('a'), { toString() { throw new RangeError('late') } }])" =>
                "RangeError: late",
        );
        assert!(lines.borrow().is_empty(), "{:?}", lines.borrow());
        // an element that throws does not close the iterator: WebIDL does not
        check!(
            s,
            "(() => { let closed = false; \
               function* names() { try { yield Symbol() } finally { closed = true } } \
               try { console.table([{ a: 1 }], names()) } catch (x) { return x instanceof TypeError && !closed } })()",
        );
        assert!(lines.borrow().is_empty(), "{:?}", lines.borrow());

        // wide columns, from the data or from properties: the header, a row and the count fit
        for code in [
            "console.table([Object.fromEntries(Array.from({ length: 100 }, (_, c) => ['k'.repeat(200) + c, 1]))])",
            "console.table([Object.fromEntries(Array.from({ length: 100 }, (_, c) => ['\\u{1F600}'.repeat(150) + c, 1]))])",
            "console.table([{ a: 1 }], ['a', ...Array.from({ length: 99 }, (_, c) => '\\u{1F600}'.repeat(300) + c)])",
        ] {
            let wide = printed::<R>(s, &lines, code);
            assert!(wide[0].len() <= "[log] ".len() + MAX_CALL_TEXT, "{code}: {}", wide[0].len());
            assert!(wide[0].contains("\n| 0 ") && wide[0].contains("more columns"), "{code}");
            assert!(!wide[0].ends_with(CUT), "{code}");
        }
        // a property text is held at most MAX_CALL_TEXT long, so two that differ only past it
        // are one column; the same text twice is one column too
        let long = printed::<R>(
            s,
            &lines,
            "console.table([{ a: 1 }], ['a', ...new Array(98).fill('x'.repeat(1 << 20)), \
               'x'.repeat(65536) + 'a', 'x'.repeat(65536) + 'b'])",
        );
        let header = long[0].lines().nth(1).unwrap_or_default();
        assert_eq!(header.matches(" | ").count(), 2, "{header}");
        assert!(header.starts_with("| (index) | a | xxx") && header.ends_with(&format!("{CUT} |")), "{header}");
        // ... and a row is not read at the cut text, which is another key
        let cut = printed::<R>(
            s,
            &lines,
            "(() => { let read = false; const p = 'x'.repeat(65536); \
               console.table([{ get [p]() { read = true; return 1 } }], [p + 'a']); console.log(read) })()",
        );
        assert_eq!(cut.last().map(String::as_str), Some("[log] false"), "{cut:?}");

        // a long cell is cut where the table is built, not by the printer: the other rows stay
        let long = printed::<R>(
            s,
            &lines,
            "console.table(Array.from({ length: 100 }, (_, r) => r ? { a: r } : { a: 'x'.repeat(60000) }))",
        );
        assert!(long[0].len() <= "[log] ".len() + MAX_CALL_TEXT, "{}", long[0].len());
        assert!(
            !long[0].ends_with(CUT) && long[0].contains("| 99      | 99 "),
            "{}",
            long[0]
        );
        // 100 rows of 100 keys each: whole rows, the rest counted
        let wide = printed::<R>(
            s,
            &lines,
            "console.table(Array.from({ length: 100 }, (_, r) => \
               Object.fromEntries(Array.from({ length: 100 }, (_, c) => ['k' + r + '_' + c, c]))))",
        );
        assert!(wide[0].len() <= "[log] ".len() + MAX_CALL_TEXT, "{}", wide[0].len());
        let tail = &wide[0][wide[0].len() - 40..];
        assert!(tail.contains("more rows") && tail.ends_with("more columns"), "{tail}");
    });
}

/// Set once the getter of `check_console_dir_passes_a_termination_on` runs.
static STARTED: AtomicBool = AtomicBool::new(false);

fn started<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    STARTED.store(true, Ordering::SeqCst);
    Ok(s.undefined())
}

fn check_console_dir_passes_a_termination_on<R: Runtime>() {
    let mut realm = realm::<R>();
    let terminator = realm.terminator();
    // the request comes once the getter runs: made before, it ends the script before the
    // console is reached. False when the getter did not start within a few seconds.
    let stopper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !STARTED.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        terminator.terminate() && STARTED.load(Ordering::SeqCst)
    });
    realm.enter(|s| {
        let lines = console::<R>(s);
        let Ok(function) = s.new_function("started", 0, started::<R>) else {
            panic!("no function");
        };
        put::<R>(s, "started", function.into());
        let code = "console.dir({ get spin() { started(); for (;;) {} } }), console.log('after')";
        assert!(matches!(
            s.try_catch(|s| s.evaluate(code, &origin())),
            Err(Caught::Terminated(_))
        ));
        assert!(lines.borrow().is_empty(), "{:?}", lines.borrow());
    });
    assert!(matches!(stopper.join(), Ok(true)));
}

/// timeEnd removes the timer: the label can be started again, and a second timeEnd or a
/// timeLog warns. (That the new timer counts from its own start is checked in the unit test:
/// here it would depend on how fast the test runs.)
fn check_console_time_end<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);

        // Date.now is in whole ms, so 100 by Date.now can be 99.x ms of real time, and the
        // timer prints whole ms of real time
        check!(
            s,
            "console.time('a'), true",
            "(() => { const t = Date.now(); while (Date.now() - t < 101); })(), true",
            "console.timeEnd('a'), console.timeEnd('a'), console.timeLog('a'), true",
            "console.time('a'), console.timeEnd('a'), true",
            "console.time(), console.timeEnd(), console.time(), console.timeEnd(), true",
        );
        let lines = lines.borrow();
        let ms = |line: &str, prefix: &str| {
            line.strip_prefix(prefix)
                .and_then(|rest| rest.strip_suffix("ms"))
                .and_then(|ms| ms.parse::<u32>().ok())
        };
        assert!(
            ms(&lines[0], "[timeend] a: ").is_some_and(|ms| ms >= 100),
            "{}",
            lines[0]
        );
        assert_eq!(lines[1], "[warn] Timer 'a' does not exist");
        assert_eq!(lines[2], "[warn] Timer 'a' does not exist");
        assert!(ms(&lines[3], "[timeend] a: ").is_some(), "{}", lines[3]);
        assert!(ms(&lines[4], "[timeend] default: ").is_some(), "{}", lines[4]);
        assert!(ms(&lines[5], "[timeend] default: ").is_some(), "{}", lines[5]);
        assert_eq!(lines.len(), 6);
    });
}

/// Labels are DOMStrings: a lone surrogate is its own counter or timer, not U+FFFD's, and
/// prints as U+FFFD.
fn check_console_labels<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);

        check!(
            s,
            "console.count('\\uD800'), console.count('\\uFFFD'), console.count('\\uDC00'), true",
            "console.count('a\\uD800'), console.count('a\\uFFFD'), true",
            "console.count({ toString() { return '\\uD800' } }), true",
            "console.count('\\uD83D\\uDE00'), console.count('\\uD83D\\uDE00'), true",
            // U+DFFF has no counter; U+D800's goes back to 0, U+FFFD's is left alone
            "console.countReset('\\uDFFF'), console.countReset('\\uD800'), console.count('\\uD800'), true",
            "console.count('\\uFFFD'), true",
            "console.time('\\uFFFD'), console.time('\\uD800'), true",
            "console.timeLog('\\uDC00'), console.timeEnd('\\uDC00'), true",
            "console.group('\\uD800'), console.groupEnd(), true",
            "console.timeLog('\\uD800', 'x'), console.timeEnd('\\uD800'), true",
        );
        let lines = lines.borrow();
        assert_eq!(
            lines[..14],
            [
                "[count] \u{FFFD}: 1",
                "[count] \u{FFFD}: 1",
                "[count] \u{FFFD}: 1",
                "[count] a\u{FFFD}: 1",
                "[count] a\u{FFFD}: 1",
                "[count] \u{FFFD}: 2",
                "[count] \u{1F600}: 1",
                "[count] \u{1F600}: 2",
                "[countreset] label does not exist",
                "[count] \u{FFFD}: 1",
                "[count] \u{FFFD}: 2",
                "[warn] Timer '\u{FFFD}' does not exist",
                "[warn] Timer '\u{FFFD}' does not exist",
                "[group] \u{FFFD}",
            ]
        );
        let timed = |line: &str, prefix: &str, suffix: &str| {
            line.strip_prefix(prefix)
                .and_then(|rest| rest.strip_suffix(suffix))
                .is_some_and(|ms| ms.parse::<u32>().is_ok())
        };
        assert!(timed(&lines[14], "[timelog] \u{FFFD}: ", "ms x"), "{}", lines[14]);
        assert!(timed(&lines[15], "[timeend] \u{FFFD}: ", "ms"), "{}", lines[15]);
        assert_eq!(lines.len(), 16);
    });
}

/// A long label is cut as a `String` would be, a lone surrogate counting as its U+FFFD, and
/// keeps the lone surrogates in front of the cut.
fn check_console_long_labels_keep_lone_surrogates<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);
        let kept = MAX_CALL_TEXT - CUT.len();
        check!(
            s,
            "globalThis.long = 'a'.repeat(64 * 1024), true",
            &format!("globalThis.fits = 'a'.repeat({}), true", kept - 3),
            &format!("globalThis.misses = 'a'.repeat({}), true", kept - 1),
            // a lone surrogate in front of the cut is kept
            "console.count('\\uD800' + long + '1'), console.countReset('\\uFFFD' + long + '2'), true",
            "console.countReset('\\uD800' + long + '3'), true",
            // one that ends right at the cut is kept too
            "console.count(fits + '\\uD800' + long), console.countReset(fits + '\\uFFFD' + long), true",
            // one that does not fit is cut off with what follows
            "console.count(misses + '\\uD800' + long), console.countReset(misses + '\\uDC00' + long), true",
            "console.countReset(misses + 'b' + long), true",
            // cut there, a label with a lone surrogate and one without are the same label
            "console.countReset(misses + '\\u00E9' + long), true",
            "console.time('\\uD800' + long + '1'), console.timeEnd('\\uFFFD' + long), true",
            "console.timeEnd('\\uD800' + long + '2'), true",
        );
        let levels: Vec<String> = lines
            .borrow()
            .iter()
            .map(|line| line.split(' ').next().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            levels,
            [
                "[count]",
                "[countreset]",
                "[count]",
                "[countreset]",
                "[count]",
                "[countreset]",
                "[warn]",
                "[timeend]"
            ]
        );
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
fn v8_domstring_arguments_keep_lone_surrogates() {
    check_domstrings::<V8>();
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
fn v8_console_prints_a_symbol_without_the_global_string() {
    check_console_symbol_without_the_global_string::<V8>();
}

#[test]
fn v8_console_time_log_takes_the_timer_before_the_data() {
    check_console_time_log::<V8>();
}

#[test]
fn v8_console_format() {
    check_console_format::<V8>();
}

#[test]
fn v8_console_dir_shows_the_properties_of_its_item() {
    check_console_dir::<V8>();
}

#[test]
fn v8_console_table_shows_a_table() {
    check_console_table::<V8>();
}

#[test]
fn v8_console_dir_passes_a_termination_on() {
    check_console_dir_passes_a_termination_on::<V8>();
}

#[test]
fn v8_console_time_end_removes_the_timer() {
    check_console_time_end::<V8>();
}

#[test]
fn v8_console_labels_keep_lone_surrogates() {
    check_console_labels::<V8>();
}

#[test]
fn v8_console_long_labels_keep_lone_surrogates() {
    check_console_long_labels_keep_lone_surrogates::<V8>();
}
