//! The `console` object, bound with `gosub_js_macros`.
//!
//! WebIDL makes `console` a namespace: functions on a plain object, callable detached.
//! `gosub_js` has neither namespaces nor per-realm data yet, so the state comes in through
//! the receiver: the host puts one instance of the interface `console` on the global, and
//! `const log = console.log; log("x")` throws where a browser logs.
//!
//! The spec's `any... data` arrives as text (ECMAScript ToString), which is what the
//! formatter works on. Where ToString throws, the call throws instead of logging:
//! `console.log(Symbol())`, an object whose `toString` throws. Not for an assertion that
//! holds: it returns before it looks at its data, as the spec says.

use std::cell::RefCell;
use std::fmt;

use gosub_js::{FromJs, JsResult, Runtime, Trace};
use gosub_js_macros::interface;

use super::{Console, Printer};

/// The data of `console`: a [`Console`] printing to the host.
pub struct ConsoleObject {
    console: RefCell<Console>,
}

impl ConsoleObject {
    #[must_use]
    pub fn new(printer: Box<dyn Printer>) -> Self {
        Self {
            console: RefCell::new(Console::new(printer)),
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

// SAFETY: holds no `Traced`
#[allow(unsafe_code)]
unsafe impl<R: Runtime> Trace<R> for ConsoleObject {
    fn trace(&self, _tracer: &mut R::Tracer<'_>) {}
}

fn displays(data: &[String]) -> Vec<&dyn fmt::Display> {
    data.iter().map(|text| text as &dyn fmt::Display).collect()
}

#[interface(name = "console")]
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
        let data = data
            .into_iter()
            .map(|value| <String as FromJs<'s, R>>::from_js(s, value))
            .collect::<JsResult<Vec<_>>>()?;
        self.with(|c| c.assert(condition, &displays(&data)));
        Ok(())
    }

    #[operation]
    fn clear(&self) {
        self.with(Console::clear);
    }

    #[operation]
    fn debug(&self, #[variadic] data: Vec<String>) {
        self.with(|c| c.debug(&displays(&data)));
    }

    #[operation]
    fn error(&self, #[variadic] data: Vec<String>) {
        self.with(|c| c.error(&displays(&data)));
    }

    #[operation]
    fn info(&self, #[variadic] data: Vec<String>) {
        self.with(|c| c.info(&displays(&data)));
    }

    #[operation]
    fn log(&self, #[variadic] data: Vec<String>) {
        self.with(|c| c.log(&displays(&data)));
    }

    // `properties` (a sequence<DOMString>) is not taken: the console ignores it
    #[operation]
    fn table(&self, #[optional] tabular_data: Option<String>) {
        if let Some(data) = tabular_data {
            self.with(|c| c.table(data, &[]));
        }
    }

    #[operation]
    fn trace(&self, #[variadic] data: Vec<String>) {
        self.with(|c| c.trace(&displays(&data)));
    }

    #[operation]
    fn warn(&self, #[variadic] data: Vec<String>) {
        self.with(|c| c.warn(&displays(&data)));
    }

    // `options` is not taken: the console ignores it
    #[operation]
    fn dir(&self, #[optional] item: Option<String>) {
        if let Some(item) = item {
            self.with(|c| c.dir(&item, &[]));
        }
    }

    #[operation]
    fn dirxml(&self, #[variadic] data: Vec<String>) {
        self.with(|c| c.dirxml(&displays(&data)));
    }

    #[operation]
    fn count(&self, #[optional(default = String::from("default"))] label: String) {
        self.with(|c| c.count(&label));
    }

    #[operation]
    fn count_reset(&self, #[optional(default = String::from("default"))] label: String) {
        self.with(|c| c.count_reset(&label));
    }

    #[operation]
    fn group(&self, #[variadic] data: Vec<String>) {
        self.with(|c| c.group(&displays(&data)));
    }

    #[operation]
    fn group_collapsed(&self, #[variadic] data: Vec<String>) {
        self.with(|c| c.group_collapsed(&displays(&data)));
    }

    #[operation]
    fn group_end(&self) {
        self.with(|c| {
            c.group_end();
        });
    }

    #[operation]
    fn time(&self, #[optional(default = String::from("default"))] label: String) {
        self.with(|c| c.time(&label));
    }

    #[operation]
    fn time_log(&self, #[optional(default = String::from("default"))] label: String, #[variadic] data: Vec<String>) {
        self.with(|c| c.time_log(&label, &displays(&data)));
    }

    #[operation]
    fn time_end(&self, #[optional(default = String::from("default"))] label: String) {
        self.with(|c| c.time_end(&label));
    }
}
