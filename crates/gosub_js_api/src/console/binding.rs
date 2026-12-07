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

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashSet;
use std::convert::Infallible;
use std::fmt;

use gosub_js::{Caught, DomString, ErrorKind, JsResult, ObjectClass, Root, Runtime, Scope, Thrown, ValueKind};
use gosub_js_macros::{namespace, Trace};

use super::inspect::date;
use super::{Console, Inspected, LogLevel, Printer, DEPTH, MAX_ENTRIES};

/// The most text one console call passes on, in bytes, [`CUT`] included, each argument
/// counting for one more (the space after it, and an empty argument is not free either).
/// The argument that goes over it is cut and marked, and the ones after it are not looked
/// at: the text of a call does not grow with the number of its arguments.
pub const MAX_CALL_TEXT: usize = 64 * 1024;

/// Ends the text of a call that was cut.
pub const CUT: &str = "... (cut)";

/// The data of `console`: a [`Console`] printing to the host.
#[derive(Trace)]
pub struct ConsoleObject {
    /// Holds no JS value.
    #[trace(skip)]
    console: RefCell<Console>,
    /// `String` as the realm started with it, a `Root<R>` of the console's runtime. A root
    /// is safe here: the realm keeps namespace data for as long as it lives anyway.
    #[trace(skip)]
    string: Option<Box<dyn Any>>,
}

impl ConsoleObject {
    #[must_use]
    pub fn new(printer: Box<dyn Printer>) -> Self {
        Self {
            console: RefCell::new(Console::new(Box::new(Bounded(printer)))),
            string: None,
        }
    }

    /// Prints a symbol through `string`, the realm's original `String`, instead of the
    /// global one a page can replace. A root of another runtime or another realm than the
    /// one the console runs in is not used, and the global `String` is.
    #[must_use]
    pub fn with_string<R: Runtime>(mut self, string: Root<R>) -> Self {
        self.string = Some(Box::new(string));
        self
    }

    /// Runs `f` on the console. The arguments are converted before, so no script runs while
    /// it is borrowed; a call that finds it borrowed anyway prints nothing.
    fn with(&self, f: impl FnOnce(&mut Console)) {
        if let Ok(mut console) = self.console.try_borrow_mut() {
            f(&mut console);
        }
    }
}

/// `value` as `String(value)` gives it; empty where that throws. Only a termination is
/// passed on.
fn text<'s, R: Runtime>(s: &mut R::Scope<'s>, value: R::Value<'s>) -> JsResult<String> {
    let text = s.try_catch(|s| {
        if s.kind(value) != ValueKind::Symbol {
            return s.to_string(value);
        }
        // ToString throws on a symbol, `String(symbol)` gives its description. The spec's
        // formatter calls %String%: the one the host gave, or else the global `String`,
        // which a page can replace.
        let original = s
            .namespace::<ConsoleObject>()
            .and_then(|console| console.string.as_ref())
            .and_then(|string| string.downcast_ref::<Root<R>>());
        let string = match original.and_then(|root| s.rooted(root)) {
            Some(string) => Some(string),
            None => {
                let global = s.global();
                Some(s.get(global, "String")?)
            }
        };
        let Some(string) = string.and_then(|string| s.as_function(string)) else {
            return Ok(String::new());
        };
        let undefined = s.undefined();
        let description = s.call(string, undefined, &[value])?;
        s.to_string(description)
    });
    match text {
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
/// Getters and proxy traps run.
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
/// function is read by its keys too. With `columns`, a row (an entry of `value`) is read only
/// at the keys in `columns` that are its own, enumerable or not, as Node does: the keys
/// `table` leaves out are not walked at all, and neither is a key that was cut.
fn inspect_only<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: R::Value<'s>,
    columns: Option<&Columns>,
) -> JsResult<Inspected> {
    let mut walk = Walk::<R> {
        ancestors: Vec::new(),
        left: MAX_CALL_TEXT,
        table: true,
        columns: columns.map(|columns| {
            let mut seen = HashSet::new();
            columns
                .keys
                .iter()
                .zip(&columns.cut)
                .filter(|&(_, &cut)| !cut)
                .map(|(column, _)| column.as_str())
                .filter(|&column| seen.insert(column))
                .collect()
        }),
    };
    walk.value(s, value, 0)
}

struct Walk<'c, 's, R: Runtime> {
    /// The objects the walk is inside of: one of them again is circular.
    ancestors: Vec<R::Value<'s>>,
    /// The text that may still be taken, in bytes.
    left: usize,
    /// Whether the value is walked for `table`: the rows of an array, and the cells of a row
    /// that is an array, are then its keys.
    table: bool,
    /// The only keys a row shows, for `table` with `properties`, each once.
    columns: Option<Vec<&'c str>>,
}

impl<'s, R: Runtime> Walk<'_, 's, R> {
    fn value(&mut self, s: &mut R::Scope<'s>, value: R::Value<'s>, depth: usize) -> JsResult<Inspected> {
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
            ValueKind::Function => {
                let name = match s.as_object(value) {
                    Some(function) => caught::<R, _>(s, |s| {
                        let name = s.get(function, "name")?;
                        Ok(s.as_string(name).map(|name| s.string_text(name)))
                    })?
                    .flatten()
                    .unwrap_or_default(),
                    None => String::new(),
                };
                Ok(Inspected::Function(self.take(name)))
            }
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

    fn object(&mut self, s: &mut R::Scope<'s>, value: R::Value<'s>, depth: usize) -> JsResult<Inspected> {
        let Some(object) = s.as_object(value) else {
            return Ok(Inspected::Primitive(String::new()));
        };
        let array = match s.class(object) {
            ObjectClass::Array => true,
            // a row of `table` is read by its keys, whatever built-in it is, as Node does
            _ if self.table && depth == 1 => false,
            ObjectClass::Ordinary => false,
            class => return self.built_in(s, object, class, depth),
        };
        if self.ancestors.iter().any(|&ancestor| s.strict_equals(ancestor, value)) {
            return Ok(Inspected::Circular);
        }
        if depth > DEPTH {
            return Ok(Inspected::Nested { array });
        }

        self.ancestors.push(value);
        let inspected = if depth == 1 && self.columns.is_some() {
            self.selected(s, object, depth)
        } else if array && !(self.table && depth <= 1) {
            self.elements(s, object, depth)
        } else {
            self.properties(s, object, depth)
        };
        self.ancestors.pop();
        inspected
    }

    /// A built-in that is no plain object or array, as Node shows it: an error by its
    /// stack, a date in ISO form, a boxed primitive as `[Number: 5]`, a map or set by its
    /// size, anything else by its text.
    fn built_in(
        &mut self,
        s: &mut R::Scope<'s>,
        object: R::Object<'s>,
        class: ObjectClass,
        depth: usize,
    ) -> JsResult<Inspected> {
        let text = match class {
            ObjectClass::Error => {
                let stack = caught::<R, _>(s, |s| {
                    let stack = s.get(object, "stack")?;
                    Ok(s.as_string(stack).map(|stack| s.string_text(stack)))
                })?
                .flatten();
                match stack {
                    Some(stack) => stack,
                    None => text::<R>(s, object.into())?,
                }
            }
            ObjectClass::Date(time) => date(time),
            ObjectClass::Boxed(kind) => {
                // `valueOf` is the way to the primitive `gosub_js` has; a symbol in its box
                // has no text that ToString gives
                let primitive = caught::<R, _>(s, |s| {
                    let value_of = s.get(object, "valueOf")?;
                    match s.as_function(value_of) {
                        Some(value_of) => s.call(value_of, object.into(), &[]).map(Some),
                        None => Ok(None),
                    }
                })?
                .flatten();
                // an object from a `valueOf` a page replaced is not followed: it could box again
                let primitive = match primitive {
                    Some(primitive) if !matches!(s.kind(primitive), ValueKind::Object | ValueKind::Function) => {
                        self.value(s, primitive, depth)?.to_string()
                    }
                    _ => String::new(),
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
            ObjectClass::Map { size } => format!("Map({size}) {{}}"),
            ObjectClass::Set { size } => format!("Set({size}) {{}}"),
            ObjectClass::Promise => "Promise {}".to_owned(),
            _ => text::<R>(s, object.into())?,
        };
        Ok(Inspected::Primitive(self.take(text)))
    }

    fn elements(&mut self, s: &mut R::Scope<'s>, array: R::Object<'s>, depth: usize) -> JsResult<Inspected> {
        let len = length::<R>(s, array)?;
        let mut items = Vec::new();
        for index in 0..len {
            if items.len() == MAX_ENTRIES || self.left == 0 {
                break;
            }
            // the ", " before it
            self.left = self.left.saturating_sub(2);
            let item = match caught::<R, _>(s, |s| s.get_index(array, index))? {
                Some(item) => self.value(s, item, depth + 1)?,
                None => Inspected::Primitive(String::new()),
            };
            items.push(item);
        }
        let more = (len as usize).saturating_sub(items.len());
        Ok(Inspected::Array(items, more))
    }

    fn properties(&mut self, s: &mut R::Scope<'s>, object: R::Object<'s>, depth: usize) -> JsResult<Inspected> {
        let Some(keys) = caught::<R, _>(s, |s| s.keys(object))? else {
            return Ok(Inspected::Object(Vec::new(), 0));
        };
        let len = length::<R>(s, keys)?;
        let mut entries = Vec::new();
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
            // a row of `table` is read at a key only while the key is still its own, as Node
            // does: a getter read before it can have deleted it
            let own = !(self.table && depth == 1) || caught::<R, _>(s, |s| s.has_own(object, &key))?.unwrap_or(false);
            let value = if own {
                caught::<R, _>(s, |s| s.get(object, &key))?
            } else {
                None
            };
            // the ", " before it and the ": " after the key
            self.left = self.left.saturating_sub(4);
            let key = self.take(key);
            let value = match value {
                Some(value) => self.value(s, value, depth + 1)?,
                None => Inspected::Primitive(String::new()),
            };
            entries.push((key, value));
        }
        let more = (len as usize).saturating_sub(entries.len());
        Ok(Inspected::Object(entries, more))
    }

    /// A row of `table` with `properties`: the keys in `columns` that are its own. Only those
    /// are read, so a row costs what is selected, not what it holds.
    fn selected(&mut self, s: &mut R::Scope<'s>, row: R::Object<'s>, depth: usize) -> JsResult<Inspected> {
        let columns = self.columns.clone().unwrap_or_default();
        let mut entries = Vec::new();
        for column in columns {
            if self.left == 0 {
                break;
            }
            if !caught::<R, _>(s, |s| s.has_own(row, column))?.unwrap_or(false) {
                continue;
            }
            let value = caught::<R, _>(s, |s| s.get(row, column))?;
            // the ", " before it and the ": " after the key
            self.left = self.left.saturating_sub(4);
            let key = self.take(column.to_owned());
            let value = match value {
                Some(value) => self.value(s, value, depth + 1)?,
                None => Inspected::Primitive(String::new()),
            };
            entries.push((key, value));
        }
        Ok(Inspected::Object(entries, 0))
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

/// The columns `console.table`'s `properties` names: their keys, each cut to
/// [`MAX_CALL_TEXT`], and which of them were cut. A cut key is shown but not read: it is not
/// the key `properties` named.
struct Columns {
    keys: Vec<String>,
    cut: Vec<bool>,
}

/// The `properties` of `console.table`, an `optional sequence<DOMString>`: `None` when
/// undefined, a `TypeError` when it is no object. An array's elements are converted as
/// DOMStrings, which throws for a symbol; at most [`MAX_ENTRIES`] of them, the columns a table
/// shows. Any other object is taken as no properties: reading it as a sequence needs the
/// iterator protocol, which `gosub_js` has no way to call yet.
fn columns<'s, R: Runtime>(s: &mut R::Scope<'s>, properties: R::Value<'s>) -> JsResult<Option<Columns>> {
    match s.kind(properties) {
        ValueKind::Undefined => return Ok(None),
        ValueKind::Object | ValueKind::Function => {}
        _ => return Err(s.throw_error(ErrorKind::TypeError, "console.table: argument 2 is not a sequence")),
    }
    let Some(array) = s.as_object(properties) else {
        return Ok(None);
    };
    if s.class(array) != ObjectClass::Array {
        return Ok(None);
    }
    let len = s.get(array, "length")?;
    let len = s.to_number(len)?;
    let mut columns = Columns {
        keys: Vec::new(),
        cut: Vec::new(),
    };
    for index in 0..len.min(MAX_ENTRIES as f64) as u32 {
        let value = s.get_index(array, index)?;
        let mut column = s.to_string(value)?;
        // held bounded; a key cut here is not read, so its cells are empty
        columns.cut.push(column.len() > MAX_CALL_TEXT);
        truncate(&mut column, MAX_CALL_TEXT);
        column.shrink_to_fit();
        columns.keys.push(column);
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
        let tabular = match s.as_object(tabular_data) {
            Some(object) if s.kind(tabular_data) == ValueKind::Object => {
                matches!(s.class(object), ObjectClass::Ordinary | ObjectClass::Array)
            }
            _ => false,
        };
        if !tabular {
            // no table, so it is logged as `log` would (spec section 1.1.7)
            let first_is_string = first_is_string::<R>(s, &[tabular_data]);
            let data = texts::<R>(s, &[tabular_data])?;
            self.with(|c| c.log(&displays(&data), first_is_string));
            return Ok(());
        }
        let tabular_data = inspect_only::<R>(s, tabular_data, properties.as_ref())?;
        let keys = properties.as_ref().map(|properties| properties.keys.as_slice());
        self.with(|c| c.table(&tabular_data, keys));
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
