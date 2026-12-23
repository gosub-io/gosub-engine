//! Console api as described by <https://console.spec.whatwg.org/>
mod binding;
mod buffer;
mod formatter;
mod inspect;
mod writable_printer;

pub use crate::console::binding::{
    exception_to_page, report, report_exception, set_report_hook, ConsoleObject, ReportHook, Reporting, CUT,
    MAX_CALL_TEXT,
};
use crate::console::formatter::Formatter;
pub use crate::console::inspect::Inspected;
pub(crate) use crate::console::inspect::{DEPTH, MAX_ENTRIES};
use cow_utils::CowUtils;
use gosub_js::DomString;
use std::collections::HashMap;
use std::fmt;
use std::time::Instant;
use uuid::Uuid;

#[derive(Debug)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
    Log,
    Debug,
    Assert,
    Group,
    GroupCollapsed,
    GroupEnd,
    TimeLog,
    TimeEnd,
    Count,
    CountReset,
    Dir,
    Dirxml,
    Trace,
}

impl fmt::Display for LogLevel {
    // When displaying the enum, make sure it is in lowercase
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", format!("{self:?}").cow_to_lowercase())
    }
}

/// Timer holds the start and end time of a timer. Monotonic, so a wall clock that steps back
/// between `time` and `timeEnd` cannot make the elapsed time negative.
#[allow(dead_code)]
struct Timer {
    label: DomString,
    start: Instant,
    end: Option<Instant>,
}

pub struct Group {
    label: String,
}

/// Console is the main struct that holds all the console methods.
pub struct Console {
    /// Timers that are currently running
    timer_map: HashMap<DomString, Timer>,
    /// Counts that are currently running or have run
    count_map: HashMap<DomString, usize>,
    /// Stack of groups. The last group is the current group
    group_stacks: Vec<Group>,
    /// Printer that will output any data from the console
    printer: Box<dyn Printer>,
    /// Formatter that will format any data that is passed to the console
    formatter: Formatter,
}

impl Console {
    #[must_use]
    pub fn new(printer: Box<dyn Printer>) -> Self {
        Self {
            timer_map: HashMap::new(),
            count_map: HashMap::new(),
            group_stacks: vec![],
            printer,
            formatter: Formatter::new(),
        }
    }

    /// Returns the printer that is used by the console
    #[must_use]
    pub fn get_printer(self) -> Box<dyn Printer> {
        self.printer
    }

    /// Emit an assert message and `data` if the condition is false. `first_is_string` says
    /// whether `data[0]` was a string: a string gets the message as a prefix, anything else
    /// gets it as an item in front (spec section 1.1.1).
    pub fn assert(&mut self, condition: bool, data: &[&dyn fmt::Display], first_is_string: bool) {
        if condition {
            return;
        }

        let message = "Assertion failed";

        match data.split_first() {
            Some((first, rest)) if first_is_string => {
                let concat = format!("{message}: {first}");
                let mut args: Vec<&dyn fmt::Display> = vec![&concat];
                args.extend_from_slice(rest);
                self.logger(LogLevel::Assert, &args, true);
            }
            _ => {
                let mut args: Vec<&dyn fmt::Display> = vec![&message];
                args.extend_from_slice(data);
                self.logger(LogLevel::Assert, &args, true);
            }
        }
    }

    /// Clears the console output (if possible)
    pub fn clear(&mut self) {
        self.printer.clear();
    }

    /// Emit debug message
    pub fn debug(&mut self, data: &[&dyn fmt::Display], first_is_string: bool) {
        self.logger(LogLevel::Debug, data, first_is_string);
    }

    /// Emit error message
    pub fn error(&mut self, data: &[&dyn fmt::Display], first_is_string: bool) {
        self.logger(LogLevel::Error, data, first_is_string);
    }

    /// Emit info message
    pub fn info(&mut self, data: &[&dyn fmt::Display], first_is_string: bool) {
        self.logger(LogLevel::Info, data, first_is_string);
    }

    /// Emit log message
    pub fn log(&mut self, data: &[&dyn fmt::Display], first_is_string: bool) {
        self.logger(LogLevel::Log, data, first_is_string);
    }

    /// Emit `tabular_data` as a table if it is an array, object, map or set, `properties`
    /// picking the columns of an array or object when given (a map or set has its own, see
    /// [`Inspected::table`]); log it otherwise.
    pub fn table(&mut self, tabular_data: &Inspected, properties: Option<&[String]>) {
        self.print_table(tabular_data, tabular_data.table(properties));
    }

    /// [`Console::table`] for the binding: a row holds its cells by the position of their
    /// column in `headers` (see [`Inspected::table_by_position`]).
    pub(crate) fn table_by_position(&mut self, tabular_data: &Inspected, headers: &[String]) {
        self.print_table(tabular_data, tabular_data.table_by_position(headers));
    }

    fn print_table(&mut self, tabular_data: &Inspected, table: Option<String>) {
        match table {
            Some(table) => self.printer.print(LogLevel::Log, &[&table], &[]),
            None => match tabular_data {
                // logged as `log` would: a string is not quoted
                Inspected::String(text) => self.logger(LogLevel::Log, &[text], true),
                _ => self.logger(LogLevel::Log, &[tabular_data], false),
            },
        }
    }

    /// Emit a trace message
    pub fn trace(&mut self, data: &[&dyn fmt::Display], first_is_string: bool) {
        let formatted_data = self.formatter.format(data, first_is_string);

        self.printer.print(LogLevel::Trace, &[&formatted_data], &[]);
    }

    /// Emit a warning
    pub fn warn(&mut self, data: &[&dyn fmt::Display], first_is_string: bool) {
        self.logger(LogLevel::Warn, data, first_is_string);
    }

    /// Emit a list of properties of the given item
    pub fn dir(&mut self, item: &Inspected, options: &[&str]) {
        self.printer.print(LogLevel::Dir, &[item], options);
    }

    /// Displays the data at "dir" level. An interactive XML/HTML tree view is not supported.
    pub fn dirxml(&mut self, data: &[&dyn fmt::Display]) {
        self.printer.print(LogLevel::Dir, data, &[]);
    }

    /// Create a counter named "label". Labels are told apart by their code units; one with a
    /// lone surrogate prints it as U+FFFD.
    pub fn count(&mut self, label: &DomString) {
        let cnt = self.count_map.get(label).map_or(1, |c| c + 1);
        self.count_map.insert(label.clone(), cnt);

        let concat = format!("{}: {}", label.to_string_lossy(), cnt);
        self.logger(LogLevel::Count, &[&concat], true);
    }

    /// Reset count of the given label to 0
    pub fn count_reset(&mut self, label: &DomString) {
        if !self.count_map.contains_key(label) {
            self.logger(LogLevel::CountReset, &[&"label does not exist"], true);
            return;
        }

        self.count_map.insert(label.clone(), 0);
    }

    /// Create an group that will be displayed as expanded
    pub fn group(&mut self, data: &[&dyn fmt::Display], first_is_string: bool) {
        let group_label = if data.is_empty() {
            format!("console.group.{}", Uuid::new_v4())
        } else {
            self.formatter.format(data, first_is_string).to_string()
        };

        let group = Group {
            label: group_label.clone(),
        };

        // Group should be expanded
        self.printer.print(LogLevel::Group, &[&group.label], &[]);

        self.group_stacks.push(group);
    }

    /// Create a group that will be displayed as collapsed
    pub fn group_collapsed(&mut self, data: &[&dyn fmt::Display], first_is_string: bool) {
        let group_label = if data.is_empty() {
            format!("console.group.{}", Uuid::new_v4())
        } else {
            self.formatter.format(data, first_is_string).to_string()
        };

        let group = Group {
            label: group_label.clone(),
        };

        self.printer.print(LogLevel::GroupCollapsed, &[&group.label], &[]);

        self.group_stacks.push(group);
    }

    /// End the current group (if any)
    pub fn group_end(&mut self) -> Option<Group> {
        self.printer.end_group();
        self.group_stacks.pop()
    }

    /// Create a timer with given label
    pub fn time(&mut self, label: &DomString) {
        if self.timer_map.contains_key(label) {
            let warning = format!("Timer '{}' already started", label.to_string_lossy());
            self.logger(LogLevel::Warn, &[&warning], true);
            return;
        }

        self.timer_map.insert(
            label.clone(),
            Timer {
                label: label.clone(),
                start: Instant::now(),
                end: None,
            },
        );
    }

    /// Log time
    pub fn time_log(&mut self, label: &DomString, data: &[&dyn fmt::Display]) {
        let elapsed = self.elapsed(label);
        self.time_log_elapsed(label, elapsed, data);
    }

    /// Milliseconds since the timer with the given label started, `None` if there is no
    /// such timer
    #[must_use]
    pub fn elapsed(&self, label: &DomString) -> Option<u128> {
        let cur = Instant::now();
        self.timer_map
            .get(label)
            .map(|timer| cur.saturating_duration_since(timer.start).as_millis())
    }

    /// Log time, `elapsed` as [`Console::elapsed`] gave it before the data was made
    pub fn time_log_elapsed(&mut self, label: &DomString, elapsed: Option<u128>, data: &[&dyn fmt::Display]) {
        let mut message = String::from(" ");
        for arg in data {
            message.push_str(&format!("{arg} "));
        }
        let message = message.trim_end();

        let Some(elapsed) = elapsed else {
            let warning = format!("Timer '{}' does not exist", label.to_string_lossy());
            self.printer.print(LogLevel::Warn, &[&warning], &[]);
            return;
        };

        let concat = format!("{}: {}ms{}", label.to_string_lossy(), elapsed, message);
        self.printer.print(LogLevel::TimeLog, &[&concat], &[]);
    }

    /// End the timer with the given label
    pub fn time_end(&mut self, label: &DomString) {
        let end = Instant::now();

        // The timer goes, so the label can be started again (spec section 1.4.3 step 3)
        let Some(timer) = self.timer_map.remove(label) else {
            let warning = format!("Timer '{}' does not exist", label.to_string_lossy());
            self.printer.print(LogLevel::Warn, &[&warning], &[]);
            return;
        };

        let concat = format!(
            "{}: {}ms",
            label.to_string_lossy(),
            end.saturating_duration_since(timer.start).as_millis()
        );
        self.printer.print(LogLevel::TimeEnd, &[&concat], &[]);
    }

    /// Logger (spec section 2.1). `first_is_string` says whether `args[0]` was a string: only
    /// a string is formatted.
    fn logger(&mut self, log_level: LogLevel, args: &[&dyn fmt::Display], first_is_string: bool) {
        if args.is_empty() {
            return;
        }

        let first = args[0];
        let rest = &args[1..];
        if rest.is_empty() {
            self.printer.print(log_level, &[&first], &[]);
            return;
        }

        self.printer
            .print(log_level, &[&self.formatter.format(args, first_is_string)], &[]);
    }
}

pub trait Printer {
    /// Prints the given data
    fn print(&mut self, log_level: LogLevel, args: &[&dyn fmt::Display], _options: &[&str]);
    /// Clears the console output (if possible)
    fn clear(&mut self);
    /// Notify the printer that the current group has ended
    fn end_group(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::{buffer::Buffer, writable_printer::WritablePrinter};
    use regex::Regex;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::thread::sleep;

    #[test]
    fn console() {
        let buffer = Rc::new(RefCell::new(Buffer::new()));
        let printer = WritablePrinter::new(Rc::clone(&buffer));
        let mut c = Console::new(Box::new(printer));

        c.log(&[&"some", &"data", &12i32], true);
        c.warn(&[&"Hello", &"World"], true);

        let out = buffer.borrow().try_to_string().unwrap();
        assert_eq!(
            out,
            "\
[log] some data 12\n\
[warn] Hello World\n\
"
        );
    }

    #[test]
    fn groups_and_timers() {
        let buffer = Rc::new(RefCell::new(Buffer::new()));
        let printer = WritablePrinter::new(Rc::clone(&buffer));
        let mut c = Console::new(Box::new(printer));

        c.clear();
        c.time(&"foo".into());
        c.group(&[&"foo"], true);
        c.warn(&[&"Hello", &"World"], true);
        c.group(&[&"bar"], true);
        c.warn(&[&"Hello", &"World"], true);
        c.group_end();
        c.warn(&[&"Hello", &"World"], true);
        c.clear();
        c.group_end();
        sleep(std::time::Duration::from_millis(123));
        c.time_end(&"foo".into());
        c.group_end();
        c.group_end();
        c.warn(&[&"Back", &"To root"], true);

        let out = buffer.borrow().try_to_string().unwrap();
        let re = Regex::new(
            r"^--- Clear ---
 > Expanded group: foo
 > \[warn\] Hello World
 >  > Expanded group: bar
 >  > \[warn\] Hello World
 > \[warn\] Hello World
--- Clear ---
foo: 1\d\dms - timer ended
\[warn\] Back To root
$",
        )
        .unwrap();
        assert!(re.is_match(&out));
    }

    #[test]
    fn labels_are_told_apart_by_code_units_and_print_lossy() {
        let buffer = Rc::new(RefCell::new(Buffer::new()));
        let printer = WritablePrinter::new(Rc::clone(&buffer));
        let mut c = Console::new(Box::new(printer));
        let lone = DomString::from_utf16(&[0xD800]);
        let other = DomString::from_utf16(&[0xDC00]);
        let replacement = DomString::from("\u{FFFD}");

        c.count(&lone);
        c.count(&replacement);
        c.count(&replacement);
        c.count_reset(&other);
        assert_eq!(c.count_map.get(&lone), Some(&1));
        assert_eq!(c.count_map.get(&replacement), Some(&2));
        assert_eq!(c.count_map.get(&other), None);

        c.time(&lone);
        c.time(&replacement);
        c.time(&lone);
        c.time_end(&other);
        c.time_end(&lone);

        let out = buffer.borrow().try_to_string().unwrap();
        let re = Regex::new(
            "^\\[warn\\] Timer '\u{FFFD}' already started
\\[warn\\] Timer '\u{FFFD}' does not exist
\u{FFFD}: \\d+ms - timer ended
$",
        )
        .unwrap();
        assert!(re.is_match(&out), "{out}");
    }

    #[test]
    fn time_end_removes_the_timer() {
        let buffer = Rc::new(RefCell::new(Buffer::new()));
        let printer = WritablePrinter::new(Rc::clone(&buffer));
        let mut c = Console::new(Box::new(printer));
        let lone = DomString::from_utf16(&[0xD800]);
        let replacement = DomString::from("\u{FFFD}");

        c.time(&"a".into());
        let first = c.timer_map.get(&"a".into()).map(|timer| timer.start);
        c.time(&"b".into());
        sleep(std::time::Duration::from_millis(100));
        c.time_end(&"a".into());
        c.time_end(&"a".into());
        c.time_log(&"a".into(), &[]);
        assert!(c.elapsed(&"b".into()).is_some_and(|ms| ms >= 100));
        // started again, so it times from here and not from the first start
        c.time(&"a".into());
        let again = c.timer_map.get(&"a".into()).map(|timer| timer.start);
        assert!(first
            .zip(again)
            .is_some_and(|(first, again)| again >= first + std::time::Duration::from_millis(100)));
        c.time_end(&"a".into());
        c.time_end(&"never".into());

        c.time(&lone);
        c.time(&replacement);
        c.time_end(&lone);
        assert!(c.elapsed(&replacement).is_some());
        c.time_log(&lone, &[]);

        let out = buffer.borrow().try_to_string().unwrap();
        let re = Regex::new(
            "^a: \\d{3,}ms - timer ended
\\[warn\\] Timer 'a' does not exist
\\[warn\\] Timer 'a' does not exist
a: \\d+ms - timer ended
\\[warn\\] Timer 'never' does not exist
\u{FFFD}: \\d+ms - timer ended
\\[warn\\] Timer '\u{FFFD}' does not exist
$",
        )
        .unwrap();
        assert!(re.is_match(&out), "{out}");
    }

    #[test]
    fn a_start_ahead_of_now_times_as_zero() {
        let buffer = Rc::new(RefCell::new(Buffer::new()));
        let printer = WritablePrinter::new(Rc::clone(&buffer));
        let mut c = Console::new(Box::new(printer));

        // a start later than now: on a wall clock that is what a step back gives
        c.time(&"x".into());
        let ahead = Instant::now() + std::time::Duration::from_secs(10);
        c.timer_map.get_mut(&"x".into()).unwrap().start = ahead;
        assert_eq!(c.elapsed(&"x".into()), Some(0));
        c.time_log(&"x".into(), &[]);
        c.time_end(&"x".into());
        assert!(c.timer_map.is_empty());

        let out = buffer.borrow().try_to_string().unwrap();
        // WritablePrinter leaves timeLog out
        assert_eq!(out, "x: 0ms - timer ended\n");
    }

    #[test]
    fn assertions() {
        let buffer = Rc::new(RefCell::new(Buffer::new()));
        let printer = WritablePrinter::new(Rc::clone(&buffer));
        let mut c = Console::new(Box::new(printer));

        c.assert(true, &[&"This assertion asserts"], true);
        c.assert(false, &[&"This assertion does not assert"], true);
        c.assert(true, &[], false);
        c.assert(false, &[], false);

        let out = buffer.borrow().try_to_string().unwrap();
        assert_eq!(
            out,
            "\
[assert] Assertion failed: This assertion does not assert\n\
[assert] Assertion failed\n\
"
        );
    }

    #[test]
    fn a_failed_assertion_prints_all_its_data() {
        let buffer = Rc::new(RefCell::new(Buffer::new()));
        let printer = WritablePrinter::new(Rc::clone(&buffer));
        let mut c = Console::new(Box::new(printer));

        c.assert(true, &[&"a", &"b"], true);
        c.assert(false, &[&"a", &"b"], true);
        c.assert(false, &[&1, &2], false);
        c.assert(false, &[&1], false);
        c.assert(false, &[&"a", &1, &true], true);
        c.assert(false, &[&"", &"b"], true);

        let out = buffer.borrow().try_to_string().unwrap();
        assert_eq!(
            out,
            "\
[assert] Assertion failed: a b\n\
[assert] Assertion failed 1 2\n\
[assert] Assertion failed 1\n\
[assert] Assertion failed: a 1 true\n\
[assert] Assertion failed:  b\n\
"
        );
    }

    /// Prints each call as one line: `[level] text`, at every level.
    struct Lines(Rc<RefCell<Vec<String>>>);

    impl Printer for Lines {
        fn print(&mut self, log_level: LogLevel, args: &[&dyn fmt::Display], _options: &[&str]) {
            let text: Vec<String> = args.iter().map(ToString::to_string).collect();
            self.0.borrow_mut().push(format!("[{log_level}] {}", text.join(" ")));
        }

        fn clear(&mut self) {}

        fn end_group(&mut self) {}
    }

    fn lines() -> (Console, Rc<RefCell<Vec<String>>>) {
        let lines = Rc::new(RefCell::new(Vec::new()));
        (Console::new(Box::new(Lines(Rc::clone(&lines)))), lines)
    }

    #[test]
    fn data_is_formatted_by_every_method_that_logs_it() {
        let (mut c, lines) = lines();

        c.log(&[&"%s!", &"x"], true);
        c.info(&[&"%d", &4.7], true);
        c.warn(&[&"a%cb", &"color: red"], true);
        c.error(&[&"%f", &"1e21"], true);
        c.debug(&[&"%s", &"a", &"b"], true);
        c.trace(&[&"%s!", &"x"], true);
        c.group(&[&"%s", &"g"], true);
        c.group_collapsed(&[&"%s", &"h"], true);
        c.assert(false, &[&"%s", &"x"], true);
        c.assert(false, &[&1, &"%s"], false);

        assert_eq!(
            *lines.borrow(),
            [
                "[log] x!",
                "[info] 4",
                "[warn] ab",
                "[error] 1e+21",
                "[debug] a b",
                "[trace] x!",
                "[group] g",
                "[groupcollapsed] h",
                "[assert] Assertion failed: x",
                "[assert] Assertion failed 1 %s",
            ]
        );
    }

    #[test]
    fn data_that_does_not_start_with_a_string_is_not_formatted() {
        let (mut c, lines) = lines();

        c.log(&[&"%s", &"x"], true);
        c.log(&[&"%s", &"x"], false);
        c.trace(&[&"%s", &"x"], false);
        c.group(&[&"%s", &"g"], false);
        c.log(&[&"%s"], true);

        assert_eq!(
            *lines.borrow(),
            ["[log] x", "[log] %s x", "[trace] %s x", "[group] %s g", "[log] %s"]
        );
    }

    #[test]
    fn data_keeps_its_whitespace() {
        let (mut c, lines) = lines();

        c.log(&[&"a", &"b  "], true);
        c.warn(&[&"%s ", &"x"], true);
        c.group(&[&"g", &""], true);

        assert_eq!(*lines.borrow(), ["[log] a b  ", "[warn] x ", "[group] g "]);
    }

    #[test]
    fn time_log_and_dirxml_do_not_format_what_log_formats() {
        let (mut c, lines) = lines();

        c.log(&[&"%s", &"x"], true);
        c.time_log_elapsed(&"t".into(), Some(1), &[&"%s", &"x"]);
        c.dirxml(&[&"%s", &"x"]);

        assert_eq!(*lines.borrow(), ["[log] x", "[timelog] t: 1ms %s x", "[dir] %s x"]);
    }

    #[test]
    fn a_table_is_printed_and_data_that_is_no_table_is_logged() {
        let buffer = Rc::new(RefCell::new(Buffer::new()));
        let printer = WritablePrinter::new(Rc::clone(&buffer));
        let mut c = Console::new(Box::new(printer));

        let row = Inspected::Object(vec![("x".to_owned(), Inspected::Primitive("1".to_owned()))], 0);
        c.table(&Inspected::Array(vec![row], 0), None);
        c.table(&Inspected::String("text".to_owned()), None);
        c.table(&Inspected::Primitive("1".to_owned()), Some(&["x".to_owned()]));

        let out = buffer.borrow().try_to_string().unwrap();
        assert_eq!(
            out,
            "\
[log] +---------+---+
| (index) | x |
+---------+---+
| 0       | 1 |
+---------+---+
[log] text
[log] 1
"
        );
    }

    #[test]
    fn table_reads_a_row_by_the_names_in_properties() {
        let buffer = Rc::new(RefCell::new(Buffer::new()));
        let printer = WritablePrinter::new(Rc::clone(&buffer));
        let mut c = Console::new(Box::new(printer));

        let row = |x: &str, y: &str| {
            Inspected::Object(
                vec![
                    ("x".to_owned(), Inspected::Primitive(x.to_owned())),
                    ("y".to_owned(), Inspected::Primitive(y.to_owned())),
                ],
                0,
            )
        };
        let data = Inspected::Array(vec![row("1", "2"), row("3", "4")], 0);
        c.table(&data, Some(&["y".to_owned(), "x".to_owned()]));

        let out = buffer.borrow().try_to_string().unwrap();
        assert_eq!(
            out,
            "\
[log] +---------+---+---+
| (index) | y | x |
+---------+---+---+
| 0       | 2 | 1 |
| 1       | 4 | 3 |
+---------+---+---+
"
        );
    }
}
