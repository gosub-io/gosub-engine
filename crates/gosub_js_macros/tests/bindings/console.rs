//! `gosub_js_api`'s `console`, as bound with the macros.

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

use gosub_js::{Member, Namespace, Scope};
use gosub_js_api::console::{ConsoleObject, LogLevel, Printer, CUT, MAX_CALL_TEXT};

use crate::stub::{Stub, StubScope, Val};

/// Prints each call as one line: `[level] text`.
pub struct Lines(pub Rc<RefCell<Vec<String>>>);

impl Printer for Lines {
    fn print(&mut self, log_level: LogLevel, args: &[&dyn fmt::Display], _options: &[&str]) {
        let text: Vec<String> = args.iter().map(ToString::to_string).collect();
        self.0.borrow_mut().push(format!("[{log_level}] {}", text.join(" ")));
    }

    fn clear(&mut self) {
        self.0.borrow_mut().clear();
    }

    fn end_group(&mut self) {}
}

fn console(s: &mut StubScope) -> (Val, Rc<RefCell<Vec<String>>>) {
    let lines = Rc::new(RefCell::new(Vec::new()));
    let Ok(console) = s.new_namespace::<ConsoleObject>(ConsoleObject::new(Box::new(Lines(Rc::clone(&lines))))) else {
        panic!("no console");
    };
    (console, lines)
}

fn call(s: &mut StubScope, this: Val, name: &str, args: &[Val]) -> bool {
    let members = <ConsoleObject as Namespace<Stub>>::MEMBERS;
    match members.iter().find(|m| m.name() == name) {
        Some(Member::Operation { call, .. }) => s.call_native(*call, this, args, false).is_ok(),
        _ => panic!("console has no operation {name}"),
    }
}

#[test]
fn console_has_the_spec_operations() {
    assert_eq!(<ConsoleObject as Namespace<Stub>>::NAME, "console");
    let members = <ConsoleObject as Namespace<Stub>>::MEMBERS;
    let names: Vec<&str> = members.iter().map(Member::name).collect();
    assert_eq!(
        names,
        [
            "assert",
            "clear",
            "debug",
            "error",
            "info",
            "log",
            "table",
            "trace",
            "warn",
            "dir",
            "dirxml",
            "count",
            "countReset",
            "group",
            "groupCollapsed",
            "groupEnd",
            "time",
            "timeLog",
            "timeEnd"
        ]
    );
    // every argument is optional or variadic
    assert!(members.iter().all(|m| matches!(m, Member::Operation { length: 0, .. })));
}

#[test]
fn console_logs_at_each_level() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    let hello = s.str("hello");
    for level in ["log", "warn", "error", "info", "debug"] {
        assert!(call(&mut s, console, level, &[hello, Val::Num(2.0), Val::Bool(true)]));
    }
    assert!(call(&mut s, console, "log", &[]));
    assert_eq!(
        *lines.borrow(),
        [
            "[log] hello 2 true",
            "[warn] hello 2 true",
            "[error] hello 2 true",
            "[info] hello 2 true",
            "[debug] hello 2 true",
        ]
    );
}

#[test]
fn console_defaults_follow_the_spec() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    let label = s.str("x");
    assert!(call(&mut s, console, "count", &[]));
    assert!(call(&mut s, console, "count", &[Val::Undefined]));
    assert!(call(&mut s, console, "count", &[label]));
    // assert() is assert(false)
    assert!(call(&mut s, console, "assert", &[]));
    assert!(call(&mut s, console, "assert", &[Val::Bool(true), label]));
    assert!(call(&mut s, console, "assert", &[Val::Num(0.0), label]));
    assert_eq!(
        *lines.borrow(),
        [
            "[count] default: 1",
            "[count] default: 2",
            "[count] x: 1",
            "[assert] Assertion failed",
            "[assert] Assertion failed: x",
        ]
    );
}

#[test]
fn an_assertion_that_holds_does_not_look_at_its_data() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    let bad = s.unstringable();
    assert!(call(&mut s, console, "assert", &[Val::Bool(true), bad]));
    assert!(lines.borrow().is_empty());
    let x = s.str("x");
    assert!(call(&mut s, console, "assert", &[Val::Bool(false), x]));
    assert_eq!(*lines.borrow(), ["[assert] Assertion failed: x"]);
}

#[test]
fn data_whose_to_string_throws_prints_as_empty_text() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    let bad = s.unstringable();
    let x = s.str("x");
    assert!(call(&mut s, console, "log", &[x, bad, x]));
    assert!(call(&mut s, console, "assert", &[Val::Bool(false), bad]));
    assert!(call(&mut s, console, "dir", &[bad]));
    assert!(call(&mut s, console, "table", &[bad]));
    assert_eq!(s.error_message(), None);
    // the message and the empty text, separated by a space; dir and table do not ask an
    // object for its text: they show its keys, of which a stub object has none
    assert_eq!(
        *lines.borrow(),
        [
            "[log] x  x",
            "[assert] Assertion failed ",
            "[dir] {}",
            "[log] +---------+\n| (index) |\n+---------+\n+---------+",
        ]
    );
}

#[test]
fn a_failed_assertion_prints_all_its_data() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    let a = s.str("a");
    let b = s.str("b");
    let empty = s.str("");
    assert!(call(&mut s, console, "assert", &[Val::Bool(true), a, b]));
    assert!(call(&mut s, console, "assert", &[Val::Bool(false), a, b]));
    assert!(call(
        &mut s,
        console,
        "assert",
        &[Val::Bool(false), a, Val::Num(1.0), Val::Bool(true)]
    ));
    assert!(call(&mut s, console, "assert", &[Val::Bool(false), empty, b]));
    assert_eq!(
        *lines.borrow(),
        [
            "[assert] Assertion failed: a b",
            "[assert] Assertion failed: a 1 true",
            "[assert] Assertion failed:  b",
        ]
    );
}

#[test]
fn a_failed_assertion_puts_its_message_before_data_that_is_no_string() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    assert!(call(
        &mut s,
        console,
        "assert",
        &[Val::Bool(false), Val::Num(1.0), Val::Num(2.0)]
    ));
    assert!(call(&mut s, console, "assert", &[Val::Bool(false), Val::Num(1.0)]));
    assert!(call(&mut s, console, "assert", &[Val::Bool(false), Val::Null]));
    assert_eq!(
        *lines.borrow(),
        [
            "[assert] Assertion failed 1 2",
            "[assert] Assertion failed 1",
            "[assert] Assertion failed null",
        ]
    );
}

#[test]
fn an_undefined_that_was_passed_is_printed_by_table_and_dir() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    assert!(call(&mut s, console, "table", &[]));
    assert!(call(&mut s, console, "dir", &[]));
    assert!(call(&mut s, console, "table", &[Val::Undefined]));
    assert!(call(&mut s, console, "dir", &[Val::Undefined]));
    // a table that is no table is logged
    assert_eq!(*lines.borrow(), ["[log] undefined", "[dir] undefined"]);
}

#[test]
fn a_call_passes_on_a_bounded_amount_of_text() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    let long = s.str(&"a".repeat(MAX_CALL_TEXT + 10));
    let tail = s.str("tail");
    assert!(call(&mut s, console, "log", &[long, tail]));
    let exact = s.str(&"c".repeat(MAX_CALL_TEXT));
    assert!(call(&mut s, console, "log", &[exact]));
    let empty = s.str("");
    let empties = vec![empty; MAX_CALL_TEXT + 10];
    assert!(call(&mut s, console, "log", &empties));
    assert_eq!(
        *lines.borrow(),
        [
            format!("[log] {}{CUT}", "a".repeat(MAX_CALL_TEXT - CUT.len())),
            format!("[log] {}", "c".repeat(MAX_CALL_TEXT)),
            format!("[log] {}{CUT}", " ".repeat(MAX_CALL_TEXT - CUT.len())),
        ]
    );
}

#[test]
fn the_cut_mark_is_within_the_bound() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    let over = s.str(&"a".repeat(MAX_CALL_TEXT + 1));
    assert!(call(&mut s, console, "log", &[over]));
    // an exact fit that is followed by more
    let exact = s.str(&"c".repeat(MAX_CALL_TEXT));
    let tail = s.str("tail");
    assert!(call(&mut s, console, "log", &[exact, tail]));
    // the room left before the mark is not on a character boundary
    let wide = s.str(&"\u{e9}".repeat(MAX_CALL_TEXT));
    assert!(call(&mut s, console, "log", &[wide]));
    // the mark does not fit after the last text that fits, so that one goes
    let short = s.str("x");
    let long = s.str(&"b".repeat(MAX_CALL_TEXT - 2));
    assert!(call(&mut s, console, "log", &[long, short, tail]));
    assert_eq!(
        *lines.borrow(),
        [
            format!("[log] {}{CUT}", "a".repeat(MAX_CALL_TEXT - CUT.len())),
            format!("[log] {}{CUT}", "c".repeat(MAX_CALL_TEXT - CUT.len())),
            format!("[log] {}{CUT}", "\u{e9}".repeat((MAX_CALL_TEXT - CUT.len()) / 2)),
            format!("[log] {}{CUT}", "b".repeat(MAX_CALL_TEXT - CUT.len())),
        ]
    );
}

#[test]
fn a_label_is_printed_within_the_bound() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    let a = "a".repeat(MAX_CALL_TEXT);
    let long = s.str(&a);
    // cut, it reads as `long`, but it is another counter and another timer
    let longer = s.str(&format!("{a}b"));
    assert!(call(&mut s, console, "count", &[long]));
    assert!(call(&mut s, console, "countReset", &[longer]));
    assert!(call(&mut s, console, "time", &[long]));
    assert!(call(&mut s, console, "time", &[longer]));
    assert!(call(&mut s, console, "time", &[long]));
    assert!(call(&mut s, console, "timeLog", &[long]));
    assert!(call(&mut s, console, "timeEnd", &[longer]));
    let cut = format!("{}{CUT}", "a".repeat(MAX_CALL_TEXT - CUT.len()));
    let timer = format!(
        "Timer '{}{CUT}",
        "a".repeat(MAX_CALL_TEXT - CUT.len() - "Timer '".len())
    );
    assert_eq!(
        *lines.borrow(),
        [
            format!("[count] {cut}"),
            "[countreset] label does not exist".to_owned(),
            format!("[warn] {timer}"),
            format!("[timelog] {cut}"),
            format!("[timeend] {cut}"),
        ]
    );
}

#[test]
fn a_string_first_argument_is_formatted() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    let target = s.str("%s!");
    let x = s.str("x");
    let number = s.str("%d|%f");
    let css = s.str("a%cb");
    let red = s.str("color: red");
    let specifier = s.str("%s");
    let empty = s.str("");
    for level in [
        "log",
        "warn",
        "error",
        "info",
        "debug",
        "trace",
        "group",
        "groupCollapsed",
    ] {
        assert!(call(&mut s, console, level, &[target, x]));
    }
    assert!(call(&mut s, console, "log", &[number, Val::Num(4.7), Val::Num(4.7)]));
    assert!(call(&mut s, console, "log", &[css, red]));
    assert!(call(&mut s, console, "log", &[specifier, x, x]));
    assert!(call(&mut s, console, "assert", &[Val::Bool(false), specifier, x]));
    // no string first: printed as it is
    assert!(call(&mut s, console, "log", &[Val::Num(1.0), specifier]));
    assert!(call(
        &mut s,
        console,
        "assert",
        &[Val::Bool(false), Val::Num(1.0), specifier]
    ));
    assert!(call(&mut s, console, "log", &[empty, specifier]));
    assert_eq!(
        *lines.borrow(),
        [
            "[log] x!",
            "[warn] x!",
            "[error] x!",
            "[info] x!",
            "[debug] x!",
            "[trace] x!",
            "[group] x!",
            "[groupcollapsed] x!",
            "[log] 4|4.7",
            "[log] ab",
            "[log] x x",
            "[assert] Assertion failed: x",
            "[log] 1 %s",
            "[assert] Assertion failed 1 %s",
            "[log]  %s",
        ]
    );
}

#[test]
fn a_formatted_call_passes_on_a_bounded_amount_of_text() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    // 65534 bytes of data, each `%f` of `1e20` writes 21
    let target = s.str(&"%f".repeat(9362));
    let big = s.str("1e20");
    let mut args = vec![target];
    args.extend(vec![big; 9362]);
    assert!(call(&mut s, console, "log", &args));
    let lines = lines.borrow();
    let text = lines[0].strip_prefix("[log] ").unwrap_or_default();
    assert!(text.ends_with(CUT), "{}", &text[text.len() - 20..]);
    assert_eq!(text.len(), MAX_CALL_TEXT);
    assert!(text.starts_with("100000000000000000000100000000000000000000"));
}

#[test]
fn a_formatted_call_is_not_cut_inside_a_mark() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    // the second cut falls inside the mark of the cut `a`s: it is cut in front of it
    let target = s.str(&format!("%f%s{}", "X".repeat(15)));
    let big = s.str("1e20");
    let long = s.str(&"a".repeat(100_000));
    assert!(call(&mut s, console, "log", &[target, big, long]));
    let lines = lines.borrow();
    let text = lines[0].strip_prefix("[log] ").unwrap_or_default();
    assert!(text.len() <= MAX_CALL_TEXT, "{}", text.len());
    assert!(text.starts_with("100000000000000000000aaa"));
    assert!(text.ends_with(&format!("a{CUT}")), "{}", &text[text.len() - 20..]);
    assert_eq!(text.matches(CUT).count(), 1);
}

#[test]
fn console_data_keeps_its_whitespace() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    let a = s.str("a");
    let b = s.str("b  ");
    let target = s.str("%s\n");
    assert!(call(&mut s, console, "log", &[a, b]));
    assert!(call(&mut s, console, "log", &[target, a]));
    assert_eq!(*lines.borrow(), ["[log] a b  ", "[log] a\n"]);
}

#[test]
fn console_does_not_look_at_its_receiver() {
    let mut s = StubScope::new();
    let (console, lines) = console(&mut s);
    let hello = s.str("hello");
    let other = s.unstringable();
    for this in [Val::Undefined, Val::Null, Val::Num(1.0), hello, other, console] {
        assert!(call(&mut s, this, "log", &[hello]));
    }
    assert_eq!(lines.borrow().len(), 6);
}

#[test]
fn console_without_its_namespace_in_the_realm_throws() {
    let mut s = StubScope::new();
    let hello = s.str("hello");
    assert!(!call(&mut s, Val::Undefined, "log", &[hello]));
    assert_eq!(
        s.error_message(),
        Some("console: the namespace is not set up in this realm")
    );
}
