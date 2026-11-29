//! `gosub_js_api`'s `console`, as bound with the macros.

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

use gosub_js::{class_info, Class, Member};
use gosub_js_api::console::{ConsoleObject, LogLevel, Printer};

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
    let console = s.instance::<ConsoleObject>(ConsoleObject::new(Box::new(Lines(Rc::clone(&lines)))));
    (console, lines)
}

fn call(s: &mut StubScope, this: Val, name: &str, args: &[Val]) -> bool {
    let members = <ConsoleObject as Class<Stub>>::MEMBERS;
    match members.iter().find(|m| m.name() == name) {
        Some(Member::Operation { call, .. }) => s.call_native(*call, this, args, false).is_ok(),
        _ => panic!("console has no operation {name}"),
    }
}

#[test]
fn console_has_the_spec_operations() {
    let info = class_info::<Stub, ConsoleObject>();
    assert_eq!(info.name, "console");
    let names: Vec<&str> = info.members.iter().map(Member::name).collect();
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
    assert!(info
        .members
        .iter()
        .all(|m| matches!(m, Member::Operation { length: 0, .. })));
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
    // one that fails converts it, as log does
    assert!(!call(&mut s, console, "assert", &[Val::Bool(false), bad]));
    assert_eq!(s.error_message(), Some("toString threw"));
    assert!(!call(&mut s, console, "log", &[bad]));
    let x = s.str("x");
    assert!(call(&mut s, console, "assert", &[Val::Bool(false), x]));
    assert_eq!(*lines.borrow(), ["[assert] Assertion failed: x"]);
}

#[test]
fn console_needs_its_receiver() {
    let mut s = StubScope::new();
    let hello = s.str("hello");
    assert!(!call(&mut s, Val::Undefined, "log", &[hello]));
    assert_eq!(s.error_message(), Some("Illegal invocation"));
}
