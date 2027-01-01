//! The `console` object, bound with `gosub_js_macros`.
//!
//! WebIDL makes `console` a namespace: functions on a plain object, callable detached
//! (`const log = console.log; log("x")`). The host makes it once per realm with
//! `Scope::new_namespace`, which keeps the [`ConsoleObject`] the functions print through.
//! Its prototype is an empty object, as the Console Standard asks (section 1).
//!
//! The spec's `any... data` is printed as text, as `String(value)` gives it, and a console
//! call does not throw for its data: a symbol prints as `Symbol(description)`, and a value
//! whose `toString` throws prints as empty text. The labels (`count`, `time`, ...) are
//! DOMStrings, converted as WebIDL says, so those do throw; a label keeps its lone
//! surrogates, so `'\uD800'` and `'\uFFFD'` are two counters, though both print as U+FFFD.
//! An assertion that holds returns before it looks at its data, as the spec says.
//!
//! `dir` and `table` show their item with its properties: it is walked into an
//! [`Inspected`], under the same rule that a part that throws is empty text. `table`'s
//! `properties` is a `sequence<DOMString>` and throws as WebIDL says.

use std::cell::{Cell, RefCell};
use std::convert::Infallible;
use std::fmt;

use gosub_js::{
    convert, Accessor, Caught, DomString, Ended, JsResult, ObjectClass, Position, Root, Runtime, Scope, Thrown,
    ValueKind, WellKnownSymbol,
};
use gosub_js_macros::{namespace, Trace};

use super::inspect::{date, prefix, MAX_CELL};
use super::{Console, Inspected, LogLevel, Printer, DEPTH, MAX_ENTRIES};

/// The most text one console call passes on, in bytes, [`CUT`] included, each argument
/// counting for one more (the space after it, and an empty argument is not free either).
/// The argument that goes over it is cut and marked, and the ones after it are not looked
/// at: the text of a call does not grow with the number of its arguments.
pub const MAX_CALL_TEXT: usize = 64 * 1024;

/// Ends the text of a call that was cut.
pub const CUT: &str = "... (cut)";

/// The most elements of an array, or entries of a map or set, a cell of `table` shows, as
/// Node's `maxArrayLength: 3` for a cell.
const MAX_CELL_ITEMS: usize = 3;

/// The data of `console`: a [`Console`] printing to the host.
#[derive(Trace)]
pub struct ConsoleObject {
    /// Holds no JS value.
    #[trace(skip)]
    console: RefCell<Console>,
}

impl ConsoleObject {
    #[must_use]
    pub fn new(printer: Box<dyn Printer>) -> Self {
        Self {
            console: RefCell::new(Console::new(Box::new(Bounded(printer)))),
        }
    }

    /// Runs `f` on the console. The arguments are converted before, so no script runs while
    /// it is borrowed; a call that finds it borrowed anyway prints nothing.
    fn with(&self, f: impl FnOnce(&mut Console)) {
        if let Ok(mut console) = self.console.try_borrow_mut() {
            f(&mut console);
        }
    }
}

/// Prints `message` as an error, the way an exception nobody caught is shown ("Uncaught
/// TypeError: ..."): for the bindings the spec tells to "report the exception" and go on (an
/// event listener, a timer callback). Nothing in a realm without a console. Runs no JS.
pub fn report<'s, R: Runtime>(s: &mut R::Scope<'s>, message: &str) {
    if let Some(console) = s.namespace::<ConsoleObject>() {
        console.with(|c| c.error(&[&message], false));
    }
}

/// Where [`report_exception`] hands an exception to the page: true when the page handled it
/// (a listener canceled its `error` event), and nothing is to be printed.
pub type ReportHook<R> =
    for<'s> fn(&mut <R as Runtime>::Scope<'s>, <R as Runtime>::Value<'s>, &str, &Position) -> JsResult<bool>;

/// The realm's [`ReportHook`]. Namespace data, never on the global.
#[derive(Trace)]
pub struct ReportData<R: Runtime> {
    #[trace(skip)]
    hook: Cell<Option<ReportHook<R>>>,
}

pub struct Reporting;

#[namespace(name = "GosubReporting", data = ReportData<R>)]
impl Reporting {}

/// From now on [`report_exception`] hands exceptions to `hook`.
pub fn set_report_hook<'s, R: Runtime>(s: &mut R::Scope<'s>, hook: ReportHook<R>) -> JsResult<()> {
    if s.namespace::<Reporting>().is_none() {
        s.new_namespace::<Reporting>(ReportData { hook: Cell::new(None) })?;
    }
    if let Some(data) = s.namespace::<Reporting>() {
        data.hook.set(Some(hook));
    }
    Ok(())
}

/// HTML 8.1.4.6, "report an exception": `value`, thrown where `position` says and shown as
/// `message`, goes to the page (its `error` event, once a DOM set a [`ReportHook`]), and is
/// printed as [`report`] does unless the page handled it. Only a termination is an error.
pub fn report_exception<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: R::Value<'s>,
    message: &str,
    position: &Position,
) -> Result<(), Ended> {
    if !exception_to_page::<R>(s, value, message, position)? {
        report::<R>(s, message);
    }
    Ok(())
}

/// The page's half of [`report_exception`], for a caller that prints the exception itself:
/// true when the page handled it. What the hook throws is printed.
pub fn exception_to_page<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: R::Value<'s>,
    message: &str,
    position: &Position,
) -> Result<bool, Ended> {
    let Some(hook) = s.namespace::<Reporting>().and_then(|data| data.hook.get()) else {
        return Ok(false);
    };
    match s.try_catch(|s| hook(s, value, message, position)) {
        Ok(handled) => Ok(handled),
        Err(Caught::Terminated(ended)) => Err(ended),
        Err(Caught::Exception { message, .. }) => {
            report::<R>(s, &message);
            Ok(false)
        }
    }
}

/// `value` as %String% gives it, whatever a page made of the global `String`; empty where
/// that throws. Only a termination is passed on.
fn text<'s, R: Runtime>(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<String> {
    // ToString throws on a symbol; the spec's formatter calls %String%, which gives
    // `Symbol(description)` (SymbolDescriptiveString). Read from the symbol, so a page that
    // replaces the global `String` does not change it.
    if let Some(description) = s.symbol_description(value) {
        let description = s
            .as_string(description)
            .map(|description| s.string_text(description))
            .unwrap_or_default();
        return Ok(format!("Symbol({description})"));
    }
    match s.try_catch(|s| s.to_string(value)) {
        Ok(text) => Ok(text),
        Err(Caught::Exception { .. }) => Ok(String::new()),
        Err(Caught::Terminated(_)) => Err(Thrown::pending()),
    }
}

/// Whether `values` starts with a string: the console formats only that (spec section 2.1).
fn first_is_string<'s, R: Runtime>(s: &mut R::Scope<'s>, values: &[R::Value<'s>]) -> bool {
    values.first().is_some_and(|&first| s.kind(first) == ValueKind::String)
}

/// What `f` gives, `None` where it throws. Only a termination is passed on.
fn caught<'s, R: Runtime, T>(
    s: &mut R::Scope<'s>,
    f: impl FnOnce(&mut R::Scope<'s>) -> JsResult<T>,
) -> JsResult<Option<T>> {
    match s.try_catch(f) {
        Ok(value) => Ok(Some(value)),
        Err(Caught::Exception { .. }) => Ok(None),
        Err(Caught::Terminated(_)) => Err(Thrown::pending()),
    }
}

/// The `length` of an array; 0 where reading it throws.
fn length<'s, R: Runtime>(s: &mut R::Scope<'s>, array: R::Object<'s>) -> JsResult<u32> {
    let length = caught::<R, _>(s, |s| s.get(array, "length"))?;
    // an array's length is a u32; `as` saturates anything else
    Ok(length
        .and_then(|length| s.number_value(length))
        .map_or(0, |length| length as u32))
}

/// `value` as `dir` shows it, walked down to [`DEPTH`], at most
/// [`MAX_ENTRIES`] per array or object, and up to [`MAX_CALL_TEXT`] of text in all.
/// Getters run; a proxy is shown as its target, and its traps do not run.
fn inspect<'s, R: Runtime>(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<Inspected> {
    let mut walk = Walk::<R> {
        ancestors: Vec::new(),
        left: MAX_CALL_TEXT,
        table: false,
        columns: None,
    };
    walk.value(s, value, 0)
}

/// `value` as `table` shows it: as [`inspect`], but the rows of an array, and the cells of a
/// row that is an array, are its own enumerable keys, as Node's `console.table` reads them (so
/// a hole is no row and no cell, and a named property is one). A row that is a built-in or a
/// function is read by its keys too. With `columns`, a row (an entry of `value`) is read by
/// those keys: only its own properties of those keys are shown, and the others are not read.
/// A map or set is walked into its entries (see [`Walk::entries`]).
fn inspect_only<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: R::Value<'s>,
    columns: Option<&Columns<'s, R>>,
) -> JsResult<Inspected> {
    let mut walk = Walk::<R> {
        ancestors: Vec::new(),
        left: MAX_CALL_TEXT,
        table: true,
        columns,
    };
    walk.value(s, value, 0)
}

/// `value`, or the target of the proxy it is, followed down to one that is no proxy; `None`
/// for a revoked proxy. No trap runs, as in Node's `util.inspect`.
fn unproxied<'s, R: Runtime>(s: &mut R::Scope<'s>, mut value: R::Value<'s>) -> Option<R::Value<'s>> {
    while let Some(target) = s.as_object(value).and_then(|object| s.proxy_target(object)) {
        // a revoked proxy has a null target
        if s.kind(target) == ValueKind::Null {
            return None;
        }
        value = target;
    }
    Some(value)
}

/// The `name` of `object` as text, as Node writes it: `String(name)`, but empty for
/// undefined and where reading or converting it throws.
fn name_of<'s, R: Runtime>(s: &mut R::Scope<'s>, object: R::Object<'s>) -> JsResult<String> {
    let Some(name) = caught::<R, _>(s, |s| s.get(object, "name"))? else {
        return Ok(String::new());
    };
    if s.kind(name) == ValueKind::Undefined {
        return Ok(String::new());
    }
    Ok(name_text::<R>(s, name)?.unwrap_or_default())
}

/// `String(name)`; `None` where that throws.
fn name_text<'s, R: Runtime>(s: &mut R::Scope<'s>, name: R::Value<'s>) -> JsResult<Option<String>> {
    match s.kind(name) {
        ValueKind::String => Ok(s.as_string(name).map(|name| s.string_text(name))),
        // `String(symbol)` is its description, which `text` writes
        ValueKind::Symbol => text::<R>(s, name).map(Some),
        _ => caught::<R, _>(s, |s| s.to_string(name)),
    }
}

/// The name of the class of `object` as Node's `util.inspect` finds it: up the prototype chain
/// from `object`, the first own `constructor` data property that is a function with a name
/// and whose `prototype` is on the chain of `object` (Node asks `instanceof`, without
/// `Symbol.hasInstance`). `None` when there is none and the prototype of `object` is null.
/// `fallback` when none is found otherwise: the chain is followed at most [`MAX_ENTRIES`]
/// levels, and not past a proxy, whose traps would run.
fn constructor_name<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    object: R::Object<'s>,
    fallback: &str,
) -> JsResult<Option<String>> {
    let mut chain = vec![object];
    let mut ends_in_null = false;
    while let Some(&last) = chain.last() {
        if chain.len() == MAX_ENTRIES || s.proxy_target(last).is_some() {
            break;
        }
        match s.prototype(last) {
            Some(prototype) => chain.push(prototype),
            None => {
                ends_in_null = true;
                break;
            }
        }
    }

    let key: R::Value<'s> = s.string("constructor")?.into();
    for &current in &chain {
        if s.proxy_target(current).is_some() {
            break;
        }
        let name = caught::<R, _>(s, |s| {
            // a getter does not count, as in Node (`Iterator.prototype` has one)
            let Some(constructor) = s.own_value(current, key)?.and_then(|value| s.as_function(value)) else {
                return Ok(None);
            };
            // the name first, as Node reads it: its getter can change the chain, which is
            // looked at as it is after that
            let name = s.get(constructor.into(), "name")?;
            let prototype = s.get(constructor.into(), "prototype")?;
            if !on_chain::<R>(s, object, prototype) {
                return Ok(None);
            }
            Ok(Some(name))
        })?
        .flatten();
        let Some(name) = name else {
            continue;
        };
        // Node skips an empty name, and writes any other as `String(name)`; one whose
        // conversion throws is taken as none
        match name_text::<R>(s, name)? {
            Some(name) if !name.is_empty() => return Ok(Some(name)),
            _ => continue,
        }
    }
    if ends_in_null && chain.len() == 1 {
        return Ok(None);
    }
    Ok(Some(fallback.to_owned()))
}

/// Whether `value` is on the prototype chain of `object` as it is now, followed as far as
/// [`constructor_name`] follows it.
fn on_chain<'s, R: Runtime>(s: &mut R::Scope<'s>, object: R::Object<'s>, value: R::Value<'s>) -> bool {
    let mut current = object;
    for _ in 1..MAX_ENTRIES {
        if s.proxy_target(current).is_some() {
            return false;
        }
        let Some(prototype) = s.prototype(current) else {
            return false;
        };
        if s.strict_equals(prototype.into(), value) {
            return true;
        }
        current = prototype;
    }
    false
}

/// `object[Symbol.toStringTag]` when it is a string and no own enumerable property (Node
/// shows that one as a key); empty otherwise and where reading it throws.
fn tag<'s, R: Runtime>(s: &mut R::Scope<'s>, object: R::Object<'s>) -> JsResult<String> {
    let key = s.symbol(WellKnownSymbol::ToStringTag);
    Ok(caught::<R, _>(s, |s| {
        let tag = s.get_key(object, key)?;
        let Some(tag) = s.as_string(tag).map(|tag| s.string_text(tag)) else {
            return Ok(None);
        };
        if !tag.is_empty() && s.is_own_enumerable(object, key)? {
            return Ok(None);
        }
        Ok(Some(tag))
    })?
    .flatten()
    .unwrap_or_default())
}

/// An object Node does not open, as its class in brackets: `[Foo]`, `[Object [Math]]`,
/// `[Object: null prototype]` (Node's `getCtxStyle`, see [`prefix`]).
fn nested(constructor: Option<&str>, tag: &str, fallback: &str) -> String {
    let mut name = prefix(constructor, tag, fallback, "");
    name.pop();
    if constructor.is_some() {
        name = format!("[{name}]");
    }
    name
}

/// Whether `object` has no own enumerable keys, strings or symbols, as Node's `getKeys` counts
/// them; false where reading them throws.
fn has_no_keys<'s, R: Runtime>(s: &mut R::Scope<'s>, object: R::Object<'s>) -> JsResult<bool> {
    let keys = caught::<R, _>(s, |s| {
        let keys = s.keys(object)?;
        let symbols = s.symbol_keys(object)?;
        Ok((keys, symbols))
    })?;
    let Some((keys, symbols)) = keys else {
        return Ok(false);
    };
    Ok(length::<R>(s, keys)? == 0 && length::<R>(s, symbols)? == 0)
}

/// What Node writes for the own accessor property `key` of `object` in place of its value:
/// `[Getter]`, `[Setter]` or `[Getter/Setter]`; `None` for any other property, and where
/// reading its descriptor throws. No getter runs.
fn accessor<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    object: R::Object<'s>,
    key: R::Value<'s>,
) -> JsResult<Option<&'static str>> {
    let accessor = caught::<R, _>(s, |s| s.own_accessor(object, key))?.flatten();
    Ok(accessor.map(|accessor| match accessor {
        Accessor::Getter => "[Getter]",
        Accessor::Setter => "[Setter]",
        Accessor::Both => "[Getter/Setter]",
    }))
}

/// The columns `table`'s `properties` gives, each key once: as a JS string, the key a row is
/// read by, and as text, which heads its column.
struct Columns<'s, R: Runtime> {
    keys: Vec<R::Value<'s>>,
    texts: Vec<String>,
}

struct Walk<'c, 's, R: Runtime> {
    /// The objects the walk is inside of: one of them again is circular.
    ancestors: Vec<R::Value<'s>>,
    /// The text that may still be taken, in bytes.
    left: usize,
    /// Whether the value is walked for `table`: the rows of an array, and the cells of a row
    /// that is an array, are then its keys, and a cell (depth 2) is written as Node writes one.
    table: bool,
    /// The keys a row is read by, for `table` with `properties`.
    columns: Option<&'c Columns<'s, R>>,
}

impl<'s, R: Runtime> Walk<'_, 's, R> {
    fn value(&mut self, s: &mut R::Scope<'s>, value: R::Value<'s>, depth: usize) -> JsResult<Inspected> {
        // `table` reads its data and rows through a proxy, traps and all, as Node does; a cell
        // is shown as its target, as anything `dir` shows
        let cell = value;
        let value = if self.table && depth <= 1 {
            value
        } else {
            match unproxied::<R>(s, value) {
                Some(value) => value,
                None => return Ok(Inspected::Primitive(self.take("<Revoked Proxy>".to_owned()))),
            }
        };
        if self.table && depth == 2 && s.kind(value) == ValueKind::Object {
            if let Some(shallow) = self.shallow(s, cell, value)? {
                return Ok(shallow);
            }
        }
        let object = matches!(s.kind(value), ValueKind::Object | ValueKind::Function);
        if object && depth == 1 && self.columns.is_some() {
            return self.row(s, value, depth);
        }
        match s.kind(value) {
            ValueKind::String => {
                let text = match s.as_string(value) {
                    Some(string) => s.string_text(string),
                    None => String::new(),
                };
                Ok(Inspected::String(self.take(text)))
            }
            // a row of `table` is read by its keys, a function's too, as Node does
            ValueKind::Function if self.table && depth == 1 => self.object(s, value, depth),
            ValueKind::Function => self.function(s, value),
            ValueKind::Object => self.object(s, value, depth),
            // `String(-0)` is "0"; Node shows the sign
            ValueKind::Number if s.number_value(value).is_some_and(|n| n == 0.0 && n.is_sign_negative()) => {
                Ok(Inspected::Primitive(self.take("-0".to_owned())))
            }
            ValueKind::BigInt => {
                let mut text = text::<R>(s, value)?;
                text.push('n');
                Ok(Inspected::Primitive(self.take(text)))
            }
            _ => {
                let text = text::<R>(s, value)?;
                Ok(Inspected::Primitive(self.take(text)))
            }
        }
    }

    /// A function by its name, a class as Node shows it: `[class K extends B]`, where `B` is
    /// the name of the prototype of `K`. A class is anonymous unless its own `name` is truthy,
    /// as in Node.
    fn function(&mut self, s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<Inspected> {
        let Some(function) = s.as_function(value) else {
            return Ok(Inspected::Function(String::new()));
        };
        if !s.is_class_constructor(function) {
            let name = name_of::<R>(s, function.into())?;
            return Ok(Inspected::Function(self.take(name)));
        }
        let key: R::Value<'s> = s.string("name")?.into();
        let name = caught::<R, _>(s, |s| {
            if !s.has_own_key(function.into(), key)? {
                return Ok(None);
            }
            s.get(function.into(), "name").map(Some)
        })?
        .flatten();
        let name = match name {
            Some(name) if s.to_boolean(name) => name_text::<R>(s, name)?.unwrap_or_default(),
            _ => String::new(),
        };
        let name = self.take(name);
        let extends = match s.prototype(function.into()) {
            Some(parent) => Some(name_of::<R>(s, parent)?).filter(|extends| !extends.is_empty()),
            None => None,
        };
        Ok(Inspected::Class(name, extends.map(|extends| self.take(extends))))
    }

    fn object(&mut self, s: &mut R::Scope<'s>, value: R::Value<'s>, depth: usize) -> JsResult<Inspected> {
        let Some(object) = s.as_object(value) else {
            return Ok(Inspected::Primitive(String::new()));
        };
        let class = s.class(object);
        let array = match class {
            ObjectClass::Array => true,
            // the data of `table` that is a map or set is a row per entry, as Node shows it
            ObjectClass::Map { .. } | ObjectClass::Set { .. } if self.table && depth == 0 => {
                return self.entries(s, object, class, 2, MAX_ENTRIES);
            }
            // a row of `table` is read by its keys, whatever built-in it is, as Node does
            _ if self.table && depth == 1 => false,
            ObjectClass::Ordinary => false,
            // in a cell Node shows a map's or set's entries
            ObjectClass::Map { .. } | ObjectClass::Set { .. } if self.table => {
                return self.collection_entries(s, object, class, depth);
            }
            ObjectClass::Map { .. } | ObjectClass::Set { .. } | ObjectClass::Promise => {
                return self.collection(s, object, class);
            }
            class => return self.built_in(s, object, class, depth),
        };
        if self.ancestors.iter().any(|&ancestor| s.strict_equals(ancestor, value)) {
            return Ok(Inspected::Circular);
        }

        // Node leaves the prefix out for a plain object or array without a tag
        let fallback = if array { "Array" } else { "Object" };
        // `table` shows no prefix for its data or a row, so their class is not looked up: the
        // tag's getter or a proxy's `get` trap does not run where Node does not run it
        let (constructor, tag) = if self.table && depth <= 1 {
            (Some(fallback.to_owned()), String::new())
        } else {
            (constructor_name::<R>(s, object, fallback)?, tag::<R>(s, object)?)
        };
        let plain = tag.is_empty() && constructor.as_deref() == Some(fallback);
        // `table` reads an array that is its data or a row by its keys, so not its length
        let elements = array && !(self.table && depth <= 1);
        let len = if elements { length::<R>(s, object)? } else { 0 };
        // below the depth Node still writes an empty one, `{}`, `[]`, `Foo {}`: one with no
        // keys and, for an array, no length
        if depth > DEPTH && (len > 0 || !has_no_keys::<R>(s, object)?) {
            // `[Foo]`, `[Object [Math]]`, `[Object: null prototype]`, `[Array: null prototype]`
            let name = nested(constructor.as_deref(), &tag, fallback);
            return Ok(Inspected::Nested(self.take(name)));
        }
        let size = if elements { format!("({len})") } else { String::new() };
        let prefix = (!plain).then(|| prefix(constructor.as_deref(), &tag, fallback, &size));
        let prefix = prefix.map(|prefix| self.take(prefix));

        self.ancestors.push(value);
        let inspected = if elements {
            self.elements(s, object, len, depth)
        } else {
            self.properties(s, object, depth, None)
        };
        self.ancestors.pop();
        let inspected = inspected?;
        Ok(match prefix {
            Some(prefix) => Inspected::Prefixed(prefix, Box::new(inspected)),
            None => inspected,
        })
    }

    /// A map or set by its size, a promise, with their class as Node writes it: `Map(1) {}`,
    /// `M(1) [Map] {}` for a subclass. Their entries are not shown.
    fn collection(&mut self, s: &mut R::Scope<'s>, object: R::Object<'s>, class: ObjectClass) -> JsResult<Inspected> {
        let fallback = match class {
            ObjectClass::Map { .. } => "Map",
            ObjectClass::Set { .. } => "Set",
            _ => "Promise",
        };
        let constructor = constructor_name::<R>(s, object, fallback)?;
        let tag = tag::<R>(s, object)?;
        // the size after the lookups, which can run page code, as in `collection_entries`
        let size = match s.class(object) {
            ObjectClass::Map { size } | ObjectClass::Set { size } => format!("({size})"),
            _ => String::new(),
        };
        let text = format!("{}{{}}", prefix(constructor.as_deref(), &tag, fallback, &size));
        Ok(Inspected::Primitive(self.take(text)))
    }

    /// A map or set in a cell of `table`, or inside one, as Node writes it there:
    /// `Map(1) { 1 => 2, p: 3 }`, its first [`MAX_CELL_ITEMS`] entries, then its own
    /// properties; below the cell by its class, `[Map]`, unless it is empty and has no keys.
    fn collection_entries(
        &mut self,
        s: &mut R::Scope<'s>,
        object: R::Object<'s>,
        class: ObjectClass,
        depth: usize,
    ) -> JsResult<Inspected> {
        let fallback = match class {
            ObjectClass::Map { .. } => "Map",
            ObjectClass::Set { .. } => "Set",
            _ => return self.collection(s, object, class),
        };
        let value: R::Value<'s> = object.into();
        if self.ancestors.iter().any(|&ancestor| s.strict_equals(ancestor, value)) {
            return Ok(Inspected::Circular);
        }
        let constructor = constructor_name::<R>(s, object, fallback)?;
        let tag = tag::<R>(s, object)?;
        // the constructor or tag lookup can run page code that changes the collection: its size
        // is read after them, as Node reads it
        let class = s.class(object);
        let size = match class {
            ObjectClass::Map { size } | ObjectClass::Set { size } => size,
            _ => 0,
        };
        let prefix = prefix(constructor.as_deref(), &tag, fallback, &format!("({size})"));
        if depth > DEPTH {
            // Node writes an empty one without keys before it looks at the depth
            if size == 0 && has_no_keys::<R>(s, object)? {
                return Ok(Inspected::Primitive(self.take(format!("{prefix}{{}}"))));
            }
            let name = nested(constructor.as_deref(), &tag, fallback);
            return Ok(Inspected::Nested(self.take(name)));
        }
        let prefix = self.take(prefix);
        self.ancestors.push(value);
        // its own properties after the entries; a cell with more than 2 is written `[Map]` (see
        // `Walk::shallow`) unless a proxy hides them from the count
        let walked = match self.entries(s, object, class, depth + 1, MAX_CELL_ITEMS) {
            Ok(entries) => self
                .properties(s, object, depth, None)
                .map(|properties| (entries, properties)),
            Err(thrown) => Err(thrown),
        };
        self.ancestors.pop();
        let (entries, properties) = walked?;
        let properties = match properties {
            Inspected::Object(properties, _) => properties,
            _ => Vec::new(),
        };
        let entries = match entries {
            Inspected::Map(pairs, more, _) => Inspected::Map(pairs, more, properties),
            Inspected::Set(values, more, _) => Inspected::Set(values, more, properties),
            entries => entries,
        };
        Ok(Inspected::Prefixed(prefix, Box::new(entries)))
    }

    /// A cell of `table` with more than 2 keys, which Node writes by its class only: `[Object]`,
    /// `[Foo]`, `[Map]`. `None` for any other cell. `cell` is the cell as the row holds it, and
    /// its keys are counted through a proxy, traps and all, as Node counts them; where that
    /// throws, those of `value`, the target, are. Arrays, regular expressions, boxed strings
    /// (whose keys are their characters) and the other built-ins are not counted.
    fn shallow(
        &mut self,
        s: &mut R::Scope<'s>,
        cell: R::Value<'s>,
        value: R::Value<'s>,
    ) -> JsResult<Option<Inspected>> {
        let (Some(object), Some(counted)) = (s.as_object(value), s.as_object(cell)) else {
            return Ok(None);
        };
        let class = s.class(object);
        let fallback = match class {
            ObjectClass::Ordinary => "Object",
            ObjectClass::Map { .. } => "Map",
            ObjectClass::Set { .. } => "Set",
            ObjectClass::Promise => "Promise",
            ObjectClass::Error => "Error",
            ObjectClass::Date(_) => "Date",
            ObjectClass::Boxed(ValueKind::Number) => "Number",
            ObjectClass::Boxed(ValueKind::Boolean) => "Boolean",
            ObjectClass::Boxed(ValueKind::BigInt) => "BigInt",
            ObjectClass::Boxed(ValueKind::Symbol) => "Symbol",
            _ => return Ok(None),
        };
        let keys = match caught::<R, _>(s, |s| s.keys(counted))? {
            Some(keys) => keys,
            None => match caught::<R, _>(s, |s| s.keys(object))? {
                Some(keys) => keys,
                None => return Ok(None),
            },
        };
        if length::<R>(s, keys)? <= 2 {
            return Ok(None);
        }
        let constructor = constructor_name::<R>(s, object, fallback)?;
        let tag = tag::<R>(s, object)?;
        let name = nested(constructor.as_deref(), &tag, fallback);
        Ok(Some(Inspected::Nested(self.take(name))))
    }

    /// The entries of a map or set: the first `max`, read without running the page's
    /// `entries` or `Symbol.iterator`, a key and a value each at `depth`. For the data of
    /// `table`, a row each.
    fn entries(
        &mut self,
        s: &mut R::Scope<'s>,
        object: R::Object<'s>,
        class: ObjectClass,
        depth: usize,
        max: usize,
    ) -> JsResult<Inspected> {
        let (size, map) = match class {
            ObjectClass::Map { size } => (size, true),
            ObjectClass::Set { size } => (size, false),
            _ => return Ok(Inspected::Object(Vec::new(), 0)),
        };
        let mut pairs = Vec::new();
        let mut values = Vec::new();
        for (key, value) in s.entries(object, max)? {
            if self.left == 0 {
                break;
            }
            if map {
                // the ", " before it and the " => " after the key
                self.left = self.left.saturating_sub(6);
                let key = self.value(s, key, depth)?;
                pairs.push((key, self.value(s, value, depth)?));
            } else {
                // the ", " before it
                self.left = self.left.saturating_sub(2);
                values.push(self.value(s, value, depth)?);
            }
        }
        Ok(if map {
            let more = size.saturating_sub(pairs.len());
            Inspected::Map(pairs, more, Vec::new())
        } else {
            let more = size.saturating_sub(values.len());
            Inspected::Set(values, more, Vec::new())
        })
    }

    /// A built-in that is no plain object, array or collection, as Node shows it: an error by
    /// its stack and its own enumerable properties, a date in ISO form, a boxed primitive as
    /// `[Number: 5]`, anything else by its text.
    fn built_in(
        &mut self,
        s: &mut R::Scope<'s>,
        object: R::Object<'s>,
        class: ObjectClass,
        depth: usize,
    ) -> JsResult<Inspected> {
        let text = match class {
            ObjectClass::Error => {
                // before the stack is read: its getter runs once, as in Node
                let value: R::Value<'s> = object.into();
                if self.ancestors.iter().any(|&ancestor| s.strict_equals(ancestor, value)) {
                    return Ok(Inspected::Circular);
                }
                let stack = caught::<R, _>(s, |s| {
                    let stack = s.get(object, "stack")?;
                    Ok(s.as_string(stack).map(|stack| s.string_text(stack)))
                })?
                .flatten();
                let stack = match stack {
                    Some(stack) => stack,
                    None => text::<R>(s, object.into())?,
                };
                return self.error(s, object, stack, depth);
            }
            ObjectClass::Date(time) => date(time),
            ObjectClass::Boxed(kind) => {
                // read from the slot, as Node does: the page's `valueOf` does not run
                let primitive = match caught::<R, _>(s, |s| s.boxed_primitive(object))?.flatten() {
                    Some(primitive) => self.value(s, primitive, depth)?.to_string(),
                    None => String::new(),
                };
                let name = match kind {
                    ValueKind::Number => "Number",
                    ValueKind::String => "String",
                    ValueKind::Boolean => "Boolean",
                    ValueKind::BigInt => "BigInt",
                    _ => "Symbol",
                };
                format!("[{name}: {primitive}]")
            }
            _ => text::<R>(s, object.into())?,
        };
        Ok(Inspected::Primitive(self.take(text)))
    }

    /// An error by its stack, then its own enumerable properties as an object, as Node shows
    /// it: `Error: m\n    at ... { code: 'E' }`. A `stack` property is left out, and a `name` or
    /// `message` property unless it is a string the stack does not hold.
    fn error(
        &mut self,
        s: &mut R::Scope<'s>,
        object: R::Object<'s>,
        stack: String,
        depth: usize,
    ) -> JsResult<Inspected> {
        if depth > DEPTH {
            return Ok(Inspected::Primitive(self.take(stack)));
        }
        let stack = self.take(stack);
        // the space after it
        self.left = self.left.saturating_sub(1);
        let value: R::Value<'s> = object.into();
        self.ancestors.push(value);
        let properties = self.properties(s, object, depth, Some(&stack));
        self.ancestors.pop();
        let Inspected::Object(entries, more) = properties? else {
            return Ok(Inspected::Primitive(stack));
        };
        if entries.is_empty() && more == 0 {
            return Ok(Inspected::Primitive(stack));
        }
        Ok(Inspected::Prefixed(
            stack + " ",
            Box::new(Inspected::Object(entries, more)),
        ))
    }

    fn elements(&mut self, s: &mut R::Scope<'s>, array: R::Object<'s>, len: u32, depth: usize) -> JsResult<Inspected> {
        let cell = self.table && depth >= 2;
        let max = if cell { MAX_CELL_ITEMS } else { MAX_ENTRIES };
        let mut items = Vec::new();
        for index in 0..len {
            if items.len() == max || self.left == 0 {
                break;
            }
            // the ", " before it
            self.left = self.left.saturating_sub(2);
            // in a cell Node shows an accessor, and does not run it
            let accessor = if cell {
                let key: R::Value<'s> = s.string(&index.to_string())?.into();
                accessor::<R>(s, array, key)?
            } else {
                None
            };
            if let Some(accessor) = accessor {
                items.push(Inspected::Primitive(self.take(accessor.to_owned())));
                continue;
            }
            let item = match caught::<R, _>(s, |s| s.get_index(array, index))? {
                Some(item) => self.value(s, item, depth + 1)?,
                None => Inspected::Primitive(String::new()),
            };
            items.push(item);
        }
        let more = (len as usize).saturating_sub(items.len());
        Ok(Inspected::Array(items, more))
    }

    /// A row of `table` with `properties`, any object or function, read by column as Node
    /// reads it: for each column that is an own property of the row (enumerable or not, an
    /// index or not), its value.
    fn row(&mut self, s: &mut R::Scope<'s>, value: R::Value<'s>, depth: usize) -> JsResult<Inspected> {
        let (Some(row), Some(columns)) = (s.as_object(value), self.columns) else {
            return Ok(Inspected::Object(Vec::new(), 0));
        };
        if self.ancestors.iter().any(|&ancestor| s.strict_equals(ancestor, value)) {
            return Ok(Inspected::Circular);
        }
        self.ancestors.push(value);
        let cells = self.cells(s, row, columns, depth);
        self.ancestors.pop();
        cells
    }

    fn cells(
        &mut self,
        s: &mut R::Scope<'s>,
        row: R::Object<'s>,
        columns: &Columns<'s, R>,
        depth: usize,
    ) -> JsResult<Inspected> {
        let mut entries = Vec::new();
        for (position, &key) in columns.keys.iter().enumerate() {
            // a cell is keyed by its column's position (see `Inspected::table_by_position`)
            let position = position.to_string();
            // the key, the ", " before it and the ": " after it
            let len = position.len() + 4;
            if len > self.left {
                self.left = 0;
                break;
            }
            if caught::<R, _>(s, |s| s.has_own_key(row, key))? != Some(true) {
                continue;
            }
            self.left -= len;
            let value = match caught::<R, _>(s, |s| s.get_key(row, key))? {
                Some(value) => self.value(s, value, depth + 1)?,
                None => Inspected::Primitive(String::new()),
            };
            entries.push((position, value));
        }
        Ok(Inspected::Object(entries, 0))
    }

    /// The own enumerable properties of `object`. For an error, `stack` is its stack: a `stack`
    /// property is left out without being read again, as Node does, and a `name` or `message`
    /// property unless it is a string the stack does not hold. One left out does not count
    /// against [`MAX_ENTRIES`] or the text.
    fn properties(
        &mut self,
        s: &mut R::Scope<'s>,
        object: R::Object<'s>,
        depth: usize,
        stack: Option<&str>,
    ) -> JsResult<Inspected> {
        let Some(keys) = caught::<R, _>(s, |s| s.keys(object))? else {
            return Ok(Inspected::Object(Vec::new(), 0));
        };
        let len = length::<R>(s, keys)?;
        // an error's keys that are left out, wherever they are among its keys, so that they
        // do not count as cut; its `name` and `message` with their values
        let tested = match stack {
            Some(stack) => error_keys::<R>(s, object, stack)?,
            None => Vec::new(),
        };
        let mut entries = Vec::new();
        let mut left_out = tested.iter().filter(|(_, value)| value.is_none()).count();
        let mut reached = Vec::new();
        for index in 0..len {
            if entries.len() == MAX_ENTRIES || self.left == 0 {
                break;
            }
            // a key of `Object.keys` is a string: this does not throw
            let key = caught::<R, _>(s, |s| {
                let key = s.get_index(keys, index)?;
                s.to_string(key)
            })?
            .unwrap_or_default();
            let mut tested = tested.iter().find(|(name, _)| *name == key).map(|&(_, value)| value);
            if matches!(tested, Some(None)) {
                continue;
            }
            // Node shows `name` and `message` as they are once both are tested: a getter of
            // the other can have changed or deleted one. A getter is not run again.
            if tested.is_some() {
                reached.push(key.clone());
                if caught::<R, _>(s, |s| s.has_own(object, &key))? != Some(true) {
                    left_out += 1;
                    continue;
                }
                let name: R::Value<'s> = s.string(&key)?.into();
                if accessor::<R>(s, object, name)?.is_none() {
                    tested = None;
                }
            }
            // a row of `table` is read at a key only while the key is still its own, as Node
            // does: a getter read before it can have deleted it
            let own = !(self.table && depth == 1) || caught::<R, _>(s, |s| s.has_own(object, &key))?.unwrap_or(false);
            // in a cell Node shows an accessor, and does not run it
            let accessor = if self.table && depth >= 2 {
                let name: R::Value<'s> = s.string(&key)?.into();
                accessor::<R>(s, object, name)?
            } else {
                None
            };
            let value = match tested {
                Some(value) => value,
                None if own && accessor.is_none() => caught::<R, _>(s, |s| s.get(object, &key))?,
                None => None,
            };
            // the ", " before it and the ": " after the key
            self.left = self.left.saturating_sub(4);
            let key = self.take(key);
            let value = match (accessor, value) {
                (Some(accessor), _) => Inspected::Primitive(self.take(accessor.to_owned())),
                (None, Some(value)) => self.value(s, value, depth + 1)?,
                (None, None) => Inspected::Primitive(String::new()),
            };
            entries.push((key, value));
        }
        // one past the last entry shown that is gone by now is not cut either
        for (name, value) in &tested {
            if value.is_some()
                && !reached.iter().any(|key| key == name)
                && caught::<R, _>(s, |s| s.has_own(object, name))? != Some(true)
            {
                left_out += 1;
            }
        }
        let more = (len as usize).saturating_sub(entries.len() + left_out);
        Ok(Inspected::Object(entries, more))
    }

    /// `text`, cut and marked where it is longer than what is left.
    fn take(&mut self, mut text: String) -> String {
        if text.len() > self.left {
            truncate(&mut text, self.left);
            text.push_str(CUT);
            self.left = 0;
        } else {
            self.left -= text.len();
        }
        text
    }
}

/// A key of an error with the value it is shown with, or `None` where it is left out.
type ErrorKey<'s, R> = (&'static str, Option<<R as Runtime>::Value<'s>>);

/// The own enumerable `stack`, `name` and `message` of an error whose stack is `stack`, each
/// with the value it is shown with, or `None` where it is left out: `stack` always, its
/// getter does not run again, as in Node; `name` and `message` unless they are a string the
/// stack does not hold. Those two are read first, an accessor's too, as Node reads them; a
/// data property is read again where it is shown.
fn error_keys<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    object: R::Object<'s>,
    stack: &str,
) -> JsResult<Vec<ErrorKey<'s, R>>> {
    // which are its keys before any is read: a getter of one can add another
    let mut own = Vec::new();
    for name in ["stack", "name", "message"] {
        let key: R::Value<'s> = s.string(name)?.into();
        if caught::<R, _>(s, |s| s.is_own_enumerable(object, key))? == Some(true) {
            own.push(name);
        }
    }
    let mut keys = Vec::new();
    for name in own {
        let value = match name {
            "stack" => None,
            _ => caught::<R, _>(s, |s| s.get(object, name))?,
        };
        let shown = value
            .and_then(|value| s.as_string(value))
            .is_some_and(|text| !stack.contains(s.string_text(text).as_str()));
        keys.push((name, if shown { value } else { None }));
    }
    Ok(keys)
}

/// The `properties` of `console.table`, an `optional sequence<DOMString>`: `None` when
/// undefined, else read through the iterator protocol, which throws a `TypeError` for a value
/// that is not iterable. Each element is converted as a DOMString, which throws for a symbol;
/// only the first [`MAX_ENTRIES`] are kept, the columns a table shows.
fn columns<'s, R: Runtime>(s: &mut R::Scope<'s>, properties: R::Value<'s>) -> JsResult<Option<Columns<'s, R>>> {
    if s.kind(properties) == ValueKind::Undefined {
        return Ok(None);
    }
    // each element is read in a scope of its own, so a key is rooted to outlive it
    let mut keys: Vec<Root<R>> = Vec::new();
    let mut texts = Vec::new();
    let mut read = 0;
    convert::sequence::<R>(s, properties, "console.table: argument 2", |s, value| {
        read += 1;
        if read > MAX_ENTRIES {
            // converted, as that can throw, but not copied out: a string needs no converting
            if s.as_string(value).is_none() {
                s.to_string(value)?;
            }
            return Ok(());
        }
        // a row is read by the whole key, lone surrogates included
        let (key, mut text) = match s.as_string(value) {
            Some(_) => (value, s.to_string(value)?),
            None => {
                let units = s.to_dom_string(value)?;
                let key = s.dom_string(&units)?.into();
                (key, units.to_string_lossy().into_owned())
            }
        };
        // the same key twice is one column, as in Node
        for seen in &keys {
            if s.rooted(seen).is_some_and(|seen| s.strict_equals(seen, key)) {
                return Ok(());
            }
        }
        // the text only heads the column, so it is held as long as a header cell shows it, and
        // one character more for the cut mark
        if let Some((end, _)) = text.char_indices().nth(MAX_CELL + 1) {
            text.truncate(end);
        }
        text.shrink_to_fit();
        keys.push(s.root(key));
        texts.push(text);
        Ok(())
    })?;
    let mut columns = Columns {
        keys: Vec::new(),
        texts: Vec::new(),
    };
    for (key, text) in keys.iter().zip(texts) {
        // a root this scope made is of its realm
        if let Some(key) = s.rooted(key) {
            columns.keys.push(key);
            columns.texts.push(text);
        }
    }
    Ok(Some(columns))
}

/// The text of `values`, up to [`MAX_CALL_TEXT`] in all.
fn texts<'s, R: Runtime>(s: &mut R::Scope<'s>, values: &[R::Value<'s>]) -> JsResult<Vec<String>> {
    bounded(values, |&value| text::<R>(s, value))
}

/// The text `text` gives for `items`, up to [`MAX_CALL_TEXT`] in all. It is not asked for
/// the items after the one that goes over.
fn bounded<T, E>(items: &[T], mut text: impl FnMut(&T) -> Result<String, E>) -> Result<Vec<String>, E> {
    let mut texts: Vec<String> = Vec::new();
    let mut left = MAX_CALL_TEXT;

    for item in items {
        if left == 0 {
            mark_cut(&mut texts);
            break;
        }

        let mut text = text(item)?;
        if text.len() > left {
            truncate(&mut text, left);
            text.shrink_to_fit();
            texts.push(text);
            mark_cut(&mut texts);
            break;
        }
        left = (left - text.len()).saturating_sub(1);
        texts.push(text);
    }

    Ok(texts)
}

/// Cuts `text` to at most `len` bytes, on a character boundary.
fn truncate(text: &mut String, len: usize) {
    let mut end = len.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

/// Cuts `text` to at most `len` bytes, on a character boundary and in front of a [`CUT`] the
/// cut would split: formatting can move the mark of a cut argument to where this cut falls.
fn truncate_before_mark(text: &mut String, len: usize) {
    let from = (len + 1).saturating_sub(CUT.len());
    let to = (len + CUT.len() - 1).min(text.len());
    let len = text
        .as_bytes()
        .get(from..to)
        .and_then(|bytes| bytes.windows(CUT.len()).position(|w| w == CUT.as_bytes()))
        .map_or(len, |at| from + at);
    truncate(text, len);
}

/// Ends `texts` with [`CUT`], taking text off the end so that, joined with spaces, they
/// stay within [`MAX_CALL_TEXT`].
fn mark_cut(texts: &mut Vec<String>) {
    let mut len = texts.iter().map(|text| text.len() + 1).sum::<usize>().saturating_sub(1);
    while let Some(last) = texts.last_mut() {
        let over = (len + CUT.len()).saturating_sub(MAX_CALL_TEXT);
        if over <= last.len() {
            truncate_before_mark(last, last.len() - over);
            last.push_str(CUT);
            return;
        }
        len = len.saturating_sub(last.len() + 1);
        texts.pop();
    }
    texts.push(CUT.to_owned());
}

/// `label` cut to [`MAX_CALL_TEXT`] and marked, as the data of a call is: the console keeps
/// labels as keys, and a page should not make it keep text of any size. Labels that differ
/// only after that are the same label. A lone surrogate counts as the U+FFFD it prints as.
fn label(label: DomString) -> DomString {
    let keep = MAX_CALL_TEXT - CUT.len();
    if let Some(text) = label.as_str() {
        if text.len() <= MAX_CALL_TEXT {
            return label;
        }
        let mut end = keep;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let mut cut = String::with_capacity(end + CUT.len());
        cut.push_str(&text[..end]);
        cut.push_str(CUT);
        return cut.into();
    }

    let mut units = label.to_utf16();
    let (mut len, mut end) = (0, 0);
    for c in char::decode_utf16(units.iter().copied()) {
        // a lone surrogate prints as U+FFFD: three bytes, one unit
        let (bytes, n) = c.map_or((3, 1), |c| (c.len_utf8(), c.len_utf16()));
        len += bytes;
        if len > MAX_CALL_TEXT {
            break;
        }
        if len <= keep {
            end += n;
        }
    }
    if len <= MAX_CALL_TEXT {
        return label;
    }
    units.truncate(end);
    units.extend(CUT.encode_utf16());
    DomString::from_utf16(&units)
}

fn displays(data: &[String]) -> Vec<&dyn fmt::Display> {
    data.iter().map(|text| text as &dyn fmt::Display).collect()
}

/// The host's printer, given at most [`MAX_CALL_TEXT`] per print. The data is bounded
/// before it is converted; this bounds what [`Console`] puts around it, a label above all.
struct Bounded(Box<dyn Printer>);

impl Printer for Bounded {
    fn print(&mut self, log_level: LogLevel, args: &[&dyn fmt::Display], options: &[&str]) {
        let len = args
            .iter()
            .map(|arg| text_len(arg) + 1)
            .sum::<usize>()
            .saturating_sub(1);
        if len <= MAX_CALL_TEXT {
            self.0.print(log_level, args, options);
            return;
        }
        let Ok(texts) = bounded(args, |arg| Ok::<_, Infallible>(arg.to_string()));
        self.0.print(log_level, &displays(&texts), options);
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    fn end_group(&mut self) {
        self.0.end_group();
    }
}

/// The length of `value` as text, in bytes, without making the text.
fn text_len(value: &dyn fmt::Display) -> usize {
    struct Len(usize);

    impl fmt::Write for Len {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.0 += s.len();
            Ok(())
        }
    }

    let mut len = Len(0);
    let _ = fmt::write(&mut len, format_args!("{value}"));
    len.0
}

#[namespace(name = "console", empty_prototype)]
impl ConsoleObject {
    #[operation]
    fn assert<'s, R: Runtime>(
        &self,
        s: &mut R::Scope<'s>,
        #[optional(default = false)] condition: bool,
        #[variadic] data: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        if condition {
            return Ok(());
        }
        let first_is_string = first_is_string::<R>(s, &data);
        let data = texts::<R>(s, &data)?;
        self.with(|c| c.assert(condition, &displays(&data), first_is_string));
        Ok(())
    }

    #[operation]
    fn clear(&self) {
        self.with(Console::clear);
    }

    #[operation]
    fn debug<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, #[variadic] data: Vec<R::Value<'s>>) -> JsResult<()> {
        let first_is_string = first_is_string::<R>(s, &data);
        let data = texts::<R>(s, &data)?;
        self.with(|c| c.debug(&displays(&data), first_is_string));
        Ok(())
    }

    #[operation]
    fn error<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, #[variadic] data: Vec<R::Value<'s>>) -> JsResult<()> {
        let first_is_string = first_is_string::<R>(s, &data);
        let data = texts::<R>(s, &data)?;
        self.with(|c| c.error(&displays(&data), first_is_string));
        Ok(())
    }

    #[operation]
    fn info<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, #[variadic] data: Vec<R::Value<'s>>) -> JsResult<()> {
        let first_is_string = first_is_string::<R>(s, &data);
        let data = texts::<R>(s, &data)?;
        self.with(|c| c.info(&displays(&data), first_is_string));
        Ok(())
    }

    #[operation]
    fn log<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, #[variadic] data: Vec<R::Value<'s>>) -> JsResult<()> {
        let first_is_string = first_is_string::<R>(s, &data);
        let data = texts::<R>(s, &data)?;
        self.with(|c| c.log(&displays(&data), first_is_string));
        Ok(())
    }

    // `optional any tabularData, optional sequence<DOMString> properties`, taken as a
    // variadic: `#[optional]` would make an undefined that was passed `None`, and that
    // prints. `properties` is converted first, as WebIDL converts the arguments before the
    // call, so one that throws prints nothing.
    #[operation]
    fn table<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, #[variadic] data: Vec<R::Value<'s>>) -> JsResult<()> {
        let properties = match data.get(1) {
            Some(&properties) => columns::<R>(s, properties)?,
            None => None,
        };
        let Some(&tabular_data) = data.first() else {
            return Ok(());
        };
        let class = match s.as_object(tabular_data) {
            Some(object) if s.kind(tabular_data) == ValueKind::Object => Some(s.class(object)),
            _ => None,
        };
        let entries = matches!(class, Some(ObjectClass::Map { .. } | ObjectClass::Set { .. }));
        if !entries && !matches!(class, Some(ObjectClass::Ordinary | ObjectClass::Array)) {
            // no table, so it is logged as `log` would (spec section 1.1.7)
            let first_is_string = first_is_string::<R>(s, &[tabular_data]);
            let data = texts::<R>(s, &[tabular_data])?;
            self.with(|c| c.log(&displays(&data), first_is_string));
            return Ok(());
        }
        // a map or set is a row per entry, whatever `properties` names, as in Node
        let properties = properties.filter(|_| !entries);
        let tabular_data = inspect_only::<R>(s, tabular_data, properties.as_ref())?;
        self.with(|c| match properties {
            Some(columns) => c.table_by_position(&tabular_data, &columns.texts),
            None => c.table(&tabular_data, None),
        });
        Ok(())
    }

    #[operation]
    fn trace<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, #[variadic] data: Vec<R::Value<'s>>) -> JsResult<()> {
        let first_is_string = first_is_string::<R>(s, &data);
        let data = texts::<R>(s, &data)?;
        self.with(|c| c.trace(&displays(&data), first_is_string));
        Ok(())
    }

    #[operation]
    fn warn<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, #[variadic] data: Vec<R::Value<'s>>) -> JsResult<()> {
        let first_is_string = first_is_string::<R>(s, &data);
        let data = texts::<R>(s, &data)?;
        self.with(|c| c.warn(&displays(&data), first_is_string));
        Ok(())
    }

    // `optional any item`, a variadic as in `table`; `options` is not taken: the console
    // ignores it
    #[operation]
    fn dir<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, #[variadic] data: Vec<R::Value<'s>>) -> JsResult<()> {
        if let Some(&item) = data.first() {
            let item = inspect::<R>(s, item)?;
            self.with(|c| c.dir(&item, &[]));
        }
        Ok(())
    }

    #[operation]
    fn dirxml<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, #[variadic] data: Vec<R::Value<'s>>) -> JsResult<()> {
        let data = texts::<R>(s, &data)?;
        self.with(|c| c.dirxml(&displays(&data)));
        Ok(())
    }

    #[operation]
    fn count(&self, #[optional(default = DomString::from("default"))] label: DomString) {
        let label = self::label(label);
        self.with(|c| c.count(&label));
    }

    #[operation]
    fn count_reset(&self, #[optional(default = DomString::from("default"))] label: DomString) {
        let label = self::label(label);
        self.with(|c| c.count_reset(&label));
    }

    #[operation]
    fn group<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, #[variadic] data: Vec<R::Value<'s>>) -> JsResult<()> {
        let first_is_string = first_is_string::<R>(s, &data);
        let data = texts::<R>(s, &data)?;
        self.with(|c| c.group(&displays(&data), first_is_string));
        Ok(())
    }

    #[operation]
    fn group_collapsed<'s, R: Runtime>(
        &self,
        s: &mut R::Scope<'s>,
        #[variadic] data: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        let first_is_string = first_is_string::<R>(s, &data);
        let data = texts::<R>(s, &data)?;
        self.with(|c| c.group_collapsed(&displays(&data), first_is_string));
        Ok(())
    }

    #[operation]
    fn group_end(&self) {
        self.with(|c| {
            c.group_end();
        });
    }

    #[operation]
    fn time(&self, #[optional(default = DomString::from("default"))] label: DomString) {
        let label = self::label(label);
        self.with(|c| c.time(&label));
    }

    #[operation]
    fn time_log<'s, R: Runtime>(
        &self,
        s: &mut R::Scope<'s>,
        #[optional(default = DomString::from("default"))] label: DomString,
        #[variadic] data: Vec<R::Value<'s>>,
    ) -> JsResult<()> {
        let label = self::label(label);
        // the timer is looked up before the data turns into text, as the spec says: that
        // runs script, which can start the timer or take time
        let Ok(elapsed) = self.console.try_borrow().map(|c| c.elapsed(&label)) else {
            return Ok(());
        };
        let data = texts::<R>(s, &data)?;
        self.with(|c| c.time_log_elapsed(&label, elapsed, &displays(&data)));
        Ok(())
    }

    #[operation]
    fn time_end(&self, #[optional(default = DomString::from("default"))] label: DomString) {
        let label = self::label(label);
        self.with(|c| c.time_end(&label));
    }
}
