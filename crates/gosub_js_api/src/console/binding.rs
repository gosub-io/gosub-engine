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
//! DOMStrings, converted as WebIDL says, so those do throw. An assertion that holds returns
//! before it looks at its data, as the spec says.

use std::any::Any;
use std::cell::RefCell;
use std::convert::Infallible;
use std::fmt;

use gosub_js::{Caught, JsResult, Root, Runtime, Scope, Thrown, ValueKind};
use gosub_js_macros::{namespace, Trace};

use super::{Console, LogLevel, Printer};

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
/// only after that are the same label.
fn label(mut label: String) -> String {
    if label.len() > MAX_CALL_TEXT {
        truncate(&mut label, MAX_CALL_TEXT - CUT.len());
        label.push_str(CUT);
        label.shrink_to_fit();
    }
    label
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

    // `optional any tabularData`, taken as a variadic: `#[optional]` would make an
    // undefined that was passed `None`, and that prints. `properties` is not taken: the
    // console ignores it.
    #[operation]
    fn table<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, #[variadic] data: Vec<R::Value<'s>>) -> JsResult<()> {
        if let Some(data) = texts::<R>(s, data.get(..1).unwrap_or_default())?.pop() {
            self.with(|c| c.table(data, &[]));
        }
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
        if let Some(item) = texts::<R>(s, data.get(..1).unwrap_or_default())?.pop() {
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
    fn count(&self, #[optional(default = String::from("default"))] label: String) {
        let label = self::label(label);
        self.with(|c| c.count(&label));
    }

    #[operation]
    fn count_reset(&self, #[optional(default = String::from("default"))] label: String) {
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
    fn time(&self, #[optional(default = String::from("default"))] label: String) {
        let label = self::label(label);
        self.with(|c| c.time(&label));
    }

    #[operation]
    fn time_log<'s, R: Runtime>(
        &self,
        s: &mut R::Scope<'s>,
        #[optional(default = String::from("default"))] label: String,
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
    fn time_end(&self, #[optional(default = String::from("default"))] label: String) {
        let label = self::label(label);
        self.with(|c| c.time_end(&label));
    }
}
