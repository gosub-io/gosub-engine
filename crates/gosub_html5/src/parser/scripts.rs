//! Running the document's scripts during the parse: inline and blocking classic ones where
//! they stand, `defer` and `async` ones and module scripts when the document has been parsed.
//! An external one gets its `load` or `error` event.

use crate::node::{HTML_NAMESPACE, SVG_NAMESPACE};
use crate::parser::Html5Parser;
use gosub_interface::config::HasDocument;
use gosub_interface::document::Document;
use gosub_interface::script::{
    DocumentReadiness, DomEvent, EventDetail, EventTarget, FetchedScript, Lent, LentDocument, ModuleScript,
    ScriptOrigin,
};
use gosub_shared::node::NodeId;
use gosub_shared::timing::Timer;
use log::warn;
use url::Url;
/// A script element the parser runs.
enum Script {
    Inline(String),
    External {
        url: String,
        when: ScriptTiming,
    },
    /// A module script, which runs after the parse ([`ScriptTiming::Defer`]) unless it is
    /// `async`.
    Module(Deferred, ScriptTiming),
}

/// A script kept for the end of the parse.
pub(crate) enum Deferred {
    /// A classic script at this URL.
    Classic(String),
    /// A module script at this URL.
    ExternalModule(String),
    /// An inline module script, with the line of the document its source starts on.
    InlineModule { source: String, line: u32 },
}

/// When an external script runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScriptTiming {
    /// Where it stands; the parse waits for it.
    Blocking,
    /// After the parse, once the stylesheets are in.
    Defer,
    /// After the parse for now, and without waiting for stylesheets.
    Async,
}

/// The JavaScript MIME type essences.
const JAVASCRIPT_MIME_TYPES: [&str; 16] = [
    "application/ecmascript",
    "application/javascript",
    "application/x-ecmascript",
    "application/x-javascript",
    "text/ecmascript",
    "text/javascript",
    "text/javascript1.0",
    "text/javascript1.1",
    "text/javascript1.2",
    "text/javascript1.3",
    "text/javascript1.4",
    "text/javascript1.5",
    "text/jscript",
    "text/livescript",
    "text/x-ecmascript",
    "text/x-javascript",
];

/// Whether a script element with this `type` attribute is a module script (HTML 4.12.1,
/// "the script's type").
fn is_module_script_type(type_attr: Option<&str>) -> bool {
    type_attr.is_some_and(|t| {
        t.trim_matches(|c: char| c.is_ascii_whitespace())
            .eq_ignore_ascii_case("module")
    })
}

/// Whether a script element with these `type` and `language` attributes is a classic
/// script: no type, or a JavaScript MIME type. A module or a data block is not.
pub fn is_classic_script_type(type_attr: Option<&str>, language: Option<&str>) -> bool {
    let is_javascript = |mime: &str| JAVASCRIPT_MIME_TYPES.iter().any(|js| mime.eq_ignore_ascii_case(js));

    match (type_attr, language) {
        (Some(""), _) | (None, None | Some("")) => true,
        // a type is matched after trimming, a language as it is written
        (Some(type_attr), _) => is_javascript(type_attr.trim_matches(|c: char| c.is_ascii_whitespace())),
        (None, Some(language)) => is_javascript(&format!("text/{language}")),
    }
}

/// Somewhere the parser can get an external script from, when it is time to run it.
///
/// Like [`StylesheetSource`]: the parser does not fetch, it asks and blocks.
pub trait ScriptSource: Send + Sync + std::fmt::Debug {
    /// Block until the script at `url` has been fetched, and answer with it.
    ///
    /// `None` for a script that could not be had; it must not hang instead.
    fn fetch_blocking(&self, url: &str) -> Option<FetchedScript>;

    /// Block until the image at `url` has been fetched and read, and answer with its natural
    /// width and height, for the `load` and `error` events of the page's `img` elements. `None`
    /// for one that could not be had or read; a source that fetches no images answers that for
    /// all. `referrer_policy` is the element's `referrerpolicy` attribute, `""` without one.
    fn image_size_blocking(&self, _url: &str, _referrer_policy: &str) -> Option<(u32, u32)> {
        None
    }
}

/// The document being parsed, lent to a script to read and change.
fn lend(document: &mut dyn std::any::Any) -> Lent<'_> {
    Lent {
        document: Some(LentDocument::Mut(document)),
        interaction: None,
        layout: None,
    }
}

impl<C: HasDocument> Html5Parser<'_, C> {
    /// Runs the script element whose end tag was just seen, if it is one this parser runs
    /// now: a classic script, inline or blocking, in a document whose scripts run. A `defer`
    /// or `async` script is kept for the end of the parse. Returns whether a script ran.
    ///
    /// A script that fails does not stop the parse; the host reports its own errors.
    pub(crate) fn run_script(&mut self, script: NodeId) -> bool {
        if self.script_host.is_none() || !self.scripts_run_here() {
            return false;
        }

        let mut spent = Timer::new(None);
        let ran = self.run_script_now(script);
        spent.end();
        self.script_us += spent.duration();

        ran
    }

    /// Whether a script element the parser has just closed can run at all: scripting is on,
    /// this is not a fragment, and the element is not in the contents of a template.
    fn scripts_run_here(&self) -> bool {
        if !self.scripting_enabled || self.is_fragment_case {
            return false;
        }
        // the contents of a template belong to a document that runs nothing
        let in_template =
            |id: &NodeId| node_tag!(self, *id) == "template" && node_ns!(self, *id) == Some(HTML_NAMESPACE);
        !self.open_elements.iter().any(in_template)
    }

    fn run_script_now(&mut self, script: NodeId) -> bool {
        match self.script_to_run(script) {
            Some(Script::Inline(source)) => {
                let origin = ScriptOrigin {
                    url: self.document_url(),
                    line: self.inline_source_line(&source),
                    element: Some(script),
                    muted_errors: false,
                };
                self.execute_script(&source, &origin)
            }
            Some(Script::External {
                url,
                when: ScriptTiming::Blocking,
            }) => self.run_external_script(script, &url),
            Some(Script::External { url, when }) => {
                self.deferred_scripts.push((script, Deferred::Classic(url), when));
                false
            }
            Some(Script::Module(module, when)) => {
                self.deferred_scripts.push((script, module, when));
                false
            }
            None => false,
        }
    }

    fn document_url(&self) -> String {
        self.document.url().map(|url| url.to_string()).unwrap_or_default()
    }

    /// The line of the document inline script `source` starts on, at its end tag.
    fn inline_source_line(&self, source: &str) -> u32 {
        // The tokenizer is just past the end tag; the source starts as many lines up as it
        // has line breaks.
        let end_line = u32::try_from(self.tokenizer.get_location().line).unwrap_or(0);
        let line_breaks = u32::try_from(source.matches('\n').count()).unwrap_or(0);
        end_line.saturating_sub(1).saturating_sub(line_breaks)
    }

    /// Fetches the graph of module script `script` and runs it, then fires `load` at an
    /// external one. One whose graph cannot be had is skipped, with an `error` event (HTML
    /// 4.12.1.1, "execute the script element"). `source` is an inline one's text; `origin.url`
    /// is the URL of an external one.
    fn run_module_script(&mut self, script: NodeId, source: Option<&str>, origin: &ScriptOrigin) {
        let script_source = self.script_source.clone();
        let fetch = |url: &str| {
            script_source
                .as_ref()
                .and_then(|source| source.fetch_blocking(url))
                .map(|script| script.source)
        };
        let graph = self
            .script_host
            .as_mut()
            .and_then(|host| host.fetch_module_graph(source, origin, &fetch));
        let Some(graph) = graph else {
            warn!("Could not load the module script {}", origin.url);
            self.fire_at_script(script, "error");
            return;
        };

        self.execute_module(&graph, origin);
        // its promise jobs come first: the script's run ends with a checkpoint
        self.script_checkpoint();
        if source.is_none() {
            self.fire_at_script(script, "load");
        }
    }

    fn execute_module(&mut self, module: &ModuleScript, origin: &ScriptOrigin) {
        let held = self.pin_held_nodes();
        if let Some(host) = self.script_host.as_mut() {
            if let Err(e) = host.execute_module_with(module, origin, lend(&mut *self.document)) {
                log::debug!("module script {} failed: {e}", origin.url);
            }
        }
        self.unpin(&held);
    }

    /// Fetches and runs external script `script`, then fires `load` at it. One that cannot be
    /// loaded is skipped, with an `error` event (HTML 4.12.1.1, "execute the script element").
    fn run_external_script(&mut self, script: NodeId, url: &str) -> bool {
        let Some(fetched) = self
            .script_source
            .as_ref()
            .and_then(|source| source.fetch_blocking(url))
        else {
            warn!("Could not load script from {url}");
            self.fire_at_script(script, "error");
            return false;
        };

        let origin = ScriptOrigin {
            url: url.to_owned(),
            line: 0,
            element: Some(script),
            muted_errors: fetched.muted_errors,
        };
        let ran = self.execute_script(&fetched.source, &origin);
        // its promise jobs come first: the script's run ends with a checkpoint
        self.script_checkpoint();
        self.fire_at_script(script, "load");
        ran
    }

    /// Fires `load` or `error`, a plain event that does not bubble, at script element `script`.
    fn fire_at_script(&mut self, script: NodeId, kind: &str) {
        if self.script_host.is_none() {
            return;
        }
        let event = DomEvent::new(EventTarget::Node(script), kind, false, false, EventDetail::Plain);
        let held = self.pin_held_nodes();
        if let Some(host) = self.script_host.as_mut() {
            if let Err(e) = host.dispatch_event(&event, lend(&mut *self.document)) {
                log::debug!("a {kind} listener of a script failed: {e}");
            }
        }
        self.unpin(&held);
    }

    fn execute_script(&mut self, source: &str, origin: &ScriptOrigin) -> bool {
        if self.script_host.is_none() {
            return false;
        }
        let held = self.pin_held_nodes();
        if let Some(host) = self.script_host.as_mut() {
            if let Err(e) = host.execute_with(source, origin, lend(&mut *self.document)) {
                log::debug!("script in {} failed: {e}", origin.url);
            }
        }
        self.unpin(&held);

        true
    }

    /// Pins the nodes the parser holds by id and goes on using: the open elements, the active
    /// formatting elements, and the head and form element pointers. A script can detach any of
    /// them, and the realm frees a detached tree nothing reaches; the parser still inserts into
    /// it, or clones it. Freeing happens only while a script runs, so they are pinned around
    /// each call. Returns what to unpin after it.
    fn pin_held_nodes(&mut self) -> Vec<NodeId> {
        let held: Vec<NodeId> = self
            .open_elements
            .iter()
            .copied()
            .chain(self.active_formatting_elements.iter().filter_map(|e| e.node_id()))
            .chain(self.head_element)
            .chain(self.form_element)
            .collect();
        for &id in &held {
            self.document.pin(id);
        }
        held
    }

    fn unpin(&mut self, held: &[NodeId]) {
        for &id in held {
            self.document.unpin(id);
        }
    }

    /// Tells the host how far the document has loaded.
    pub(crate) fn document_readiness(&mut self, readiness: DocumentReadiness) {
        if !self.scripting_enabled || self.is_fragment_case {
            return;
        }
        if let Some(host) = self.script_host.as_mut() {
            host.document_readiness(readiness, lend(&mut *self.document));
        }
    }

    /// Runs the `defer` and `async` scripts and the module scripts, in document order, now
    /// that the document has been parsed. `async` scripts do not run earlier than this yet.
    pub(crate) fn run_deferred_scripts(&mut self) {
        let mut settled = false;
        for (script, deferred, when) in std::mem::take(&mut self.deferred_scripts) {
            // a `defer` script waits for the stylesheets of the document, as a blocking
            // script does; an `async` one does not
            if when == ScriptTiming::Defer && !settled {
                self.settle_stylesheets();
                settled = true;
            }
            match &deferred {
                Deferred::Classic(url) => {
                    if self.run_external_script(script, url) {
                        self.script_checkpoint();
                    }
                }
                Deferred::ExternalModule(url) => {
                    let origin = ScriptOrigin {
                        url: url.clone(),
                        line: 0,
                        element: Some(script),
                        muted_errors: false,
                    };
                    self.run_module_script(script, None, &origin);
                }
                Deferred::InlineModule { source, line } => {
                    let origin = ScriptOrigin {
                        url: self.document_url(),
                        line: *line,
                        element: Some(script),
                        muted_errors: false,
                    };
                    self.run_module_script(script, Some(source), &origin);
                }
            }
        }
    }

    /// The promise jobs a script queued run once no script is on the stack.
    pub(crate) fn script_checkpoint(&mut self) {
        if self.script_host.is_none() {
            return;
        }
        let held = self.pin_held_nodes();
        if let Some(host) = self.script_host.as_mut() {
            if let Err(e) = host.microtask_checkpoint_with(lend(&mut *self.document)) {
                log::debug!("promise job failed: {e}");
            }
        }
        self.unpin(&held);
    }

    /// Whether an SVG script blocks the parser, and so waits for the stylesheets before it
    /// (HTML 4.2.7, "a style sheet that is blocking scripts").
    ///
    /// "Prepare the script element" (HTML 4.12.1.1) gives up on an empty script, an empty
    /// `href`, and a parse that runs nothing, before it can block. Of the types it prepares,
    /// only a classic script blocks: a module runs after parsing and an import map is
    /// registered at once. One with
    /// an `href` blocks only without `async` and `defer`. That part is Gecko's: SVG 2 gives
    /// the element neither attribute, and Blink ignores `defer` on it.
    pub(crate) fn svg_script_blocks(&self, script: NodeId) -> bool {
        if !self.scripts_run_here() {
            return false;
        }
        let attributes = self.document.attributes(script);
        let attribute = |name: &str| attributes.and_then(|a| a.get(name));

        if !is_classic_script_type(attribute("type"), attribute("language")) {
            return false;
        }
        // `href` wins over `xlink:href`, which is stored under its adjusted name
        if let Some(file) = attribute("href").or_else(|| attribute("xlink href")) {
            return !file.is_empty() && attribute("async").is_none() && attribute("defer").is_none();
        }

        self.document
            .children(script)
            .iter()
            .any(|&child| self.document.text_value(child).is_some_and(|text| !text.is_empty()))
    }

    /// What there is to run for a script element: `None` when it is neither a classic nor a
    /// module script, is a `nomodule` classic one, has nothing in it, or is external with
    /// nowhere to get it from.
    fn script_to_run(&self, script: NodeId) -> Option<Script> {
        let attributes = self.document.attributes(script);
        let attribute = |name: &str| attributes.and_then(|a| a.get(name));

        let module = is_module_script_type(attribute("type"));
        // a browser that runs modules leaves the fallback for those that do not
        if !module
            && (!is_classic_script_type(attribute("type"), attribute("language")) || attribute("nomodule").is_some())
        {
            return None;
        }
        // an SVG script names its file with `href`; those are not loaded yet
        let in_svg = node_ns!(self, script) == Some(SVG_NAMESPACE);
        // (`xlink:href` is stored under its adjusted name)
        if in_svg && (attribute("href").is_some() || attribute("xlink href").is_some()) {
            return None;
        }

        if let Some(src) = attribute("src").filter(|_| !in_svg) {
            self.script_source.as_ref()?;
            if src.is_empty() {
                return None;
            }
            // resolved the way a stylesheet link is
            let url = match Url::parse(src) {
                Ok(url) => url,
                Err(_) => self.document.url()?.join(src).ok()?,
            };

            if module {
                let when = if attribute("async").is_some() {
                    ScriptTiming::Async
                } else {
                    ScriptTiming::Defer
                };
                return Some(Script::Module(Deferred::ExternalModule(url.to_string()), when));
            }
            return Some(Script::External {
                url: url.to_string(),
                when: if attribute("async").is_some() {
                    ScriptTiming::Async
                } else if attribute("defer").is_some() {
                    ScriptTiming::Defer
                } else {
                    ScriptTiming::Blocking
                },
            });
        }

        let source: String = self
            .document
            .children(script)
            .iter()
            .filter_map(|&child| self.document.text_value(child))
            .collect();

        if source.is_empty() {
            return None;
        }
        if module {
            // an inline module is deferred too, unless it is `async` (HTML 4.12.1.1)
            let when = if attribute("async").is_some() {
                ScriptTiming::Async
            } else {
                ScriptTiming::Defer
            };
            let line = self.inline_source_line(&source);
            return Some(Script::Module(Deferred::InlineModule { source, line }, when));
        }
        Some(Script::Inline(source))
    }
}

#[cfg(test)]
mod script_tests {
    use std::sync::Arc;

    use super::*;
    use crate::document::builder::DocumentBuilderImpl;
    use crate::document::document_impl::DocumentImpl;
    use crate::parser::{Html5ParserOptions, StylesheetSource};
    use gosub_css3::system::Css3System;
    use gosub_interface::config::HasCssSystem;
    use gosub_interface::script::ScriptHost;
    use gosub_interface::script::{ScriptError, ScriptErrorKind, ScriptTerminator, ScriptValue};
    use gosub_shared::attributes::Attributes;
    use gosub_shared::byte_stream::{ByteStream, Encoding, Location};
    use parking_lot::Mutex;

    #[derive(Clone, Debug, PartialEq)]
    struct Config;

    impl HasCssSystem for Config {
        type CssSystem = Css3System;
    }
    impl HasDocument for Config {
        type Document = DocumentImpl<Self>;
    }

    #[derive(Clone, Debug, PartialEq)]
    enum Call {
        Execute {
            source: String,
            url: String,
            line: u32,
        },
        Checkpoint,
        /// The stylesheets the parser asked for.
        Sheets(Vec<String>),
        /// An event fired at a script element.
        Event(String),
    }

    /// Records what the parser asks of it. A source that starts with `throw` fails.
    struct Recorder(Arc<Mutex<Vec<Call>>>);

    impl ScriptHost for Recorder {
        fn execute_with(
            &mut self,
            source: &str,
            origin: &ScriptOrigin,
            _lent: Lent<'_>,
        ) -> std::result::Result<ScriptValue, ScriptError> {
            self.0.lock().push(Call::Execute {
                source: source.to_owned(),
                url: origin.url.clone(),
                line: origin.line,
            });
            if source.starts_with("throw") {
                return Err(ScriptError::new(ScriptErrorKind::Exception, "thrown"));
            }
            Ok(ScriptValue::Undefined)
        }

        /// An inline module that names `missing` imports what cannot be had; an external one is
        /// fetched with `fetch`. The graph is the module's text.
        fn fetch_module_graph(
            &mut self,
            source: Option<&str>,
            origin: &ScriptOrigin,
            fetch: &(dyn Fn(&str) -> Option<String> + Sync),
        ) -> Option<ModuleScript> {
            match source {
                Some(source) if source.contains("missing") => {
                    fetch("https://example.test/missing.js").map(ModuleScript)
                }
                Some(source) => Some(ModuleScript(source.to_owned())),
                None => fetch(&origin.url).map(ModuleScript),
            }
        }

        fn execute_module_with(
            &mut self,
            module: &ModuleScript,
            origin: &ScriptOrigin,
            _lent: Lent<'_>,
        ) -> std::result::Result<ScriptValue, ScriptError> {
            self.0.lock().push(Call::Execute {
                source: module.0.clone(),
                url: origin.url.clone(),
                line: origin.line,
            });
            Ok(ScriptValue::Undefined)
        }

        fn microtask_checkpoint_with(&mut self, _lent: Lent<'_>) -> std::result::Result<(), ScriptError> {
            self.0.lock().push(Call::Checkpoint);
            Ok(())
        }

        fn dispatch_event(&mut self, event: &DomEvent, _lent: Lent<'_>) -> std::result::Result<bool, ScriptError> {
            assert!(matches!(event.target, EventTarget::Node(_)) && !event.bubbles && !event.cancelable);
            self.0.lock().push(Call::Event(event.kind.clone()));
            Ok(true)
        }

        fn terminator(&self) -> ScriptTerminator {
            ScriptTerminator::noop()
        }
    }

    fn calls_with(html: &str, scripting_enabled: bool) -> Vec<Call> {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let options = Html5ParserOptions {
            scripting_enabled,
            stylesheets: None,
            scripts: Some(Box::new(Recorder(Arc::clone(&calls)))),
            script_sources: None,
        };

        let mut stream = ByteStream::from_str(html, Encoding::UTF8);
        let url = Url::parse("https://example.test/page.html").unwrap();
        let mut doc = DocumentBuilderImpl::new_document::<Config>(Some(url));
        let _ = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));

        let calls = calls.lock().clone();
        calls
    }

    /// The sources the parser ran for `html`, in order.
    fn sources(html: &str) -> Vec<String> {
        calls_with(html, true)
            .into_iter()
            .filter_map(|call| match call {
                Call::Execute { source, .. } => Some(source),
                _ => None,
            })
            .collect()
    }

    fn execute(source: &str, line: u32) -> Call {
        Call::Execute {
            source: source.to_owned(),
            url: "https://example.test/page.html".to_owned(),
            line,
        }
    }

    #[test]
    fn inline_scripts_run_in_document_order_each_followed_by_a_checkpoint() {
        let html = "<html><head><script>first()</script></head><body><p>x</p><script>second()</script></body></html>";

        assert_eq!(
            calls_with(html, true),
            [
                execute("first()", 0),
                Call::Checkpoint,
                execute("second()", 0),
                Call::Checkpoint
            ]
        );
    }

    #[test]
    fn a_failing_script_does_not_stop_the_next() {
        let html = "<script>throw 1</script><script>after()</script>";

        assert_eq!(
            calls_with(html, true),
            [
                execute("throw 1", 0),
                Call::Checkpoint,
                execute("after()", 0),
                Call::Checkpoint
            ]
        );
    }

    #[test]
    fn the_origin_has_the_line_the_source_starts_on() {
        let html = "<html>\n<body>\n<script>\na()\nb()\n</script>\n<script>c()</script>";

        assert_eq!(
            calls_with(html, true),
            [
                execute("\na()\nb()\n", 2),
                Call::Checkpoint,
                execute("c()", 6),
                Call::Checkpoint
            ]
        );
    }

    #[test]
    fn a_script_in_svg_runs() {
        assert_eq!(sources("<svg><script>inSvg()</script></svg>"), ["inSvg()"]);
        assert_eq!(
            sources("<svg><script href=\"a.js\">no()</script></svg>"),
            [] as [&str; 0]
        );
        assert_eq!(
            sources("<svg><script type=\"text/plain\">no()</script></svg>"),
            [] as [&str; 0]
        );
    }

    #[test]
    fn only_javascript_types_run() {
        let run = |attrs: &str| !sources(&format!("<script {attrs}>x()</script>")).is_empty();

        for attrs in [
            "",
            "type=\"\"",
            "type=\"text/javascript\"",
            "type=\" TEXT/JavaScript \"",
            "type=\"application/javascript\"",
            "type=\"application/ecmascript\"",
            "type=\"text/jscript\"",
            "language=\"\"",
            "language=\"JavaScript\"",
            "language=\"javascript1.5\"",
            // the type decides when both are there
            "type=\"text/javascript\" language=\"vbscript\"",
            // a module script, after the parse
            "type=\"module\"",
            "type=\" MODULE \"",
        ] {
            assert!(run(attrs), "<script {attrs}> did not run");
        }

        for attrs in [
            // the fallback for a browser without modules
            "nomodule",
            "type=\"text/javascript\" nomodule",
            "type=\"text/plain\"",
            "type=\"application/json\"",
            "type=\"importmap\"",
            "type=\"text/javascript; charset=utf-8\"",
            "type=\"javascript\"",
            "language=\"vbscript\"",
            "language=\" javascript\"",
            "type=\"text/plain\" language=\"javascript\"",
        ] {
            assert!(!run(attrs), "<script {attrs}> ran");
        }
    }

    #[test]
    fn external_and_empty_scripts_are_not_run_here() {
        assert_eq!(sources("<script src=\"a.js\">inline()</script>"), [] as [&str; 0]);
        assert_eq!(sources("<script src=\"\">inline()</script>"), [] as [&str; 0]);
        assert_eq!(sources("<script></script>"), [] as [&str; 0]);
    }

    #[test]
    fn a_script_in_a_template_does_not_run() {
        assert_eq!(
            sources("<template><script>inTemplate()</script></template><script>outside()</script>"),
            ["outside()"]
        );
        assert_eq!(
            sources("<template><div><script>nested()</script></div></template>"),
            [] as [&str; 0]
        );
    }

    #[test]
    fn nothing_runs_with_scripting_disabled() {
        assert_eq!(calls_with("<script>x()</script>", false), []);
    }

    #[test]
    fn nothing_runs_in_a_fragment() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let options = Html5ParserOptions {
            scripting_enabled: true,
            stylesheets: None,
            scripts: Some(Box::new(Recorder(Arc::clone(&calls)))),
            script_sources: None,
        };

        // the way innerHTML parses: a fresh document, with the context element made in it
        let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
        let context = doc.create_element("div", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
        let mut fragment = ByteStream::from_str("<script>inFragment()</script>", Encoding::UTF8);
        let _ =
            Html5Parser::<Config>::parse_fragment(&mut fragment, &mut doc, context, Some(options), Location::default());

        assert_eq!(*calls.lock(), []);
    }

    #[test]
    fn script_text_is_taken_as_written() {
        assert_eq!(
            sources("<script>if (a < b && c) { d('</p>') } // <!-- x</script>"),
            ["if (a < b && c) { d('</p>') } // <!-- x"]
        );
    }

    /// Records the element each script the parser runs comes with.
    struct Elements(Arc<Mutex<Vec<Option<NodeId>>>>);

    impl ScriptHost for Elements {
        fn execute_with(
            &mut self,
            _source: &str,
            origin: &ScriptOrigin,
            _lent: Lent<'_>,
        ) -> std::result::Result<ScriptValue, ScriptError> {
            self.0.lock().push(origin.element);
            Ok(ScriptValue::Undefined)
        }

        fn microtask_checkpoint_with(&mut self, _lent: Lent<'_>) -> std::result::Result<(), ScriptError> {
            Ok(())
        }

        fn terminator(&self) -> ScriptTerminator {
            ScriptTerminator::noop()
        }
    }

    #[test]
    fn each_script_runs_with_its_element() {
        let elements = Arc::new(Mutex::new(Vec::new()));
        let options = Html5ParserOptions {
            scripting_enabled: true,
            stylesheets: None,
            scripts: Some(Box::new(Elements(Arc::clone(&elements)))),
            script_sources: Some(Arc::new(Files::default())),
        };
        let mut stream = ByteStream::from_str(
            "<script id=i>inline()</script><script id=b src=\"/b.js\"></script>\
             <script id=d defer src=\"/d.js\"></script>",
            Encoding::UTF8,
        );
        let url = Url::parse("https://example.test/").unwrap();
        let mut doc = DocumentBuilderImpl::new_document::<Config>(Some(url));
        let _ = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));

        let id = |name: &str| doc.node_by_dom_id_in(NodeId::root(), &name.into());
        assert_eq!(*elements.lock(), [id("i"), id("b"), id("d")]);
        assert!(elements.lock().iter().all(Option::is_some));
    }

    /// Serves `/<name>.js` as `<name>()`, except `missing.js`. Records what was asked for.
    #[derive(Debug, Default)]
    struct Files(Mutex<Vec<String>>);

    impl ScriptSource for Files {
        fn fetch_blocking(&self, url: &str) -> Option<FetchedScript> {
            self.0.lock().push(url.to_owned());
            let name = url.strip_prefix("https://example.test/")?.strip_suffix(".js")?;

            (name != "missing").then(|| format!("{name}()").into())
        }
    }

    /// The scripts the parser ran for `html` as (source, url), and the URLs it fetched.
    fn external(html: &str) -> (Vec<(String, String)>, Vec<String>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let files = Arc::new(Files::default());
        let options = Html5ParserOptions {
            scripting_enabled: true,
            stylesheets: None,
            scripts: Some(Box::new(Recorder(Arc::clone(&calls)))),
            script_sources: Some(Arc::clone(&files) as Arc<dyn ScriptSource>),
        };

        let mut stream = ByteStream::from_str(html, Encoding::UTF8);
        let url = Url::parse("https://example.test/dir/page.html").unwrap();
        let mut doc = DocumentBuilderImpl::new_document::<Config>(Some(url));
        let _ = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));

        let ran = calls
            .lock()
            .iter()
            .filter_map(|call| match call {
                Call::Execute { source, url, line } => {
                    assert!(
                        *line == 0 || !url.ends_with(".js"),
                        "an external script starts on line 0"
                    );
                    Some((source.clone(), url.clone()))
                }
                _ => None,
            })
            .collect();
        let fetched = files.0.lock().clone();

        (ran, fetched)
    }

    /// A script with a `src` is run with its errors muted as its fetch says, an inline one
    /// never.
    #[test]
    fn a_fetched_script_is_muted_as_its_fetch_says() {
        /// Keeps the URL each script ran with, and whether its errors were muted.
        struct Muted(Arc<Mutex<Vec<(String, bool)>>>);

        impl ScriptHost for Muted {
            fn execute_with(
                &mut self,
                _: &str,
                origin: &ScriptOrigin,
                _: Lent<'_>,
            ) -> std::result::Result<ScriptValue, ScriptError> {
                self.0.lock().push((origin.url.clone(), origin.muted_errors));
                Ok(ScriptValue::Undefined)
            }

            fn microtask_checkpoint_with(&mut self, _: Lent<'_>) -> std::result::Result<(), ScriptError> {
                Ok(())
            }

            fn terminator(&self) -> ScriptTerminator {
                ScriptTerminator::noop()
            }
        }

        #[derive(Debug)]
        struct TwoSites;

        impl ScriptSource for TwoSites {
            fn fetch_blocking(&self, url: &str) -> Option<FetchedScript> {
                Some(FetchedScript {
                    source: String::new(),
                    muted_errors: !url.starts_with("https://example.test/"),
                })
            }
        }

        let ran = Arc::default();
        let options = Html5ParserOptions {
            scripting_enabled: true,
            stylesheets: None,
            scripts: Some(Box::new(Muted(Arc::clone(&ran)))),
            script_sources: Some(Arc::new(TwoSites)),
        };
        let html = "<script>inline()</script><script src=/own.js></script>\
                    <script src=https://other.test/a.js></script><script defer src=https://other.test/b.js></script>";
        let mut stream = ByteStream::from_str(html, Encoding::UTF8);
        let url = Url::parse("https://example.test/").unwrap();
        let mut doc = DocumentBuilderImpl::new_document::<Config>(Some(url));
        let _ = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));

        let expected = [
            ("https://example.test/", false),
            ("https://example.test/own.js", false),
            ("https://other.test/a.js", true),
            ("https://other.test/b.js", true),
        ];
        assert_eq!(*ran.lock(), expected.map(|(url, muted)| (url.to_owned(), muted)));
    }

    fn ran(html: &str) -> Vec<String> {
        external(html).0.into_iter().map(|(source, _)| source).collect()
    }

    #[test]
    fn a_blocking_external_script_runs_where_it_stands() {
        let (ran, fetched) =
            external("<script>before()</script><script src=\"/a.js\"></script><script>after()</script>");

        assert_eq!(
            ran,
            [
                ("before()".to_owned(), "https://example.test/dir/page.html".to_owned()),
                ("a()".to_owned(), "https://example.test/a.js".to_owned()),
                ("after()".to_owned(), "https://example.test/dir/page.html".to_owned()),
            ]
        );
        assert_eq!(fetched, ["https://example.test/a.js"]);
    }

    #[test]
    fn a_src_is_resolved_against_the_document() {
        let (_, fetched) = external(
            "<script src=\"rel.js\"></script><script src=\"../up.js\"></script>\
             <script src=\"https://example.test/abs.js\"></script>",
        );

        assert_eq!(
            fetched,
            [
                "https://example.test/dir/rel.js",
                "https://example.test/up.js",
                "https://example.test/abs.js"
            ]
        );
    }

    #[test]
    fn defer_and_async_scripts_run_after_the_parse_in_document_order() {
        let html = "<script defer src=\"/d1.js\"></script><script>inline1()</script>\
                    <script async src=\"/a1.js\"></script><script src=\"/block.js\"></script>\
                    <script defer src=\"/d2.js\"></script><script>inline2()</script>";

        assert_eq!(ran(html), ["inline1()", "block()", "inline2()", "d1()", "a1()", "d2()"]);
    }

    /// HTML 4.12.1.1: a module script is deferred, inline or not, unless it is `async`.
    #[test]
    fn module_scripts_run_after_the_parse_in_document_order_with_the_deferred_ones() {
        let html = "<script type=\"module\">inlineModule()</script><script defer src=\"/d1.js\"></script>\
                    <script>inline()</script><script type=\"module\" src=\"/m.js\"></script>\
                    <script type=\"module\" async src=\"/am.js\"></script>\
                    <script nomodule>fallback()</script><script nomodule src=\"/nm.js\"></script>";

        let (ran, fetched) = external(html);
        let ran: Vec<&str> = ran.iter().map(|(source, _)| source.as_str()).collect();
        assert_eq!(ran, ["inline()", "inlineModule()", "d1()", "m()", "am()"]);
        assert_eq!(
            fetched,
            [
                "https://example.test/d1.js",
                "https://example.test/m.js",
                "https://example.test/am.js"
            ]
        );
    }

    /// An external module script fires `load` after it ran; one whose graph cannot be had,
    /// inline or not, fires `error` and does not run.
    #[test]
    fn a_module_script_fires_load_or_error() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let options = Html5ParserOptions {
            scripting_enabled: true,
            stylesheets: None,
            scripts: Some(Box::new(Recorder(Arc::clone(&calls)))),
            script_sources: Some(Arc::new(Files::default())),
        };
        let mut stream = ByteStream::from_str(
            "<script type=\"module\" src=\"/m.js\"></script><script type=\"module\" src=\"/missing.js\"></script>\
             <script type=\"module\">import './missing.js'</script>\n<script type=\"module\">\nok()</script>",
            Encoding::UTF8,
        );
        let url = Url::parse("https://example.test/").unwrap();
        let mut doc = DocumentBuilderImpl::new_document::<Config>(Some(url));
        let _ = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));

        let seen: Vec<String> = calls
            .lock()
            .iter()
            .filter_map(|call| match call {
                Call::Execute { url, line, .. } => Some(format!("{url} {line}")),
                Call::Event(kind) => Some(kind.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            seen,
            [
                "https://example.test/m.js 0",
                "load",
                "error",
                "error",
                "https://example.test/ 1"
            ]
        );
    }

    #[test]
    fn each_script_is_followed_by_a_checkpoint() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let options = Html5ParserOptions {
            scripting_enabled: true,
            stylesheets: None,
            scripts: Some(Box::new(Recorder(Arc::clone(&calls)))),
            script_sources: Some(Arc::new(Files::default())),
        };
        let mut stream = ByteStream::from_str(
            "<script src=\"/a.js\"></script><script defer src=\"/d.js\"></script>",
            Encoding::UTF8,
        );
        let url = Url::parse("https://example.test/").unwrap();
        let mut doc = DocumentBuilderImpl::new_document::<Config>(Some(url));
        let _ = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));

        let kinds: Vec<&str> = calls
            .lock()
            .iter()
            .map(|call| match call {
                Call::Checkpoint => "checkpoint",
                Call::Event(_) => "event",
                _ => "other",
            })
            .collect();
        // the checkpoint of the script's run, then its load event's
        let one = ["other", "checkpoint", "event", "checkpoint"];
        assert_eq!(kinds, [one, one].concat());
    }

    /// HTML 4.12.1.1: an external script fires `load` after it ran, `error` when it could
    /// not be had.
    #[test]
    fn an_external_script_fires_load_or_error() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let options = Html5ParserOptions {
            scripting_enabled: true,
            stylesheets: None,
            scripts: Some(Box::new(Recorder(Arc::clone(&calls)))),
            script_sources: Some(Arc::new(Files::default())),
        };
        let mut stream = ByteStream::from_str(
            "<script src=\"/a.js\"></script><script src=\"/missing.js\"></script>\
             <script defer src=\"/missing.js\"></script>",
            Encoding::UTF8,
        );
        let url = Url::parse("https://example.test/").unwrap();
        let mut doc = DocumentBuilderImpl::new_document::<Config>(Some(url));
        let _ = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));

        let seen: Vec<String> = calls
            .lock()
            .iter()
            .filter_map(|call| match call {
                Call::Execute { url, .. } => Some(url.clone()),
                Call::Event(kind) => Some(kind.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(seen, ["https://example.test/a.js", "load", "error", "error"]);
    }

    #[test]
    fn a_script_that_cannot_be_loaded_is_skipped() {
        assert_eq!(
            ran(
                "<script src=\"/missing.js\"></script><script defer src=\"/missing.js\"></script>\
                 <script src=\"/a.js\"></script><script defer src=\"/d.js\"></script>"
            ),
            ["a()", "d()"]
        );
    }

    #[test]
    fn the_text_of_an_external_script_element_is_not_run() {
        assert_eq!(ran("<script src=\"/a.js\">inline()</script>"), ["a()"]);
        assert_eq!(ran("<script src=\"/missing.js\">inline()</script>"), [] as [&str; 0]);
    }

    #[test]
    fn external_scripts_that_are_not_fetched() {
        for html in [
            "<script src=\"\"></script>",
            "<script nomodule src=\"/a.js\"></script>",
            "<script type=\"text/plain\" src=\"/a.js\"></script>",
            "<template><script src=\"/a.js\"></script></template>",
            "<svg><script href=\"/a.js\"></script></svg>",
        ] {
            let (ran, fetched) = external(html);
            assert!(
                ran.is_empty() && fetched.is_empty(),
                "{html}: ran {ran:?}, fetched {fetched:?}"
            );
        }
    }

    #[test]
    fn href_only_names_a_file_on_an_svg_script() {
        assert_eq!(ran("<script href=\"/a.js\">inline()</script>"), ["inline()"]);
        assert_eq!(
            ran("<svg><script href=\"/a.js\">inline()</script></svg>"),
            [] as [&str; 0]
        );
        // an SVG `template` is not a template
        assert_eq!(
            ran("<svg><template><script>inSvg()</script></template></svg>"),
            ["inSvg()"]
        );
        // and `src` only on an HTML one
        assert_eq!(ran("<svg><script src=\"/a.js\">inSvg()</script></svg>"), ["inSvg()"]);
    }

    #[test]
    fn xlink_href_names_a_file_on_an_svg_script() {
        for html in [
            "<svg><script xlink:href=\"/a.js\">inline()</script></svg>",
            "<svg><script src=\"/ignored.js\" xlink:href=\"/a.js\">inline()</script></svg>",
        ] {
            let (ran, fetched) = external(html);
            assert!(
                ran.is_empty() && fetched.is_empty(),
                "{html}: ran {ran:?}, fetched {fetched:?}"
            );
        }
        // not an attribute of an HTML script
        assert_eq!(ran("<script xlink:href=\"/a.js\">inline()</script>"), ["inline()"]);
    }

    /// Records the stylesheets asked for in the same log as the scripts, and has none.
    #[derive(Debug)]
    struct Sheets(Arc<Mutex<Vec<Call>>>);

    impl StylesheetSource for Sheets {
        fn fetch_blocking(&self, urls: &[String]) -> Vec<Option<(String, Vec<u8>)>> {
            self.0.lock().push(Call::Sheets(urls.to_vec()));
            vec![None; urls.len()]
        }
    }

    #[test]
    fn deferred_scripts_wait_for_the_stylesheets() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let options = Html5ParserOptions {
            scripting_enabled: true,
            stylesheets: Some(Arc::new(Sheets(Arc::clone(&calls)))),
            scripts: Some(Box::new(Recorder(Arc::clone(&calls)))),
            script_sources: Some(Arc::new(Files::default())),
        };
        let mut stream = ByteStream::from_str(
            "<script defer src=\"/d.js\"></script><link rel=\"stylesheet\" href=\"/late.css\">",
            Encoding::UTF8,
        );
        let url = Url::parse("https://example.test/").unwrap();
        let mut doc = DocumentBuilderImpl::new_document::<Config>(Some(url));
        let _ = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));

        assert_eq!(
            *calls.lock(),
            [
                Call::Sheets(vec!["https://example.test/late.css".to_owned()]),
                Call::Execute {
                    source: "d()".to_owned(),
                    url: "https://example.test/d.js".to_owned(),
                    line: 0
                },
                Call::Checkpoint,
                Call::Event("load".to_owned()),
                Call::Checkpoint,
            ]
        );
    }

    /// What a parse with pending stylesheets asks for and runs: `sheets` or a script's source.
    fn with_late_sheet(html: &str) -> Vec<String> {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let options = Html5ParserOptions {
            scripting_enabled: true,
            stylesheets: Some(Arc::new(Sheets(Arc::clone(&calls)))),
            scripts: Some(Box::new(Recorder(Arc::clone(&calls)))),
            script_sources: Some(Arc::new(Files::default())),
        };
        let mut stream = ByteStream::from_str(html, Encoding::UTF8);
        let url = Url::parse("https://example.test/").unwrap();
        let mut doc = DocumentBuilderImpl::new_document::<Config>(Some(url));
        let _ = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));

        let calls = calls.lock();
        calls
            .iter()
            .filter_map(|call| match call {
                Call::Sheets(_) => Some("sheets".to_owned()),
                Call::Execute { source, .. } => Some(source.clone()),
                Call::Checkpoint | Call::Event(_) => None,
            })
            .collect()
    }

    #[test]
    fn async_scripts_do_not_wait_for_the_stylesheets() {
        const LINK: &str = "<link rel=\"stylesheet\" href=\"/late.css\">";

        assert_eq!(
            with_late_sheet(&format!("<script async src=\"/a1.js\"></script>{LINK}")),
            ["a1()"]
        );
        // `async` wins over `defer`
        assert_eq!(
            with_late_sheet(&format!("<script async defer src=\"/a1.js\"></script>{LINK}")),
            ["a1()"]
        );
        // only the deferred ones wait, and once
        assert_eq!(
            with_late_sheet(&format!(
                "<script async src=\"/a1.js\"></script><script defer src=\"/d1.js\"></script>\
                 <script async src=\"/a.js\"></script><script defer src=\"/d2.js\"></script>{LINK}"
            )),
            ["a1()", "sheets", "d1()", "a()", "d2()"]
        );
    }

    #[test]
    fn an_svg_script_runs_after_the_stylesheets_before_it() {
        assert_eq!(
            with_late_sheet("<link rel=\"stylesheet\" href=\"/a.css\"><svg><script>go()</script></svg>"),
            ["sheets", "go()"]
        );
    }

    #[test]
    fn defer_on_an_inline_script_changes_nothing() {
        assert_eq!(
            ran("<script defer>first()</script><script async>second()</script><script src=\"/a.js\"></script>"),
            ["first()", "second()", "a()"]
        );
    }

    /// A host that hands each script the document the parser lends it, and logs what it is
    /// told.
    type OnScript = Box<dyn FnMut(&mut DocumentImpl<Config>)>;

    struct OnDocument {
        on_script: OnScript,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl ScriptHost for OnDocument {
        fn execute_with(
            &mut self,
            source: &str,
            _origin: &ScriptOrigin,
            lent: Lent<'_>,
        ) -> std::result::Result<ScriptValue, ScriptError> {
            self.log.lock().push(source.to_owned());
            let Some(LentDocument::Mut(doc)) = lent.document else {
                panic!("{source}: no document lent to change");
            };
            (self.on_script)(doc.downcast_mut().expect("the parser's document"));
            Ok(ScriptValue::Undefined)
        }

        fn microtask_checkpoint_with(&mut self, lent: Lent<'_>) -> std::result::Result<(), ScriptError> {
            assert!(
                matches!(lent.document, Some(LentDocument::Mut(_))),
                "jobs are lent it too"
            );
            Ok(())
        }

        fn document_readiness(&mut self, readiness: DocumentReadiness, lent: Lent<'_>) {
            let lent = matches!(lent.document, Some(LentDocument::Mut(_)));
            self.log.lock().push(format!("{readiness:?} lent={lent}"));
        }

        fn terminator(&self) -> ScriptTerminator {
            ScriptTerminator::noop()
        }
    }

    /// Parses `html`, calling `on_script` with the document at each script. The document, and
    /// what the host was told.
    fn parse_lending(
        html: &str,
        on_script: impl FnMut(&mut DocumentImpl<Config>) + 'static,
    ) -> (DocumentImpl<Config>, Vec<String>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let options = Html5ParserOptions {
            scripting_enabled: true,
            stylesheets: None,
            scripts: Some(Box::new(OnDocument {
                on_script: Box::new(on_script),
                log: Arc::clone(&log),
            })),
            script_sources: None,
        };
        let mut stream = ByteStream::from_str(html, Encoding::UTF8);
        let url = Url::parse("https://example.test/page.html").unwrap();
        let mut doc = DocumentBuilderImpl::new_document::<Config>(Some(url));
        let _ = Html5Parser::<Config>::parse_document(&mut stream, &mut doc, Some(options));

        let log = log.lock().clone();
        (doc, log)
    }

    fn by_id(doc: &DocumentImpl<Config>, id: &str) -> Option<NodeId> {
        doc.node_by_dom_id_in(NodeId::root(), &id.into())
    }

    #[test]
    fn a_script_is_lent_the_document_as_parsed_so_far_and_its_change_stays() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let saw = Arc::clone(&seen);
        let (doc, _) = parse_lending("<p id=a>one</p><script>s()</script><p id=b>two</p>", move |doc| {
            saw.lock().push((by_id(doc, "a").is_some(), by_id(doc, "b").is_some()));
            let a = by_id(doc, "a").unwrap();
            doc.set_attribute(a, "class", "seen");
        });

        assert_eq!(*seen.lock(), [(true, false)]);
        let a = by_id(&doc, "a").unwrap();
        assert_eq!(doc.attributes(a).and_then(|a| a.get("class")), Some("seen"));
        assert!(by_id(&doc, "b").is_some());
    }

    #[test]
    fn the_nodes_the_parser_holds_are_pinned_while_a_script_runs() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let saw = Arc::clone(&seen);
        let html = "<html id=html><head id=head></head><body id=body>\
                    <form id=form><b id=b><p id=p><script>s()</script></p></b></form><i id=i>x</i>";
        let ids = ["html", "head", "body", "form", "b", "p", "i"];
        let (doc, _) = parse_lending(html, move |doc| {
            for id in ids {
                saw.lock()
                    .push((id, by_id(doc, id).is_some_and(|node| doc.is_pinned(node))));
            }
        });

        // open: html body form b p; the head and form pointers; b is a formatting element
        assert_eq!(
            *seen.lock(),
            [
                ("html", true),
                ("head", true),
                ("body", true),
                ("form", true),
                ("b", true),
                ("p", true),
                ("i", false)
            ]
        );
        for id in ids {
            let node = by_id(&doc, id).unwrap();
            assert!(!doc.is_pinned(node), "{id} let go after the script");
        }
    }

    #[test]
    fn an_open_element_a_script_detaches_is_not_freed_and_still_takes_content() {
        let kept = Arc::new(Mutex::new(None));
        let keep = Arc::clone(&kept);
        let (doc, _) = parse_lending("<div id=d><script>s()</script>after</div>", move |doc| {
            let div = by_id(doc, "d").unwrap();
            doc.detach(div);
            *keep.lock() = Some((div, doc.free_tree(div)));
        });

        let (div, freed) = kept.lock().unwrap();
        assert!(!freed, "pinned while open");
        assert!(doc.node_by_id(div).is_some());
        let text: String = doc
            .children(div)
            .iter()
            .filter_map(|&child| doc.text_value(child))
            .collect();
        assert_eq!(text, "after");
        assert_eq!(doc.parent(div), None);
    }

    #[test]
    fn the_host_hears_when_the_document_is_parsed_with_the_document_lent() {
        let (_, log) = parse_lending("<script>first()</script><p>x</p>", |_| {});

        assert_eq!(log, ["first()", "Interactive lent=true", "Complete lent=true"]);
    }
}
