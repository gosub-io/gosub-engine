//! Running page scripts somewhere behind an interface.
//!
//! The engine and the HTML parser talk to a script engine through [`ScriptHost`] only.
//! Source text goes in and plain data comes out: no script value, object or callback
//! crosses this interface, so nothing here names a script engine. What a script works on, the
//! document and what the user did to it, its owner lends for the call ([`Lent`]).

use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::interaction::InteractionState;
use gosub_shared::node::NodeId;

/// A script as it was fetched.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchedScript {
    pub source: String,
    /// See [`ScriptOrigin::muted_errors`].
    pub muted_errors: bool,
}

/// A script whose errors the page may see.
impl From<String> for FetchedScript {
    fn from(source: String) -> Self {
        Self {
            source,
            muted_errors: false,
        }
    }
}

/// Fetches the script at an absolute URL, blocking until it has it; `None` for one that
/// cannot be had. Called on a thread of the host's own, never the script thread.
pub type ScriptFetch = Arc<dyn Fn(&str) -> Option<FetchedScript> + Send + Sync>;

/// A module script whose graph has been fetched ([`ScriptHost::fetch_module_graph`]), to run
/// with [`ScriptHost::execute_module_with`]. What it holds is the host's name for the script's
/// module, and means nothing to anyone else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleScript(pub String);

/// Fetches the image at an absolute URL, blocking until it has it, and answers with its
/// natural width and height; `None` for one that cannot be had or read. The second argument is
/// the `img` element's `referrerpolicy` attribute, `""` without one. Called on a thread of the
/// host's own, never the script thread.
pub type ImageFetch = Arc<dyn Fn(&str, &str) -> Option<(u32, u32)> + Send + Sync>;

/// A request a page's script makes (`fetch`, `XMLHttpRequest`), as data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageRequest {
    pub method: String,
    /// Absolute.
    pub url: String,
    /// As the script set them; what a script may not set is the fetcher's to drop.
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

/// The answer to a [`PageRequest`]: any status, also an error one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageResponse {
    /// After redirects.
    pub url: String,
    pub status: u16,
    pub status_text: String,
    /// The headers a script may read: no `Set-Cookie`.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Makes a page's request, blocking until the response is complete; `None` for a network
/// error, which includes a request the page may not make. Called on a thread of the host's
/// own, never the script thread.
pub type PageFetch = Arc<dyn Fn(&PageRequest) -> Option<PageResponse> + Send + Sync>;

/// Where a script came from, for error messages and stack traces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptOrigin {
    /// The script's own URL, or the document's for an inline script.
    pub url: String,
    /// Line of the document the source starts on (0-based); 0 for an external script.
    pub line: u32,
    /// The script element the source is of, `None` for a script that is no element's: it is
    /// `document.currentScript` while the script runs.
    pub element: Option<NodeId>,
    /// HTML 8.1.4.1, "muted errors": a classic script that came from another origin without
    /// CORS. The page learns that it failed, not how: its text is not the page's to read.
    pub muted_errors: bool,
}

/// What a script evaluated to, as data.
#[derive(Clone, Debug, PartialEq)]
pub enum ScriptValue {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    /// A string, or a BigInt as its decimal text (`String(value)`): JSON has no form for one.
    String(String),
    /// Anything else, as JSON text. A value JSON has no form for (a function, a symbol) is
    /// [`Undefined`](ScriptValue::Undefined).
    Json(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptErrorKind {
    /// The source did not compile, or the script threw.
    Exception,
    /// Stopped through a [`ScriptTerminator`], or because a native function it called panicked.
    Terminated,
    /// Reached the host's memory limit.
    OutOfMemory,
    /// Nothing ran: scripting is off, or there is no engine to run it.
    Unavailable,
}

/// Why a script produced no value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptError {
    pub kind: ScriptErrorKind,
    pub message: String,
    /// Position in the source, both 1-based; 0 when unknown.
    pub line: u32,
    pub column: u32,
}

impl ScriptError {
    pub fn new(kind: ScriptErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            line: 0,
            column: 0,
        }
    }
}

impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{} (line {}, column {})", self.message, self.line, self.column)
        }
    }
}

impl std::error::Error for ScriptError {}

/// The severity of a line a script wrote to its console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleLevel {
    Debug,
    Log,
    Info,
    Warn,
    Error,
}

/// Where a page's console output goes. Called on the page's script thread.
pub type ConsoleSink = Arc<dyn Fn(ConsoleLevel, String) + Send + Sync>;

/// Limits for the host of one page.
#[derive(Clone, Copy, Debug)]
pub struct ScriptLimits {
    /// Heap size in bytes at which a script is ended.
    pub heap_bytes: usize,
    /// The engine starts no thread of its own. For a renderer process, which may not
    /// start any. The first initialization of the engine in the process decides: a host
    /// that asks for this after the engine started with threads fails.
    pub single_threaded: bool,
}

/// Stops the script a host is running. Can be used from any thread, which is the point:
/// the thread running the script is busy.
#[derive(Clone)]
pub struct ScriptTerminator(Arc<dyn Fn() + Send + Sync>);

impl ScriptTerminator {
    pub fn new(terminate: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(terminate))
    }

    /// For a host that never runs anything.
    pub fn noop() -> Self {
        Self::new(|| {})
    }

    pub fn terminate(&self) {
        (self.0)();
    }
}

impl fmt::Debug for ScriptTerminator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ScriptTerminator")
    }
}

/// The document a script runs on, as its owner holds it (`C::Document`), lent for one call.
pub enum LentDocument<'a> {
    /// The scripts may read and change it.
    Mut(&'a mut dyn Any),
    /// An `Arc<C::Document>` the owner shares with others: the scripts may read it, and a
    /// change throws.
    Shared(&'a dyn Any),
}

/// What the owner of a document lends its scripts for one call. The host gives it back when
/// the call returns; between calls the scripts have no document.
#[derive(Default)]
pub struct Lent<'a> {
    pub document: Option<LentDocument<'a>>,
    /// What the user did to the document, as its selectors read it (`:hover`, `:focus`).
    pub interaction: Option<&'a mut InteractionState>,
    /// What the scripts read of the page's layout. The realm holds it for the call and puts it
    /// back, so it owns what it answers from.
    pub layout: Option<&'a mut Box<dyn LayoutQuery>>,
}

/// The viewport as scripts see it (CSSOM View 4, 6), in CSS pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScriptViewport {
    /// The viewport, scroll bars included (`innerWidth`, `innerHeight`).
    pub width: f64,
    pub height: f64,
    /// How far the page is scrolled (`scrollX`, `scrollY`).
    pub scroll_x: f64,
    pub scroll_y: f64,
    /// Device pixels per CSS pixel.
    pub device_pixel_ratio: f64,
    /// The screen the page is shown on (`screen.width`, `screen.height`).
    pub screen_width: f64,
    pub screen_height: f64,
}

/// What a page's scripts read of its layout, answered by the owner of the document for the
/// document lent with it.
pub trait LayoutQuery {
    /// The viewport now.
    fn viewport(&self) -> ScriptViewport;

    /// The computed value of property `name` (lower case) of element `node` of `document`, or of
    /// its pseudo-element `pseudo` (`before`, `after`, ...): `""` for a property it does not
    /// know, and for an element not in the document. `document` is the document lent with this
    /// query (`C::Document`).
    fn computed_value(&mut self, document: &dyn Any, node: NodeId, pseudo: Option<&str>, name: &str) -> String;

    /// The properties the computed style of `node` (or of its `pseudo`) lists, in order: none
    /// for an element not in the document.
    fn property_names(&mut self, document: &dyn Any, node: NodeId, pseudo: Option<&str>) -> Vec<String>;
}

/// The layout of no page: a viewport of nothing, and no computed values. What a realm holds
/// while nothing is lent.
#[derive(Debug, Default)]
pub struct NoLayout;

impl LayoutQuery for NoLayout {
    fn viewport(&self) -> ScriptViewport {
        ScriptViewport {
            device_pixel_ratio: 1.0,
            ..ScriptViewport::default()
        }
    }

    fn computed_value(&mut self, _document: &dyn Any, _node: NodeId, _pseudo: Option<&str>, _name: &str) -> String {
        String::new()
    }

    fn property_names(&mut self, _document: &dyn Any, _node: NodeId, _pseudo: Option<&str>) -> Vec<String> {
        Vec::new()
    }
}

impl Lent<'_> {
    /// The same loan for a shorter call, so it can be lent again after it.
    pub fn reborrow(&mut self) -> Lent<'_> {
        Lent {
            document: match &mut self.document {
                Some(LentDocument::Mut(document)) => Some(LentDocument::Mut(&mut **document)),
                Some(LentDocument::Shared(document)) => Some(LentDocument::Shared(*document)),
                None => None,
            },
            interaction: self.interaction.as_deref_mut(),
            layout: self.layout.as_deref_mut(),
        }
    }
}

/// How far a document has loaded (HTML 3.1.3, "current document readiness").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentReadiness {
    Loading,
    /// Parsed; its deferred scripts are still to run.
    Interactive,
    Complete,
}

/// A mouse event the user caused, for the page's listeners (UI Events 3.5).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MouseInput {
    /// `mousedown`, `mouseup`, `click` or `dblclick`.
    pub kind: &'static str,
    /// The element it is fired at.
    pub target: NodeId,
    /// 0 for the main button, 1 the middle, 2 the secondary one.
    pub button: i16,
    /// Where it happened in the viewport, in CSS px.
    pub client_x: f64,
    pub client_y: f64,
    /// The click count.
    pub detail: i32,
}

/// What an event the engine fires is aimed at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventTarget {
    Window,
    Node(NodeId),
}

/// A keyboard event's members (UI Events 5.6.1), as the engine fills them in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyInit {
    pub key: String,
    pub code: String,
    /// The legacy `keyCode`; for `keypress`, the character's code, as `charCode` is.
    pub key_code: u32,
    pub char_code: u32,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
}

/// What an event carries beyond `Event`'s members, and so which interface it is made with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventDetail {
    /// An `Event`.
    Plain,
    Keyboard(KeyInit),
    /// A `FocusEvent`; `related` is the element focus came from or goes to.
    Focus {
        related: Option<NodeId>,
    },
    /// `hashchange`: the URL before and after the fragment navigation.
    HashChange {
        old_url: String,
        new_url: String,
    },
    /// `popstate`: the document is at `url` now, at a history entry of its own. `state` is the
    /// key its scripts keep the entry's state under ([`ScriptNavigation::Push`]); `None` for an
    /// entry without one; `gosub_js_api::history::NOT_THIS_DOCUMENTS` for an entry another
    /// document made.
    PopState {
        url: String,
        state: Option<u64>,
    },
}

/// A navigation a page's scripts ask of the tab that shows it (HTML 7.4.3, the `History`
/// interface). The scripts keep each entry's state themselves, under a key: the tab keeps
/// only the key, and gives it back when it returns to the entry (`EventDetail::PopState`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptNavigation {
    /// `pushState`: a new entry of the same document at `url`, after the current one.
    Push { url: String, state: u64 },
    /// `replaceState`: the current entry is at `url` now, with this state.
    Replace { url: String, state: u64 },
    /// `go(delta)`: that many entries back (negative) or forward; 0 reloads.
    Traverse(i32),
    /// `location.hash` and the like: the same document at `url`, another fragment of it. `push`
    /// is the key of the new entry's state; `None` keeps the current entry.
    Fragment { url: String, push: Option<u64> },
    /// `location.href` and the like: a navigation to `url`, as a link starts it; `replace`
    /// takes the current entry's place. `referrer_policy` is the one a clicked link asks
    /// for, as markup writes it (`no-referrer` for `rel="noreferrer"`); `None` leaves the
    /// document's.
    Navigate {
        url: String,
        replace: bool,
        referrer_policy: Option<String>,
    },
    /// A submit button's `click()`: `form` is submitted by `submitter`, its `submit` event
    /// fired and not canceled. The tab makes the request from the form's controls.
    Submit { form: NodeId, submitter: Option<NodeId> },
}

/// An event the engine fires at a page's listeners: the user typed, focus moved, the URL's
/// fragment changed. Data only, like everything else that crosses this interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DomEvent {
    pub target: EventTarget,
    pub kind: String,
    pub bubbles: bool,
    pub cancelable: bool,
    pub detail: EventDetail,
}

impl DomEvent {
    pub fn new(target: EventTarget, kind: &str, bubbles: bool, cancelable: bool, detail: EventDetail) -> Self {
        Self {
            target,
            kind: kind.to_owned(),
            bubbles,
            cancelable,
            detail,
        }
    }
}

/// A script engine with one global scope: what one document's scripts run in.
pub trait ScriptHost {
    /// Runs a classic script to completion, with what `lent` lends it. A script that is ended
    /// (terminated, or out of memory) takes the promise jobs queued since the last checkpoint
    /// with it, unrun. Its reactions to promises still pending stay, and run in the checkpoint
    /// of whatever settles them, on its time.
    fn execute_with(&mut self, source: &str, origin: &ScriptOrigin, lent: Lent<'_>)
        -> Result<ScriptValue, ScriptError>;

    /// [`execute_with`](ScriptHost::execute_with), with nothing lent.
    fn execute(&mut self, source: &str, origin: &ScriptOrigin) -> Result<ScriptValue, ScriptError> {
        self.execute_with(source, origin, Lent::default())
    }

    /// Fetches module script `source` (`None`: the one at `origin.url`) and every module it
    /// imports, and theirs, with `fetch`, and parses them; runs none. `fetch` blocks as
    /// [`ScriptFetch`] does and may be called from several threads at once. A module the
    /// document already has is not fetched again. `None` when one of them could not be had:
    /// nothing of the script runs, and its element gets `error` (HTML 8.1.4.2, "fetch the
    /// descendants of and link"). A module that does not parse is not that: running the
    /// script reports it.
    fn fetch_module_graph(
        &mut self,
        _source: Option<&str>,
        _origin: &ScriptOrigin,
        _fetch: &(dyn Fn(&str) -> Option<String> + Sync),
    ) -> Option<ModuleScript> {
        None
    }

    /// Runs module script `module`: links its graph and evaluates it, with what `lent` lends
    /// it. What the evaluation does after a top-level `await` runs in later checkpoints. An
    /// error for a module of the graph that did not parse, a link error, and what the
    /// evaluation threw before its first `await`; [`ScriptValue::Undefined`] otherwise.
    fn execute_module_with(
        &mut self,
        _module: &ModuleScript,
        _origin: &ScriptOrigin,
        _lent: Lent<'_>,
    ) -> Result<ScriptValue, ScriptError> {
        Err(ScriptError::new(
            ScriptErrorKind::Unavailable,
            "module scripts are not supported",
        ))
    }

    /// Runs the promise jobs the scripts so far have queued, with what `lent` lends them.
    fn microtask_checkpoint_with(&mut self, lent: Lent<'_>) -> Result<(), ScriptError>;

    /// [`microtask_checkpoint_with`](ScriptHost::microtask_checkpoint_with), with nothing lent.
    fn microtask_checkpoint(&mut self) -> Result<(), ScriptError> {
        self.microtask_checkpoint_with(Lent::default())
    }

    /// The document `lent` lends has reached `readiness`. Fires what HTML fires then
    /// (`readystatechange`; `DOMContentLoaded` and the window's `load` at `Complete`), which
    /// runs the page's listeners.
    fn document_readiness(&mut self, _readiness: DocumentReadiness, _lent: Lent<'_>) {}

    /// Fires `event` at its target in the document `lent` lends, then runs the promise jobs its
    /// listeners queued. False when a listener canceled it: its default action is not done.
    fn dispatch_mouse_with(&mut self, _event: &MouseInput, _lent: Lent<'_>) -> Result<bool, ScriptError> {
        Ok(true)
    }

    /// How long until a timer the scripts set is due: zero when one is, `None` when none is
    /// set.
    fn next_timer(&mut self) -> Option<Duration> {
        None
    }

    /// Runs the timer callbacks that are due, each followed by its microtask checkpoint, with
    /// what `lent` lends them. Only an ending (time or memory) is an error.
    fn run_timers_with(&mut self, _lent: Lent<'_>) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Fires `event` at the listeners of the document `lent` lends, then runs the promise jobs
    /// they queued. False when a listener canceled it. Without listeners, a document or a
    /// realm, nothing runs and it is not canceled. Only an ending (time or memory) is an error.
    fn dispatch_event(&mut self, _event: &DomEvent, _lent: Lent<'_>) -> Result<bool, ScriptError> {
        Ok(true)
    }

    /// What fetches the scripts a script inserts (`<script src>`) from now on. Without it,
    /// they fail to load.
    fn fetch_scripts_with(&mut self, _fetch: ScriptFetch) {}

    /// What fetches the images of the page's `img` elements for their `load` and `error`
    /// events from now on. Without it, an image fires neither.
    fn fetch_images_with(&mut self, _fetch: ImageFetch) {}

    /// What makes the requests of the page's scripts (`fetch`, `XMLHttpRequest`) from now on.
    /// Without it, each one is a network error.
    fn fetch_requests_with(&mut self, _fetch: PageFetch) {}

    /// A handle that ends the running script with [`ScriptErrorKind::Terminated`].
    fn terminator(&self) -> ScriptTerminator;

    /// Drops a request to end a script that came too late for the script it was meant
    /// for, so it does not end the next one. For whoever times the scripts, before the
    /// time of the next one starts: a request made after this call counts.
    fn forget_termination(&mut self) {}

    /// A script of this host was ended for reaching the heap limit. What the page keeps alive
    /// stays in the heap, so its next script may reach the limit again, and an engine may take
    /// the process down for that (V8 does, after a few times). The owner then drops the host
    /// and runs none of the page's scripts again.
    fn out_of_memory(&self) -> bool {
        false
    }
}

/// Runs nothing: every script evaluates to undefined. For where scripting is off or no
/// engine is compiled in.
#[derive(Clone, Copy, Debug, Default)]
pub struct NullScriptHost;

impl ScriptHost for NullScriptHost {
    fn execute_with(
        &mut self,
        _source: &str,
        _origin: &ScriptOrigin,
        _lent: Lent<'_>,
    ) -> Result<ScriptValue, ScriptError> {
        Ok(ScriptValue::Undefined)
    }

    fn microtask_checkpoint_with(&mut self, _lent: Lent<'_>) -> Result<(), ScriptError> {
        Ok(())
    }

    fn terminator(&self) -> ScriptTerminator {
        ScriptTerminator::noop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn the_null_host_runs_nothing() {
        // through `dyn`, the way the engine holds a host
        let mut host: Box<dyn ScriptHost> = Box::new(NullScriptHost);

        let value = host.execute("throw new Error('never runs')", &ScriptOrigin::default());
        assert_eq!(value, Ok(ScriptValue::Undefined));
        assert_eq!(host.microtask_checkpoint(), Ok(()));
        host.terminator().terminate();
    }

    #[test]
    fn a_terminator_reaches_its_host_from_another_thread() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let terminator = ScriptTerminator::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        });

        let copy = terminator.clone();
        let joined = std::thread::spawn(move || copy.terminate()).join();
        terminator.terminate();

        assert!(joined.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn an_error_shows_its_position_when_it_has_one() {
        let mut error = ScriptError::new(ScriptErrorKind::Exception, "ReferenceError: x is not defined");
        assert_eq!(error.to_string(), "ReferenceError: x is not defined");

        error.line = 3;
        error.column = 7;
        assert_eq!(error.to_string(), "ReferenceError: x is not defined (line 3, column 7)");
    }
}
