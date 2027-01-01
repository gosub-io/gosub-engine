//! Running scripts for a tab's page.
//!
//! The thread is `gosub_script_thread`'s and the host `gosub_js_host`'s, which is written
//! against `gosub_js` and names no script engine. This picks the engine ([`page_host`]) and
//! connects the thread to the parse of a document ([`DocumentScripts`]). Without the `js`
//! feature no host is made and no JavaScript crate is linked: a document still gets its
//! thread.

use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;

use gosub_interface::script::{ConsoleLevel, ScriptError, ScriptHost, ScriptNavigation, ScriptValue};

use crate::html::DocumentParse;

pub(crate) use gosub_interface::script::{ConsoleSink, ScriptLimits};
pub(crate) use gosub_script_thread::{fire_event, page_listens, unavailable, ErrorSink, Lender, ScriptThread, Scripts};

#[cfg(feature = "js")]
mod storage;
#[cfg(test)]
pub(crate) mod test_gate;

#[cfg(feature = "js")]
pub(crate) use storage::page_storage;

/// What a page's `localStorage` and `sessionStorage` open: the engine's storage areas for an
/// origin. A build without a script engine has none to give.
#[cfg(feature = "js")]
pub(crate) type PageStorage = gosub_js_api::storage::Opener;
#[cfg(not(feature = "js"))]
pub(crate) type PageStorage = std::convert::Infallible;

/// Where the history entries and traversals a page's scripts ask for go: the tab worker.
pub(crate) type NavigationSink = Arc<dyn Fn(ScriptNavigation) + Send + Sync>;

/// The engine's script host for a page whose document is `C`'s, or why there is none. The
/// document reaches the scripts lent per call. Without `storage`, reading `localStorage` throws.
/// What they ask of the tab goes to `navigate`; without one it is only logged.
#[cfg(feature = "js")]
pub(crate) fn page_host<C: crate::html::RenderConfiguration>(
    limits: ScriptLimits,
    navigator: &Navigator,
    console: ConsoleSink,
    storage: Option<PageStorage>,
    navigate: Option<NavigationSink>,
) -> Result<Box<dyn ScriptHost>, ScriptError> {
    // what the owner of a document lent to be changed holds in its place meanwhile
    let stand_in = gosub_html5::document::builder::DocumentBuilderImpl::new_document::<C>(None);
    let mut host = gosub_js_host::JsHost::<gosub_js_v8::V8>::new(limits, console)?
        .navigator(&navigator.user_agent, &navigator.language)?
        .lends(gosub_js_host::Lending::new(stand_in));
    if let Some(storage) = storage {
        host = host.storage(storage);
    }
    if let Some(navigate) = navigate {
        host = host.navigates(move |navigation| navigate(navigation));
    }
    Ok(Box::new(host))
}

#[cfg(not(feature = "js"))]
#[allow(clippy::extra_unused_type_parameters)] // the same call as with `js`
pub(crate) fn page_host<C: crate::html::RenderConfiguration>(
    _limits: ScriptLimits,
    _navigator: &Navigator,
    _console: ConsoleSink,
    _storage: Option<PageStorage>,
    _navigate: Option<NavigationSink>,
) -> Result<Box<dyn ScriptHost>, ScriptError> {
    Err(unavailable("this build has no JavaScript engine (cargo feature `js`)"))
}

/// What `navigator` tells a page's scripts.
#[cfg_attr(not(feature = "js"), allow(dead_code))] // nothing reads it without an engine
#[derive(Clone, Debug)]
pub(crate) struct Navigator {
    pub user_agent: String,
    /// A language tag, such as `en-US`.
    pub language: String,
}

impl Navigator {
    /// The `User-Agent` the page was fetched with, and the first language of its
    /// `Accept-Language`; `en-US` when it names none.
    pub(crate) fn new(user_agent: String, accept_language: Option<&str>) -> Self {
        let language = accept_language
            .and_then(|langs| langs.split(',').next())
            .and_then(|lang| lang.split(';').next())
            .map(str::trim)
            .filter(|lang| !lang.is_empty() && *lang != "*")
            .unwrap_or("en-US")
            .to_owned();
        Self { user_agent, language }
    }
}

/// A page's console line in the engine's own log.
#[cfg_attr(not(feature = "js"), allow(dead_code))] // nothing writes to a console without an engine
pub(crate) fn log_console(level: ConsoleLevel, text: &str) {
    match level {
        ConsoleLevel::Debug => log::debug!(target: "console", "{text}"),
        ConsoleLevel::Log | ConsoleLevel::Info => log::info!(target: "console", "{text}"),
        ConsoleLevel::Warn => log::warn!(target: "console", "{text}"),
        ConsoleLevel::Error => log::error!(target: "console", "{text}"),
    }
}

/// A page's script thread as the parse of its document sees it: the parse runs there, whether
/// or not its scripts do. `on_error` gets the scripts that fail.
#[derive(Clone)]
pub(crate) struct DocumentScripts {
    pub thread: Arc<ScriptThread>,
    /// Whether the document's scripts run: off, it is parsed there without a host.
    pub scripts_run: bool,
    /// How long one script may run.
    pub limit: Duration,
    pub on_error: ErrorSink,
}

impl std::fmt::Debug for DocumentScripts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocumentScripts")
            .field("scripts_run", &self.scripts_run)
            .field("limit", &self.limit)
            .finish()
    }
}

impl crate::html::ScriptHostSource for DocumentScripts {
    fn parse_on_thread(&self, parse: DocumentParse) -> Result<BoxFuture<'static, ()>, ScriptError> {
        let parsed = self
            .thread
            .parse_on_thread(parse, self.limit, Arc::clone(&self.on_error))?;

        Ok(Box::pin(parsed))
    }

    fn runs_scripts(&self) -> bool {
        self.scripts_run
    }
}

/// `ScriptValue` as the JSON an embedder gets. JSON has no undefined and no NaN or
/// infinity: those are null.
pub(crate) fn to_json(value: ScriptValue) -> serde_json::Value {
    use serde_json::Value;

    match value {
        ScriptValue::Undefined | ScriptValue::Null => Value::Null,
        ScriptValue::Bool(b) => Value::Bool(b),
        ScriptValue::Number(n) => serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number),
        ScriptValue::String(s) => Value::String(s),
        ScriptValue::Json(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
    }
}

/// What a panic said, as far as it says anything: its message, when it has one.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    payload
        .downcast_ref::<&'static str>()
        .map_or_else(|| "panic with non-string payload".to_owned(), |text| (*text).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_as_json() {
        use serde_json::json;

        assert_eq!(to_json(ScriptValue::Undefined), json!(null));
        assert_eq!(to_json(ScriptValue::Null), json!(null));
        assert_eq!(to_json(ScriptValue::Bool(true)), json!(true));
        assert_eq!(to_json(ScriptValue::Number(2.0)), json!(2.0));
        assert_eq!(to_json(ScriptValue::Number(f64::NAN)), json!(null));
        assert_eq!(to_json(ScriptValue::String("a".to_owned())), json!("a"));
        assert_eq!(to_json(ScriptValue::Json(r#"{"a":[1]}"#.to_owned())), json!({"a": [1]}));
    }

    #[test]
    fn navigator_language_is_the_first_accepted_language() {
        let language = |accept: Option<&str>| Navigator::new(String::new(), accept).language;
        assert_eq!(language(Some("nl-NL,nl;q=0.9,en;q=0.8")), "nl-NL");
        assert_eq!(language(Some(" fr-CH ;q=1, fr")), "fr-CH");
        assert_eq!(language(Some("*")), "en-US");
        assert_eq!(language(Some("")), "en-US");
        assert_eq!(language(None), "en-US");
    }

    #[cfg(not(feature = "js"))]
    #[test]
    fn a_build_without_js_has_no_host() {
        let error = page_host::<crate::html::DefaultRenderConfig>(
            ScriptLimits {
                heap_bytes: 1 << 20,
                single_threaded: false,
            },
            &Navigator::new(String::new(), None),
            Arc::new(|_, _| {}),
            None,
            None,
        )
        .err()
        .unwrap();
        assert_eq!(error.kind, gosub_interface::script::ScriptErrorKind::Unavailable);
    }
}
