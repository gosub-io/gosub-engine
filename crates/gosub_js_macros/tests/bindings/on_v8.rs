//! The hierarchy of `main.rs` and `gosub_js_api`'s `console` on V8, driven from scripts.
//! As in `gosub_js_v8`'s trait tests, each check is generic over the runtime and called
//! here with V8.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use gosub_js::{
    Args, Caught, Ended, JsResult, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin, Terminator,
};
use gosub_js_api::console::{report, ConsoleObject, CUT, MAX_CALL_TEXT};
use gosub_js_api::timers::{self, run_next};
use gosub_js_v8::V8;

use crate::console::Lines;
use crate::texts::Texts;
use crate::{tally_data, Doohickey, Element, Failure, Gadget, Gizmo, Node, NodeData, Tally, Widget};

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

fn check_embedded_parent_data<R: Runtime>() {
    realm::<R>().enter(|s| {
        let (Ok(gadget), Ok(widget), Ok(gizmo), Ok(doohickey)) = (
            s.constructor::<Gadget>(),
            s.constructor::<Widget>(),
            s.constructor::<Gizmo>(),
            s.constructor::<Doohickey>(),
        ) else {
            panic!("no interface objects");
        };
        put::<R>(s, "Gadget", gadget.into());
        put::<R>(s, "Widget", widget.into());
        put::<R>(s, "Gizmo", gizmo.into());
        put::<R>(s, "Doohickey", doohickey.into());
        check!(
            s,
            "Object.getPrototypeOf(Widget.prototype) === Gadget.prototype",
            "(() => { const w = new Widget('w'); \
               return w instanceof Gadget && w.click() === 1 && w.click() === 2 && w.label === 'w' })()",
            "(() => { const g = new Gadget(), w = new Widget('x'); \
               return Gadget.prototype.click.call(w) === 1 && g.click() === 1 && w.click() === 2 })()",
            "(() => { class Custom extends Widget {} const c = new Custom('c'); \
               return c.click() === 1 && c.label === 'c' })()",
            // below the class whose data changes, with its data implied and named
            "(() => { const z = new Gizmo('z'), d = new Doohickey('d'); \
               return z.click() === 1 && z.label === 'z' && d instanceof Gizmo && d.click() === 1 && d.label === 'd' })()",
            // a value kept in the parent's part of the data
            "(() => { const d = new Doohickey('k'), v = {}; d.keep(v); return d.kept === v })()",
            // a constructor that makes its instance, to store into it
            "(() => { const v = {}, z = new Gizmo('z', v); \
               return z.kept === v && z.label === 'z' && Object.getPrototypeOf(z) === Gizmo.prototype \
                 && new Gizmo('y').kept === undefined && Gizmo.length === 1 })()",
            "(() => { class Sub extends Gizmo {} const v = [], c = new Sub('c', v); \
               return Object.getPrototypeOf(c) === Sub.prototype && c.kept === v })()",
            // the receiver object, through any class below
            "(() => { const d = new Doohickey('i'); return d.itself(1) === d && Gadget.prototype.itself.call(d, 1) === d \
               && Gadget.prototype.itself.length === 1 })()",
        );
        throws!(
            s,
            "Object.getOwnPropertyDescriptor(Widget.prototype, 'label').get.call(new Gadget())" => "TypeError: Illegal invocation",
            "Gadget.prototype.itself.call({}, 1)" => "TypeError: Illegal invocation",
            "Gizmo('x')" => "TypeError: Illegal constructor: use 'new'",
        );
    });
}

fn check_intrinsic_parent<R: Runtime>() {
    realm::<R>().enter(|s| {
        // the page replaces the global before the class is first used
        check!(
            s,
            "globalThis.original = Error; globalThis.Error = function Error() {}; true",
        );
        let Ok(failure) = s.constructor::<Failure>() else {
            panic!("no interface object");
        };
        put::<R>(s, "Failure", failure.into());
        dom::<R>(s);
        check!(
            s,
            "Object.getPrototypeOf(Failure.prototype) === original.prototype",
            "new Failure('x') instanceof original && new Failure('x') instanceof Failure",
            "new Failure('x').reason === 'x' && String(new Failure('x')) === 'Error'",
            "Object.prototype.toString.call(new Failure('x')) === '[object Failure]'",
            // the interface object is not Error's subclass: WebIDL says so of the prototype only
            "Object.getPrototypeOf(Failure) === Function.prototype",
            "(() => { class Custom extends Failure {} const c = new Custom('y'); \
               return c instanceof original && c instanceof Failure && c.reason === 'y' })()",
            // the others keep Object.prototype
            "Object.getPrototypeOf(Node.prototype) === Object.prototype",
            "!(e instanceof original)",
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

/// A binding reports an exception on the realm's console, as an error; a realm without one
/// prints nothing.
fn check_console_report<R: Runtime>() {
    realm::<R>().enter(|s| {
        report::<R>(s, "Uncaught RangeError: before");
        let lines = console::<R>(s);
        report::<R>(s, "Uncaught TypeError: x is not a function");
        // whatever a page did to the console object
        check!(
            s,
            "(console.error = () => { throw 1 }, delete globalThis.console, true)"
        );
        report::<R>(s, "Uncaught 1");
        assert_eq!(
            *lines.borrow(),
            ["[error] Uncaught TypeError: x is not a function", "[error] Uncaught 1"]
        );
    });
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
                "{ f: [Function: f], g: [Function: g], h: [ [Function (anonymous)] ], i: [class K] }",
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
            ("console.dir(new (class Foo { constructor() { this.a = 1 } })())", "Foo { a: 1 }"),
            // the name is read before the chain is looked at: a getter that changes the chain
            (
                "(() => { class A {}; class B {}; const a = new A(); Object.defineProperty(A, 'name', \
                   { get() { Object.setPrototypeOf(a, B.prototype); return 'A' } }); console.dir(a) })()",
                "{}",
            ),
            (
                "(() => { class A {}; class B {}; const a = new A(); Object.defineProperty(A, 'name', \
                   { get() { Object.setPrototypeOf(a, B.prototype); return 'A' } }); \
                   Object.setPrototypeOf(B.prototype, A.prototype); console.dir(a) })()",
                "A {}",
            ),
            // getters run; one that throws is empty text
            ("console.dir({ get g() { return 2 } })", "{ g: 2 }"),
            ("console.dir({ get bad() { throw new Error('no') }, ok: 1 })", "{ bad: , ok: 1 }"),
            // a proxy is shown as its target, as in Node: its traps do not run
            ("console.dir(new Proxy({ t: 1 }, { ownKeys() { throw new Error('no') } }))", "{ t: 1 }"),
            (
                "console.dir({ a: new Proxy({}, { get() { throw new Error('no') }, \
                  ownKeys() { return ['k'] }, getOwnPropertyDescriptor() { return { value: 1, enumerable: true, configurable: true } } }) })",
                "{ a: {} }",
            ),
            ("console.dir(new Proxy([1, 2], {}))", "[ 1, 2 ]"),
            ("console.dir(new Proxy(new Proxy(new Map([[1, 2]]), {}), {}))", "Map(1) {}"),
            ("console.dir(new Proxy(function f() {}, {}))", "[Function: f]"),
            (
                "(() => { const { proxy, revoke } = Proxy.revocable({}, {}); revoke(); console.dir([proxy]) })()",
                "[ <Revoked Proxy> ]",
            ),
            // the class of an object, as Node writes it: by its constructor and its tag
            ("console.dir([].values())", "Object [Array Iterator] {}"),
            ("console.dir('x'.matchAll(/x/g))", "Object [RegExp String Iterator] {}"),
            ("console.dir(new WeakRef({}))", "WeakRef {}"),
            ("console.dir(new FinalizationRegistry(() => {}))", "FinalizationRegistry {}"),
            ("console.dir(new Intl.DateTimeFormat())", "DateTimeFormat [Intl.DateTimeFormat] {}"),
            ("console.dir([Math, JSON])", "[ Object [Math] {}, Object [JSON] {} ]"),
            (
                "console.dir(['ab'[Symbol.iterator](), [].values().map((x) => x), new Intl.Collator()])",
                "[ Object [String Iterator] {}, Object [Iterator Helper] {}, Collator [Intl.Collator] {} ]",
            ),
            ("console.dir(Object.create(null))", "[Object: null prototype] {}"),
            ("console.dir(Object.assign(Object.create(null), { a: 1 }))", "[Object: null prototype] { a: 1 }"),
            (
                "console.dir(new (class Q { get [Symbol.toStringTag]() { return 'T' } })())",
                "Q [T] {}",
            ),
            ("console.dir(Object.create({ [Symbol.toStringTag]: 'T' }))", "Object [T] {}"),
            // an own enumerable tag is a key in Node, not part of the class (symbol keys are not
            // shown here)
            ("console.dir({ [Symbol.toStringTag]: 'T', a: 1 })", "{ a: 1 }"),
            (
                "console.dir(Object.defineProperty({ a: 1 }, Symbol.toStringTag, { value: 'T' }))",
                "Object [T] { a: 1 }",
            ),
            (
                "console.dir(Object.create({ get [Symbol.toStringTag]() { throw new Error('no') } }))",
                "{}",
            ),
            ("console.dir(Object.create(class Foo {}.prototype))", "Foo {}"),
            ("console.dir(Object.create(Array.prototype))", "Array {}"),
            // a constructor counts when the object is an instance of it, and has a name
            ("console.dir({ constructor: function Bar() {} })", "{ constructor: [Function: Bar] }"),
            ("console.dir(new (function () { this.a = 1 })())", "{ a: 1 }"),
            (
                "(() => { const a = []; a.constructor = function Fake() {}; \
                   a.constructor.prototype = Array.prototype; console.dir(a) })()",
                "Fake(0) []",
            ),
            // a name that is no string, as `String(name)`
            ("(() => { class A { static name = 5 }; console.dir([new A(), A]) })()", "[ 5 {}, [class 5] ]"),
            (
                "(() => { class A { static name = undefined }; console.dir([new A(), A]) })()",
                "[ undefined {}, [class (anonymous)] ]",
            ),
            // a class whose own name is falsy is anonymous, as in Node; its instance is not
            (
                "(() => { class A { static name = 0 }; class B { static name = null }; \
                   console.dir([new A(), A, B]) })()",
                "[ 0 {}, [class (anonymous)], [class (anonymous)] ]",
            ),
            // a name whose conversion throws is none: the class above it is taken
            (
                "(() => { class A { static name = { toString() { throw new Error('x') } } }; \
                   console.dir(new A()) })()",
                "{}",
            ),
            ("console.dir(new (class extends Array {})())", "[]"),
            ("console.dir(new (class A extends Array {})(1, 2))", "A(2) [ 1, 2 ]"),
            ("console.dir(new (class M extends Map {})([[1, 2]]))", "M(1) [Map] {}"),
            ("console.dir(new (class S extends Set {})())", "S(0) [Set] {}"),
            ("console.dir(new (class P extends Promise {})(() => {}))", "P [Promise] {}"),
            // below the depth, by the class's name
            (
                "console.dir({ a: { b: { c: new (class Foo { constructor() { this.x = 1 } })(), \
                  d: Object.assign(Object.create(null), { y: 1 }), e: Object.assign(Object.create(Math), { z: 1 }) } } })",
                "{ a: { b: { c: [Foo], d: [Object: null prototype], e: [Object [Math]] } } }",
            ),
            (
                "console.dir({ a: { b: { c: Object.setPrototypeOf([1], null), d: [1], \
                  e: Object.defineProperty(Object.setPrototypeOf([1], null), Symbol.toStringTag, { value: 'Q' }) } } })",
                "{ a: { b: { c: [Array: null prototype], d: [Array], e: [Array: null prototype] [Q] } } }",
            ),
            // ... unless it is empty, with no keys, strings or symbols: that is written in full
            (
                "console.dir({ a: { b: { c: {}, d: [], e: new (class P {})(), f: Object.create(null) } } })",
                "{ a: { b: { c: {}, d: [], e: P {}, f: [Object: null prototype] {} } } }",
            ),
            (
                "console.dir({ a: { b: { g: { [Symbol()]: 1 }, h: new Array(3), i: Object.assign([], { [Symbol()]: 1 }), \
                  j: Object.defineProperty({}, 'x', { value: 1 }) } } })",
                "{ a: { b: { g: [Object], h: [Array], i: [Array], j: {} } } }",
            ),
            (
                "console.dir({ a: { b: { k: { [Symbol.toStringTag]: 'T' }, t: Object.defineProperty({}, Symbol.toStringTag, { value: 'T' }), \
                  m: new (class A extends Array {})(), n: Object.setPrototypeOf([], null), p: new Proxy({}, {}) } } })",
                "{ a: { b: { k: [Object], t: Object [T] {}, m: A(0) [], n: [Array(0): null prototype] [], p: {} } } }",
            ),
            // a class
            ("console.dir(class K extends Array {})", "[class K extends Array]"),
            ("console.dir(class {})", "[class (anonymous)]"),
            ("console.dir(class /* (x) */ K {})", "[class K]"),
            ("console.dir(class K { static toString() { return 'no' } })", "[class K]"),
            (
                "console.dir(class K { m() { return [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25] } })",
                "[class K]",
            ),
            ("console.dir(function classy() {})", "[Function: classy]"),
            // an arrow function whose parameter starts with `class` is no class (Node says it is)
            (
                "console.dir([classy => {}, class_ => ({}), ({ class() {} }).class])",
                "[ [Function (anonymous)], [Function (anonymous)], [Function: class] ]",
            ),
            // Node's test: a `(` in the head is no class
            (
                "(() => { const mixin = (b) => class extends b {}; console.dir(class K extends mixin(Object) {}) })()",
                "[Function: K]",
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
            // the size after the tag was read, which can change it
            (
                "(() => { const m = new Map([[1, 1], [2, 2]]); \
                   Object.defineProperty(m, Symbol.toStringTag, { get() { m.clear(); return 'Map' } }); \
                   console.dir(m) })()",
                "Map(0) {}",
            ),
            (
                "(() => { const s = new Set([1, 2]); \
                   Object.defineProperty(s, Symbol.toStringTag, { get() { s.clear(); return 'Set' } }); \
                   console.dir(s) })()",
                "Set(0) {}",
            ),
            (
                "console.dir(new (class M extends Map { get [Symbol.toStringTag]() { this.clear(); return 'Map' } })([[1, 1]]))",
                "M(0) [Map] {}",
            ),
            (
                "(() => { const m = new Map([[1, 1]]); \
                   Object.defineProperty(m, Symbol.toStringTag, { get() { m.clear(); return 'T' } }); \
                   console.dir(m) })()",
                "Map(0) [T] {}",
            ),
            // the tag is read with a plain get, as Node reads it: a proxy on the prototype chain
            // answers it
            (
                "console.dir(Object.create(new Proxy({}, { get(t, k, r) { \
                   return k === Symbol.toStringTag ? 'P' : Reflect.get(t, k, r) } })))",
                "Object [P] {}",
            ),
            ("console.dir(Promise.resolve(1))", "Promise {}"),
            (
                "console.dir({ d: new Date(0), r: /x/, n: new Number(1) })",
                "{ d: 1970-01-01T00:00:00.000Z, r: /x/, n: [Number: 1] }",
            ),
            // other built-ins with slots by their text
            ("console.dir(new WeakMap())", "[object WeakMap]"),
            ("console.dir(new Uint8Array([1, 2]))", "1,2"),
            ("console.dir((function* () {})())", "[object Generator]"),
            ("console.dir({ b: new ArrayBuffer(2) })", "{ b: [object ArrayBuffer] }"),
            ("console.dir([-0, 0, -1])", "[ -0, 0, -1 ]"),
            // a prototype or tag a page sets does not make a built-in, only its class name
            ("console.dir(Object.setPrototypeOf({ a: 1 }, Date.prototype))", "Date { a: 1 }"),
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
        // and its own enumerable properties after it; a name, message or stack the stack holds
        // is left out (V8 writes the stack when it is first read)
        let error = printed::<R>(
            s,
            &lines,
            "(() => { const e = new TypeError('m'); e.stack; \
               Object.defineProperty(e, 'message', { enumerable: true }); \
               console.dir(Object.assign(e, { code: 'E', x: [1], name: 'Zq9' })) })()",
        );
        assert!(error[0].starts_with("[dir] TypeError: m\n    at "), "{}", error[0]);
        assert!(error[0].ends_with(" { code: 'E', x: [ 1 ], name: 'Zq9' }"), "{}", error[0]);
        // one left out takes none of the entries shown
        let error = printed::<R>(
            s,
            &lines,
            "(() => { const e = new Error('m'); \
               Object.defineProperty(e, 'stack', { value: 'Error: m\\n    at y', enumerable: true }); \
               for (let i = 0; i < 100; i++) e['k' + i] = i; console.dir(e) })()",
        );
        assert!(error[0].ends_with(" k98: 98, k99: 99 }"), "{}", error[0]);
        // the stack of an error met again is not read again: Node shows it as circular first
        let error = printed::<R>(
            s,
            &lines,
            "(() => { let n = 0; const e = new Error('m'); \
               Object.defineProperty(e, 'stack', { get() { n++; return 'Error: m' } }); \
               e.self = e; console.dir(e); console.log(n) })()",
        );
        assert_eq!(error, ["[dir] Error: m { self: [Circular] }", "[log] 1"]);
        // an enumerable `stack` is the stack shown: its getter is not read again for the key
        let error = printed::<R>(
            s,
            &lines,
            "(() => { let n = 0; const e = new Error('m'); \
               Object.defineProperty(e, 'stack', { get() { n++; return 'Error: m' + n }, enumerable: true }); \
               e.code = 1; console.dir(e); console.log(n) })()",
        );
        assert_eq!(error, ["[dir] Error: m1 { code: 1 }", "[log] 1"]);
        let error = printed::<R>(s, &lines, "console.dir(new Proxy(new Error('boom'), {}))");
        assert!(error[0].starts_with("[dir] Error: boom\n    at ") && !error[0].ends_with('}'), "{}", error[0]);
        let error = printed::<R>(
            s,
            &lines,
            "(() => { const e = new Error('c'); e.self = e; console.dir({ e }) })()",
        );
        assert!(error[0].ends_with(" { self: [Circular] } }"), "{}", error[0]);

        // at most 100 entries of an array or object
        let many = printed::<R>(s, &lines, "console.dir(new Array(150).fill(0))");
        assert_eq!(many, [format!("[dir] [ {}, ... 50 more items ]", ["0"; 100].join(", "))]);
        let many = printed::<R>(
            s,
            &lines,
            "console.dir(Object.fromEntries(Array.from({ length: 101 }, (_, i) => ['k' + i, i])))",
        );
        assert!(many[0].ends_with(", k99: 99, ... 1 more item }"), "{}", many[0]);
        // an error's keys that are left out are not counted as cut, also after the 100th
        for code in [
            "(() => { const e = new Error(); for (let i = 0; i < 100; i++) e['k' + i] = i; \
               e.message = 'Error'; console.dir(e) })()",
            "(() => { const e = new Error(); for (let i = 0; i < 100; i++) e['k' + i] = i; \
               delete e.stack; Object.defineProperty(e, 'stack', { value: 'Error: s', enumerable: true }); \
               console.dir(e) })()",
            // nor is one a getter deleted
            "(() => { const e = new Error('m'); e.stack = 'Error: fixed'; \
               for (let i = 0; i < 100; i++) e['k' + i] = i; e.name = 'Before'; \
               Object.defineProperty(e, 'message', { enumerable: true, \
                 get() { delete e.name; return 'fixed' } }); console.dir(e) })()",
        ] {
            let many = printed::<R>(s, &lines, code);
            assert!(many[0].ends_with(", k99: 99 }"), "{}", many[0]);
        }
        for code in [
            "(() => { const e = new Error(); for (let i = 0; i < 101; i++) e['k' + i] = i; console.dir(e) })()",
            // a key a getter adds after the keys are read is not counted as left out (the
            // getter runs before that too, for the stack)
            "(() => { let n = 0; const e = new Error(); for (let i = 0; i < 101; i++) e['k' + i] = i; \
               Object.defineProperty(e, 'name', { enumerable: true, \
                 get() { if (++n === 2) e.message = 'Error'; return 'Error' } }); console.dir(e) })()",
        ] {
            let many = printed::<R>(s, &lines, code);
            assert!(many[0].ends_with(", k99: 99, ... 1 more item }"), "{}", many[0]);
        }
        // `name` and `message` are shown as they are once both are tested, and a getter runs
        // once, as in Node (which shows an accessor as `[Getter]`)
        let error = printed::<R>(
            s,
            &lines,
            "(() => { const e = new Error('m'); e.stack = 'Error: fixed'; e.name = 'Before'; \
               Object.defineProperty(e, 'message', { enumerable: true, \
                 get() { e.name = 'After'; return 'fixed' } }); console.dir(e) })()",
        );
        assert_eq!(error, ["[dir] Error: fixed { name: 'After' }"]);
        let error = printed::<R>(
            s,
            &lines,
            "(() => { let n = 0; const e = new Error('m'); e.stack = 'Error: fixed'; \
               Object.defineProperty(e, 'message', { enumerable: true, writable: true, value: 'Before' }); \
               Object.defineProperty(e, 'name', { enumerable: true, \
                 get() { n++; e.message = 'After'; return 'N' } }); console.dir(e); console.log(n) })()",
        );
        assert_eq!(error, ["[dir] Error: fixed { message: 'After', name: 'N' }", "[log] 1"]);
        let error = printed::<R>(
            s,
            &lines,
            "(() => { const e = new Error('m'); e.stack = 'Error: fixed'; e.name = 'Before'; e.k = 1; \
               Object.defineProperty(e, 'message', { enumerable: true, \
                 get() { delete e.name; return 'fixed' } }); console.dir(e) })()",
        );
        assert_eq!(error, ["[dir] Error: fixed { k: 1 }"]);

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
            // a row is read by column, as Node reads it: any own property, enumerable or not,
            // and no inherited one
            (
                "(() => { const a = [1]; a.foo = 2; \
                   console.table([[1, 2], a, Object.defineProperty(Object.create({ inh: 1 }), 'h', { value: 3 })], \
                     ['length', 'foo', 'h', 'inh']) })()",
                "\
+---------+--------+-----+---+-----+
| (index) | length | foo | h | inh |
+---------+--------+-----+---+-----+
| 0       | 2      |     |   |     |
| 1       | 1      | 2   |   |     |
| 2       |        |     | 3 |     |
+---------+--------+-----+---+-----+",
            ),
            // the same column twice is one column, as in Node
            (
                "console.table([{ a: 1, b: 2 }], ['a', 'a'])",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
            // a property that is no string is read at the string ToString gives, lone
            // surrogates kept, and heads its column with that text
            (
                "console.table([{ '\\uD800': 1, '\\uFFFD': 2 }], [{ toString() { return '\\uD800' } }])",
                "\
+---------+---+
| (index) | \u{FFFD} |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
            (
                "console.table([{ '\\uD800': 1, '\\uFFFD': 2 }], [{ toString() { return '\\uFFFD' } }])",
                "\
+---------+---+
| (index) | \u{FFFD} |
+---------+---+
| 0       | 2 |
+---------+---+",
            ),
            (
                "console.table([{ '\\uD800': 1, '\\uFFFD': 2 }], [new String('\\uD800')])",
                "\
+---------+---+
| (index) | \u{FFFD} |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
            // ... so two that print alike are two columns
            (
                "console.table([{ '\\uD800': 1, '\\uFFFD': 2 }], \
                   [{ toString() { return '\\uD800' } }, { toString() { return '\\uFFFD' } }])",
                "\
+---------+---+---+
| (index) | \u{FFFD} | \u{FFFD} |
+---------+---+---+
| 0       | 1 | 2 |
+---------+---+---+",
            ),
            // ... and one column with the string it gives
            (
                "console.table([{ '\\uD800': 1 }], [{ toString() { return '\\uD800' } }, '\\uD800'])",
                "\
+---------+---+
| (index) | \u{FFFD} |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
            // a string property is the key as it is
            (
                "console.table([{ '\\uD800': 1, '\\uFFFD': 2 }], ['\\uD800'])",
                "\
+---------+---+
| (index) | \u{FFFD} |
+---------+---+
| 0       | 1 |
+---------+---+",
            ),
            // a number is read at its text
            (
                "console.table([{ 1: 'x' }], [1])",
                "\
+---------+-----+
| (index) | 1   |
+---------+-----+
| 0       | 'x' |
+---------+-----+",
            ),
            // ... also a row that is no plain object or array
            (
                "(() => { const e = new Error('m'); for (let i = 0; i < 200; i++) e['k' + i] = i; \
                   console.table([e, function f() {}, new String('ab'), Object.assign(new Map(), { x: 1 })], \
                     ['k150', 'message', 'name', 'length', 'x']) })()",
                "\
+---------+------+---------+------+--------+---+
| (index) | k150 | message | name | length | x |
+---------+------+---------+------+--------+---+
| 0       | 150  | 'm'     |      |        |   |
| 1       |      |         | 'f'  | 0      |   |
| 2       |      |         |      | 2      |   |
| 3       |      |         |      |        | 1 |
+---------+------+---------+------+--------+---+",
            ),
            // a revoked proxy is a row with no property to read
            (
                "(() => { const { proxy, revoke } = Proxy.revocable({}, {}); revoke(); \
                   console.table([proxy, { a: 1 }], ['a']) })()",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       |   |
| 1       | 1 |
+---------+---+",
            ),
            // an error's own enumerable properties are its columns
            (
                "console.table([Object.assign(new Error('m'), { code: 'E' })])",
                "\
+---------+------+
| (index) | code |
+---------+------+
| 0       | 'E'  |
+---------+------+",
            ),
            // a cell is shown with its class
            (
                "console.table([{ o: new (class Foo { constructor() { this.a = 1 } })() }])",
                "\
+---------+--------------+
| (index) | o            |
+---------+--------------+
| 0       | Foo { a: 1 } |
+---------+--------------+",
            ),
            // the data and its rows are read through a proxy, traps and all, as Node reads them;
            // a cell is shown as its target
            (
                "console.table([new Proxy({ a: 1 }, { get() { return 9 } })])",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 9 |
+---------+---+",
            ),
            (
                "console.table([new Proxy({ a: 1 }, { get() { return 9 } })], ['a'])",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 9 |
+---------+---+",
            ),
            (
                "console.table(new Proxy([{ a: 1 }], { get(t, k) { return k === '0' ? { a: 2 } : t[k] } }))",
                "\
+---------+---+
| (index) | a |
+---------+---+
| 0       | 2 |
+---------+---+",
            ),
            (
                "console.table(new Proxy({}, { ownKeys() { return ['r'] }, \
                   getOwnPropertyDescriptor() { return { value: 0, enumerable: true, configurable: true } }, get() { return { a: 5 } } }))",
                "\
+---------+---+
| (index) | a |
+---------+---+
| r       | 5 |
+---------+---+",
            ),
            (
                "console.table([new Proxy({}, { ownKeys() { return ['v'] }, getOwnPropertyDescriptor() { return { value: 1, enumerable: true, configurable: true } }, get() { return 3 } })])",
                "\
+---------+---+
| (index) | v |
+---------+---+
| 0       | 3 |
+---------+---+",
            ),
            (
                "console.table([new Proxy({}, { ownKeys() { return ['v'] }, getOwnPropertyDescriptor() { return { value: 1, enumerable: true, configurable: true } }, get() { return 3 } })], ['v'])",
                "\
+---------+---+
| (index) | v |
+---------+---+
| 0       | 3 |
+---------+---+",
            ),
            (
                "console.table(new Proxy(new Map([[1, 2]]), {}))",
                "\
+---------+
| (index) |
+---------+
+---------+",
            ),
            (
                "console.table(new Proxy(new Error('x'), {}))",
                "\
+---------+
| (index) |
+---------+
+---------+",
            ),
            (
                "console.table([{ p: new Proxy({ a: 1 }, { get() { return 9 } }) }])",
                "\
+---------+----------+
| (index) | p        |
+---------+----------+
| 0       | { a: 1 } |
+---------+----------+",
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
            // a map or set is a row per entry, as Node shows it
            (
                "console.table(new Map([['a', 1], ['b', { x: 2 }]]))",
                "\
+-------------------+-----+----------+
| (iteration index) | Key | Values   |
+-------------------+-----+----------+
| 0                 | 'a' | 1        |
| 1                 | 'b' | { x: 2 } |
+-------------------+-----+----------+",
            ),
            (
                "console.table(new Set(['p', { y: 3 }]))",
                "\
+-------------------+----------+
| (iteration index) | Values   |
+-------------------+----------+
| 0                 | 'p'      |
| 1                 | { y: 3 } |
+-------------------+----------+",
            ),
            // ... whatever properties names
            (
                "console.table(new Map([['a', { x: 1 }]]), ['x'])",
                "\
+-------------------+-----+----------+
| (iteration index) | Key | Values   |
+-------------------+-----+----------+
| 0                 | 'a' | { x: 1 } |
+-------------------+-----+----------+",
            ),
            (
                "console.table(new Set([{ x: 1 }]), ['x'])",
                "\
+-------------------+----------+
| (iteration index) | Values   |
+-------------------+----------+
| 0                 | { x: 1 } |
+-------------------+----------+",
            ),
            (
                "console.table(new Map())",
                "\
+-------------------+-----+--------+
| (iteration index) | Key | Values |
+-------------------+-----+--------+
+-------------------+-----+--------+",
            ),
            (
                "console.table(new Set())",
                "\
+-------------------+--------+
| (iteration index) | Values |
+-------------------+--------+
+-------------------+--------+",
            ),
            // a key or value of any kind is a cell, in insertion order
            (
                "(() => { const m = new Map([[{ k: 1 }, [1, 2]], ['gone', 0], [null, undefined], [Symbol('s'), -0], [1n, 'q']]); \
                   m.delete('gone'); console.table(m) })()",
                "\
+-------------------+-----------+-----------+
| (iteration index) | Key       | Values    |
+-------------------+-----------+-----------+
| 0                 | { k: 1 }  | [ 1, 2 ]  |
| 1                 | null      | undefined |
| 2                 | Symbol(s) | -0        |
| 3                 | 1n        | 'q'       |
+-------------------+-----------+-----------+",
            ),
            (
                "console.table(new Map([['a', { b: { c: { d: 1 } } }], ['f', function g() {}], ['a\\nb', 'c\\td']]))",
                r"+-------------------+--------+-----------------+
| (iteration index) | Key    | Values          |
+-------------------+--------+-----------------+
| 0                 | 'a'    | { b: [Object] } |
| 1                 | 'f'    | [Function: g]   |
| 2                 | 'a\nb' | 'c\td'          |
+-------------------+--------+-----------------+",
            ),
            (
                "(() => { class M extends Map {} console.table(new M([[1, 2]])) })()",
                "\
+-------------------+-----+--------+
| (iteration index) | Key | Values |
+-------------------+-----+--------+
| 0                 | 1   | 2      |
+-------------------+-----+--------+",
            ),
            // a map that holds itself is a cell with its entries, the map in it circular
            (
                "(() => { const m = new Map(); m.set('self', m); console.table(m) })()",
                "\
+-------------------+--------+---------------------------------+
| (iteration index) | Key    | Values                          |
+-------------------+--------+---------------------------------+
| 0                 | 'self' | Map(1) { 'self' => [Circular] } |
+-------------------+--------+---------------------------------+",
            ),
            // a cell is written as Node writes it: an object of more than 2 keys by its class, a
            // map or set with its entries, at most 3 elements or entries
            (
                "console.table([{ a: { x: 1, y: 2, z: 3 }, m: new Map([[1, 2]]), arr: [1, 2, 3, 4, 5] }])",
                "\
+---------+----------+-------------------+-------------------------------+
| (index) | a        | m                 | arr                           |
+---------+----------+-------------------+-------------------------------+
| 0       | [Object] | Map(1) { 1 => 2 } | [ 1, 2, 3, ... 2 more items ] |
+---------+----------+-------------------+-------------------------------+",
            ),
            (
                "console.table([{ o: { x: 1, y: { z: 1 } }, p: new (class P { constructor() { this.x = 1; this.y = 2; this.z = 3 } })(), \
                   n: Object.assign(Object.create(null), { a: 1, b: 2, c: 3 }) }])",
                "\
+---------+-----------------------+-----+--------------------------+
| (index) | o                     | p   | n                        |
+---------+-----------------------+-----+--------------------------+
| 0       | { x: 1, y: [Object] } | [P] | [Object: null prototype] |
+---------+-----------------------+-----+--------------------------+",
            ),
            (
                "(() => { const p3 = o => Object.assign(o, { p: 1, q: 2, r: 3 }); \
                   console.table([{ e: p3(new Error('m')), d: p3(new Date(0)), m: p3(new Map()), n: p3(new Number(5)) }]) })()",
                "\
+---------+---------+--------+-------+----------+
| (index) | e       | d      | m     | n        |
+---------+---------+--------+-------+----------+
| 0       | [Error] | [Date] | [Map] | [Number] |
+---------+---------+--------+-------+----------+",
            ),
            (
                "console.table([{ s: new Set([1, 2, 3, 4]), m: new Map([[{ a: 1 }, new Map([[2, 3]])], [2, new Map()]]), a: [1, 2, 3, 4] }])",
                "\
+---------+-------------------------------------+----------------------------------------------+------------------------------+
| (index) | s                                   | m                                            | a                            |
+---------+-------------------------------------+----------------------------------------------+------------------------------+
| 0       | Set(4) { 1, 2, 3, ... 1 more item } | Map(2) { [Object] => [Map], 2 => Map(0) {} } | [ 1, 2, 3, ... 1 more item ] |
+---------+-------------------------------------+----------------------------------------------+------------------------------+",
            ),
            (
                "(() => { class M extends Map {} const m = new M([[1, 2]]); m.set('self', m); console.table([{ m }]) })()",
                "\
+---------+---------------------------------------------+
| (index) | m                                           |
+---------+---------------------------------------------+
| 0       | M(2) [Map] { 1 => 2, 'self' => [Circular] } |
+---------+---------------------------------------------+",
            ),
            (
                "console.table([[{ x: 1, y: 2, z: 3 }]], ['0'])",
                "\
+---------+----------+
| (index) | 0        |
+---------+----------+
| 0       | [Object] |
+---------+----------+",
            ),
            // an empty value inside a map or set in a cell is written in full, as below any depth
            (
                "console.table([{ c: new Map([[1, {}], [2, []], [3, { a: 1 }]]), s: new Set([new (class P {})(), Object.create(null)]) }])",
                "\
+---------+--------------------------------------------+----------------------------------------------+
| (index) | c                                          | s                                            |
+---------+--------------------------------------------+----------------------------------------------+
| 0       | Map(3) { 1 => {}, 2 => [], 3 => [Object] } | Set(2) { P {}, [Object: null prototype] {} } |
+---------+--------------------------------------------+----------------------------------------------+",
            ),
            // a map or set in a cell shows its own properties after its entries
            (
                "console.table([{ c: Object.assign(new Map([[1, 1], [2, 2], [3, 3], [4, 4]]), { p: 1 }), \
                   s: Object.assign(new Set(), { p: 1 }), \
                   g: Object.defineProperty(new Map([[1, 2]]), 'g', { get() { console.log('ran') }, enumerable: true }), \
                   y: new Map([[1, Object.assign(new Map(), { [Symbol('s')]: 1 })]]) }])",
                "\
+---------+----------------------------------------------------------+-----------------+--------------------------------+-----------------------+
| (index) | c                                                        | s               | g                              | y                     |
+---------+----------------------------------------------------------+-----------------+--------------------------------+-----------------------+
| 0       | Map(4) { 1 => 1, 2 => 2, 3 => 3, ... 1 more item, p: 1 } | Set(0) { p: 1 } | Map(1) { 1 => 2, g: [Getter] } | Map(1) { 1 => [Map] } |
+---------+----------------------------------------------------------+-----------------+--------------------------------+-----------------------+",
            ),
            // a map or set is shown with the size it has after its tag was read
            (
                "(() => { const m = new Map([[1, 1], [2, 2], [3, 3], [4, 4]]); \
                   Object.defineProperty(m, Symbol.toStringTag, { get() { m.clear(); return 'Map' } }); \
                   const s = new Set([1, 2]); \
                   Object.defineProperty(s, Symbol.toStringTag, { get() { s.add(3); s.add(4); return 'Set' } }); \
                   console.table([{ m, s }]) })()",
                "\
+---------+-----------+-------------------------------------+
| (index) | m         | s                                   |
+---------+-----------+-------------------------------------+
| 0       | Map(0) {} | Set(4) { 1, 2, 3, ... 1 more item } |
+---------+-----------+-------------------------------------+",
            ),
            // ... also below the cell, where it decides whether it is written in full
            (
                "(() => { const tagged = (c, f) => Object.defineProperty(c, Symbol.toStringTag, { get() { f(c); return 'Map' } }); \
                   console.table([{ grown: new Map([[1, tagged(new Map(), m => m.set(1, 1))]]), \
                     cleared: new Map([[1, tagged(new Map([[1, 1]]), m => m.clear())]]) }]) })()",
                "\
+---------+-----------------------+---------------------------+
| (index) | grown                 | cleared                   |
+---------+-----------------------+---------------------------+
| 0       | Map(1) { 1 => [Map] } | Map(1) { 1 => Map(0) {} } |
+---------+-----------------------+---------------------------+",
            ),
            // an empty map or set is written in full below the cell, unless it has keys
            (
                "console.table([{ c: new Set([Object.assign(new Set(), { p: 1 })]), \
                   m: new Map([[1, Object.assign(new Map(), { p: 1 })], [2, new Map()]]), o: { a: Object.assign(new Map(), { p: 1 }) } }])",
                "\
+---------+------------------+---------------------------------------+--------------+
| (index) | c                | m                                     | o            |
+---------+------------------+---------------------------------------+--------------+
| 0       | Set(1) { [Set] } | Map(2) { 1 => [Map], 2 => Map(0) {} } | { a: [Map] } |
+---------+------------------+---------------------------------------+--------------+",
            ),
            // the keys of a cell are counted through a proxy, traps and all, as Node counts
            // them; where that throws, those of its target are
            (
                "console.table([{ more: new Proxy({ x: 1 }, { ownKeys() { return ['x', 'y', 'z'] }, \
                     getOwnPropertyDescriptor() { return { value: 1, enumerable: true, configurable: true } } }), \
                   fewer: new Proxy({ x: 1, y: 2, z: 3 }, { ownKeys() { return [] } }), \
                   throws: new Proxy({ x: 1, y: 2, z: 3 }, { ownKeys() { throw new Error('keys') } }) }])",
                "\
+---------+----------+----------------------+----------+
| (index) | more     | fewer                | throws   |
+---------+----------+----------------------+----------+
| 0       | [Object] | { x: 1, y: 2, z: 3 } | [Object] |
+---------+----------+----------------------+----------+",
            ),
            // an accessor in a cell is shown by what it has, its getter not run (the getter of a
            // row's own key runs, see above)
            (
                "console.table([{ g: { get g() { console.log('ran') } }, s: { set s(v) {} }, \
                   b: { get b() { console.log('ran') }, set b(v) {} }, \
                   a: Object.defineProperty([1], 0, { get() { console.log('ran') }, enumerable: true }) }])",
                "\
+---------+-----------------+-----------------+------------------------+--------------+
| (index) | g               | s               | b                      | a            |
+---------+-----------------+-----------------+------------------------+--------------+
| 0       | { g: [Getter] } | { s: [Setter] } | { b: [Getter/Setter] } | [ [Getter] ] |
+---------+-----------------+-----------------+------------------------+--------------+",
            ),
            // an error's `message` that is an accessor is read to compare it with the stack, as
            // Node does, and shown as an accessor
            (
                "(() => { const e = new Error('m'); e.stack = 'Error: m'; \
                   Object.defineProperty(e, 'message', { get() { return 'zzz' }, enumerable: true }); \
                   Object.defineProperty(e, 'name', { get() { return 'Error' }, enumerable: true }); \
                   console.table([{ c: e }]) })()",
                "\
+---------+--------------------------------+
| (index) | c                              |
+---------+--------------------------------+
| 0       | Error: m { message: [Getter] } |
+---------+--------------------------------+",
            ),
            // the key and value of a map or set are cells too
            (
                "console.table(new Map([[{ x: 1, y: 2, z: 3 }, [1, 2, 3, 4, 5]], ['k', new Map([[1, 2]])], \
                   ['g', { get g() { console.log('ran') } }]]))",
                "\
+-------------------+----------+-------------------------------+
| (iteration index) | Key      | Values                        |
+-------------------+----------+-------------------------------+
| 0                 | [Object] | [ 1, 2, 3, ... 2 more items ] |
| 1                 | 'k'      | Map(1) { 1 => 2 }             |
| 2                 | 'g'      | { g: [Getter] }               |
+-------------------+----------+-------------------------------+",
            ),
            (
                "console.table(new Set([{ x: 1, y: 2, z: 3 }, new Set([1, 2, 3, 4])]))",
                "\
+-------------------+-------------------------------------+
| (iteration index) | Values                              |
+-------------------+-------------------------------------+
| 0                 | [Object]                            |
| 1                 | Set(4) { 1, 2, 3, ... 1 more item } |
+-------------------+-------------------------------------+",
            ),
            // the entries are read without the page's methods: the built-in ones, also where a
            // page replaced them
            (
                "(() => { const m = new Map([[1, 2]]); \
                   m.entries = m.forEach = m.keys = m.values = () => { throw new Error('ran') }; \
                   m[Symbol.iterator] = function* () { yield ['x', 'y'] }; console.table(m) })()",
                "\
+-------------------+-----+--------+
| (iteration index) | Key | Values |
+-------------------+-----+--------+
| 0                 | 1   | 2      |
+-------------------+-----+--------+",
            ),
            (
                "(() => { const s = new Set([1]); s[Symbol.iterator] = function* () { yield 'z' }; \
                   s.values = s.entries = () => { throw new Error('ran') }; console.table(s) })()",
                "\
+-------------------+--------+
| (iteration index) | Values |
+-------------------+--------+
| 0                 | 1      |
+-------------------+--------+",
            ),
            // no table: logged as `log` would
            ("console.table(1)", "1"),
            ("console.table('s')", "s"),
            ("console.table(null)", "null"),
            ("console.table(function f() {})", "function f() {}"),
            ("console.table(Symbol('t'))", "Symbol(t)"),
            // a built-in that is no plain object, array, map or set is logged too
            ("console.table(new Error('boom'))", "Error: boom"),
            ("console.table(new WeakMap())", "[object WeakMap]"),
            ("console.table(new Map([[1, 2]]).entries())", "[object Map Iterator]"),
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
            "console.table(new Map([[1, 2]]), 'a')" => "TypeError: console.table: argument 2 is not a sequence",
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
        // each element is converted once
        check!(
            s,
            "(() => { let calls = 0; \
               console.table([{ a: 1 }], [{ toString() { calls++; return 'a' } }, { toString() { calls++; return '\\uD800' } }]); \
               return calls === 2 })()"
        );
        lines.borrow_mut().clear();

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
        // the same key twice is one column; keys that differ, also only past 64 KB, are two
        let long = printed::<R>(
            s,
            &lines,
            "console.table([{ a: 1 }], ['a', ...new Array(97).fill('x'.repeat(1 << 20)), \
               'x'.repeat(65536) + 'a', 'x'.repeat(65536) + 'b'])",
        );
        let header = long[0].lines().nth(1).unwrap_or_default();
        assert_eq!(header.matches(" | ").count(), 4, "{header}");
        assert!(header.starts_with("| (index) | a | xxx") && header.ends_with(&format!("{CUT} |")), "{header}");
        // ... and a row is not read at the cut text, which is another key
        let cut = printed::<R>(
            s,
            &lines,
            "(() => { let read = false; const p = 'x'.repeat(65536); \
               console.table([{ get [p]() { read = true; return 1 } }], [p + 'a']); console.log(read) })()",
        );
        assert_eq!(cut.last().map(String::as_str), Some("[log] false"), "{cut:?}");
        // keys that differ only past what a header shows are two columns, each with its value
        let long = printed::<R>(
            s,
            &lines,
            "(() => { const p = 'x'.repeat(250); console.table([{ [p + 'a']: 1, [p + 'b']: 2 }], [p + 'a', p + 'b']) })()",
        );
        let row = long[0].lines().nth(3).unwrap_or_default();
        let cells: Vec<&str> = row.split('|').map(str::trim).filter(|cell| !cell.is_empty()).collect();
        assert_eq!(cells, ["0", "1", "2"], "{row}");

        // a selected key longer than a property text is held is still read by its whole key
        let long = printed::<R>(
            s,
            &lines,
            "(() => { const k = 'k'.repeat(70000); console.table([{ [k]: 1 }, { [k.slice(1)]: 2 }], [k]) })()",
        );
        let rows: Vec<&str> = long[0].lines().filter(|line| line.starts_with("| ")).collect();
        assert_eq!(rows.len(), 3, "{}", long[0]);
        assert!(rows[1].starts_with("| 0       | 1 "), "{}", rows[1]);
        assert!(rows[2].starts_with("| 1       |   "), "{}", rows[2]);

        // a row is read by column, not key by key: rows of a million keys
        let many = printed::<R>(
            s,
            &lines,
            "(() => { const o = {}; for (let i = 0; i < 1e6; i++) o['k' + i] = i; o.zz = 1; \
               console.table(new Array(100).fill(o), ['zz']) })()",
        );
        assert!(many[0].contains("| 99      | 1  |"), "{}", many[0]);

        // the entries of a map or set: no page code runs, not even a built-in prototype's
        // method a page replaced, and the first MAX_ENTRIES are shown
        let read = printed::<R>(
            s,
            &lines,
            "(() => { let ran = false; const saved = []; \
               for (const C of [Map, Set]) for (const k of ['entries', 'values', 'keys', 'forEach', Symbol.iterator]) { \
                 saved.push([C.prototype, k, C.prototype[k]]); C.prototype[k] = function () { ran = true; return saved[0][2].call(this) } } \
               try { console.table(new Map([[1, 2]])); console.table(new Set([3])) } \
               finally { for (const [p, k, f] of saved) p[k] = f } console.log(ran) })()",
        );
        assert_eq!(read.len(), 3, "{read:?}");
        assert!(read[0].contains("| 0                 | 1   | 2      |"), "{}", read[0]);
        assert!(read[1].contains("| 0                 | 3      |"), "{}", read[1]);
        assert_eq!(read[2], "[log] false");
        for code in [
            "console.table(new Map(Array.from({ length: 102 }, (_, i) => [i, i])))",
            "console.table(new Set(Array.from({ length: 102 }, (_, i) => i)))",
        ] {
            let many = printed::<R>(s, &lines, code);
            let rows: Vec<&str> = many[0].lines().filter(|line| line.starts_with("| ")).collect();
            assert_eq!(rows.len(), 101, "{code}");
            assert!(rows[100].starts_with("| 99 "), "{code}: {}", rows[100]);
            assert!(many[0].ends_with("+\n... 2 more rows"), "{code}");
        }
        // entries of long text: whole rows, within the bound, the rest counted
        let long = printed::<R>(
            s,
            &lines,
            "console.table(new Map(Array.from({ length: 100 }, (_, i) => ['k'.repeat(1000) + i, 'v'.repeat(1000)])))",
        );
        assert!(long[0].len() <= "[log] ".len() + MAX_CALL_TEXT, "{}", long[0].len());
        assert!(long[0].contains("| 0                 | 'kkk") && long[0].contains("more rows"), "{}", &long[0][..200]);
        assert!(!long[0].ends_with(CUT), "{}", &long[0][long[0].len() - 100..]);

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

/// A boxed primitive is read from its slot, as Node reads it: whatever the page puts on the
/// prototype (`valueOf`, `toString`, `Symbol.toPrimitive`) does not run and changes nothing.
fn check_console_dir_reads_a_boxed_primitive<R: Runtime>() {
    realm::<R>().enter(|s| {
        let lines = console::<R>(s);
        let boxes = [
            ("Number", "new Number(-0)", "[Number: -0]"),
            ("String", "new String(\"it's\")", r#"[String: "it's"]"#),
            ("Boolean", "new Boolean(false)", "[Boolean: false]"),
            ("BigInt", "Object(10n)", "[BigInt: 10n]"),
            ("Symbol", "Object(Symbol('y'))", "[Symbol: Symbol(y)]"),
        ];
        let replaced = [
            ("'valueOf'", "{ value() { ran++; return 'fake' } }"),
            ("'valueOf'", "{ value() { ran++; throw new Error('v') } }"),
            ("'valueOf'", "{ value() { ran++; return new Number(2) } }"),
            ("'valueOf'", "{ get() { ran++; return () => 'fake' } }"),
            ("'toString'", "{ value() { ran++; return 'fake' } }"),
            ("Symbol.toPrimitive", "{ value() { ran++; return 'fake' } }"),
        ];
        for (name, boxed, text) in boxes {
            for (key, descriptor) in replaced {
                let code = format!(
                    "(() => {{ let ran = 0; const P = {name}.prototype; const d = Object.getOwnPropertyDescriptor(P, {key}); \
                       const n = {descriptor}; n.configurable = true; Object.defineProperty(P, {key}, n); \
                       try {{ const b = {boxed}; console.dir(b); console.dir({{ a: {{ b: {{ c: b }} }} }}); console.table([{{ c: b, o: {{ b }} }}]); console.table(new Map([[b, b]])) }} \
                       finally {{ if (d) Object.defineProperty(P, {key}, d); else delete P[{key}] }} console.log(ran) }})()"
                );
                let lines = printed::<R>(s, &lines, &code);
                assert_eq!(lines[0], format!("[dir] {text}"), "{code}");
                assert_eq!(lines[1], format!("[dir] {{ a: {{ b: {{ c: {text} }} }} }}"), "{code}");
                assert!(lines[2].contains(&format!("| {text} ")), "{code}: {}", lines[2]);
                assert!(lines[2].contains(&format!("| {{ b: {text} }} ")), "{code}: {}", lines[2]);
                assert!(lines[3].contains(&format!("| {text} | {text} ")), "{code}: {}", lines[3]);
                assert_eq!(lines[4], "[log] 0", "{code}");
            }
            // on the box itself, or no prototype at all
            let code = format!(
                "(() => {{ let ran = 0; const b = {boxed}; b.valueOf = () => {{ ran++; return new Number(2) }}; console.dir(b); \
                   console.dir(Object.setPrototypeOf({boxed}, null)); console.log(ran) }})()"
            );
            let lines = printed::<R>(s, &lines, &code);
            assert!(lines[0].starts_with(&format!("[dir] {text}")), "{code}: {}", lines[0]);
            // Node adds ` (null prototype)` after the name
            let primitive = &text[name.len() + 3..];
            assert!(lines[1].starts_with(&format!("[dir] [{name}")), "{code}: {}", lines[1]);
            assert!(lines[1].ends_with(&format!(": {primitive}")), "{code}: {}", lines[1]);
            assert_eq!(lines[2], "[log] 0", "{code}");
        }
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
fn v8_intrinsic_parent() {
    check_intrinsic_parent::<V8>();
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
fn v8_embedded_parent_data() {
    check_embedded_parent_data::<V8>();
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
fn v8_console_report() {
    check_console_report::<V8>();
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
fn v8_console_dir_reads_a_boxed_primitive_from_its_slot() {
    check_console_dir_reads_a_boxed_primitive::<V8>();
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

/// Runs the queued timers, each with the microtask checkpoint, as a host does; at most
/// `budget` of them. Gives how many ran.
fn pump<R: Runtime>(s: &mut R::Scope<'_>, budget: usize) -> usize {
    let mut fired = 0;
    while fired < budget {
        match run_next::<R>(s, |s| s.run_jobs()) {
            Ok(true) => fired += 1,
            Ok(false) => break,
            Err(ended) => panic!("run_next: {ended}"),
        }
    }
    fired
}

/// A realm with timers and a console; gives what the console printed.
fn with_timers<R: Runtime>(f: impl FnOnce(&mut R::Scope<'_>)) -> Vec<String> {
    let mut printed = Vec::new();
    realm::<R>().enter(|s| {
        if s.try_catch(|s| timers::install::<R>(s)).is_err() {
            panic!("no timers");
        }
        let lines = console::<R>(s);
        f(s);
        printed = lines.take();
    });
    printed
}

fn check_timers_run_by_due_time<R: Runtime>() {
    with_timers::<R>(|s| {
        check!(
            s,
            "globalThis.seen = []; setTimeout(() => seen.push('late'), 50);
             setTimeout(() => seen.push('early'), 1); setTimeout(() => seen.push('same-time-second'), 1); true",
        );
        assert_eq!(pump::<R>(s, 100), 3);
        check!(s, "seen.join() === 'early,same-time-second,late'");
        // nothing left
        assert_eq!(pump::<R>(s, 100), 0);
        // the clock moved on: a new 0 ms timer runs after one that was due earlier
        check!(
            s,
            "seen = []; setTimeout(() => seen.push('b'), 0); setTimeout(() => seen.push('a'), -5); true",
        );
        pump::<R>(s, 100);
        check!(s, "seen.join() === 'b,a'");
    });
}

fn check_a_timer_gets_its_arguments_and_the_global_as_this<R: Runtime>() {
    with_timers::<R>(|s| {
        check!(
            s,
            "globalThis.got = null; const o = {};
             setTimeout(function (a, b, c) { got = [this === globalThis, a, b === o, c, arguments.length] },
                 1, 'x', o, undefined); globalThis.o = o; true",
            "gc(), true",
        );
        pump::<R>(s, 100);
        check!(s, "got.join() === 'true,x,true,,3'");
    });
}

fn check_a_cleared_timer_never_runs<R: Runtime>() {
    with_timers::<R>(|s| {
        check!(
            s,
            "globalThis.log = '';
             clearTimeout(setTimeout(() => log += 'a', 5));
             clearInterval(setTimeout(() => log += 'b', 5));
             clearTimeout(setInterval(() => log += 'c', 5));
             setTimeout(() => log += 'late', '20');
             const id = setTimeout(() => log += 'cancelled', '10'); clearTimeout(String(id));
             clearTimeout(); clearTimeout(undefined); clearTimeout(12345); clearInterval(null); true",
        );
        assert_eq!(pump::<R>(s, 100), 1);
        check!(s, "log === 'late'");
        // a timeout clearing a later one, and itself while it runs
        check!(
            s,
            "log = ''; let later; setTimeout(() => { log += 'first'; clearTimeout(later) }, 1);
             later = setTimeout(() => log += 'later', 2);
             const self = setTimeout(() => { clearTimeout(self); log += ',self' }, 3); true",
        );
        pump::<R>(s, 100);
        check!(s, "log === 'first,self'");
    });
}

fn check_timer_ids_grow_and_timeouts_convert_as_webidl_long<R: Runtime>() {
    with_timers::<R>(|s| {
        check!(
            s,
            "(() => { const a = setTimeout(() => {}), b = setInterval(() => {}, 1), c = setTimeout(() => {});
                clearInterval(b); return a > 0 && b > a && c > b && Number.isInteger(a) })()",
            "setTimeout.length === 1 && setInterval.length === 1 && clearTimeout.length === 0
                && clearInterval.length === 0 && requestAnimationFrame.length === 1 && cancelAnimationFrame.length === 1",
            // timeouts: NaN, Infinity and a negative are 0; 2 ** 32 + 7 wraps to 7
            "globalThis.order = []; setTimeout(() => order.push('wrapped'), 2 ** 32 + 7);
             setTimeout(() => order.push('nan'), NaN); setTimeout(() => order.push('inf'), Infinity);
             setTimeout(() => order.push('five'), { valueOf() { return 5 } }); true",
        );
        pump::<R>(s, 100);
        check!(s, "order.join() === 'nan,inf,five,wrapped'");
        throws!(
            s,
            "setTimeout()" => "TypeError: setTimeout: at least 1 argument required",
            "setTimeout.call({}, () => {})" => "TypeError: Illegal invocation",
            "setTimeout(() => {}, Symbol())" => "TypeError: Cannot convert a Symbol value to a number",
            "setTimeout({ toString() { throw new RangeError('no') } })" => "RangeError: no",
            "requestAnimationFrame('x')" => "TypeError: requestAnimationFrame: argument 1 is not a function",
            "cancelAnimationFrame()" => "TypeError: cancelAnimationFrame: at least 1 argument required",
        );
        // the handler is converted before the timeout
        check!(
            s,
            "(() => { const seen = []; setTimeout({ toString() { seen.push('h'); return '' } },
                { valueOf() { seen.push('t'); return 1 } }); return seen.join() === 'h,t' })()",
        );
    });
}

fn check_a_string_handler_runs_as_a_script<R: Runtime>() {
    let printed = with_timers::<R>(|s| {
        check!(
            s,
            "globalThis.ran = []; setTimeout('ran.push(1)', 2); setTimeout({ toString() { return 'ran.push(2)' } }, 3);
             setTimeout('syntax error here', 4); setTimeout('throw new TypeError(\\'boom\\')', 5);
             setTimeout('ran.push(this === globalThis)', 6); true",
        );
        pump::<R>(s, 100);
        check!(s, "ran.join() === '1,2,true'");
    });
    assert_eq!(printed.len(), 2, "{printed:?}");
    assert!(printed[0].starts_with("[error] Uncaught SyntaxError"), "{printed:?}");
    assert_eq!(printed[1], "[error] Uncaught TypeError: boom");
}

fn check_a_throwing_callback_is_reported<R: Runtime>() {
    let printed = with_timers::<R>(|s| {
        check!(
            s,
            "globalThis.after = 0; setTimeout(() => { throw new RangeError('first') }, 1);
             setTimeout(() => after++, 2); requestAnimationFrame(() => { throw 3 }); true",
        );
        pump::<R>(s, 100);
        check!(s, "after === 1");
    });
    assert_eq!(printed, ["[error] Uncaught RangeError: first", "[error] Uncaught 3"]);
}

fn check_an_interval_repeats_until_cleared<R: Runtime>() {
    with_timers::<R>(|s| {
        // runs at 10, 20 and 30; cleared at 35
        check!(
            s,
            "globalThis.n = 0; const id = setInterval((a) => n += a, 10, 1); setTimeout(() => clearInterval(id), 35); true",
        );
        assert_eq!(pump::<R>(s, 100), 4);
        check!(s, "n === 3");
        // cleared from its own callback
        check!(
            s,
            "globalThis.m = 0; const me = setInterval(() => { if (++m === 2) clearInterval(me) }, 1); true",
        );
        assert_eq!(pump::<R>(s, 100), 2);
        check!(s, "m === 2");
    });
}

/// HTML 8.6: a timer set from a timer task nested more than 5 deep waits at least 4 ms.
fn check_the_nesting_clamp<R: Runtime>() {
    with_timers::<R>(|s| {
        check!(
            s,
            "globalThis.seen = []; let depth = 0;
             const chain = () => { seen.push(++depth); if (depth < 8) setTimeout(chain, 0) };
             setTimeout(chain, 0); setTimeout(() => seen.push('g'), 3); true",
        );
        pump::<R>(s, 100);
        check!(s, "seen.join() === '1,2,3,4,5,6,g,7,8'");
        // an interval of 0 runs 6 times at once, then every 4 ms: twice more before 10
        check!(
            s,
            "globalThis.runs = 0; const i = setInterval(() => runs++, 0);
             setTimeout(() => { globalThis.before = runs; clearInterval(i) }, 10); true",
        );
        assert!(pump::<R>(s, 100) < 100, "the interval was not clamped");
        check!(s, "before === 8");
    });
}

/// The microtask checkpoint is part of the timer task: a timer set from a promise reaction or
/// an await continuation of a timer callback has the task's nesting level.
fn check_the_nesting_clamp_holds_through_the_checkpoint<R: Runtime>() {
    with_timers::<R>(|s| {
        check!(
            s,
            "globalThis.seen = []; let depth = 0;
             const chain = () => { seen.push(++depth); if (depth < 8) Promise.resolve().then(() => setTimeout(chain, 0)) };
             setTimeout(chain, 0); setTimeout(() => seen.push('g'), 3); true",
        );
        pump::<R>(s, 100);
        check!(s, "seen.join() === '1,2,3,4,5,6,g,7,8'");
        check!(
            s,
            "globalThis.seen = []; let level = 0;
             const step = async () => { seen.push(++level); await null; if (level < 8) setTimeout(step, 0) };
             setTimeout(step, 0); setTimeout(() => seen.push('g'), 3); true",
        );
        pump::<R>(s, 100);
        check!(s, "seen.join() === '1,2,3,4,5,6,g,7,8'");
    });
}

fn check_frame_callbacks_share_their_frames_time<R: Runtime>() {
    with_timers::<R>(|s| {
        check!(
            s,
            "globalThis.frames = [];
             requestAnimationFrame(t => { frames.push(t); requestAnimationFrame(u => frames.push(u)) });
             requestAnimationFrame(t => frames.push(t));
             cancelAnimationFrame(requestAnimationFrame(() => frames.push('cancelled')));
             setTimeout(() => frames.push('timeout'), 20); true",
        );
        pump::<R>(s, 100);
        check!(s, "frames.join() === '16,16,timeout,32'");
        // frame handles are their own: clearing a timer id does not cancel a frame
        check!(
            s,
            "globalThis.f = 0; const h = requestAnimationFrame(() => f++); clearTimeout(h); clearInterval(h); true",
        );
        pump::<R>(s, 100);
        check!(s, "f === 1");
        // a callback that cancels a sibling of its own frame keeps it from running
        check!(
            s,
            "globalThis.r = []; let b; requestAnimationFrame(() => { r.push('A'); cancelAnimationFrame(b) });
             b = requestAnimationFrame(() => r.push('B')); requestAnimationFrame(() => r.push('C')); true",
        );
        pump::<R>(s, 100);
        check!(s, "r.join() === 'A,C'");
    });
}

fn check_timers_install_once<R: Runtime>() {
    realm::<R>().enter(|s| {
        assert_eq!(run_next::<R>(s, |s| s.run_jobs()), Ok(false));
        assert!(s.try_catch(|s| timers::install::<R>(s)).is_ok());
        assert!(s.try_catch(|s| timers::install::<R>(s)).is_err());
        check!(
            s,
            "(() => { const d = Object.getOwnPropertyDescriptor(globalThis, 'setTimeout');
                return d.writable && d.enumerable && d.configurable && !('GosubTimers' in globalThis) })()",
        );
    });
}

#[test]
fn v8_timers_run_by_due_time() {
    check_timers_run_by_due_time::<V8>();
}

#[test]
fn v8_a_timer_gets_its_arguments_and_the_global_as_this() {
    check_a_timer_gets_its_arguments_and_the_global_as_this::<V8>();
}

#[test]
fn v8_a_cleared_timer_never_runs() {
    check_a_cleared_timer_never_runs::<V8>();
}

#[test]
fn v8_timer_ids_grow_and_timeouts_convert_as_webidl_long() {
    check_timer_ids_grow_and_timeouts_convert_as_webidl_long::<V8>();
}

#[test]
fn v8_a_string_handler_runs_as_a_script() {
    check_a_string_handler_runs_as_a_script::<V8>();
}

#[test]
fn v8_a_throwing_timer_callback_is_reported() {
    check_a_throwing_callback_is_reported::<V8>();
}

#[test]
fn v8_an_interval_repeats_until_cleared() {
    check_an_interval_repeats_until_cleared::<V8>();
}

#[test]
fn v8_the_nesting_clamp() {
    check_the_nesting_clamp::<V8>();
}

#[test]
fn v8_the_nesting_clamp_holds_through_the_checkpoint() {
    check_the_nesting_clamp_holds_through_the_checkpoint::<V8>();
}

#[test]
fn v8_frame_callbacks_share_their_frames_time() {
    check_frame_callbacks_share_their_frames_time::<V8>();
}

#[test]
fn v8_timers_install_once() {
    check_timers_install_once::<V8>();
}

/// Set once the timer callback of `check_a_terminated_timer_callback_ends_run_next` runs.
static TIMER_STARTED: AtomicBool = AtomicBool::new(false);

fn timer_started<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    TIMER_STARTED.store(true, Ordering::SeqCst);
    Ok(s.undefined())
}

/// A termination in a callback ends `run_next`, which returns it, and is not reported; the
/// queue is left as after any run: the timeout is gone, an interval goes again, and the
/// nesting level is back to that of no timer task.
fn check_a_terminated_timer_callback_ends_run_next<R: Runtime>() {
    let mut realm = realm::<R>();
    let terminator = realm.terminator();
    let stopper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !TIMER_STARTED.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        terminator.terminate() && TIMER_STARTED.load(Ordering::SeqCst)
    });
    let lines = Rc::new(RefCell::new(Vec::new()));
    realm.enter(|s| {
        if s.try_catch(|s| timers::install::<R>(s)).is_err() {
            panic!("no timers");
        }
        let Ok(console) = s.new_namespace::<ConsoleObject>(ConsoleObject::new(Box::new(Lines(Rc::clone(&lines)))))
        else {
            panic!("no console");
        };
        put::<R>(s, "console", console.into());
        let Ok(function) = s.new_function("started", 0, timer_started::<R>) else {
            panic!("no function");
        };
        put::<R>(s, "started", function.into());
        check!(
            s,
            "globalThis.ticks = 0; setTimeout(() => { started(); for (;;) {} }, 1);
             globalThis.ticker = setInterval(() => ticks++, 1); true",
        );
        let checked = std::cell::Cell::new(false);
        let checkpoint = |s: &mut R::Scope<'_>| {
            checked.set(true);
            s.run_jobs()
        };
        assert_eq!(run_next::<R>(s, checkpoint), Err(Ended::Requested));
        // no checkpoint after a terminated callback
        assert!(!checked.get());
        // the realm runs again in the same call
        check!(s, "true");
    });
    assert!(matches!(stopper.join(), Ok(true)));
    realm.forget_termination();
    realm.enter(|s| {
        // the interval runs, the ended timeout does not run again
        assert_eq!(pump::<R>(s, 3), 3);
        check!(
            s,
            "ticks === 3",
            "clearInterval(ticker), true",
            // a chain set from outside any timer task starts at nesting level 0
            "globalThis.seen = []; let depth = 0;
             const chain = () => { seen.push(++depth); if (depth < 8) setTimeout(chain, 0) };
             setTimeout(chain, 0); setTimeout(() => seen.push('g'), 3); true",
        );
        pump::<R>(s, 100);
        check!(s, "seen.join() === '1,2,3,4,5,6,g,7,8'");
    });
    assert!(lines.borrow().is_empty(), "{:?}", lines.borrow());
}

#[test]
fn v8_a_terminated_timer_callback_ends_run_next() {
    check_a_terminated_timer_callback_ends_run_next::<V8>();
}

/// HTML 8.11: the callbacks of one frame run in one pass, so a timer due at the frame's time
/// runs before or after all of them, never between two.
fn check_a_frame_runs_its_callbacks_in_one_pass<R: Runtime>() {
    with_timers::<R>(|s| {
        check!(
            s,
            "globalThis.r = []; requestAnimationFrame(() => r.push('A'));
             setTimeout(() => r.push('T'), 16); requestAnimationFrame(() => r.push('B')); true",
        );
        pump::<R>(s, 100);
        check!(s, "r.join() === 'A,B,T'");
        // a 0 ms timeout set from a frame callback waits for the frame's other callbacks
        check!(
            s,
            "r = []; requestAnimationFrame(() => { r.push('A'); setTimeout(() => r.push('f'), 0) });
             requestAnimationFrame(() => r.push('B')); true",
        );
        pump::<R>(s, 100);
        check!(s, "r.join() === 'A,B,f'");
    });
}

/// The checkpoint is part of the interval's task: a clear from a promise reaction of its
/// callback keeps it from going again.
fn check_an_interval_cleared_in_its_checkpoint_runs_once<R: Runtime>() {
    with_timers::<R>(|s| {
        check!(
            s,
            "globalThis.runs = 0; const i = setInterval(() => { runs++; Promise.resolve().then(() => clearInterval(i)) }, 1);
             true",
        );
        assert_eq!(pump::<R>(s, 100), 1);
        check!(s, "runs === 1");
    });
}

/// Set once the promise reaction of `check_a_termination_in_the_checkpoint_ends_run_next` runs.
static CHECKPOINT_STARTED: AtomicBool = AtomicBool::new(false);

fn checkpoint_started<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    CHECKPOINT_STARTED.store(true, Ordering::SeqCst);
    Ok(s.undefined())
}

/// A termination in the checkpoint ends `run_next`, which returns it; the realm runs again,
/// an interval goes on, and the nesting level is that of no timer task.
fn check_a_termination_in_the_checkpoint_ends_run_next<R: Runtime>() {
    let mut realm = realm::<R>();
    let terminator = realm.terminator();
    let stopper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !CHECKPOINT_STARTED.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        terminator.terminate() && CHECKPOINT_STARTED.load(Ordering::SeqCst)
    });
    realm.enter(|s| {
        if s.try_catch(|s| timers::install::<R>(s)).is_err() {
            panic!("no timers");
        }
        let Ok(function) = s.new_function("started", 0, checkpoint_started::<R>) else {
            panic!("no function");
        };
        put::<R>(s, "started", function.into());
        check!(
            s,
            "globalThis.ticks = 0; setTimeout(() => Promise.resolve().then(() => { started(); for (;;) {} }), 1);
             globalThis.ticker = setInterval(() => ticks++, 1); true",
        );
        assert_eq!(run_next::<R>(s, |s| s.run_jobs()), Err(Ended::Requested));
        check!(s, "true");
    });
    assert!(matches!(stopper.join(), Ok(true)));
    realm.forget_termination();
    realm.enter(|s| {
        assert_eq!(pump::<R>(s, 3), 3);
        check!(
            s,
            "ticks === 3",
            "clearInterval(ticker), true",
            "globalThis.seen = []; let depth = 0;
             const chain = () => { seen.push(++depth); if (depth < 8) setTimeout(chain, 0) };
             setTimeout(chain, 0); setTimeout(() => seen.push('g'), 3); true",
        );
        pump::<R>(s, 100);
        check!(s, "seen.join() === '1,2,3,4,5,6,g,7,8'");
    });
}

#[test]
fn v8_a_frame_runs_its_callbacks_in_one_pass() {
    check_a_frame_runs_its_callbacks_in_one_pass::<V8>();
}

#[test]
fn v8_an_interval_cleared_in_its_checkpoint_runs_once() {
    check_an_interval_cleared_in_its_checkpoint_runs_once::<V8>();
}

#[test]
fn v8_a_termination_in_the_checkpoint_ends_run_next() {
    check_a_termination_in_the_checkpoint_ends_run_next::<V8>();
}
