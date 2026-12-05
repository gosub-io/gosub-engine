//! `console` for page scripts: `gosub_js_api`'s console, bound with `gosub_js_macros` as a
//! namespace, on the global object.

use std::fmt;
use std::sync::Arc;

use gosub_interface::script::ConsoleLevel;
use gosub_js::{JsResult, PropertyFlags, Runtime, Scope};
use gosub_js_api::console::{ConsoleObject, LogLevel, Printer};

/// Where a page's console output goes. Called on the script thread.
pub type ConsoleSink = Arc<dyn Fn(ConsoleLevel, String) + Send + Sync>;

/// Puts `console` on the global object. Its output goes to `sink`.
pub(crate) fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, sink: ConsoleSink) -> JsResult<()> {
    let global = s.global();
    // before any page script, so the realm's own: a symbol prints through it
    let string = s.get(global, "String")?;
    let string = s.root(string);
    let console = ConsoleObject::new(Box::new(SinkPrinter { sink, depth: 0 })).with_string(string);
    let namespace = s.new_namespace::<ConsoleObject>(console)?;

    // as WebIDL defines a namespace on the global: not enumerable
    s.define(
        global,
        "console",
        namespace.into(),
        PropertyFlags {
            writable: true,
            enumerable: false,
            configurable: true,
        },
    )
}

/// Hands what the console prints to the sink, one message per call, indented by group.
struct SinkPrinter {
    sink: ConsoleSink,
    depth: usize,
}

impl Printer for SinkPrinter {
    fn print(&mut self, log_level: LogLevel, args: &[&dyn fmt::Display], _options: &[&str]) {
        let text = args.iter().map(ToString::to_string).collect::<Vec<_>>().join(" ");
        let text = format!("{}{text}", "  ".repeat(self.depth));

        let level = match log_level {
            LogLevel::Debug => ConsoleLevel::Debug,
            LogLevel::Info => ConsoleLevel::Info,
            LogLevel::Warn | LogLevel::CountReset => ConsoleLevel::Warn,
            LogLevel::Error | LogLevel::Assert => ConsoleLevel::Error,
            LogLevel::Group | LogLevel::GroupCollapsed => {
                // the label itself is outside the group it opens
                self.depth += 1;
                ConsoleLevel::Log
            }
            _ => ConsoleLevel::Log,
        };

        (self.sink)(level, text);
    }

    fn clear(&mut self) {
        self.depth = 0;
    }

    fn end_group(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }
}
