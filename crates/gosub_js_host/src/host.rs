//! The page's script host on a `gosub_js` runtime.

use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gosub_interface::script::{
    ConsoleSink, DocumentReadiness, DomEvent, FetchedScript, ImageFetch, Lent, LentDocument, ModuleScript, MouseInput,
    PageFetch, PageRequest, PageResponse, ScriptError, ScriptErrorKind, ScriptFetch, ScriptHost, ScriptLimits,
    ScriptNavigation, ScriptOrigin, ScriptTerminator, ScriptValue,
};
use gosub_js::{
    Caught, Ended, JsResult, Position, ProcessOptions, Realm, RealmOptions, Root, Runtime, Scope, Terminator, ValueKind,
};
use gosub_js_api::blob::BlobUrls;
use gosub_js_dom::Lending;
use gosub_shared::node::NodeId;

use crate::console;
use crate::modules::{self, Modules};
use gosub_script_thread::unavailable;

/// The most timer callbacks one [`ScriptHost::run_timers_with`] runs.
const TIMERS_PER_TURN: usize = 64;

/// How often the thread looks for an inserted script or a response that came, while one is on
/// its way.
const LOAD_POLL: Duration = Duration::from_millis(10);

/// The most inserted scripts, page requests and images fetched at once; the rest wait for one
/// of those threads.
const FETCHES_AT_ONCE: usize = 6;

/// The most of those threads that fetch images, so a script or request never waits behind all
/// of the page's images.
const IMAGES_AT_ONCE: usize = 4;

/// The most page requests whose reply the realm has not taken: waiting for a thread, on one,
/// or come back. One more is a network error at once.
const REQUESTS_OPEN: usize = 256;

/// The most bytes of responses that came and wait for the realm; a response that does not fit
/// is a network error, its body let go. Like request bodies they are out of the script heap.
const REPLY_BYTES_WAITING: usize = 64 * 1024 * 1024;

/// The most bytes of request bodies that wait for a thread; a request whose body does not fit
/// is a network error at once. The bodies are out of the script heap, under no other limit.
const BODY_BYTES_WAITING: usize = 16 * 1024 * 1024;

/// What a fetch thread does.
enum Job {
    /// The script the page inserted as `element`, at `url`.
    Script {
        element: NodeId,
        url: String,
        fetch: ScriptFetch,
    },
    /// The module at `url`, for an `import()`.
    Module { url: String, fetch: ScriptFetch },
    /// The image of `img` element `element`, at `url`, for its request `generation`, under the
    /// element's `referrerpolicy`.
    Image {
        element: NodeId,
        generation: u64,
        url: String,
        referrer_policy: String,
        fetch: ImageFetch,
    },
    /// A request of the page's scripts (`fetch`, `XMLHttpRequest`), by its id.
    Request {
        id: u64,
        request: PageRequest,
        fetch: PageFetch,
    },
}

impl Job {
    fn fetch(self) -> Came {
        match self {
            Job::Script { element, url, fetch } => {
                let script = fetch(&url);
                Came::Script(element, url, script)
            }
            Job::Module { url, fetch } => {
                let script = fetch(&url);
                Came::Module(url, script.map(|script| script.source))
            }
            Job::Image {
                element,
                generation,
                url,
                referrer_policy,
                fetch,
            } => Came::Image(element, generation, fetch(&url, &referrer_policy)),
            Job::Request { id, request, fetch } => Came::Request(id, fetch(&request)),
        }
    }

    /// What came of a job that cannot be done.
    fn failed(self) -> Came {
        match self {
            Job::Script { element, url, .. } => Came::Script(element, url, None),
            Job::Module { url, .. } => Came::Module(url, None),
            Job::Image {
                element, generation, ..
            } => Came::Image(element, generation, None),
            Job::Request { id, .. } => Came::Request(id, None),
        }
    }
}

/// What a fetch thread brought back, for the script thread.
enum Came {
    /// The element, its script's URL, and the script, or `None` when it could not be had.
    Script(NodeId, String, Option<FetchedScript>),
    /// A module's URL and its text, or `None` when it could not be had.
    Module(String, Option<String>),
    /// An `img` element, the generation of its request, and the image's natural size, or
    /// `None` when it could not be had or read.
    Image(NodeId, u64, Option<(u32, u32)>),
    /// A request's id and its response, or `None` for a network error.
    Request(u64, Option<PageResponse>),
    /// Requests were refused at once (id 0): the realm fails every one refused before it. In
    /// `came` once at most, so a page that makes requests without end grows only its heap.
    Refused,
}

/// The bytes of a response held for the realm.
fn reply_bytes(response: &PageResponse) -> usize {
    let headers: usize = response
        .headers
        .iter()
        .map(|(name, value)| name.len() + value.len())
        .sum();
    response.body.len() + headers + response.url.len() + response.status_text.len()
}

/// The scripts the page inserts with a `src`, the requests of its scripts and the images of
/// its `img` elements: fetched on at most [`FETCHES_AT_ONCE`] threads of their own, and handed
/// to the realm on the script thread when they came ([`ScriptHost::run_timers_with`]). A
/// script or request waiting goes before an image.
#[derive(Default)]
struct Loads {
    fetch: parking_lot::Mutex<Option<ScriptFetch>>,
    images: parking_lot::Mutex<Option<ImageFetch>>,
    requests: parking_lot::Mutex<Option<PageFetch>>,
    /// The id of the last request.
    last_request: AtomicU64,
    /// Jobs waiting or running.
    pending: AtomicUsize,
    waiting: parking_lot::Mutex<Waiting>,
    came: parking_lot::Mutex<VecDeque<Came>>,
    /// The bytes of the responses in `came`; changed under its lock.
    reply_bytes: AtomicUsize,
    /// Whether `came` holds [`Came::Refused`].
    refused: AtomicBool,
    /// The image requests started and not yet taken by the realm, which delay the window's
    /// `load` (HTML 4.8.4.3).
    images_open: AtomicUsize,
}

/// The jobs no fetch thread took yet, how many requests are open ([`REQUESTS_OPEN`]), how many
/// bytes the bodies of the waiting ones have, and how many of those threads run.
#[derive(Default)]
struct Waiting {
    jobs: VecDeque<Job>,
    /// The image jobs, taken only when no other job waits.
    images: VecDeque<Job>,
    requests: usize,
    body_bytes: usize,
    threads: usize,
    /// The threads fetching an image now, at most [`IMAGES_AT_ONCE`].
    image_threads: usize,
}

/// The bytes of a request's body; none for another job.
fn body_bytes(job: &Job) -> usize {
    match job {
        Job::Request { request, .. } => request.body.as_ref().map_or(0, Vec::len),
        Job::Script { .. } | Job::Module { .. } | Job::Image { .. } => 0,
    }
}

impl Loads {
    /// Starts the fetch of the script for `element` at `url`.
    fn start(self: &Arc<Self>, element: NodeId, url: Option<String>) {
        let fetch = self.fetch.lock().clone();
        let (Some(url), Some(fetch)) = (url, fetch) else {
            self.came.lock().push_back(Came::Script(element, String::new(), None));
            return;
        };
        self.queue(Job::Script { element, url, fetch });
    }

    /// Starts the fetch of the module at `url`.
    fn start_module(self: &Arc<Self>, url: String) {
        let fetch = self.fetch.lock().clone();
        let Some(fetch) = fetch else {
            self.came.lock().push_back(Came::Module(url, None));
            return;
        };
        self.queue(Job::Module { url, fetch });
    }

    /// Starts fetching the image of `element` for its request `generation`; an `img` with no
    /// URL to fetch fails at once. A host with nothing to fetch images with fires nothing: the
    /// image may well show, so it must not get an `error`: false then.
    fn start_image(
        self: &Arc<Self>,
        element: NodeId,
        generation: u64,
        url: Option<String>,
        referrer_policy: String,
    ) -> bool {
        let Some(url) = url else {
            self.images_open.fetch_add(1, Ordering::SeqCst);
            self.came.lock().push_back(Came::Image(element, generation, None));
            return true;
        };
        let Some(fetch) = self.images.lock().clone() else {
            return false;
        };
        self.images_open.fetch_add(1, Ordering::SeqCst);
        self.queue(Job::Image {
            element,
            generation,
            url,
            referrer_policy,
            fetch,
        });
        true
    }

    /// Starts `request` and gives the id its response comes back under, or 0 when it is
    /// refused at once ([`Came::Refused`]).
    fn request(self: &Arc<Self>, request: PageRequest) -> u64 {
        let fetch = self.requests.lock().clone();
        // a page that makes requests without end must not queue them without end
        let full = {
            let waiting = self.waiting.lock();
            let body = request.body.as_ref().map_or(0, Vec::len);
            waiting.requests >= REQUESTS_OPEN || waiting.body_bytes + body > BODY_BYTES_WAITING
        };
        match fetch {
            Some(fetch) if !full => {
                let id = self.last_request.fetch_add(1, Ordering::Relaxed) + 1;
                self.queue(Job::Request { id, request, fetch });
                id
            }
            _ => {
                if !self.refused.swap(true, Ordering::SeqCst) {
                    self.came.lock().push_back(Came::Refused);
                }
                0
            }
        }
    }

    /// Puts what a fetch thread brought back in `came`; a response that does not fit
    /// [`REPLY_BYTES_WAITING`] becomes a network error.
    fn arrive(&self, came: Came) {
        let mut queue = self.came.lock();
        let came = match came {
            Came::Request(id, Some(response)) => {
                let bytes = reply_bytes(&response);
                let held = self.reply_bytes.load(Ordering::SeqCst);
                if held + bytes > REPLY_BYTES_WAITING {
                    log::debug!("request {id}: {bytes} bytes do not fit next to the {held} waiting for the realm");
                    Came::Request(id, None)
                } else {
                    self.reply_bytes.store(held + bytes, Ordering::SeqCst);
                    Came::Request(id, Some(response))
                }
            }
            came => came,
        };
        queue.push_back(came);
    }

    /// The next thing that came, for the realm: what it holds is no longer counted.
    fn take(&self) -> Option<Came> {
        let came = {
            let mut queue = self.came.lock();
            let came = queue.pop_front()?;
            if let Came::Request(_, Some(response)) = &came {
                self.reply_bytes.fetch_sub(reply_bytes(response), Ordering::SeqCst);
            }
            came
        };
        match &came {
            Came::Request(..) => self.waiting.lock().requests -= 1,
            // before the realm fails those refused so far: one refused after it gets a new one
            Came::Refused => self.refused.store(false, Ordering::SeqCst),
            Came::Image(..) => {
                self.images_open.fetch_sub(1, Ordering::SeqCst);
            }
            Came::Script(..) | Came::Module(..) => {}
        }
        Some(came)
    }

    /// Runs `job` on a fetch thread, or queues it while [`FETCHES_AT_ONCE`] run: a page that
    /// inserts scripts or makes requests without end must not start a thread for each.
    fn queue(self: &Arc<Self>, job: Job) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        let mut waiting = self.waiting.lock();
        if matches!(job, Job::Request { .. }) {
            waiting.requests += 1;
            waiting.body_bytes += body_bytes(&job);
        }
        let image = matches!(job, Job::Image { .. });
        if let Job::Image { element, .. } = &job {
            // a request of the same img still waiting is no longer current: it goes, so an img
            // whose src changes without end queues one job, not one per change
            let element = *element;
            let before = waiting.images.len();
            waiting
                .images
                .retain(|queued| !matches!(queued, Job::Image { element: e, .. } if *e == element));
            let dropped = before - waiting.images.len();
            self.pending.fetch_sub(dropped, Ordering::SeqCst);
            self.images_open.fetch_sub(dropped, Ordering::SeqCst);
            waiting.images.push_back(job);
        } else {
            waiting.jobs.push_back(job);
        }
        // a thread started for an image while IMAGES_AT_ONCE fetch one would find nothing to do
        if waiting.threads >= FETCHES_AT_ONCE || image && waiting.image_threads >= IMAGES_AT_ONCE {
            return;
        }
        waiting.threads += 1;
        drop(waiting);
        let loads = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("script-fetch".to_owned())
            .spawn(move || loads.fetch_waiting());
        if let Err(e) = spawned {
            log::warn!("no thread to fetch scripts: {e}");
            let mut waiting = self.waiting.lock();
            waiting.threads -= 1;
            // the threads still running take what waits; without one it cannot be had
            if waiting.threads == 0 {
                // still open: they leave `requests` when the realm takes their failure
                let mut failed: Vec<_> = waiting.jobs.drain(..).collect();
                failed.extend(waiting.images.drain(..));
                waiting.body_bytes = 0;
                drop(waiting);
                for job in failed {
                    self.came.lock().push_back(job.failed());
                    self.pending.fetch_sub(1, Ordering::SeqCst);
                }
            }
        }
    }

    /// A fetch thread: does what waits until nothing does, or only images do while
    /// [`IMAGES_AT_ONCE`] threads fetch one.
    fn fetch_waiting(&self) {
        loop {
            let next = {
                let mut waiting = self.waiting.lock();
                let mut next = waiting.jobs.pop_front();
                if next.is_none() && waiting.image_threads < IMAGES_AT_ONCE {
                    next = waiting.images.pop_front();
                }
                match &next {
                    Some(job @ Job::Request { .. }) => waiting.body_bytes -= body_bytes(job),
                    Some(Job::Image { .. }) => waiting.image_threads += 1,
                    Some(Job::Script { .. } | Job::Module { .. }) => {}
                    // under the same lock as the push in `queue`, so a job queued just now
                    // is taken here or gets a thread there; an image left waiting is taken by
                    // a thread that fetches one now, when it is done
                    None => waiting.threads -= 1,
                }
                next
            };
            let Some(job) = next else {
                return;
            };
            let image = matches!(job, Job::Image { .. });
            // in `came` before it leaves `pending`, so the thread never sees neither
            self.arrive(job.fetch());
            if image {
                self.waiting.lock().image_threads -= 1;
            }
            self.pending.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// When the thread should look again: now when something came, soon while something is
    /// on its way.
    fn next(&self) -> Option<Duration> {
        // `pending` first: a job is in `came` before it leaves `pending`, so one that ends
        // between the two reads is seen in `came`
        let pending = self.pending.load(Ordering::SeqCst);
        if !self.came.lock().is_empty() {
            Some(Duration::ZERO)
        } else if pending > 0 {
            Some(LOAD_POLL)
        } else {
            None
        }
    }
}

/// A page's [`ScriptHost`] on the runtime `R`: one realm, with `console` and `DOMException`
/// on its global, and the page's `document` once one is lent ([`JsHost::lends`]).
pub struct JsHost<R: Runtime> {
    realm: R::Realm,
    /// `JSON.stringify` as the realm started with it, for a script's value: a page can
    /// replace the global one.
    stringify: Root<R>,
    /// Where the realm finds the document its owner lends each call.
    lending: Option<Lending>,
    dom: Dom,
    /// What the host last said of the document, for a DOM installed after it.
    readiness: DocumentReadiness,
    /// The document is parsed and its window's `load` waits for its images.
    load_held: bool,
    /// Where `localStorage` and `sessionStorage` come from, given the document's URL.
    storage: Option<gosub_js_api::storage::Opener>,
    loads: Arc<Loads>,
    /// What the realm's replies to its requests go to (`gosub_js_api::fetch::deliver`), once it
    /// has `fetch`.
    replies: Option<Root<R>>,
    /// Where the history entries and traversals the page's scripts ask for go.
    navigate: Option<Rc<dyn Fn(ScriptNavigation)>>,
    /// The document's module map.
    modules: Modules<R>,
    /// Settles an `import()` with a module's namespace once its evaluation has
    /// ([`settle_import`]).
    settle_import: Root<R>,
    /// [`ScriptLimits::single_threaded`]: the module graph is fetched on this thread.
    single_threaded: bool,
    /// The document's blob URLs, which every fetch of the host looks in first.
    blobs: BlobUrls,
}

/// Whether the realm has its `document`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dom {
    /// Installed at the first call that lends a document to change: the realm claims it.
    Waiting,
    Installed,
    /// Installing failed; the realm runs without one.
    Failed,
}

impl<R: Runtime> JsHost<R> {
    /// A host whose console output goes to `sink`.
    ///
    /// Fails when the engine was already started and is not known to have the restrictions
    /// this host asks for: jitless, and `limits.single_threaded`
    /// ([`Runtime::process_options`]). An engine started with the same or stricter ones is
    /// taken.
    pub fn new(limits: ScriptLimits, sink: ConsoleSink) -> Result<Self, ScriptError> {
        // Interpreter only: no executable memory, which a sandboxed renderer may not map.
        let wanted = ProcessOptions {
            jitless: true,
            single_threaded: limits.single_threaded,
            ..Default::default()
        };
        // the first initialization in a process decides
        if !R::init(&wanted) {
            // what the engine does not report is not confirmed
            let active = R::process_options().unwrap_or_default();
            let mut missing = Vec::new();
            if wanted.jitless && !active.jitless {
                missing.push("jitless");
            }
            if wanted.single_threaded && !active.single_threaded {
                missing.push("single_threaded");
            }
            if !missing.is_empty() {
                return Err(unavailable(&format!(
                    "the engine was already started, and is not known to be {}",
                    missing.join(" and ")
                )));
            }
        }

        let mut realm = R::Realm::new(&RealmOptions {
            heap_limit: Some(limits.heap_bytes),
        })
        .map_err(|e| unavailable(&format!("no realm: {e}")))?;

        let blobs = BlobUrls::default();
        let (stringify, settle_import) = realm.enter(|s| {
            s.try_catch(|s| console::install::<R>(s, sink))
                .map_err(|e| unavailable(&format!("no console: {}", caught_text::<R>(e))))?;
            // also where there is no document: an API without one throws it too
            s.try_catch(|s| gosub_js_api::dom_exception::install::<R>(s))
                .map_err(|e| unavailable(&format!("no DOMException: {}", caught_text::<R>(e))))?;
            s.try_catch(|s| {
                gosub_js_api::window::install_performance::<R>(s)?;
                gosub_js_api::window::install_queue_microtask::<R>(s)?;
                gosub_js_api::url::install::<R>(s)?;
                gosub_js_api::base64::install::<R>(s)?;
                gosub_js_api::text_encoding::install::<R>(s)?;
                gosub_js_api::blob::install::<R>(s, blobs.clone())?;
                gosub_js_api::window::install_message_channel::<R>(s)?;
                // run by the page's script thread when they are due (`run_timers_with`)
                gosub_js_api::timers::install_on_clock::<R>(s)?;
                gosub_js_api::window::install_idle_callbacks::<R>(s)
            })
            .map_err(|e| unavailable(&format!("no window: {}", caught_text::<R>(e))))?;
            let stringify = s
                .try_catch(|s| json_stringify::<R>(s))
                .map_err(|e| unavailable(&format!("no JSON.stringify: {}", caught_text::<R>(e))))?;
            let settle_import = s
                .try_catch(|s| settle_import::<R>(s))
                .map_err(|e| unavailable(&format!("no import(): {}", caught_text::<R>(e))))?;
            Ok::<_, ScriptError>((stringify, settle_import))
        })?;

        Ok(Self {
            realm,
            stringify,
            lending: None,
            dom: Dom::Waiting,
            readiness: DocumentReadiness::Loading,
            load_held: false,
            storage: None,
            loads: Arc::default(),
            replies: None,
            navigate: None,
            modules: Modules::default(),
            settle_import,
            single_threaded: limits.single_threaded,
            blobs,
        })
    }

    /// The page's document reaches the realm through `lending`, lent for each call. A call
    /// that lends a document of another type than `lending`'s lends none.
    #[must_use]
    pub fn lends(mut self, lending: Lending) -> Self {
        self.lending = Some(lending);
        self
    }

    /// The realm's `localStorage` and `sessionStorage` are what `open` gives for the URL of the
    /// document, once one is lent. Without, reading them throws a `SecurityError`.
    #[must_use]
    pub fn storage(mut self, open: gosub_js_api::storage::Opener) -> Self {
        self.storage = Some(open);
        self
    }

    /// The history entries and traversals the page's scripts ask for (`history.pushState`,
    /// `history.back()`) go to `navigate`, which runs inside the script's call. Without it
    /// they are only logged.
    #[must_use]
    pub fn navigates(mut self, navigate: impl Fn(ScriptNavigation) + 'static) -> Self {
        self.navigate = Some(Rc::new(navigate));
        self
    }

    /// Gives the realm `navigator`, which says `user_agent` and `language`.
    pub fn navigator(mut self, user_agent: &str, language: &str) -> Result<Self, ScriptError> {
        self.realm.enter(|s| {
            s.try_catch(|s| gosub_js_api::window::install_navigator::<R>(s, user_agent, language))
                .map_err(|e| unavailable(&format!("no navigator: {}", caught_text::<R>(e))))
        })?;
        Ok(self)
    }

    /// Runs `run` with what `lent` lends in the realm's hands. The first document lent to be
    /// changed gets the realm its `document`.
    fn with_lent<T>(&mut self, lent: Lent<'_>, run: impl FnOnce(&mut Self) -> T) -> T {
        let Some(lending) = self.lending.clone() else {
            return run(self);
        };
        let Lent {
            document,
            interaction,
            layout,
        } = lent;
        let to_change = matches!(document, Some(LentDocument::Mut(_)));
        lending.lend(document, interaction, layout, || {
            // a loan the lending refused (another type, or one already out) installs nothing
            if to_change && self.dom == Dom::Waiting && lending.lent_to_change() {
                self.install_dom(&lending);
            }
            run(self)
        })
    }

    fn install_dom(&mut self, lending: &Lending) {
        let installed = self.realm.enter(|s| {
            s.try_catch(|s| gosub_js_dom::install_lent::<R>(s, lending))
                .map_err(|e| caught_text::<R>(e))
        });
        self.dom = match installed {
            Ok(()) => {
                let sink = self.navigate.clone();
                self.realm.enter(|s| {
                    let navigate = move |navigation| asked(sink.as_deref(), navigation);
                    if let Err(e) = s.try_catch(|s| gosub_js_dom::install_location::<R>(s, navigate)) {
                        log::warn!("the page's scripts run without a location: {}", caught_text::<R>(e));
                    }
                });
                let refused: gosub_js_api::storage::Opener = Box::new(|_| None);
                let open = self.storage.as_ref().unwrap_or(&refused);
                self.realm.enter(|s| {
                    if let Err(e) = s.try_catch(|s| gosub_js_dom::install_storage::<R>(s, open)) {
                        log::warn!("the page's scripts run without storage: {}", caught_text::<R>(e));
                    }
                });
                let loads = Arc::clone(&self.loads);
                let send: gosub_js_api::fetch::Sender = Box::new(move |request| loads.request(page_request(request)));
                self.replies = self.realm.enter(|s| {
                    s.try_catch(|s| gosub_js_api::fetch::install::<R>(s, send))
                        .map_err(|e| log::warn!("the page's scripts run without fetch: {}", caught_text::<R>(e)))
                        .ok()
                });
                let loads = Arc::clone(&self.loads);
                let loader: Rc<gosub_js_dom::Loader> = Rc::new(move |element, url| loads.start(element, url));
                self.realm.enter(|s| {
                    let _ = s.try_catch(|s| gosub_js_dom::set_script_loader::<R>(s, loader));
                });
                let loads = Arc::clone(&self.loads);
                let images: Rc<gosub_js_dom::ImageLoader> = Rc::new(move |element, generation, url, policy| {
                    loads.start_image(element, generation, url, policy)
                });
                self.realm.enter(|s| {
                    let _ = s.try_catch(|s| gosub_js_dom::set_image_loader::<R>(s, images));
                });
                let readiness = self.readiness;
                self.realm.enter(|s| {
                    let _ = s.try_catch(|s| gosub_js_dom::set_readiness::<R>(s, readiness));
                });
                Dom::Installed
            }
            Err(e) => {
                log::warn!("the page's scripts run without a document: {e}");
                Dom::Failed
            }
        };
    }

    /// Fires the trusted event `kind` at the document or window, then runs the promise jobs
    /// its listeners queued. Only an ending is an error.
    fn fire(&mut self, at: gosub_js_dom::FireAt, kind: &str, bubbles: bool) -> Result<(), ScriptError> {
        let result = self.realm.enter(|s| {
            match s.try_catch(|s| gosub_js_dom::fire::<R>(s, at, kind, bubbles)) {
                Ok(()) | Err(Caught::Exception { .. }) => {}
                Err(Caught::Terminated(by)) => return Err(ended(by)),
            }
            checkpoint::<R>(s).map_err(ended)
        });
        if result.is_err() {
            self.realm.drop_jobs();
        }
        result
    }

    /// Runs the inserted scripts that came and hands the realm the responses that came, each
    /// followed by its checkpoint. Only an ending is an error. What comes during the turn waits
    /// for the next one: a request that fails at once and is made again from its own handler
    /// must not keep the turn going.
    fn run_loaded(&mut self) -> Result<(), ScriptError> {
        if self.dom != Dom::Installed {
            return Ok(());
        }
        self.take_imports();
        self.start_imports()?;
        let turn = self.loads.came.lock().len();
        for _ in 0..turn {
            let Some(came) = self.loads.take() else {
                break;
            };
            if let Came::Module(url, source) = came {
                // a module script of the parse may have fetched it in the meantime, and run it
                if self.modules.is_fetching(&url) {
                    let modules = &mut self.modules;
                    self.realm.enter(|s| modules.arrived(s, &url, &url, 0, source));
                }
                continue;
            }
            let replies = &self.replies;
            let result = self.realm.enter(|s| {
                let run = match &came {
                    Came::Script(element, url, script) => s.try_catch(|s| {
                        let source = script.as_ref().map(|script| script.source.as_str());
                        let muted = script.as_ref().is_some_and(|script| script.muted_errors);
                        gosub_js_dom::run_loaded_script::<R>(s, *element, url, source, muted)
                    }),
                    Came::Image(element, generation, size) => {
                        s.try_catch(|s| gosub_js_dom::image_loaded::<R>(s, *element, *generation, *size))
                    }
                    Came::Request(id, response) => {
                        let Some(replies) = replies else {
                            return Ok(());
                        };
                        let reply = response.as_ref().map(reply);
                        s.try_catch(|s| gosub_js_api::fetch::deliver::<R>(s, replies, *id, reply.as_ref()))
                    }
                    Came::Refused => match replies {
                        Some(replies) => s.try_catch(|s| gosub_js_api::fetch::deliver::<R>(s, replies, 0, None)),
                        None => return Ok(()),
                    },
                    Came::Module(..) => return Ok(()),
                };
                match run {
                    Ok(()) => {}
                    Err(Caught::Terminated(by)) => return Err(ended(by)),
                    Err(e) => match &came {
                        Came::Script(_, url, _) => log::debug!("{url} did not run: {}", caught_text::<R>(e)),
                        Came::Image(..) => log::debug!("an image's event was not fired: {}", caught_text::<R>(e)),
                        Came::Request(id, _) => log::debug!("request {id} was not delivered: {}", caught_text::<R>(e)),
                        Came::Refused => log::debug!("refused requests were not delivered: {}", caught_text::<R>(e)),
                        Came::Module(..) => {}
                    },
                }
                checkpoint::<R>(s).map_err(ended)
            });
            // a script that reached the heap limit is caught as it ends, inside the load it
            // came with, so the realm says it, not `result`
            let result = match result {
                Ok(()) if self.realm.reached_heap_limit() => Err(ended(Ended::OutOfMemory)),
                result => result,
            };
            if result.is_err() {
                self.realm.drop_jobs();
                return result;
            }
        }
        self.settle_imports()?;
        if self.load_held && self.loads.images_open.load(Ordering::SeqCst) == 0 {
            self.load_held = false;
            // a script ended in it ends the turn, as one of the loads above does
            self.complete()?;
        }
        Ok(())
    }

    /// HTML 13.2.7, "the end", once nothing delays the load event: the document is complete,
    /// then the window's `load`.
    fn complete(&mut self) -> Result<(), ScriptError> {
        use gosub_js_dom::FireAt;

        let stamp = |host: &mut Self, names: &[&str]| {
            host.realm.enter(|s| {
                let _ = s.try_catch(|s| gosub_js_api::window::stamp_timing::<R>(s, names));
            });
        };
        self.realm.enter(|s| {
            let _ = s.try_catch(|s| gosub_js_dom::set_readiness::<R>(s, DocumentReadiness::Complete));
        });
        stamp(self, &["domComplete"]);
        self.fire(FireAt::Document, "readystatechange", false)?;
        stamp(self, &["loadEventStart"]);
        self.fire(FireAt::Window, "load", false)?;
        stamp(self, &["loadEventEnd"]);
        Ok(())
    }

    fn run(&mut self, source: &str, origin: &ScriptOrigin) -> Result<ScriptValue, ScriptError> {
        let element = origin.element;
        let origin = gosub_js::ScriptOrigin {
            url: origin.url.clone(),
            line: origin.line,
            muted_errors: origin.muted_errors,
            ..Default::default()
        };
        let stringify = &self.stringify;
        // a page's script gives what it throws to the page too; whoever gets the error prints it
        let page = self.dom == Dom::Installed;

        let result = self.realm.enter(|s| {
            // the custom elements the parser inserted since the last script, which it would
            // have created as such: the script sees them upgraded
            if page {
                let _ = s.try_catch(|s| gosub_js_dom::upgrade_parsed::<R>(s));
            }
            // the element is `document.currentScript` while its script runs
            let entered = page && gosub_js_dom::enter_script::<R>(s, element).is_ok();
            let caught = s.try_catch(|s| {
                let value = s.evaluate(source, &origin)?;
                plain::<R>(s, value, stringify)
            });
            if entered {
                let _ = gosub_js_dom::leave_script::<R>(s);
            }
            outcome::<R>(s, caught, page)
        });
        if matches!(&result, Err(e) if e.kind != ScriptErrorKind::Exception) {
            self.realm.drop_jobs();
        }

        result
    }

    /// Fetches what the graph of module `key` is missing with `fetch`, level by level, until
    /// it is complete. False when a module of it could not be had.
    fn fetch_graph(&mut self, key: &str, fetch: &(dyn Fn(&str) -> Option<String> + Sync)) -> bool {
        loop {
            let graph = self.modules.graph(key);
            if graph.failed {
                return false;
            }
            // one an `import()` is fetching too: the first to come is taken
            let mut urls = graph.missing;
            urls.extend(graph.fetching);
            if urls.is_empty() {
                return true;
            }
            let fetched = modules::fetch_all(&urls, fetch, FETCHES_AT_ONCE, !self.single_threaded);
            let modules = &mut self.modules;
            self.realm.enter(|s| {
                for (url, source) in urls.iter().zip(fetched) {
                    modules.arrived(s, url, url, 0, source);
                }
            });
        }
    }

    /// Links and evaluates module `key`, whose graph is complete. Its exceptions are reported
    /// as a classic script's are; it is no `document.currentScript`.
    fn run_module(&mut self, key: &str) -> Result<ScriptValue, ScriptError> {
        let page = self.dom == Dom::Installed;
        let modules = &self.modules;
        let result = self.realm.enter(|s| {
            let caught = s.try_catch(|s| {
                modules.rethrow(s, key)?;
                s.evaluate_module(key)?;
                Ok(ScriptValue::Undefined)
            });
            outcome::<R>(s, caught, page)
        });
        if matches!(&result, Err(e) if e.kind != ScriptErrorKind::Exception) {
            self.realm.drop_jobs();
        }

        result
    }

    /// Takes the `import()` calls the scripts made since the last look. True when there are
    /// some to start ([`JsHost::start_imports`]).
    fn take_imports(&mut self) -> bool {
        let taken = self.realm.enter(|s| s.take_imports());
        self.modules.asked.extend(taken);
        !self.modules.asked.is_empty()
    }

    /// Starts loading what the `import()` calls taken so far ask for: a specifier that names
    /// no URL rejects at once with a `TypeError`.
    fn start_imports(&mut self) -> Result<(), ScriptError> {
        let mut asked = std::mem::take(&mut self.modules.asked).into_iter();
        while let Some(import) = asked.next() {
            let Some(url) = modules::resolve(&import.specifier, &import.referrer) else {
                let message = format!("Failed to resolve module specifier \"{}\"", import.specifier);
                if let Err(e) = self.realm.enter(|s| reject_import::<R>(s, &import.resolver, &message)) {
                    // a listener of the rejection was ended: the imports after it wait for the
                    // next turn
                    self.modules.asked.extend(asked);
                    return Err(e);
                }
                continue;
            };
            self.modules.waiting.push((url, import.resolver));
        }
        self.fetch_imports();
        Ok(())
    }

    /// Starts the fetch of each module the graphs of the waiting `import()` calls miss.
    fn fetch_imports(&mut self) {
        let mut missing = Vec::new();
        for (key, _) in &self.modules.waiting {
            missing.extend(self.modules.graph(key).missing);
        }
        for url in missing {
            if !self.modules.has(&url) {
                self.modules.fetching(&url);
                self.loads.start_module(url);
            }
        }
    }

    /// Settles each waiting `import()` whose graph is complete, with the module's namespace
    /// once its evaluation is done, or failed: rejected with a `TypeError`, or with what the
    /// evaluation threw. Only an ending is an error.
    fn settle_imports(&mut self) -> Result<(), ScriptError> {
        self.fetch_imports();
        let (settled, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.modules.waiting)
            .into_iter()
            .map(|(key, resolver)| (self.modules.graph(&key), key, resolver))
            .partition(|(graph, ..)| graph.failed || graph.complete());
        self.modules.waiting = waiting.into_iter().map(|(_, key, resolver)| (key, resolver)).collect();
        let mut settled = settled.into_iter();
        while let Some((graph, key, resolver)) = settled.next() {
            if graph.failed {
                let message = format!("Failed to fetch dynamically imported module: {key}");
                if let Err(e) = self.realm.enter(|s| reject_import::<R>(s, &resolver, &message)) {
                    // the imports after it are settled in the next turn
                    self.modules
                        .waiting
                        .extend(settled.map(|(_, key, resolver)| (key, resolver)));
                    return Err(e);
                }
                continue;
            }
            let modules = &self.modules;
            let settle = &self.settle_import;
            let result = self.realm.enter(|s| {
                let Some(resolver) = s.rooted_resolver(&resolver) else {
                    return Ok(());
                };
                let caught = s.try_catch(|s| {
                    modules.rethrow(s, &key)?;
                    let evaluation = s.evaluate_module(&key)?;
                    let namespace = s.module_namespace(&key)?;
                    let settle = s.rooted(settle).and_then(|settle| s.as_function(settle));
                    let Some(settle) = settle else {
                        return s.resolve(resolver, namespace.into());
                    };
                    let undefined = s.undefined();
                    let settled = s.call(settle, undefined, &[evaluation.into(), namespace.into()])?;
                    s.resolve(resolver, settled)
                });
                match caught {
                    Ok(()) => {}
                    Err(Caught::Exception { value, .. }) => {
                        if let Err(Caught::Terminated(by)) = s.try_catch(|s| s.reject(resolver, value)) {
                            return Err(ended(by));
                        }
                    }
                    Err(Caught::Terminated(by)) => return Err(ended(by)),
                }
                checkpoint::<R>(s).map_err(ended)
            });
            if result.is_err() {
                self.realm.drop_jobs();
                self.modules
                    .waiting
                    .extend(settled.map(|(_, key, resolver)| (key, resolver)));
                return result;
            }
        }
        Ok(())
    }
}

impl<R: Runtime> ScriptHost for JsHost<R> {
    /// A script that is ended (time or memory) takes the promise jobs queued since the last
    /// checkpoint with it, unrun: there is no telling what they would do, and the next
    /// checkpoint, the next script's, would run them. A reaction to a promise that is still
    /// pending is not queued yet, so it stays: whatever settles the promise later (a script,
    /// host code) queues it, and it runs in that checkpoint, on that one's time. Dropping the
    /// queue is the host's own step; keeping a pending promise's reactions is HTML's (aborting
    /// a script empties only its stack, 8.1.4.5), and V8 cannot skip a single job.
    fn execute_with(
        &mut self,
        source: &str,
        origin: &ScriptOrigin,
        lent: Lent<'_>,
    ) -> Result<ScriptValue, ScriptError> {
        self.with_lent(lent, |host| host.run(source, origin))
    }

    /// The graph is fetched on up to [`FETCHES_AT_ONCE`] threads at once, a level of imports
    /// at a time; single-threaded, on this one.
    fn fetch_module_graph(
        &mut self,
        source: Option<&str>,
        origin: &ScriptOrigin,
        fetch: &(dyn Fn(&str) -> Option<String> + Sync),
    ) -> Option<ModuleScript> {
        let key = match source {
            Some(source) => {
                let key = self.modules.inline_key();
                let modules = &mut self.modules;
                self.realm.enter(|s| {
                    modules.arrived(s, &key, &origin.url, origin.line, Some(source.to_owned()));
                });
                key
            }
            None => origin.url.clone(),
        };
        let blobs = self.blobs.clone();
        let fetch = move |url: &str| blob_text(&blobs, url).unwrap_or_else(|| fetch(url));
        self.fetch_graph(&key, &fetch).then_some(ModuleScript(key))
    }

    fn execute_module_with(
        &mut self,
        module: &ModuleScript,
        _origin: &ScriptOrigin,
        lent: Lent<'_>,
    ) -> Result<ScriptValue, ScriptError> {
        self.with_lent(lent, |host| host.run_module(&module.0))
    }

    fn microtask_checkpoint_with(&mut self, lent: Lent<'_>) -> Result<(), ScriptError> {
        self.with_lent(lent, |host| host.realm.enter(|s| checkpoint::<R>(s)).map_err(ended))
    }

    /// HTML 13.2.7, "the end": `readystatechange` at each step, and at `Complete`
    /// `DOMContentLoaded` before it and the window's `load` after it. A listener that is ended
    /// ends the steps.
    fn document_readiness(&mut self, readiness: DocumentReadiness, lent: Lent<'_>) {
        use gosub_js_dom::FireAt;

        self.readiness = readiness;
        self.with_lent(lent, |host| {
            if host.dom != Dom::Installed {
                return;
            }
            let set = |host: &mut Self, readiness| {
                host.realm.enter(|s| {
                    let _ = s.try_catch(|s| gosub_js_dom::set_readiness::<R>(s, readiness));
                });
            };
            // `performance.timing` says when each step happened
            let stamp = |host: &mut Self, names: &[&str]| {
                host.realm.enter(|s| {
                    let _ = s.try_catch(|s| gosub_js_api::window::stamp_timing::<R>(s, names));
                });
            };
            let fired = match readiness {
                DocumentReadiness::Loading => {
                    set(host, readiness);
                    Ok(())
                }
                DocumentReadiness::Interactive => {
                    // the custom elements the parser inserted after the last script, made
                    // while the parser still ran
                    host.realm.enter(|s| {
                        let _ = s.try_catch(|s| gosub_js_dom::upgrade_parsed::<R>(s));
                    });
                    set(host, readiness);
                    stamp(host, &["domInteractive"]);
                    // the parser's images: those a script inserts start when they get a URL
                    host.realm.enter(|s| {
                        let _ = s.try_catch(|s| gosub_js_dom::request_images::<R>(s));
                    });
                    host.fire(FireAt::Document, "readystatechange", false)
                }
                DocumentReadiness::Complete => {
                    stamp(host, &["domContentLoadedEventStart"]);
                    host.fire(FireAt::Document, "DOMContentLoaded", true).and_then(|()| {
                        stamp(host, &["domContentLoadedEventEnd"]);
                        // the images delay the rest, which `run_loaded` does once they came
                        if host.loads.images_open.load(Ordering::SeqCst) > 0 {
                            host.load_held = true;
                            Ok(())
                        } else {
                            host.complete()
                        }
                    })
                }
            };
            if let Err(e) = fired {
                log::debug!("a listener for the document's readiness was ended: {e}");
            }
        });
    }

    fn dispatch_mouse_with(&mut self, event: &MouseInput, lent: Lent<'_>) -> Result<bool, ScriptError> {
        self.with_lent(lent, |host| {
            if host.dom != Dom::Installed {
                return Ok(true);
            }
            let init = gosub_js_dom::MouseInit {
                client_x: event.client_x,
                client_y: event.client_y,
                screen_x: event.client_x,
                screen_y: event.client_y,
                button: event.button,
                detail: event.detail,
                ..Default::default()
            };
            let result = host.realm.enter(|s| {
                let fired =
                    match s.try_catch(|s| gosub_js_dom::fire_mouse::<R>(s, event.target, event.kind, init, true)) {
                        Ok(not_canceled) => not_canceled,
                        // a target the realm cannot reach: nothing listened
                        Err(Caught::Exception { .. }) => true,
                        Err(Caught::Terminated(by)) => return Err(ended(by)),
                    };
                checkpoint::<R>(s).map_err(ended)?;
                Ok(fired)
            });
            if result.is_err() {
                host.realm.drop_jobs();
            }
            result
        })
    }

    /// An `import()` a script made since is due at once: it is started in the next turn. A
    /// realm without its document loads nothing (`run_loaded`), so its imports stay pending.
    fn next_timer(&mut self) -> Option<std::time::Duration> {
        if self.dom == Dom::Installed && self.take_imports() {
            return Some(Duration::ZERO);
        }
        let timer = self.realm.enter(|s| gosub_js_api::timers::next_due::<R>(s));
        match (timer, self.loads.next()) {
            (Some(timer), Some(load)) => Some(timer.min(load)),
            (timer, load) => timer.or(load),
        }
    }

    /// At most [`TIMERS_PER_TURN`] callbacks: timers that keep each other due do not starve
    /// the rest of the thread's work.
    fn run_timers_with(&mut self, lent: Lent<'_>) -> Result<(), ScriptError> {
        self.with_lent(lent, |host| {
            host.run_loaded()?;
            for _ in 0..TIMERS_PER_TURN {
                let ran = host
                    .realm
                    .enter(|s| gosub_js_api::timers::run_due::<R>(s, |s| checkpoint::<R>(s)));
                match ran {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(by) => {
                        host.realm.drop_jobs();
                        return Err(ended(by));
                    }
                }
            }
            Ok(())
        })
    }

    /// A realm without its document has no listener to fire at. What a listener throws is
    /// reported on the console by the dispatch; a script ended in one ends the dispatch.
    fn dispatch_event(&mut self, event: &DomEvent, lent: Lent<'_>) -> Result<bool, ScriptError> {
        self.with_lent(lent, |host| {
            if host.dom != Dom::Installed {
                return Ok(true);
            }
            let result = host.realm.enter(|s| {
                let fired = match s.try_catch(|s| gosub_js_dom::fire_event::<R>(s, event)) {
                    Ok(fired) => fired,
                    Err(Caught::Terminated(by)) => return Err(ended(by)),
                    Err(e) => {
                        log::debug!("{} event not fired: {}", event.kind, caught_text::<R>(e));
                        true
                    }
                };
                checkpoint::<R>(s).map_err(ended)?;
                Ok(fired)
            });
            if result.is_err() {
                host.realm.drop_jobs();
            }
            result
        })
    }

    /// A `blob:` URL is read from the document's blob URLs, not handed to `fetch`.
    fn fetch_scripts_with(&mut self, fetch: ScriptFetch) {
        let blobs = self.blobs.clone();
        let fetch: ScriptFetch = Arc::new(move |url| match blob_text(&blobs, url) {
            Some(text) => text.map(Into::into),
            None => fetch(url),
        });
        *self.loads.fetch.lock() = Some(fetch);
    }

    /// A `blob:` URL is read from the document's blob URLs, not handed to `fetch`.
    fn fetch_requests_with(&mut self, fetch: PageFetch) {
        let blobs = self.blobs.clone();
        let fetch: PageFetch =
            Arc::new(move |request| blob_response(&blobs, request).unwrap_or_else(|| fetch(request)));
        *self.loads.requests.lock() = Some(fetch);
    }

    fn fetch_images_with(&mut self, fetch: ImageFetch) {
        *self.loads.images.lock() = Some(fetch);
    }

    fn terminator(&self) -> ScriptTerminator {
        let terminator = self.realm.terminator();
        ScriptTerminator::new(move || {
            terminator.terminate();
        })
    }

    fn forget_termination(&mut self) {
        self.realm.forget_termination();
    }

    fn out_of_memory(&self) -> bool {
        self.realm.reached_heap_limit()
    }
}

/// The most rounds of a [`checkpoint`]: listeners for what was reported may queue jobs that
/// throw or reject again.
const REPORT_ROUNDS: usize = 8;

/// A microtask checkpoint, and after it what no script caught reported to the page (HTML
/// 8.1.7.3): an exception a job threw, a promise rejected without a handler. The jobs the
/// listeners for those queue run in it too.
fn checkpoint<'s, R: Runtime>(s: &mut R::Scope<'s>) -> Result<(), Ended> {
    for _ in 0..REPORT_ROUNDS {
        s.run_jobs()?;
        match s.try_catch(|s| gosub_js_dom::report_uncaught::<R>(s)) {
            Ok(false) | Err(Caught::Exception { .. }) => return Ok(()),
            Ok(true) => {}
            Err(Caught::Terminated(by)) => return Err(by),
        }
    }
    s.run_jobs()
}

/// The text of the blob `url` names, as a script or module source: `Some(None)` for a `blob:`
/// URL that names none, `None` for a URL that is no blob URL.
fn blob_text(blobs: &BlobUrls, url: &str) -> Option<Option<String>> {
    if !url.starts_with("blob:") {
        return None;
    }
    Some(
        blobs
            .get(url)
            .map(|blob| String::from_utf8_lossy(&blob.bytes).into_owned()),
    )
}

/// The response to a request for a `blob:` URL (Fetch 4.2, "scheme fetch"): the blob with its
/// type and size, or a network error for a method other than `GET` or a URL that names no
/// blob. `None` for a URL that is no blob URL.
fn blob_response(blobs: &BlobUrls, request: &PageRequest) -> Option<Option<PageResponse>> {
    if !request.url.starts_with("blob:") {
        return None;
    }
    if request.method != "GET" {
        return Some(None);
    }
    Some(blobs.get(&request.url).map(|blob| PageResponse {
        url: request.url.clone(),
        status: 200,
        status_text: "OK".to_owned(),
        headers: vec![
            ("content-length".to_owned(), blob.bytes.len().to_string()),
            ("content-type".to_owned(), blob.kind),
        ],
        body: blob.bytes,
    }))
}

/// A request of the realm's as the host's fetcher takes it.
fn page_request(request: gosub_js_api::fetch::Request) -> PageRequest {
    PageRequest {
        method: request.method,
        url: request.url,
        headers: request.headers,
        body: request.body.map(String::into_bytes),
    }
}

/// A response as the realm takes it: the body as UTF-8, whatever its charset.
fn reply(response: &PageResponse) -> gosub_js_api::fetch::Reply {
    gosub_js_api::fetch::Reply {
        url: response.url.clone(),
        status: response.status,
        status_text: response.status_text.clone(),
        headers: response.headers.clone(),
        // UTF-8 decode, which drops a byte order mark (Fetch 5.3, XHR "text response")
        body: String::from_utf8_lossy(response.body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&response.body))
            .into_owned(),
    }
}

/// Hands what a script asked for to `sink`.
fn asked(sink: Option<&dyn Fn(ScriptNavigation)>, navigation: gosub_js_api::location::Navigation) {
    use gosub_js_api::location::Navigation;

    let navigation = match navigation {
        Navigation::Push { url, state } => ScriptNavigation::Push {
            url: url.href().to_owned(),
            state,
        },
        Navigation::Replace { url, state } => ScriptNavigation::Replace {
            url: url.href().to_owned(),
            state,
        },
        Navigation::Traverse(delta) => ScriptNavigation::Traverse(delta),
        Navigation::Fragment { url, push } => ScriptNavigation::Fragment {
            url: url.href().to_owned(),
            push,
        },
        Navigation::Navigate {
            url,
            replace,
            referrer_policy,
        } => ScriptNavigation::Navigate {
            url: url.href().to_owned(),
            replace,
            referrer_policy,
        },
        Navigation::Submit { form, submitter } => ScriptNavigation::Submit { form, submitter },
    };
    match sink {
        Some(sink) => sink(navigation),
        None => log::debug!("a script asked for {navigation:?}, which nothing carries out"),
    }
}

/// The global `JSON.stringify`, rooted.
fn json_stringify<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<Root<R>> {
    let global = s.global();
    let json = s.get(global, "JSON")?;
    let stringify = match s.as_object(json) {
        Some(json) => s.get(json, "stringify")?,
        None => s.undefined(),
    };
    match s.as_function(stringify) {
        Some(stringify) => Ok(s.root(stringify.into())),
        None => Err(s.throw_error(gosub_js::ErrorKind::TypeError, "JSON.stringify is not a function")),
    }
}

/// `(evaluation, namespace) => evaluation.then(() => namespace)`, with the `then` the realm
/// started with: what an `import()` is resolved with, so it settles when the module's
/// evaluation does, top-level `await` included (HTML 8.1.5.4, "HostLoadImportedModule" and
/// ECMA-262 16.2.1.10, "ContinueDynamicImport").
fn settle_import<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<Root<R>> {
    const SETTLE: &str = "(() => {
        const then = Promise.prototype.then;
        const apply = Reflect.apply;
        return (evaluation, namespace) => apply(then, evaluation, [() => namespace]);
    })()";
    let origin = gosub_js::ScriptOrigin::default();
    let settle = s.evaluate(SETTLE, &origin)?;
    Ok(s.root(settle))
}

/// Rejects an `import()` with a `TypeError` saying `message`, and runs the jobs that queues.
/// Only an ending is an error.
fn reject_import<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    resolver: &gosub_js::ResolverRoot<R>,
    message: &str,
) -> Result<(), ScriptError> {
    let Some(resolver) = s.rooted_resolver(resolver) else {
        return Ok(());
    };
    let rejected = s.try_catch(|s| {
        let thrown = s.throw_error(gosub_js::ErrorKind::TypeError, message);
        Err::<(), _>(thrown)
    });
    if let Err(Caught::Exception { value, .. }) = rejected {
        match s.try_catch(|s| s.reject(resolver, value)) {
            Ok(()) | Err(Caught::Exception { .. }) => {}
            Err(Caught::Terminated(by)) => return Err(ended(by)),
        }
    }
    checkpoint::<R>(s).map_err(ended)
}

/// What a script that ran came to, as the host answers it: its value, or its exception, which
/// a page's script also reports to the page (whoever gets the error prints it).
fn outcome<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    caught: Result<ScriptValue, Caught<'s, R>>,
    page: bool,
) -> Result<ScriptValue, ScriptError> {
    match caught {
        Ok(value) => Ok(value),
        Err(Caught::Exception {
            value,
            message,
            position,
        }) => {
            let error = exception::<R>(s, value, message.clone(), &position);
            if !page {
                return Err(error);
            }
            match gosub_js_api::console::exception_to_page::<R>(s, value, &message, &position) {
                Ok(_) => Err(error),
                Err(by) => Err(ended(by)),
            }
        }
        Err(Caught::Terminated(by)) => Err(ended(by)),
    }
}

/// A script's value as data. An object is given as its JSON; a function or a symbol, which
/// JSON leaves out, as undefined; a BigInt, which JSON has no form for, as its decimal text
/// (`String(value)`).
fn plain<'s, R: Runtime>(s: &mut R::Scope<'s>, value: R::Value<'s>, stringify: &Root<R>) -> JsResult<ScriptValue> {
    Ok(match s.kind(value) {
        ValueKind::Undefined | ValueKind::Function | ValueKind::Symbol => ScriptValue::Undefined,
        ValueKind::Null => ScriptValue::Null,
        ValueKind::Boolean => ScriptValue::Bool(s.to_boolean(value)),
        ValueKind::Number => ScriptValue::Number(s.number_value(value).unwrap_or(f64::NAN)),
        ValueKind::String => match s.as_string(value) {
            Some(text) => ScriptValue::String(s.string_text(text)),
            None => ScriptValue::Undefined,
        },
        // ToString of a BigInt runs no script and cannot throw
        ValueKind::BigInt => ScriptValue::String(s.to_string(value)?),
        // throws for what JSON cannot hold: a BigInt in it, a cycle
        ValueKind::Object => {
            let Some(stringify) = s.rooted(stringify).and_then(|f| s.as_function(f)) else {
                return Ok(ScriptValue::Undefined);
            };
            let undefined = s.undefined();
            let json = s.call(stringify, undefined, &[value])?;
            match s.as_string(json) {
                Some(json) => ScriptValue::Json(s.string_text(json)),
                // `toJSON` gave undefined
                None => ScriptValue::Undefined,
            }
        }
    })
}

/// A script's exception as an error: `String(exception)`, and where it was thrown. An
/// exception thrown outside any script (`JSON.stringify` on the value) has no position.
fn exception<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    value: R::Value<'s>,
    message: String,
    position: &Position,
) -> ScriptError {
    let message = match s.try_catch(|s| s.to_string(value)) {
        Ok(text) => text,
        Err(Caught::Terminated(by)) => return ended(by),
        // its `toString` threw: as the engine shows it
        Err(Caught::Exception { .. }) => message,
    };
    let line = position.line.unwrap_or(0);

    ScriptError {
        kind: ScriptErrorKind::Exception,
        message,
        line,
        column: position.column.filter(|_| line > 0).unwrap_or(0),
    }
}

fn ended(by: Ended) -> ScriptError {
    let kind = match by {
        Ended::Requested | Ended::Panicked => ScriptErrorKind::Terminated,
        Ended::OutOfMemory => ScriptErrorKind::OutOfMemory,
    };
    ScriptError::new(kind, by.to_string())
}

fn caught_text<R: Runtime>(caught: Caught<'_, R>) -> String {
    match caught {
        Caught::Exception { message, .. } => message,
        Caught::Terminated(by) => by.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use gosub_interface::script::ConsoleLevel;
    use gosub_js_v8::V8;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use std::time::Duration;

    type Lines = Arc<Mutex<Vec<(ConsoleLevel, String)>>>;

    fn host_and_console() -> (JsHost<V8>, Lines) {
        let lines = Lines::default();
        let seen = Arc::clone(&lines);
        let host = JsHost::<V8>::new(
            ScriptLimits {
                heap_bytes: 32 * 1024 * 1024,
                single_threaded: false,
            },
            Arc::new(move |level, text| seen.lock().push((level, text))),
        )
        .unwrap();

        (host, lines)
    }

    fn host() -> JsHost<V8> {
        host_and_console().0
    }

    /// What `source` writes to the console.
    fn console(source: &str) -> Vec<(ConsoleLevel, String)> {
        let (mut host, lines) = host_and_console();
        assert_eq!(host.execute(source, &origin()), Ok(ScriptValue::Undefined), "{source}");

        let lines = lines.lock().clone();
        lines
    }

    fn line(level: ConsoleLevel, text: &str) -> (ConsoleLevel, String) {
        (level, text.to_owned())
    }

    fn origin() -> ScriptOrigin {
        ScriptOrigin {
            url: "https://example.org/".to_owned(),
            line: 0,
            element: None,
            muted_errors: false,
        }
    }

    #[test]
    fn inserted_scripts_are_fetched_on_a_bounded_number_of_threads() {
        use std::sync::atomic::AtomicBool;

        let go = Arc::new(AtomicBool::new(false));
        let at_once = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let loads = Arc::new(Loads::default());
        *loads.fetch.lock() = Some({
            let (go, at_once, most) = (Arc::clone(&go), Arc::clone(&at_once), Arc::clone(&most));
            Arc::new(move |url: &str| {
                let now = at_once.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                // a server that does not answer until the test says so
                while !go.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                at_once.fetch_sub(1, Ordering::SeqCst);
                Some(url.to_owned().into())
            })
        });

        let scripts = 4 * FETCHES_AT_ONCE;
        for n in 0..scripts {
            loads.start(NodeId::from(n), Some(format!("https://example.org/{n}.js")));
        }
        let start = std::time::Instant::now();
        while most.load(Ordering::SeqCst) < FETCHES_AT_ONCE {
            assert!(start.elapsed() < Duration::from_secs(5), "the fetches did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
        // time for any thread more than the bound to show up
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(most.load(Ordering::SeqCst), FETCHES_AT_ONCE);
        assert_eq!(loads.next(), Some(LOAD_POLL), "the waiting ones are pending");
        // one inserted after the fetcher changed is fetched by the new one, also when it
        // waits for a thread the old one started
        *loads.fetch.lock() = Some(Arc::new(|_: &str| Some("new".to_owned().into())));
        loads.start(NodeId::from(scripts), Some("https://example.org/new.js".to_owned()));

        go.store(true, Ordering::SeqCst);
        while loads.pending.load(Ordering::SeqCst) > 0 || loads.waiting.lock().threads > 0 {
            assert!(start.elapsed() < Duration::from_secs(10), "the fetches did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
        let came = loads.came.lock();
        assert_eq!(came.len(), scripts + 1, "every script came");
        for came in came.iter() {
            let Came::Script(element, url, script) = came else {
                panic!("only scripts were fetched");
            };
            let fetched_by_new = usize::from(*element) == scripts;
            let expected = if fetched_by_new { "new" } else { url.as_str() };
            assert_eq!(
                script.as_ref().map(|script| script.source.as_str()),
                Some(expected),
                "{url}"
            );
        }
    }

    #[test]
    fn images_leave_threads_free_for_a_script_and_wait_behind_it() {
        use std::sync::atomic::AtomicBool;

        let go = Arc::new(AtomicBool::new(false));
        let at_once = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let loads = Arc::new(Loads::default());
        *loads.images.lock() = Some({
            let (go, at_once, most) = (Arc::clone(&go), Arc::clone(&at_once), Arc::clone(&most));
            Arc::new(move |_: &str, _: &str| {
                let now = at_once.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                while !go.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                at_once.fetch_sub(1, Ordering::SeqCst);
                Some((1, 1))
            })
        });
        *loads.fetch.lock() = Some(Arc::new(|url: &str| Some(url.to_owned().into())));

        let images = 3 * FETCHES_AT_ONCE;
        for n in 0..images {
            assert!(loads.start_image(
                NodeId::from(n),
                1,
                Some(format!("https://example.org/{n}.png")),
                String::new()
            ));
        }
        let start = std::time::Instant::now();
        while most.load(Ordering::SeqCst) < IMAGES_AT_ONCE {
            assert!(start.elapsed() < Duration::from_secs(5), "the fetches did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
        // a script inserted now does not wait for the images
        loads.start(NodeId::from(images), Some("https://example.org/x.js".to_owned()));
        while loads.came.lock().is_empty() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "the script waited for the images"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(matches!(loads.came.lock().front(), Some(Came::Script(..))));
        assert_eq!(most.load(Ordering::SeqCst), IMAGES_AT_ONCE);

        go.store(true, Ordering::SeqCst);
        while loads.pending.load(Ordering::SeqCst) > 0 || loads.waiting.lock().threads > 0 {
            assert!(start.elapsed() < Duration::from_secs(10), "the fetches did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(loads.came.lock().len(), images + 1, "every image came");
        assert_eq!(most.load(Ordering::SeqCst), IMAGES_AT_ONCE);
    }

    #[test]
    fn a_waiting_image_job_gives_way_to_a_newer_one_of_its_img() {
        use std::sync::atomic::AtomicBool;

        let go = Arc::new(AtomicBool::new(false));
        let loads = Arc::new(Loads::default());
        *loads.images.lock() = Some({
            let go = Arc::clone(&go);
            Arc::new(move |_: &str, _: &str| {
                while !go.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Some((1, 1))
            })
        });
        // fills the image threads
        for n in 0..IMAGES_AT_ONCE {
            loads.start_image(
                NodeId::from(n),
                1,
                Some(format!("https://example.org/{n}.png")),
                String::new(),
            );
        }
        let start = std::time::Instant::now();
        while loads.waiting.lock().image_threads < IMAGES_AT_ONCE {
            assert!(start.elapsed() < Duration::from_secs(5), "the fetches did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
        let img = NodeId::from(100usize);
        for generation in 1..=50 {
            loads.start_image(
                img,
                generation,
                Some(format!("https://example.org/x{generation}.png")),
                String::new(),
            );
        }
        {
            let waiting = loads.waiting.lock();
            assert_eq!(waiting.images.len(), 1, "only the last request waits");
            assert_eq!(waiting.threads, IMAGES_AT_ONCE, "no thread was started for nothing");
        }
        assert_eq!(loads.pending.load(Ordering::SeqCst), IMAGES_AT_ONCE + 1);

        go.store(true, Ordering::SeqCst);
        while loads.pending.load(Ordering::SeqCst) > 0 || loads.waiting.lock().threads > 0 {
            assert!(start.elapsed() < Duration::from_secs(10), "the fetches did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
        let came = loads.came.lock();
        assert_eq!(came.len(), IMAGES_AT_ONCE + 1);
        assert!(came.iter().any(|c| matches!(c, Came::Image(e, 50, _) if *e == img)));
    }

    #[test]
    fn without_an_image_fetch_only_an_empty_src_fails() {
        let loads = Arc::new(Loads::default());
        assert!(!loads.start_image(
            NodeId::from(1usize),
            1,
            Some("https://example.org/a.png".to_owned()),
            String::new()
        ));
        assert!(loads.came.lock().is_empty());
        assert_eq!(loads.next(), None);
        assert!(loads.start_image(NodeId::from(2usize), 2, None, String::new()));
        assert!(matches!(loads.came.lock().front(), Some(Came::Image(_, 2, None))));
    }

    #[test]
    fn requests_share_the_fetch_threads_and_wait_in_a_bounded_queue() {
        use std::sync::atomic::AtomicBool;

        let go = Arc::new(AtomicBool::new(false));
        let at_once = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let loads = Arc::new(Loads::default());
        *loads.requests.lock() = Some({
            let (go, at_once, most) = (Arc::clone(&go), Arc::clone(&at_once), Arc::clone(&most));
            Arc::new(move |request: &PageRequest| {
                let now = at_once.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                while !go.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                at_once.fetch_sub(1, Ordering::SeqCst);
                Some(PageResponse {
                    url: request.url.clone(),
                    status: 200,
                    ..Default::default()
                })
            })
        });
        let request = |n: usize| PageRequest {
            method: "GET".to_owned(),
            url: format!("https://example.org/{n}"),
            ..Default::default()
        };

        let start = std::time::Instant::now();
        let mut ids = Vec::new();
        for n in 0..FETCHES_AT_ONCE {
            ids.push(loads.request(request(n)));
        }
        while most.load(Ordering::SeqCst) < FETCHES_AT_ONCE {
            assert!(start.elapsed() < Duration::from_secs(5), "the requests did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
        for n in FETCHES_AT_ONCE..REQUESTS_OPEN {
            ids.push(loads.request(request(n)));
        }
        // the queue is full: the next one fails at once
        assert_eq!(loads.request(request(0)), 0, "the request past the bound is refused");
        assert!(
            matches!(loads.take(), Some(Came::Refused)),
            "the request past the bound is a network error"
        );
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(most.load(Ordering::SeqCst), FETCHES_AT_ONCE);

        go.store(true, Ordering::SeqCst);
        while loads.pending.load(Ordering::SeqCst) > 0 || loads.waiting.lock().threads > 0 {
            assert!(start.elapsed() < Duration::from_secs(10), "the requests did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(loads.came.lock().len(), ids.len(), "every request came");
        assert_eq!(
            loads.waiting.lock().requests,
            ids.len(),
            "open until the realm takes them"
        );
        while let Some(came) = loads.take() {
            assert!(matches!(came, Came::Request(id, Some(r)) if ids.contains(&id) && r.status == 200));
        }
        assert_eq!(loads.waiting.lock().requests, 0);
        assert_eq!(loads.reply_bytes.load(Ordering::SeqCst), 0);
    }

    /// Waits until every job of `loads` came.
    fn all_came(loads: &Loads) {
        let start = std::time::Instant::now();
        while loads.pending.load(Ordering::SeqCst) > 0 || loads.waiting.lock().threads > 0 {
            assert!(start.elapsed() < Duration::from_secs(10), "the requests did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn requests_stay_open_until_the_realm_takes_them_and_refusals_take_one_entry() {
        let loads = Arc::new(Loads::default());
        *loads.requests.lock() = Some(Arc::new(|request: &PageRequest| {
            Some(PageResponse {
                url: request.url.clone(),
                status: 204,
                ..Default::default()
            })
        }));
        let request = || PageRequest {
            method: "GET".to_owned(),
            url: "https://example.org/".to_owned(),
            ..Default::default()
        };

        for _ in 0..REQUESTS_OPEN {
            assert_ne!(loads.request(request()), 0);
        }
        all_came(&loads);
        assert_eq!(loads.waiting.lock().jobs.len(), 0, "nothing waits for a thread");
        // the replies wait for a realm that is busy: no more requests until it takes one
        for _ in 0..1000 {
            assert_eq!(loads.request(request()), 0);
        }
        assert_eq!(loads.came.lock().len(), REQUESTS_OPEN + 1, "a refusal is one entry");
        assert!(matches!(loads.take(), Some(Came::Request(_, Some(_)))));
        assert_ne!(loads.request(request()), 0, "a reply taken makes room");
        all_came(&loads);
        let mut refusals = 0;
        while let Some(came) = loads.take() {
            refusals += usize::from(matches!(came, Came::Refused));
        }
        assert_eq!(refusals, 1);
        // a refusal after the realm took the last one is a new entry
        *loads.requests.lock() = None;
        assert_eq!(loads.request(request()), 0);
        assert!(matches!(loads.take(), Some(Came::Refused)));
        assert!(loads.take().is_none());
    }

    #[test]
    fn replies_that_wait_for_the_realm_are_bounded_in_bytes() {
        let loads = Arc::new(Loads::default());
        let half = REPLY_BYTES_WAITING / 2;
        *loads.requests.lock() = Some(Arc::new(move |_: &PageRequest| {
            Some(PageResponse {
                status: 200,
                body: vec![b'x'; half],
                ..Default::default()
            })
        }));
        let request = || PageRequest {
            method: "GET".to_owned(),
            url: "https://example.org/".to_owned(),
            ..Default::default()
        };

        // one at a time, so the order they come in is known
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(loads.request(request()));
            all_came(&loads);
        }
        assert_eq!(loads.reply_bytes.load(Ordering::SeqCst), REPLY_BYTES_WAITING);
        let came: Vec<(u64, bool)> = loads
            .came
            .lock()
            .iter()
            .map(|came| match came {
                Came::Request(id, response) => (*id, response.is_some()),
                Came::Script(..) | Came::Module(..) | Came::Image(..) | Came::Refused => {
                    panic!("only requests were made")
                }
            })
            .collect();
        assert_eq!(
            came,
            [(ids[0], true), (ids[1], true), (ids[2], false)],
            "the third is a network error"
        );

        assert!(matches!(loads.take(), Some(Came::Request(_, Some(_)))));
        assert_eq!(loads.reply_bytes.load(Ordering::SeqCst), half);
        let id = loads.request(request());
        all_came(&loads);
        assert!(
            matches!(loads.came.lock().back(), Some(Came::Request(i, Some(_))) if *i == id),
            "a reply taken makes room"
        );
    }

    #[test]
    fn request_bodies_that_wait_are_bounded_in_bytes() {
        use std::sync::atomic::AtomicBool;

        let go = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicUsize::new(0));
        let loads = Arc::new(Loads::default());
        *loads.requests.lock() = Some({
            let (go, running) = (Arc::clone(&go), Arc::clone(&running));
            Arc::new(move |_: &PageRequest| {
                running.fetch_add(1, Ordering::SeqCst);
                while !go.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                None
            })
        });
        let request = |body: usize| PageRequest {
            method: "POST".to_owned(),
            url: "https://example.org/".to_owned(),
            body: Some(vec![b'x'; body]),
            ..Default::default()
        };

        let start = std::time::Instant::now();
        for _ in 0..FETCHES_AT_ONCE {
            loads.request(request(0));
        }
        while running.load(Ordering::SeqCst) < FETCHES_AT_ONCE {
            assert!(start.elapsed() < Duration::from_secs(5), "the requests did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
        let fits = loads.request(request(BODY_BYTES_WAITING - 1));
        let refused = loads.request(request(2));
        let small = loads.request(request(1));
        assert_eq!(loads.waiting.lock().body_bytes, BODY_BYTES_WAITING);
        assert!(
            matches!(loads.came.lock().iter().collect::<Vec<_>>()[..], [Came::Refused]),
            "only the body that does not fit is refused at once"
        );
        assert_eq!(refused, 0);
        assert!(fits != 0 && small != 0);

        go.store(true, Ordering::SeqCst);
        while loads.pending.load(Ordering::SeqCst) > 0 || loads.waiting.lock().threads > 0 {
            assert!(start.elapsed() < Duration::from_secs(10), "the requests did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(loads.waiting.lock().body_bytes, 0);
    }

    #[test]
    fn a_script_evaluates_to_data() {
        let mut host = host();

        assert_eq!(host.execute("1 + 1", &origin()), Ok(ScriptValue::Number(2.0)));
        assert_eq!(
            host.execute("({a: 1})", &origin()),
            Ok(ScriptValue::Json(r#"{"a":1}"#.to_owned()))
        );
        assert_eq!(host.execute("undefined", &origin()), Ok(ScriptValue::Undefined));
    }

    #[test]
    fn a_value_is_given_as_json_by_the_original_stringify() {
        let mut host = host();

        assert_eq!(
            host.execute("JSON.stringify = () => 'replaced'; ({a: [1, 'two', null]})", &origin()),
            Ok(ScriptValue::Json(r#"{"a":[1,"two",null]}"#.to_owned()))
        );
        assert_eq!(host.execute("(function () {})", &origin()), Ok(ScriptValue::Undefined));
        assert_eq!(host.execute("Symbol('s')", &origin()), Ok(ScriptValue::Undefined));
        assert_eq!(host.execute("null", &origin()), Ok(ScriptValue::Null));
        assert_eq!(
            host.execute("'text'", &origin()),
            Ok(ScriptValue::String("text".to_owned()))
        );
        assert_eq!(host.execute("true", &origin()), Ok(ScriptValue::Bool(true)));
        // JSON has no text for it
        assert_eq!(
            host.execute("({ toJSON() { return undefined } })", &origin()),
            Ok(ScriptValue::Undefined)
        );
    }

    #[test]
    fn a_bigint_is_its_decimal_text() {
        let mut host = host();

        for (source, text) in [
            ("1n", "1"),
            ("-5n", "-5"),
            ("2n ** 100n", "1267650600228229401496703205376"),
            // ToString of the value, not a `toString` the page put on the prototype
            ("BigInt.prototype.toString = () => 'x'; 10n", "10"),
        ] {
            assert_eq!(
                host.execute(source, &origin()),
                Ok(ScriptValue::String(text.to_owned())),
                "{source}"
            );
        }
    }

    #[test]
    fn a_value_json_cannot_hold_is_an_exception_without_a_position() {
        let mut host = host();

        // a BigInt itself is text, one in an object is not JSON
        for source in ["({n: 10n})", "const a = {}; a.a = a; a"] {
            let error = host.execute(source, &origin()).unwrap_err();
            assert_eq!(error.kind, ScriptErrorKind::Exception, "{source}");
            assert!(error.message.starts_with("TypeError"), "{source}: {}", error.message);
            assert_eq!((error.line, error.column), (0, 0), "{source}");
        }
    }

    #[test]
    fn the_host_is_jitless() {
        // no WebAssembly without a JIT
        assert_eq!(
            host().execute("typeof WebAssembly", &origin()),
            Ok(ScriptValue::String("undefined".to_owned()))
        );
    }

    #[test]
    fn an_exception_is_an_error_with_its_position() {
        let error = host().execute("\n  missing()", &origin()).unwrap_err();

        assert_eq!(error.kind, ScriptErrorKind::Exception);
        assert_eq!(error.message, "ReferenceError: missing is not defined");
        assert_eq!((error.line, error.column), (2, 3));
    }

    #[test]
    fn an_exception_without_text_is_given_as_the_engine_shows_it() {
        let mut host = host();

        // its `toString` throws, and a symbol has none: where it was thrown, not where
        // its text failed
        for (source, message) in [
            ("throw { toString() { throw 2 } }", "Uncaught [object Object]"),
            ("throw Symbol('s')", "Uncaught Symbol(s)"),
        ] {
            let error = host.execute(source, &origin()).unwrap_err();
            assert_eq!(error.kind, ScriptErrorKind::Exception, "{source}");
            assert_eq!(error.message, message, "{source}");
            assert_eq!((error.line, error.column), (1, 1), "{source}");
        }
    }

    #[test]
    fn an_error_position_is_in_the_script_resource() {
        let mut host = host();
        let origin = ScriptOrigin {
            url: "https://example.org/page.html".to_owned(),
            line: 10,
            element: None,
            muted_errors: false,
        };

        let error = host.execute("\n\n  missing()", &origin).unwrap_err();
        assert_eq!((error.line, error.column), (13, 3));
        assert_eq!(
            host.execute(
                "new Error('e').stack.includes('https://example.org/page.html:11')",
                &origin
            ),
            Ok(ScriptValue::Bool(true))
        );
    }

    #[test]
    fn a_script_ended_while_its_exception_is_read_was_terminated() {
        let mut host = host();
        let terminator = host.terminator();
        let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&ended);
        // asked until it has worked
        let stopper = std::thread::spawn(move || {
            while !seen.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(50));
                terminator.terminate();
            }
        });

        let error = host
            .execute("throw { toString() { for (;;) {} } }", &origin())
            .unwrap_err();
        ended.store(true, std::sync::atomic::Ordering::SeqCst);
        stopper.join().unwrap();
        assert_eq!(error.kind, ScriptErrorKind::Terminated);
        host.forget_termination();
        assert_eq!(host.execute("1 + 1", &origin()), Ok(ScriptValue::Number(2.0)));
    }

    #[test]
    fn promise_jobs_wait_for_the_checkpoint() {
        let mut host = host();

        assert_eq!(
            host.execute(
                "var seen = 0; Promise.resolve().then(() => { seen = 1 }); seen",
                &origin()
            ),
            Ok(ScriptValue::Number(0.0))
        );
        assert_eq!(host.microtask_checkpoint(), Ok(()));
        assert_eq!(host.execute("seen", &origin()), Ok(ScriptValue::Number(1.0)));
    }

    #[test]
    fn an_ended_script_takes_the_promise_jobs_queued_since_the_checkpoint_with_it() {
        let (mut host, lines) = host_and_console();

        // queued by an earlier script whose checkpoint has not come yet, and by the script
        // that is ended; one is a native job, which V8 runs before it sees a request to end
        host.execute(
            "globalThis.seen = []; Promise.resolve().then(() => seen.push('earlier'))",
            &origin(),
        )
        .unwrap();
        let terminator = host.terminator();
        let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&ended);
        // asked until it has worked
        let stopper = std::thread::spawn(move || {
            while !seen.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(50));
                terminator.terminate();
            }
        });
        let spin = "Promise.resolve('dropped').then(console.log); \
                    Promise.resolve().then(() => seen.push('ended')); for (;;) {}";
        let error = host.execute(spin, &origin()).unwrap_err();
        ended.store(true, std::sync::atomic::Ordering::SeqCst);
        stopper.join().unwrap();
        assert_eq!(error.kind, ScriptErrorKind::Terminated);
        // the stopper may have asked once more after the script ended
        host.forget_termination();
        assert_eq!(host.microtask_checkpoint(), Ok(()));
        assert_eq!(
            host.execute("seen.join()", &origin()),
            Ok(ScriptValue::String(String::new()))
        );
        assert!(lines.lock().is_empty());

        // jobs queued after it run
        host.execute("Promise.resolve().then(() => seen.push('after'))", &origin())
            .unwrap();
        assert_eq!(host.microtask_checkpoint(), Ok(()));
        assert_eq!(
            host.execute("seen.join()", &origin()),
            Ok(ScriptValue::String("after".to_owned()))
        );
    }

    #[test]
    fn a_script_that_runs_out_of_memory_takes_its_promise_jobs_with_it() {
        let (mut host, lines) = host_and_console();

        let hoard = "globalThis.seen = 0; Promise.resolve('dropped').then(console.log); \
                     Promise.resolve().then(() => { seen = 1 }); \
                     (function () { const a = []; for (;;) a.push(new Array(1000).fill(0)); })()";
        assert_eq!(
            host.execute(hoard, &origin()).unwrap_err().kind,
            ScriptErrorKind::OutOfMemory
        );
        assert_eq!(host.microtask_checkpoint(), Ok(()));
        assert_eq!(host.execute("seen", &origin()), Ok(ScriptValue::Number(0.0)));
        assert!(lines.lock().is_empty());
    }

    /// Runs `work` while another thread asks the host to end it, until it has ended.
    fn ended_by_time<T>(host: &mut JsHost<V8>, work: impl FnOnce(&mut JsHost<V8>) -> T) -> T {
        let terminator = host.terminator();
        let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&ended);
        let stopper = std::thread::spawn(move || {
            while !seen.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(50));
                terminator.terminate();
            }
        });
        let result = work(host);
        ended.store(true, std::sync::atomic::Ordering::SeqCst);
        stopper.join().unwrap();
        // the stopper may have asked once more after the work ended
        host.forget_termination();
        result
    }

    #[test]
    fn a_reaction_of_an_ended_script_to_a_pending_promise_is_charged_to_what_settles_it() {
        let mut host = host();

        let script = "globalThis.p = new Promise(r => { globalThis.settle = r }); \
                      p.then(() => { for (;;) {} }); for (;;) {}";
        let error = ended_by_time(&mut host, |host| host.execute(script, &origin()).unwrap_err());
        assert_eq!(error.kind, ScriptErrorKind::Terminated);
        assert_eq!(host.microtask_checkpoint(), Ok(()));

        // the next script settles it, and its checkpoint is charged for the reaction
        assert_eq!(host.execute("settle()", &origin()), Ok(ScriptValue::Undefined));
        let error = ended_by_time(&mut host, |host| host.microtask_checkpoint().unwrap_err());
        assert_eq!(error.kind, ScriptErrorKind::Terminated);
        assert_eq!(host.execute("1 + 1", &origin()), Ok(ScriptValue::Number(2.0)));
    }

    #[test]
    fn the_reactions_of_an_ended_script_to_pending_promises_run_once_they_are_settled() {
        let mut host = host();

        // fulfilled, rejected, awaited, and a chain; then ended by the heap limit
        let hoard = "globalThis.seen = []; globalThis.settle = {}; \
                     const pending = name => new Promise((resolve, reject) => settle[name] = { resolve, reject }); \
                     pending('then').then(v => seen.push('then ' + v)); \
                     pending('catch').catch(e => seen.push('catch ' + e)); \
                     (async () => { seen.push('await ' + await pending('await')) })(); \
                     pending('chain').then(v => v + 1).then(v => seen.push('chain ' + v)); \
                     (function () { const a = []; for (;;) a.push(new Array(1000).fill(0)); })()";
        assert_eq!(
            host.execute(hoard, &origin()).unwrap_err().kind,
            ScriptErrorKind::OutOfMemory
        );
        assert_eq!(host.microtask_checkpoint(), Ok(()));
        assert_eq!(host.execute("seen.length", &origin()), Ok(ScriptValue::Number(0.0)));

        let later = "settle.then.resolve(1); settle.catch.reject(2); settle.await.resolve(3); \
                     settle.chain.resolve(4)";
        host.execute(later, &origin()).unwrap();
        assert_eq!(host.microtask_checkpoint(), Ok(()));
        assert_eq!(
            host.execute("seen.join()", &origin()),
            Ok(ScriptValue::String("then 1,catch 2,await 3,chain 5".to_owned()))
        );
    }

    #[test]
    fn a_script_that_throws_keeps_its_promise_jobs() {
        let mut host = host();

        let throws = "globalThis.seen = 0; Promise.resolve().then(() => { seen = 1 }); missing()";
        assert_eq!(
            host.execute(throws, &origin()).unwrap_err().kind,
            ScriptErrorKind::Exception
        );
        assert_eq!(host.microtask_checkpoint(), Ok(()));
        assert_eq!(host.execute("seen", &origin()), Ok(ScriptValue::Number(1.0)));
    }

    #[test]
    fn a_running_script_is_terminated_and_the_host_runs_again() {
        let mut host = host();
        let terminator = host.terminator();
        let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = std::sync::Arc::clone(&ended);
        // asked until it has worked
        let stopper = std::thread::spawn(move || {
            while !seen.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(50));
                terminator.terminate();
            }
        });

        let error = host.execute("for (;;) {}", &origin()).unwrap_err();
        ended.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(error.kind, ScriptErrorKind::Terminated);
        stopper.join().unwrap();
        // the stopper may have asked once more after the script ended
        host.forget_termination();
        assert_eq!(host.execute("1 + 1", &origin()), Ok(ScriptValue::Number(2.0)));
    }

    #[test]
    fn a_forgotten_termination_request_does_not_end_the_next_script() {
        let mut host = host();

        host.terminator().terminate();
        host.forget_termination();
        assert_eq!(host.execute("1 + 1", &origin()), Ok(ScriptValue::Number(2.0)));
    }

    #[test]
    fn a_termination_request_made_before_the_work_starts_ends_it() {
        // whoever times a script forgets the old request first and starts the clock
        // then; a request that follows is for this script, however early it comes
        let mut host = host();
        host.forget_termination();
        host.terminator().terminate();
        assert_eq!(
            host.execute("globalThis.ran = 1", &origin()).unwrap_err().kind,
            ScriptErrorKind::Terminated
        );

        host.execute("Promise.resolve().then(() => { globalThis.job = 1 })", &origin())
            .unwrap();
        host.terminator().terminate();
        assert_eq!(
            host.microtask_checkpoint().unwrap_err().kind,
            ScriptErrorKind::Terminated
        );

        host.forget_termination();
        assert_eq!(
            host.execute("typeof ran + typeof job", &origin()),
            Ok(ScriptValue::String("undefinedundefined".to_owned()))
        );
    }

    #[test]
    fn the_heap_limit_ends_a_script() {
        let mut host = host();

        let hoard = "(function () { const a = []; for (;;) a.push(new Array(1000).fill(0)); })()";
        let error = host.execute(hoard, &origin()).unwrap_err();
        assert_eq!(error.kind, ScriptErrorKind::OutOfMemory);
        assert_eq!(host.execute("1 + 1", &origin()), Ok(ScriptValue::Number(2.0)));
    }

    #[test]
    fn the_heap_limit_ends_a_script_that_reaches_it_in_a_builtin() {
        let mut host = host();

        // a dictionary-mode fill runs in V8's runtime, which does not look at a termination
        // request: it goes past the limit and finishes in the headroom V8 is given. 2e6
        // entries reach the 32 MiB limit; 3e6 would abort the process
        for code in [
            "new Array(4e7).fill(0, 0, 2e6); 1",
            "new Array(4e7).fill(0, 0, 2e6); throw 1",
        ] {
            for _ in 0..2 {
                let error = host.execute(code, &origin()).unwrap_err();
                assert_eq!(error.kind, ScriptErrorKind::OutOfMemory, "{code}");
                assert_eq!(host.execute("1 + 1", &origin()), Ok(ScriptValue::Number(2.0)));
            }
        }
    }

    #[test]
    fn console_log_levels() {
        assert_eq!(console("console.log('a', 1)"), [line(ConsoleLevel::Log, "a 1")]);
        assert_eq!(console("console.info('i')"), [line(ConsoleLevel::Info, "i")]);
        assert_eq!(console("console.warn('w')"), [line(ConsoleLevel::Warn, "w")]);
        assert_eq!(console("console.error('e')"), [line(ConsoleLevel::Error, "e")]);
        assert_eq!(console("console.debug('d')"), [line(ConsoleLevel::Debug, "d")]);
        assert_eq!(console("console.trace('t')"), [line(ConsoleLevel::Log, "t")]);
        assert_eq!(console("console.log()"), []);
    }

    #[test]
    fn console_formats_a_string_first_argument() {
        assert_eq!(console("console.log('%s!', 'x')"), [line(ConsoleLevel::Log, "x!")]);
        assert_eq!(console("console.info('%d', 4.7)"), [line(ConsoleLevel::Info, "4")]);
        assert_eq!(
            console("console.warn('a%cb', 'color: red')"),
            [line(ConsoleLevel::Warn, "ab")]
        );
        assert_eq!(
            console("console.error('%f', '1e21')"),
            [line(ConsoleLevel::Error, "1e+21")]
        );
        assert_eq!(
            console("console.debug('%s', 'a', 'b')"),
            [line(ConsoleLevel::Debug, "a b")]
        );
        assert_eq!(console("console.trace('%s!', 'x')"), [line(ConsoleLevel::Log, "x!")]);
        assert_eq!(console("console.group('%s', 'g')"), [line(ConsoleLevel::Log, "g")]);
        assert_eq!(
            console("console.groupCollapsed('%s', 'h')"),
            [line(ConsoleLevel::Log, "h")]
        );
        assert_eq!(
            console("console.assert(false, '%s', 'x')"),
            [line(ConsoleLevel::Error, "Assertion failed: x")]
        );
        assert_eq!(
            console("console.log(new String('%s'), 'x')"),
            [line(ConsoleLevel::Log, "%s x")]
        );
        assert_eq!(console("console.log(1, '%s')"), [line(ConsoleLevel::Log, "1 %s")]);
    }

    #[test]
    fn console_arguments_are_stringified() {
        assert_eq!(
            console("console.log(1.5, true, null, undefined, [1, 2], {})"),
            [line(ConsoleLevel::Log, "1.5 true null undefined 1,2 [object Object]")]
        );
    }

    #[test]
    fn console_prints_a_symbol_as_its_description() {
        // `console` asserts that the script did not throw
        assert_eq!(
            console("console.log(Symbol('x'), Symbol(), Symbol.iterator)"),
            [line(ConsoleLevel::Log, "Symbol(x) Symbol() Symbol(Symbol.iterator)")]
        );
    }

    #[test]
    fn console_prints_a_symbol_when_the_page_replaced_string() {
        assert_eq!(
            console("String = null; console.log('x', Symbol('z'))"),
            [line(ConsoleLevel::Log, "x Symbol(z)")]
        );
    }

    #[test]
    fn a_console_call_passes_on_a_bounded_amount_of_text() {
        use gosub_js_api::console::{CUT, MAX_CALL_TEXT};

        // one argument over the limit: cut, the mark within the limit, and what follows it
        // is left out
        let lines = console("console.log('a'.repeat(100000), 'tail')");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].1, format!("{}{CUT}", "a".repeat(MAX_CALL_TEXT - CUT.len())));

        // many arguments that add up to more
        let lines = console("console.log(...new Array(5000).fill('b'.repeat(1000)))");
        assert_eq!(lines.len(), 1);
        let text = &lines[0].1;
        assert!(text.ends_with(CUT), "{}", &text[text.len() - 20..]);
        assert!(text.len() <= MAX_CALL_TEXT, "{}", text.len());

        // nor do arguments without text come for free
        let lines = console("console.log(...new Array(100000).fill(''))");
        assert_eq!(lines[0].1, format!("{}{CUT}", " ".repeat(MAX_CALL_TEXT - CUT.len())));

        // cut between characters, not inside one
        let lines = console("console.log('x' + '\\u00e9'.repeat(40000))");
        assert_eq!(
            lines[0].1,
            format!("x{}{CUT}", "\u{e9}".repeat((MAX_CALL_TEXT - CUT.len() - 1) / 2))
        );

        // text up to the limit is left alone
        let lines = console("console.log('c'.repeat(65536))");
        assert_eq!(lines[0].1, "c".repeat(MAX_CALL_TEXT));
    }

    #[test]
    fn a_formatted_console_call_passes_on_a_bounded_amount_of_text() {
        use gosub_js_api::console::{CUT, MAX_CALL_TEXT};

        // 65534 bytes of data, each `%f` of `1e20` writes 21
        let lines = console("console.log('%f'.repeat(9362), ...new Array(9362).fill('1e20'))");
        assert_eq!(lines.len(), 1);
        let text = &lines[0].1;
        assert!(text.ends_with(CUT), "{}", &text[text.len() - 20..]);
        assert_eq!(text.len(), MAX_CALL_TEXT);
        assert!(text.starts_with("100000000000000000000100000000000000000000"));

        // the mark of the cut argument would be split by the second cut: it is cut in front.
        // The data before the cut one takes 25 bytes.
        let lines = console("console.log('%f%s' + 'X'.repeat(15), '1e20', 'a'.repeat(100000))");
        assert_eq!(
            lines[0].1,
            format!("1{}{}{CUT}", "0".repeat(20), "a".repeat(MAX_CALL_TEXT - CUT.len() - 25))
        );
    }

    #[test]
    fn console_data_keeps_its_whitespace() {
        assert_eq!(console("console.log('a', 'b  ')"), [line(ConsoleLevel::Log, "a b  ")]);
        assert_eq!(console("console.log('%s\\n', 'x')"), [line(ConsoleLevel::Log, "x\n")]);
    }

    #[test]
    fn console_assert_prints_only_when_the_condition_fails() {
        assert_eq!(console("console.assert(true, 'fine')"), []);
        assert_eq!(
            console("console.assert(1 === 2, 'broken')"),
            [line(ConsoleLevel::Error, "Assertion failed: broken")]
        );
        assert_eq!(
            console("console.assert(0, 'falsy')"),
            [line(ConsoleLevel::Error, "Assertion failed: falsy")]
        );
        assert_eq!(
            console("console.assert()"),
            [line(ConsoleLevel::Error, "Assertion failed")]
        );
    }

    #[test]
    fn console_assert_prints_all_its_data() {
        assert_eq!(
            console("console.assert(false, 'a', 'b')"),
            [line(ConsoleLevel::Error, "Assertion failed: a b")]
        );
        assert_eq!(
            console("console.assert(false, 1, 2)"),
            [line(ConsoleLevel::Error, "Assertion failed 1 2")]
        );
        assert_eq!(
            console("console.assert(false, 1)"),
            [line(ConsoleLevel::Error, "Assertion failed 1")]
        );
        assert_eq!(
            console("console.assert(false, Symbol('y'))"),
            [line(ConsoleLevel::Error, "Assertion failed Symbol(y)")]
        );
        assert_eq!(
            console("console.assert(false, new String('s'))"),
            [line(ConsoleLevel::Error, "Assertion failed s")]
        );
        assert_eq!(
            console("console.assert(false, { toString() { return 'obj' } }, 'b')"),
            [line(ConsoleLevel::Error, "Assertion failed obj b")]
        );
        assert_eq!(console("console.assert(true, 'a', 'b')"), []);
    }

    #[test]
    fn console_count_and_count_reset() {
        assert_eq!(
            console("console.count(); console.count('x'); console.count(); console.countReset(); console.count()"),
            [
                line(ConsoleLevel::Log, "default: 1"),
                line(ConsoleLevel::Log, "x: 1"),
                line(ConsoleLevel::Log, "default: 2"),
                line(ConsoleLevel::Log, "default: 1"),
            ]
        );
        assert_eq!(
            console("console.countReset('never')"),
            [line(ConsoleLevel::Warn, "label does not exist")]
        );
        // a lone surrogate is its own label, printed as U+FFFD
        assert_eq!(
            console("console.count('\\uD800'); console.count('\\uFFFD'); console.countReset('\\uDC00')"),
            [
                line(ConsoleLevel::Log, "\u{FFFD}: 1"),
                line(ConsoleLevel::Log, "\u{FFFD}: 1"),
                line(ConsoleLevel::Warn, "label does not exist"),
            ]
        );
    }

    #[test]
    fn console_groups_indent_what_is_inside() {
        assert_eq!(
            console(
                "console.group('outer'); console.log('in'); console.groupCollapsed('inner'); console.log('deep'); \
                 console.groupEnd(); console.log('in again'); console.groupEnd(); console.log('out')"
            ),
            [
                line(ConsoleLevel::Log, "outer"),
                line(ConsoleLevel::Log, "  in"),
                line(ConsoleLevel::Log, "  inner"),
                line(ConsoleLevel::Log, "    deep"),
                line(ConsoleLevel::Log, "  in again"),
                line(ConsoleLevel::Log, "out"),
            ]
        );
    }

    #[test]
    fn console_clear_leaves_every_group() {
        assert_eq!(
            console("console.group('g'); console.clear(); console.log('flat')"),
            [line(ConsoleLevel::Log, "g"), line(ConsoleLevel::Log, "flat")]
        );
    }

    #[test]
    fn console_timers() {
        let lines = console("console.time('t'); console.timeLog('t', 'half'); console.timeEnd('t')");
        let texts: Vec<&str> = lines.iter().map(|(_, text)| text.as_str()).collect();

        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(
            texts[0].starts_with("t: ") && texts[0].ends_with("ms half"),
            "{texts:?}"
        );
        assert!(texts[1].starts_with("t: ") && texts[1].ends_with("ms"), "{texts:?}");
    }

    #[test]
    fn console_time_end_removes_the_timer() {
        let lines = console(
            "console.time('t'); console.timeEnd('t'); console.timeEnd('t'); console.time('t'); \
             console.timeEnd('t'); console.time(); console.timeEnd(); console.time(); console.timeEnd()",
        );
        let texts: Vec<&str> = lines.iter().map(|(_, text)| text.as_str()).collect();

        assert_eq!(texts.len(), 5, "{texts:?}");
        assert_eq!(lines[1], line(ConsoleLevel::Warn, "Timer 't' does not exist"));
        assert!(texts[0].starts_with("t: ") && texts[2].starts_with("t: "), "{texts:?}");
        assert!(
            texts[3].starts_with("default: ") && texts[4].starts_with("default: "),
            "{texts:?}"
        );
    }

    #[test]
    fn console_dir_dirxml_and_table() {
        assert_eq!(console("console.dir('item')"), [line(ConsoleLevel::Log, "'item'")]);
        assert_eq!(console("console.dirxml('a', 'b')"), [line(ConsoleLevel::Log, "a b")]);
        assert_eq!(console("console.table('rows')"), [line(ConsoleLevel::Log, "rows")]);
        assert_eq!(console("console.dir(); console.table()"), []);
    }

    #[test]
    fn console_methods_log_without_console_as_their_receiver() {
        let (mut host, lines) = host_and_console();

        assert_eq!(
            host.execute(
                "const log = console.log; log('detached'); \
                 ['each'].forEach(console.info); \
                 Promise.resolve('later').then(console.warn); \
                 console.error.call(undefined, 'called')",
                &origin()
            ),
            Ok(ScriptValue::Undefined)
        );
        assert_eq!(host.microtask_checkpoint(), Ok(()));
        assert_eq!(
            *lines.lock(),
            [
                line(ConsoleLevel::Log, "detached"),
                line(ConsoleLevel::Info, "each 0 each"),
                line(ConsoleLevel::Error, "called"),
                line(ConsoleLevel::Warn, "later"),
            ]
        );
    }

    #[test]
    fn console_is_a_namespace_on_the_global() {
        let mut host = host();

        assert_eq!(
            host.execute(
                "const d = Object.getOwnPropertyDescriptor(globalThis, 'console'); \
                 const proto = Object.getPrototypeOf(console); \
                 [d.writable, d.enumerable, d.configurable, \
                  proto !== Object.prototype, Object.getPrototypeOf(proto) === Object.prototype, \
                  Object.prototype.toString.call(console), typeof console.log, console.log.length]",
                &origin()
            ),
            Ok(ScriptValue::Json(
                "[true,false,true,true,true,\"[object console]\",\"function\",0]".to_owned()
            ))
        );
    }

    #[test]
    fn console_operations_are_named_for_the_operation() {
        assert_eq!(
            host().execute(
                "Object.keys(console).filter(k => console[k].name !== k).join() + '|' + console.countReset.name",
                &origin()
            ),
            Ok(ScriptValue::String("|countReset".to_owned()))
        );
    }

    #[test]
    fn console_operations_are_not_constructors() {
        let mut host = host();

        let error = host.execute("new console.log('n')", &origin()).unwrap_err();
        assert!(error.message.starts_with("TypeError"), "{}", error.message);
        assert_eq!(
            host.execute("'prototype' in console.log", &origin()),
            Ok(ScriptValue::Bool(false))
        );
    }

    #[test]
    fn a_missing_console_label_is_the_default_one() {
        let lines = console("console.count(undefined); console.time(undefined); console.timeEnd()");

        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0], line(ConsoleLevel::Log, "default: 1"));
        assert!(lines[1].1.starts_with("default: "), "{lines:?}");
    }

    #[test]
    fn console_data_whose_text_throws_prints_as_nothing() {
        // `console` asserts that the script did not throw
        assert_eq!(
            console("console.log({ toString() { throw new Error('x') } }, 'after'); console.log(Object.create(null))"),
            [line(ConsoleLevel::Log, " after"), line(ConsoleLevel::Log, "")]
        );
    }

    #[test]
    fn a_console_label_whose_text_throws_throws() {
        let error = host()
            .execute("console.count({ toString() { throw new Error('lbl') } })", &origin())
            .unwrap_err();

        assert_eq!(error.kind, ScriptErrorKind::Exception);
        assert_eq!(error.message, "Error: lbl");
    }

    #[test]
    fn a_console_label_is_a_string_as_webidl_converts_it() {
        let error = host().execute("console.count(Symbol('s'))", &origin()).unwrap_err();

        assert_eq!(error.kind, ScriptErrorKind::Exception);
        assert!(error.message.starts_with("TypeError"), "{}", error.message);
    }

    #[test]
    fn console_state_lasts_across_scripts() {
        let (mut host, lines) = host_and_console();

        assert_eq!(
            host.execute("console.count('n')", &origin()),
            Ok(ScriptValue::Undefined)
        );
        assert_eq!(
            host.execute("console.count('n')", &origin()),
            Ok(ScriptValue::Undefined)
        );
        assert_eq!(
            *lines.lock(),
            [line(ConsoleLevel::Log, "n: 1"), line(ConsoleLevel::Log, "n: 2")]
        );
    }

    #[test]
    fn dom_exception_is_there_without_a_document() {
        let mut host = host();

        assert_eq!(
            host.execute(
                "typeof document + ' ' + new DOMException('m', 'NotFoundError').code",
                &origin()
            ),
            Ok(ScriptValue::String("undefined 8".to_owned()))
        );
    }

    #[test]
    fn navigator_says_the_user_agent_and_language_it_was_given() {
        let mut host = host().navigator("Gosub/1", "nl-NL").unwrap();

        assert_eq!(
            host.execute("navigator.userAgent + ' ' + navigator.language", &origin()),
            Ok(ScriptValue::String("Gosub/1 nl-NL".to_owned()))
        );
    }

    #[test]
    fn navigator_says_what_a_page_reads_of_the_browser() {
        let mut host = host().navigator("Gosub/1", "nl-NL").unwrap();

        assert_eq!(
            host.execute(
                "[navigator.platform === '' ? 'none' : typeof navigator.platform, navigator.languages.join(), \
                 navigator.languages === navigator.languages, Object.isFrozen(navigator.languages), \
                 navigator.maxTouchPoints, navigator.cookieEnabled, navigator.onLine, \
                 JSON.stringify(navigator.vendor), navigator.hardwareConcurrency >= 1, navigator.webdriver, \
                 navigator.userAgentData === navigator.userAgentData, \
                 JSON.stringify(navigator.userAgentData.brands), navigator.userAgentData.mobile, \
                 typeof navigator.userAgentData.platform].join()",
                &origin()
            ),
            Ok(ScriptValue::String(
                "string,nl-NL,true,true,0,true,true,\"\",true,false,true,[],false,string".to_owned()
            ))
        );
        host.execute(
            "var hints; navigator.userAgentData.getHighEntropyValues(['platform']).then(v => { hints = v })",
            &origin(),
        )
        .unwrap();
        assert_eq!(host.microtask_checkpoint(), Ok(()));
        assert_eq!(
            host.execute("hints.platform === navigator.userAgentData.platform", &origin()),
            Ok(ScriptValue::Bool(true))
        );
    }

    #[test]
    fn performance_keeps_marks_and_measures() {
        let mut host = host();

        assert_eq!(
            host.execute(
                "const a = performance.mark('a', { startTime: 10, detail: 'd' }); \
                 performance.mark('b', { startTime: 25 }); \
                 const m = performance.measure('a to b', 'a', 'b'); \
                 const o = performance.measure('opts', { start: 'a', duration: 5 }); \
                 [a.entryType, a.startTime, a.detail, m.duration, m.startTime, o.duration, \
                  performance.getEntries().map(e => e.name).join('|'), \
                  performance.getEntriesByType('mark').length, \
                  performance.getEntriesByName('a to b')[0] === m, \
                  performance.getEntriesByType('navigation').length].join()",
                &origin()
            ),
            Ok(ScriptValue::String(
                "mark,10,d,15,10,5,a|a to b|opts|b,2,true,0".to_owned()
            ))
        );
        assert_eq!(
            host.execute(
                "performance.clearMarks('a'); performance.clearMeasures(); \
                 performance.getEntries().map(e => e.name).join()",
                &origin()
            ),
            Ok(ScriptValue::String("b".to_owned()))
        );
        let error = host.execute("performance.measure('x', 'nope')", &origin()).unwrap_err();
        assert_eq!(error.message, "SyntaxError: measure: there is no mark named nope");
    }

    #[test]
    fn performance_says_its_time_origin_and_timing() {
        let mut host = host();

        assert_eq!(
            host.execute(
                "[Math.abs(performance.timeOrigin + performance.now() - Date.now()) < 1000, \
                  performance.timing.navigationStart === Math.round(performance.timeOrigin), \
                  performance.timing.fetchStart === performance.timing.navigationStart, \
                  performance.timing.loadEventEnd, performance.timing === performance.timing].join()",
                &origin()
            ),
            Ok(ScriptValue::String("true,true,true,0,true".to_owned()))
        );
    }

    #[test]
    fn atob_and_btoa_convert_binary_strings() {
        let mut host = host();

        assert_eq!(
            host.execute(
                "[btoa('hello'), atob('aGVsbG8='), atob(' aGVs bG8 '), btoa('\\xff')].join()",
                &origin()
            ),
            Ok(ScriptValue::String("aGVsbG8=,hello,hello,/w==".to_owned()))
        );
        for source in ["btoa('\\u0100')", "atob('a')", "atob('!!!!')"] {
            let error = host.execute(source, &origin()).unwrap_err();
            assert!(
                error.message.starts_with("InvalidCharacterError"),
                "{source}: {}",
                error.message
            );
        }
        let error = host.execute("atob()", &origin()).unwrap_err();
        assert_eq!(
            error.message,
            "TypeError: atob: 1 argument required, but only 0 present"
        );
    }

    #[test]
    fn text_encoder_and_decoder_convert_utf8_and_other_encodings() {
        let mut host = host();

        assert_eq!(
            host.execute(
                "const bytes = new TextEncoder().encode('a\\u00e9\\u20ac\\ud83d\\ude00\\ud800'); \
                 [bytes instanceof Uint8Array, Array.from(bytes).join(' '), new TextEncoder().encoding, \
                  new TextDecoder().decode(bytes) === 'a\\u00e9\\u20ac\\ud83d\\ude00\\ufffd', \
                  new TextDecoder().decode(bytes.buffer).length, \
                  new TextDecoder('latin1').decode(new Uint8Array([0xe9])), \
                  new TextDecoder('latin1').encoding, new TextDecoder().decode(), \
                  new TextDecoder().decode(new Uint8Array([0xef, 0xbb, 0xbf, 0x61])), \
                  new TextDecoder('utf-8', { ignoreBOM: true }).decode(new Uint8Array([0xef, 0xbb, 0xbf])).length, \
                  new TextEncoder().encode.name, new TextDecoder().decode.name].join()",
                &origin()
            ),
            Ok(ScriptValue::String(
                "true,97 195 169 226 130 172 240 159 152 128 239 191 189,utf-8,true,6,\u{e9},windows-1252,,a,1,encode,decode"
                    .to_owned()
            ))
        );
        // a sequence split over two calls
        assert_eq!(
            host.execute(
                "const d = new TextDecoder(); \
                 d.decode(new Uint8Array([0xe2, 0x82]), { stream: true }) + '|' + d.decode(new Uint8Array([0xac]))",
                &origin()
            ),
            Ok(ScriptValue::String("|\u{20ac}".to_owned()))
        );
        let error = host
            .execute(
                "new TextDecoder('utf-8', { fatal: true }).decode(new Uint8Array([0xff]))",
                &origin(),
            )
            .unwrap_err();
        assert!(error.message.starts_with("TypeError"), "{}", error.message);
        let error = host.execute("new TextDecoder('nope')", &origin()).unwrap_err();
        assert!(error.message.starts_with("RangeError"), "{}", error.message);
        let error = host.execute("new TextDecoder().decode('text')", &origin()).unwrap_err();
        assert!(error.message.starts_with("TypeError"), "{}", error.message);
    }

    #[test]
    fn performance_now_counts_up_from_the_time_origin() {
        let mut host = host();

        assert_eq!(
            host.execute(
                "const a = performance.now(); performance.mark('x'); \
                 a >= 0 && performance.now() >= a && typeof a === 'number'",
                &origin()
            ),
            Ok(ScriptValue::Bool(true))
        );
    }

    #[test]
    fn a_queued_microtask_runs_at_the_checkpoint() {
        let mut host = host();

        assert_eq!(
            host.execute("var seen = 0; queueMicrotask(() => { seen = 1 }); seen", &origin()),
            Ok(ScriptValue::Number(0.0))
        );
        assert_eq!(host.microtask_checkpoint(), Ok(()));
        assert_eq!(host.execute("seen", &origin()), Ok(ScriptValue::Number(1.0)));
        let error = host.execute("queueMicrotask(1)", &origin()).unwrap_err();
        assert_eq!(
            error.message,
            "TypeError: queueMicrotask: the callback is not a function"
        );
    }

    #[test]
    fn a_page_can_set_and_clear_a_timer() {
        let mut host = host();

        assert_eq!(
            host.execute(
                "const id = setTimeout(() => {}, 10); clearTimeout(id); typeof id",
                &origin()
            ),
            Ok(ScriptValue::String("number".to_owned()))
        );
    }

    /// Runs the host's timers until none is left, waiting for each to be due.
    fn run_all_timers(host: &mut JsHost<V8>) {
        while let Some(wait) = host.next_timer() {
            std::thread::sleep(wait);
            assert_eq!(host.run_timers_with(Lent::default()), Ok(()));
        }
    }

    #[test]
    fn a_timer_is_due_on_the_wall_clock_and_runs_then() {
        let mut host = host();
        assert_eq!(host.next_timer(), None);

        host.execute(
            "globalThis.seen = []; setTimeout((a) => seen.push(a), 300, 'late'); \
             setTimeout(() => { seen.push('soon'); Promise.resolve().then(() => seen.push('job')) }, 0)",
            &origin(),
        )
        .unwrap();
        assert_eq!(host.next_timer(), Some(Duration::ZERO));
        assert_eq!(host.run_timers_with(Lent::default()), Ok(()));
        assert_eq!(
            host.execute("seen.join()", &origin()),
            Ok(ScriptValue::String("soon,job".to_owned()))
        );
        let wait = host.next_timer().unwrap();
        assert!(wait > Duration::ZERO && wait <= Duration::from_millis(300), "{wait:?}");
        run_all_timers(&mut host);
        assert_eq!(
            host.execute("seen.join()", &origin()),
            Ok(ScriptValue::String("soon,job,late".to_owned()))
        );
    }

    #[test]
    fn a_message_posted_on_a_channel_arrives_as_a_task() {
        let mut host = host();

        host.execute(
            "globalThis.seen = []; const channel = new MessageChannel(); \
             channel.port1.onmessage = (e) => seen.push('on ' + e.data); \
             channel.port1.addEventListener('message', (e) => seen.push('listener ' + e.data)); \
             channel.port2.postMessage(7); seen.push('posted')",
            &origin(),
        )
        .unwrap();
        run_all_timers(&mut host);
        assert_eq!(
            host.execute("seen.join()", &origin()),
            Ok(ScriptValue::String("posted,on 7,listener 7".to_owned()))
        );
    }

    pub(crate) mod lent {
        use super::*;
        use gosub_css3::system::Css3System;
        use gosub_html5::document::builder::DocumentBuilderImpl;
        use gosub_html5::document::document_impl::DocumentImpl;
        use gosub_html5::parser::Html5Parser;
        use gosub_interface::config::ModuleConfiguration;
        use gosub_interface::document::Document as _;
        use gosub_interface::script::DocumentReadiness;
        use gosub_shared::byte_stream::{ByteStream, Encoding};
        use gosub_shared::node::NodeId;

        #[derive(Clone, Debug, PartialEq)]
        pub(crate) struct Config;

        impl ModuleConfiguration for Config {
            type CssSystem = Css3System;
            type Document = DocumentImpl<Self>;
            type HtmlParser = Html5Parser<'static, Self>;
        }

        pub(crate) type Doc = DocumentImpl<Config>;

        pub(crate) fn parse(html: &str) -> Doc {
            let mut stream = ByteStream::from_str(html, Encoding::UTF8);
            let mut doc = DocumentBuilderImpl::new_document::<Config>(None);
            Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None).unwrap();
            doc
        }

        fn lending_host() -> JsHost<V8> {
            host().lends(lending())
        }

        pub(crate) fn lending() -> Lending {
            Lending::new(DocumentBuilderImpl::new_document::<Config>(None))
        }

        pub(crate) fn to_change(doc: &mut Doc) -> Lent<'_> {
            Lent {
                document: Some(LentDocument::Mut(doc)),
                interaction: None,
                layout: None,
            }
        }

        fn text(value: &str) -> Result<ScriptValue, ScriptError> {
            Ok(ScriptValue::String(value.to_owned()))
        }

        const PAGE: &str = "<p id=a>one</p>";

        #[test]
        fn a_script_reads_and_changes_the_document_lent_to_it() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);

            assert_eq!(
                host.execute_with(
                    "const a = document.getElementById('a'); a.textContent = 'two'; a.localName",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("p")
            );
            let a = doc.node_by_dom_id_in(NodeId::root(), &"a".into()).unwrap();
            assert_eq!(doc.text_value(doc.children(a)[0]), Some("two"));
        }

        #[test]
        fn promise_jobs_run_with_the_document_lent_to_the_checkpoint() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);

            host.execute_with(
                "Promise.resolve().then(() => { document.getElementById('a').textContent = 'job' })",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            assert_eq!(host.microtask_checkpoint_with(to_change(&mut doc)), Ok(()));
            let a = doc.node_by_dom_id_in(NodeId::root(), &"a".into()).unwrap();
            assert_eq!(doc.text_value(doc.children(a)[0]), Some("job"));
        }

        #[test]
        fn a_custom_element_the_parser_inserts_after_its_definition_is_upgraded_before_the_next_script() {
            use gosub_html5::node::HTML_NAMESPACE;
            use gosub_shared::attributes::Attributes;
            use gosub_shared::byte_stream::Location;

            let mut host = lending_host();
            let mut doc = parse(PAGE);
            host.execute_with(
                "window.log = []; customElements.define('x-y', class extends HTMLElement { \
                 constructor() { super(); log.push('made ' + document.readyState) } \
                 connectedCallback() { log.push('connected') } }); \
                 document.addEventListener('readystatechange', () => { window.seen = log.join() })",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            // as the parser inserts it: without the realm
            let a = doc.node_by_dom_id_in(NodeId::root(), &"a".into()).unwrap();
            let x = doc.create_element("x-y", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
            doc.attach(x, a, None).unwrap();

            assert_eq!(
                host.execute_with("log.join()", &origin(), to_change(&mut doc)),
                text("made loading,connected")
            );
            let y = doc.create_element("x-y", Some(HTML_NAMESPACE), Attributes::new(), Location::default());
            doc.attach(y, a, None).unwrap();
            // and the ones after the last script, before the document says it is interactive
            host.document_readiness(DocumentReadiness::Interactive, to_change(&mut doc));
            assert_eq!(
                host.execute_with("seen", &origin(), to_change(&mut doc)),
                text("made loading,connected,made loading,connected")
            );
        }

        #[test]
        fn a_script_with_nothing_lent_cannot_reach_the_document() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);
            host.document_readiness(DocumentReadiness::Complete, to_change(&mut doc));

            let error = host.execute("document.body", &origin()).unwrap_err();
            assert_eq!(error.message, "Error: the document is in use by the host");
            assert_eq!(host.execute("typeof document", &origin()), text("object"));
        }

        #[test]
        fn ready_state_follows_what_the_host_says() {
            let mut host = lending_host();
            let mut doc = parse("<title> A \n page </title><p id=a>one</p>");
            let state = |host: &mut JsHost<V8>, doc: &mut Doc| {
                host.execute_with("document.readyState", &origin(), to_change(doc))
            };

            assert_eq!(state(&mut host, &mut doc), text("loading"));
            host.document_readiness(DocumentReadiness::Interactive, to_change(&mut doc));
            assert_eq!(state(&mut host, &mut doc), text("interactive"));
            host.document_readiness(DocumentReadiness::Complete, to_change(&mut doc));
            assert_eq!(state(&mut host, &mut doc), text("complete"));
            assert_eq!(
                host.execute_with(
                    "'use strict'; document.title = 'set'; document.title",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("set")
            );
        }

        #[test]
        fn current_script_is_the_element_whose_script_runs() {
            let mut host = lending_host();
            let mut doc = parse("<script id=s></script><p id=a>one</p>");
            let script = doc.node_by_dom_id_in(NodeId::root(), &"s".into());
            let of_script = ScriptOrigin {
                element: script,
                ..origin()
            };

            assert_eq!(
                host.execute_with(
                    "var later = 'unset'; setTimeout(() => { later = document.currentScript }, 0); \
                     document.currentScript.id",
                    &of_script,
                    to_change(&mut doc)
                ),
                text("s")
            );
            assert_eq!(
                host.execute_with("String(document.currentScript)", &origin(), to_change(&mut doc)),
                text("null")
            );
            std::thread::sleep(Duration::from_millis(5));
            host.run_timers_with(to_change(&mut doc)).unwrap();
            assert_eq!(
                host.execute_with("String(later)", &origin(), to_change(&mut doc)),
                text("null")
            );
        }

        #[test]
        fn a_script_that_removes_its_own_element_still_reads_it_as_current_script() {
            let mut host = lending_host();
            let mut doc = parse("<body><p>one</p><script id=s></script><p id=o></p></body>");
            let script = doc.node_by_dom_id_in(NodeId::root(), &"s".into());
            let of_script = ScriptOrigin {
                element: script,
                ..origin()
            };

            // the script's element has no wrapper when the body is cleared, so nothing but
            // the running script keeps it
            assert_eq!(
                host.execute_with(
                    "document.body.textContent = ''; \
                     const inner = document.createElement('script'); \
                     inner.textContent = 'window.inner = document.currentScript === inner'; \
                     document.body.append(inner); \
                     document.body.textContent = ''; \
                     document.currentScript ? document.currentScript.id : 'null'",
                    &of_script,
                    to_change(&mut doc)
                ),
                text("s")
            );
            assert_eq!(
                host.execute_with(
                    "String(window.inner) + ':' + String(document.currentScript)",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("true:null")
            );
        }

        #[test]
        fn post_message_fires_message_at_the_window_for_its_own_origin() {
            let mut host = lending_host();
            let mut stream = ByteStream::from_str(PAGE, Encoding::UTF8);
            let url = url::Url::parse("https://example.org/page").ok();
            let mut doc = DocumentBuilderImpl::new_document::<Config>(url);
            Html5Parser::<Config>::parse_document(&mut stream, &mut doc, None).unwrap();

            assert_eq!(
                host.execute_with(
                    "var got = []; \
                     window.onmessage = e => got.push(e.data + '@' + e.origin + ':' + (e.source === window)); \
                     addEventListener('message', e => got.push('l' + e.data)); \
                     postMessage('a', '*'); postMessage('b', 'https://example.org/other'); \
                     postMessage('c', 'https://other.example'); postMessage('d', { targetOrigin: '/' }); \
                     postMessage('e'); postMessage('f', null); String(got.length)",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("0")
            );
            std::thread::sleep(Duration::from_millis(5));
            host.run_timers_with(to_change(&mut doc)).unwrap();
            assert_eq!(
                host.execute_with("got.join()", &origin(), to_change(&mut doc)),
                text(
                    "a@https://example.org:true,la,b@https://example.org:true,lb,\
                     d@https://example.org:true,ld,e@https://example.org:true,le,f@https://example.org:true,lf"
                )
            );
            let error = host
                .execute_with("postMessage('x', 'no url')", &origin(), to_change(&mut doc))
                .unwrap_err();
            assert_eq!(error.message, "SyntaxError: postMessage: 'no url' is not a valid URL");
            // cloned when posted: a later change does not reach the listener
            assert_eq!(
                host.execute_with(
                    "var cloned; addEventListener('message', e => { cloned = e.data }); \
                     const sent = { n: 1 }; postMessage(sent, '*'); sent.n = 2; String(cloned)",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("undefined")
            );
            std::thread::sleep(Duration::from_millis(5));
            host.run_timers_with(to_change(&mut doc)).unwrap();
            assert_eq!(
                host.execute_with("cloned !== sent && cloned.n === 1", &origin(), to_change(&mut doc)),
                Ok(ScriptValue::Bool(true))
            );
            for source in [
                "postMessage(() => 1, '*')",
                "postMessage(() => 1, 'https://other.example')",
                "postMessage(history, '*')",
            ] {
                let error = host.execute_with(source, &origin(), to_change(&mut doc)).unwrap_err();
                assert!(
                    error.message.starts_with("DataCloneError"),
                    "{source}: {}",
                    error.message
                );
            }
        }

        #[test]
        fn performance_timing_says_when_the_document_got_ready() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);
            host.execute_with(
                "var seen = []; document.addEventListener('DOMContentLoaded', () => \
                 seen.push(performance.timing.domContentLoadedEventStart > 0, performance.timing.domContentLoadedEventEnd)); \
                 addEventListener('load', () => seen.push(performance.timing.loadEventStart > 0, performance.timing.loadEventEnd)); \
                 String(performance.timing.domInteractive)",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            host.document_readiness(DocumentReadiness::Interactive, to_change(&mut doc));
            host.document_readiness(DocumentReadiness::Complete, to_change(&mut doc));

            assert_eq!(
                host.execute_with(
                    "const t = performance.timing; \
                     [seen.join(), t.navigationStart <= t.domInteractive, \
                      t.domInteractive <= t.domContentLoadedEventStart, \
                      t.domContentLoadedEventEnd <= t.domComplete, t.domComplete <= t.loadEventStart, \
                      t.loadEventStart <= t.loadEventEnd, t.loadEventEnd - t.navigationStart < 60000].join()",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("true,0,true,0,true,true,true,true,true,true")
            );
        }

        #[test]
        fn performance_measures_from_the_names_of_its_timing() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);
            assert_eq!(
                host.execute_with(
                    "const early = performance.measure('since', 'navigationStart'); \
                     let thrown; \
                     try { performance.measure('load', 'navigationStart', 'loadEventEnd') } catch (e) { thrown = e.name } \
                     performance.timing.custom = 0; performance.mark('custom', { startTime: 5 }); \
                     const own = performance.measure('own', 'custom', 10); \
                     [early.startTime, early.duration > 0, thrown, own.startTime, own.duration].join()",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("0,true,InvalidAccessError,5,5")
            );
            host.document_readiness(DocumentReadiness::Interactive, to_change(&mut doc));
            host.document_readiness(DocumentReadiness::Complete, to_change(&mut doc));
            assert_eq!(
                host.execute_with(
                    "const t = performance.timing; \
                     const load = performance.measure('load', 'domInteractive', 'loadEventEnd'); \
                     [load.startTime === t.domInteractive - t.navigationStart, \
                      load.duration === t.loadEventEnd - t.domInteractive].join()",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("true,true")
            );
        }

        #[test]
        fn a_page_with_an_opaque_origin_gets_messages_only_for_any_origin() {
            let mut host = lending_host();
            // no URL: about:blank, whose origin is opaque
            let mut doc = parse(PAGE);
            host.execute_with(
                "var got = []; addEventListener('message', e => got.push(e.data + ':' + e.origin)); \
                 postMessage('data', 'data:text/plain,other'); postMessage('null', 'null:'); \
                 postMessage('any', '*'); postMessage('self', '/')",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(5));
            host.run_timers_with(to_change(&mut doc)).unwrap();
            assert_eq!(
                host.execute_with("got.join()", &origin(), to_change(&mut doc)),
                text("any:null,self:null")
            );
        }

        #[test]
        fn ready_state_said_before_the_document_is_installed_holds_after() {
            let mut host = lending_host();
            let shared = std::sync::Arc::new(parse(PAGE));
            host.document_readiness(
                DocumentReadiness::Complete,
                Lent {
                    document: Some(LentDocument::Shared(&shared)),
                    interaction: None,
                    layout: None,
                },
            );

            let mut doc = parse(PAGE);
            assert_eq!(
                host.execute_with("document.readyState", &origin(), to_change(&mut doc)),
                text("complete")
            );
        }

        #[derive(Clone, Debug, PartialEq)]
        struct Other;

        impl ModuleConfiguration for Other {
            type CssSystem = Css3System;
            type Document = DocumentImpl<Self>;
            type HtmlParser = Html5Parser<'static, Self>;
        }

        #[test]
        fn a_document_of_another_type_does_not_cost_the_realm_its_document() {
            let mut host = lending_host();
            let mut other = DocumentBuilderImpl::new_document::<Other>(None);
            let lent = Lent {
                document: Some(LentDocument::Mut(&mut other)),
                interaction: None,
                layout: None,
            };
            assert_eq!(host.execute_with("typeof document", &origin(), lent), text("undefined"));

            let mut doc = parse(PAGE);
            assert_eq!(
                host.execute_with(
                    "document.getElementById('a').textContent",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("one")
            );
        }

        #[test]
        fn document_cookie_is_empty_and_a_set_does_nothing() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);

            assert_eq!(
                host.execute_with(
                    "document.cookie = 'a=1'; String(document.cookie.match(/a=/))",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("null")
            );
        }

        #[test]
        fn location_is_the_url_of_the_document_lent_to_it() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/a/b.html?q=1#top".parse().ok();

            assert_eq!(
                host.execute_with(
                    "[location.href, location.hostname, location.pathname, location.search, \
                      location.hash, document.location === location].join(' ')",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("https://example.org/a/b.html?q=1#top example.org /a/b.html ?q=1 #top true")
            );
        }

        #[test]
        fn storage_is_what_the_host_gives_for_the_url_of_the_document() {
            use gosub_js_api::storage::{Areas, Storage};
            use std::cell::RefCell;

            let asked = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
            let seen = std::sync::Arc::clone(&asked);
            let mut host = lending_host().storage(Box::new(move |href| {
                seen.lock().push(href.to_owned());
                Some(Areas {
                    local: Box::new(RefCell::new(Storage::new())),
                    session: Box::new(RefCell::new(Storage::new())),
                })
            }));
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/a".parse().ok();

            assert_eq!(
                host.execute_with(
                    "localStorage.setItem('k', 'v'); \
                     [localStorage.getItem('k'), sessionStorage.getItem('k'), \
                      typeof requestIdleCallback].join()",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("v,,function")
            );
            assert_eq!(*asked.lock(), ["https://example.org/a"]);
        }

        #[test]
        fn without_storage_reading_it_throws_a_security_error() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/a".parse().ok();

            assert_eq!(
                host.execute_with(
                    "try { localStorage; 'read' } catch (e) { e.name }",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("SecurityError")
            );
        }

        /// As the script thread does: waits for `next_timer` to say a task is due, then runs it.
        fn run_due(host: &mut JsHost<V8>, doc: &mut Doc, until: impl Fn(&mut JsHost<V8>, &mut Doc) -> bool) {
            let start = std::time::Instant::now();
            while !until(host, doc) {
                assert!(start.elapsed() < std::time::Duration::from_secs(5), "nothing came");
                match host.next_timer() {
                    Some(wait) if wait.is_zero() => host.run_timers_with(to_change(doc)).unwrap(),
                    Some(wait) => std::thread::sleep(wait),
                    None => panic!("the host is waiting for nothing"),
                }
            }
        }

        /// Images at example.org: `big.png` is 40x30, `logo.svg` 0x0, anything else cannot be had.
        fn image_host() -> JsHost<V8> {
            let mut host = lending_host();
            host.fetch_images_with(std::sync::Arc::new(|url: &str, _policy: &str| match url {
                "https://example.org/big.png" => Some((40, 30)),
                "https://example.org/logo.svg" => Some((0, 0)),
                _ => None,
            }));
            host
        }

        #[test]
        fn an_image_the_parser_made_fires_load_or_error_once_the_document_is_parsed() {
            let mut host = image_host();
            let mut doc = parse(
                "<img id=a src=big.png onload=\"seen.push('a load ' + this.complete + ' ' + this.naturalWidth)\">\
                 <img id=b src=gone.png onerror=\"seen.push('b error ' + this.complete + ' ' + this.naturalWidth)\">\
                 <img id=h src=big.png style='display: none'><img id=n><img id=e src=''>",
            );
            doc.url = "https://example.org/page".parse().ok();

            host.execute_with(
                "globalThis.seen = []; \
                 document.getElementById('h').addEventListener('load', (e) => seen.push('h load ' + e.bubbles)); \
                 document.getElementById('e').addEventListener('error', () => seen.push('e error')); \
                 document.getElementById('n').addEventListener('load', () => seen.push('n load')); \
                 document.getElementById('a').complete + ' ' + document.getElementById('n').complete",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            host.document_readiness(DocumentReadiness::Interactive, to_change(&mut doc));
            let seen = |host: &mut JsHost<V8>, doc: &mut Doc| {
                host.execute_with("seen.slice().sort().join()", &origin(), to_change(doc))
            };
            run_due(&mut host, &mut doc, |host, doc| {
                seen(host, doc) == text("a load true 40,b error true 0,e error,h load false")
            });
            assert_eq!(
                host.execute_with(
                    "const a = document.getElementById('a'); \
                     [a instanceof HTMLImageElement, a.naturalHeight, a.width, a.currentSrc].join()",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("true,30,40,https://example.org/big.png")
            );
        }

        #[test]
        fn the_window_load_waits_for_the_images() {
            let mut host = image_host();
            let mut doc = parse(
                "<img id=a src=big.png onload=\"seen.push('img ' + document.readyState)\">\
                 <img src=gone.png>",
            );
            doc.url = "https://example.org/page".parse().ok();

            host.execute_with(
                "globalThis.seen = []; \
                 document.addEventListener('DOMContentLoaded', () => seen.push('dcl')); \
                 window.addEventListener('load', () => { const a = document.getElementById('a'); \
                   seen.push('load ' + document.readyState + ' ' + a.complete + ' ' + a.naturalWidth); }); true",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            host.document_readiness(DocumentReadiness::Interactive, to_change(&mut doc));
            host.document_readiness(DocumentReadiness::Complete, to_change(&mut doc));
            assert_eq!(
                host.execute_with(
                    "seen.join() + ' ' + document.readyState",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("dcl interactive")
            );
            run_due(&mut host, &mut doc, |host, doc| {
                host.execute_with("seen.join()", &origin(), to_change(doc))
                    == text("dcl,img interactive,load complete true 40")
            });
        }

        /// A promise job of the window load listener that is ended after the last image came
        /// ends the turn that fired it, as one of any other task does.
        #[test]
        fn a_load_job_ended_after_the_images_came_ends_the_turn() {
            let mut host = image_host();
            let mut doc = parse("<img src=big.png>");
            doc.url = "https://example.org/page".parse().ok();

            host.execute_with(
                "window.addEventListener('load', () => Promise.resolve().then(() => { for (;;) {} })); true",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            host.document_readiness(DocumentReadiness::Interactive, to_change(&mut doc));
            host.document_readiness(DocumentReadiness::Complete, to_change(&mut doc));
            let ended = super::ended_by_time(&mut host, |host| {
                let start = std::time::Instant::now();
                loop {
                    assert!(
                        start.elapsed() < std::time::Duration::from_secs(5),
                        "the load never ran"
                    );
                    match host.next_timer() {
                        Some(wait) if wait.is_zero() => {
                            if let Err(error) = host.run_timers_with(to_change(&mut doc)) {
                                break Some(error);
                            }
                        }
                        Some(wait) => std::thread::sleep(wait),
                        None => break None,
                    }
                }
            });
            assert_eq!(ended.map(|error| error.kind), Some(ScriptErrorKind::Terminated));
        }

        #[test]
        fn without_images_the_window_load_comes_at_once() {
            let mut host = image_host();
            let mut doc = parse(PAGE);
            host.execute_with(
                "globalThis.seen = []; window.onload = () => seen.push('load'); true",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            host.document_readiness(DocumentReadiness::Interactive, to_change(&mut doc));
            host.document_readiness(DocumentReadiness::Complete, to_change(&mut doc));
            assert_eq!(
                host.execute_with(
                    "seen.join() + ' ' + document.readyState",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("load complete")
            );
        }

        #[test]
        fn an_image_a_script_makes_fires_once_for_its_last_src() {
            let mut host = image_host();
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/page".parse().ok();

            host.execute_with(
                "globalThis.seen = []; \
                 const i = new Image(5); i.onload = () => seen.push('i load ' + i.naturalWidth + ' ' + i.width); \
                 i.onerror = () => seen.push('i error'); i.src = 'gone.png'; i.src = 'big.png'; \
                 const j = document.createElement('img'); j.addEventListener('error', () => seen.push('j error')); \
                 j.setAttribute('src', 'nope.png'); \
                 document.body.innerHTML = '<img src=logo.svg onload=\"seen.push(`svg load`)\">'; \
                 globalThis.decoded = []; \
                 i.decode().then(() => decoded.push('i'), () => decoded.push('i rejected')); \
                 j.decode().then(() => decoded.push('j'), (e) => decoded.push('j ' + e.name)); \
                 const v = new Image(); v.src = 'logo.svg'; v.decode().then(() => decoded.push('svg')); \
                 const w = new Image(); w.src = 'big.png'; \
                 w.decode().then(() => decoded.push('w'), (e) => decoded.push('w ' + e.name)); w.src = 'big.png?2'; \
                 i.complete",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            let seen = |host: &mut JsHost<V8>, doc: &mut Doc| {
                host.execute_with(
                    "seen.slice().sort().join() + ';' + decoded.slice().sort().join()",
                    &origin(),
                    to_change(doc),
                )
            };
            run_due(&mut host, &mut doc, |host, doc| {
                seen(host, doc) == text("i load 40 5,j error,svg load;i,j EncodingError,svg,w EncodingError")
            });
        }

        #[test]
        fn an_inserted_script_is_fetched_off_the_thread_and_runs_as_a_task() {
            let mut host = lending_host();
            host.fetch_scripts_with(std::sync::Arc::new(|url: &str| {
                (url == "https://example.org/x.js").then(|| "window.fromX = 1".to_owned().into())
            }));
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/page".parse().ok();

            host.execute_with(
                "globalThis.seen = []; \
                 for (const src of ['x.js', 'gone.js']) { \
                   const s = document.createElement('script'); s.src = src; \
                   s.onload = () => seen.push(src + ' load ' + window.fromX); \
                   s.onerror = () => seen.push(src + ' error'); \
                   document.head.appendChild(s); \
                 }",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            let seen = |host: &mut JsHost<V8>, doc: &mut Doc| {
                host.execute_with("seen.slice().sort().join()", &origin(), to_change(doc))
            };
            run_due(&mut host, &mut doc, |host, doc| seen(host, doc) != text(""));
            run_due(&mut host, &mut doc, |host, doc| {
                seen(host, doc) == text("gone.js error,x.js load 1")
            });
            // a fetch thread leaves `pending` just after its script is queued
            let start = std::time::Instant::now();
            while host.next_timer().is_some() {
                assert!(start.elapsed() < std::time::Duration::from_secs(5), "still waiting");
                std::thread::sleep(LOAD_POLL);
            }
        }

        type Asked = Arc<Mutex<Vec<PageRequest>>>;

        /// A host whose requests go to a server with `data.json`, `missing.json` (404) and
        /// nothing else (a network error), on the document `https://example.org/dir/page`.
        fn serving() -> (JsHost<V8>, Doc, Asked) {
            let mut host = lending_host();
            let asked = Asked::default();
            let seen = Arc::clone(&asked);
            host.fetch_requests_with(Arc::new(move |request: &PageRequest| {
                seen.lock().push(request.clone());
                let (status, status_text, body) = match request.url.as_str() {
                    "https://example.org/dir/data.json" => (200, "OK", r#"{"name":"gosub","items":[1,2,3]}"#),
                    "https://example.org/dir/missing.json" => (404, "Not Found", "gone"),
                    "https://example.org/dir/bom.json" => (200, "OK", "\u{feff}{\"a\":1}"),
                    _ => return None,
                };
                Some(PageResponse {
                    url: request.url.clone(),
                    status,
                    status_text: status_text.to_owned(),
                    headers: vec![
                        ("content-type".to_owned(), "application/json".to_owned()),
                        ("x-b".to_owned(), "2".to_owned()),
                    ],
                    body: body.as_bytes().to_vec(),
                })
            }));
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/dir/page".parse().ok();
            // the realm gets its document, and `fetch`, at the first loan to change
            host.execute_with("1", &origin(), to_change(&mut doc)).unwrap();
            (host, doc, asked)
        }

        /// Runs `source`, then the host's tasks until `done` is no longer `''`; gives `done`.
        fn settled(host: &mut JsHost<V8>, doc: &mut Doc, source: &str) -> Result<ScriptValue, ScriptError> {
            host.execute_with(&format!("globalThis.done = ''; {source}"), &origin(), to_change(doc))
                .unwrap();
            host.microtask_checkpoint_with(to_change(doc)).unwrap();
            let done = |host: &mut JsHost<V8>, doc: &mut Doc| host.execute_with("done", &origin(), to_change(doc));
            run_due(host, doc, |host, doc| done(host, doc) != text(""));
            done(host, doc)
        }

        #[test]
        fn fetch_resolves_with_the_response_of_any_status() {
            let (mut host, mut doc, asked) = serving();

            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "fetch('data.json').then(r => r.json().then(d => { \
                       done = [r.ok, r.status, r.statusText, r.url, r.headers.get('Content-Type'), \
                               r.bodyUsed, d.name, d.items.length].join() }))"
                ),
                text("true,200,OK,https://example.org/dir/data.json,application/json,true,gosub,3")
            );
            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "fetch(new URL('missing.json', location.href)).then(r => r.text().then(t => { \
                       done = [r.ok, r.status, t, r instanceof Response].join() }))"
                ),
                text("false,404,gone,true")
            );
            let asked = asked.lock().clone();
            assert_eq!(asked[0].method, "GET");
            assert_eq!(asked[0].body, None);
        }

        #[test]
        fn a_byte_order_mark_is_not_part_of_the_text() {
            let (mut host, mut doc, _) = serving();

            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "fetch('bom.json').then(r => r.json()).then(d => { \
                       const x = new XMLHttpRequest(); x.open('GET', 'bom.json'); \
                       x.onload = () => { done = d.a + ' ' + JSON.parse(x.responseText).a }; x.send() })"
                ),
                text("1 1")
            );
        }

        /// A request that fails at once and is made again from its handler waits for the next
        /// turn, as a timer that sets itself does.
        #[test]
        fn a_turn_delivers_only_what_came_before_it() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/".parse().ok();

            host.execute_with(
                "globalThis.n = 0; globalThis.done = ''; \
                 function again() { if (++n < 5) { fetch('/a').catch(again) } else { done = String(n) } } again()",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            host.run_timers_with(to_change(&mut doc)).unwrap();
            assert_eq!(
                host.execute_with("n", &origin(), to_change(&mut doc)),
                Ok(ScriptValue::Number(2.0))
            );
            run_due(&mut host, &mut doc, |host, doc| {
                host.execute_with("done", &origin(), to_change(doc)) == text("5")
            });
        }

        #[test]
        fn fetch_rejects_on_a_network_error() {
            let (mut host, mut doc, _) = serving();

            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "fetch('https://other.example/x').then(() => { done = 'resolved' }, \
                       e => { done = e.constructor.name + ': ' + e.message })"
                ),
                text("TypeError: Failed to fetch")
            );
            // a body is read once
            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "fetch('data.json').then(r => r.text().then(() => r.text())) \
                       .then(() => { done = 'twice' }, e => { done = e.constructor.name })"
                ),
                text("TypeError")
            );
        }

        #[test]
        fn fetch_sends_the_method_headers_and_body_it_is_given() {
            let (mut host, mut doc, asked) = serving();

            settled(
                &mut host,
                &mut doc,
                "fetch('data.json', {method: 'post', headers: {'X-A': '1'}, body: '{}'}) \
                   .then(() => fetch('data.json', {method: 'PUT', headers: new Headers([['content-type', 'a/b']]), \
                                                   body: new URLSearchParams('a=1&b=2')})) \
                   .then(() => { done = 'sent' })",
            )
            .unwrap();
            let asked = asked.lock().clone();
            let header = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
                pairs.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect()
            };
            assert_eq!(asked[0].method, "POST");
            assert_eq!(
                asked[0].headers,
                header(&[("x-a", "1"), ("content-type", "text/plain;charset=UTF-8")])
            );
            assert_eq!(asked[0].body.as_deref(), Some(&b"{}"[..]));
            assert_eq!(asked[1].method, "PUT");
            assert_eq!(asked[1].headers, header(&[("content-type", "a/b")]));
            assert_eq!(asked[1].body.as_deref(), Some(&b"a=1&b=2"[..]));
            // what cannot be sent is a rejection, and nothing is asked
            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "Promise.allSettled([fetch('data.json', {body: 'x'}), fetch('data.json', {method: 'TRACE'}), \
                       fetch('data.json', {method: 'POST', body: new ArrayBuffer(1)})]) \
                       .then(all => { done = all.map(r => r.status + ' ' + r.reason.constructor.name).join() })"
                ),
                text("rejected TypeError,rejected TypeError,rejected TypeError")
            );
            assert_eq!(asked.len(), 2);
        }

        #[test]
        fn headers_combine_and_iterate_sorted_by_name() {
            let (mut host, mut doc, _) = serving();

            assert_eq!(
                host.execute_with(
                    "const h = new Headers({B: '1', a: ' 2 '}); h.append('b', '3'); h.append('C', '4'); \
                     h.set('c', '5'); h.delete('nope'); \
                     [h.get('b'), h.get('A'), h.has('c'), h.get('x'), [...h].join(';'), \
                      new Headers(h).get('c')].join('|')",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("1, 3|2|true||a,2;b,1, 3;c,5|5")
            );
            assert_eq!(
                host.execute_with(
                    "try { new Headers({'a b': '1'}); 'made' } catch (e) { e.constructor.name }",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("TypeError")
            );
        }

        #[test]
        fn xml_http_request_goes_through_its_states_to_load() {
            let (mut host, mut doc, _) = serving();

            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "const x = new XMLHttpRequest(); const seen = [x.readyState]; \
                     x.onreadystatechange = () => seen.push(x.readyState); \
                     x.open('GET', 'data.json'); x.setRequestHeader('X-A', '1'); x.send(); \
                     seen.push('sent ' + x.status); \
                     x.onload = function (e) { seen.push(e.type + ' ' + (this === x) + ' ' + x.status + ' ' + \
                       x.statusText + ' ' + JSON.parse(x.responseText).name + ' ' + x.getResponseHeader('X-B') + \
                       ' ' + x.responseURL) }; \
                     x.addEventListener('loadend', () => { seen.push('loadend'); \
                       done = seen.join() + ' | ' + x.getAllResponseHeaders() })"
                ),
                Ok(ScriptValue::String(
                    "0,1,sent 0,2,3,4,load true 200 OK gosub 2 https://example.org/dir/data.json,loadend | \
                     content-type: application/json\r\nx-b: 2\r\n"
                        .to_owned()
                ))
            );
            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "const y = new XMLHttpRequest(); y.responseType = 'json'; y.open('GET', 'data.json'); \
                     y.onload = () => { done = y.response.items.join() }; y.send()"
                ),
                text("1,2,3")
            );
        }

        #[test]
        fn xml_http_request_fails_and_aborts_without_a_load() {
            let (mut host, mut doc, _) = serving();

            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "const x = new XMLHttpRequest(); const seen = []; x.open('GET', '/nothing'); \
                     x.onload = () => seen.push('load'); x.onerror = () => seen.push('error ' + x.readyState + ' ' + x.status); \
                     x.onloadend = () => { done = seen.join() }; x.send()"
                ),
                text("error 4 0")
            );
            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "const a = new XMLHttpRequest(); const events = []; a.open('GET', 'data.json'); \
                     a.onload = () => events.push('load'); a.onabort = () => events.push('abort ' + a.readyState); \
                     a.send(); a.abort(); events.push(a.readyState); \
                     const b = new XMLHttpRequest(); b.open('GET', 'data.json'); \
                     b.onload = () => { done = events.join() }; b.send()"
                ),
                text("abort 4,0")
            );
            assert_eq!(
                host.execute_with(
                    "try { new XMLHttpRequest().open('GET', 'data.json', false); 'opened' } catch (e) { e.name }",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("InvalidAccessError")
            );
        }

        #[test]
        fn a_request_without_a_fetcher_is_a_network_error() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/".parse().ok();

            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "fetch('/a').catch(e => { const x = new XMLHttpRequest(); x.open('GET', '/a'); \
                       x.onerror = () => { done = e.message + ', xhr ' + x.status }; x.send() })"
                ),
                text("Failed to fetch, xhr 0")
            );
        }

        /// A request refused at once is kept in the realm, not by the host: a page that sends
        /// and aborts in a loop grows only its own heap.
        #[test]
        fn requests_refused_at_once_wait_in_the_realm() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/".parse().ok();

            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "const seen = []; const x = new XMLHttpRequest(); \
                     x.onerror = () => seen.push('error'); x.onabort = () => seen.push('abort'); \
                     for (let i = 0; i < 10000; i++) { x.open('GET', '/a'); x.send(); x.abort(); } \
                     fetch('/b').catch(e => { done = seen.length + ' ' + seen[0] + ' ' + e.message })"
                ),
                text("10000 abort Failed to fetch")
            );
            assert_eq!(
                host.execute_with(
                    "for (let i = 0; i < 10000; i++) { fetch('/c').catch(() => {}) } undefined",
                    &origin(),
                    to_change(&mut doc)
                ),
                Ok(ScriptValue::Undefined)
            );
            assert_eq!(host.loads.came.lock().len(), 1, "the host holds one entry for them all");
        }

        #[test]
        fn url_and_url_search_params_are_on_the_global() {
            let mut host = host();

            assert_eq!(
                host.execute(
                    "new URL('../c?x=1', 'https://example.com/a/b').href + ' ' + \
                     new URLSearchParams('a=1&a=2').getAll('a').join(',')",
                    &origin()
                ),
                Ok(ScriptValue::String("https://example.com/c?x=1 1,2".to_owned()))
            );
        }

        const CLICKS: &str = "<div id=d><button id=b>b</button></div>\
            <input id=c type=checkbox><input id=r type=radio checked>";

        #[test]
        fn click_fires_a_mouse_event_that_is_not_trusted() {
            let mut host = lending_host();
            let mut doc = parse(CLICKS);

            assert_eq!(
                host.execute_with(
                    "const seen = []; const b = document.getElementById('b'); \
                     document.getElementById('d').addEventListener('click', (e) => seen.push( \
                         e.constructor.name + ' ' + (e instanceof Event) + ' ' + e.isTrusted + ' ' + e.bubbles + \
                         ' ' + e.cancelable + ' ' + e.detail + ' ' + (e.target === b) + ' ' + (e.view === window))); \
                     b.click(); seen.join()",
                    &origin(),
                    to_change(&mut doc),
                ),
                text("MouseEvent true false true true 0 true true")
            );
        }

        #[test]
        fn a_click_inside_a_click_listener_of_the_same_element_is_not_fired() {
            let mut host = lending_host();
            let mut doc = parse(CLICKS);

            assert_eq!(
                host.execute_with(
                    "let n = 0; const b = document.getElementById('b'); \
                     b.addEventListener('click', () => { n++; b.click() }); b.click(); b.click(); n",
                    &origin(),
                    to_change(&mut doc),
                ),
                Ok(ScriptValue::Number(2.0))
            );
        }

        #[test]
        fn click_toggles_a_checkbox_before_the_listeners_and_back_when_they_cancel() {
            let mut host = lending_host();
            let mut doc = parse(CLICKS);

            assert_eq!(
                host.execute_with(
                    "const seen = []; const c = document.getElementById('c'); \
                     c.addEventListener('click', (e) => { seen.push('click ' + c.checked); if (seen.length > 3) e.preventDefault() }); \
                     c.addEventListener('input', () => seen.push('input')); \
                     c.addEventListener('change', () => seen.push('change ' + c.checked)); \
                     c.click(); c.click(); seen.push('after ' + c.checked); seen.join()",
                    &origin(),
                    to_change(&mut doc),
                ),
                text("click true,input,change true,click false,after true")
            );
        }

        #[test]
        fn click_on_a_checked_radio_button_fires_no_change() {
            let mut host = lending_host();
            let mut doc = parse(CLICKS);

            assert_eq!(
                host.execute_with(
                    "const seen = []; const r = document.getElementById('r'); \
                     r.addEventListener('change', () => seen.push('change')); \
                     r.addEventListener('click', () => seen.push('click ' + r.checked)); \
                     r.click(); seen.join()",
                    &origin(),
                    to_change(&mut doc),
                ),
                text("click true")
            );
        }

        #[test]
        fn a_mouse_event_takes_its_init() {
            let mut host = lending_host();
            let mut doc = parse(CLICKS);

            assert_eq!(
                host.execute_with(
                    "const e = new MouseEvent('mousedown', { clientX: 3, clientY: 4.5, button: 2, buttons: 2, \
                         detail: 2, ctrlKey: true, bubbles: true }); \
                     [e.type, e.clientX, e.y, e.button, e.buttons, e.detail, e.ctrlKey, e.shiftKey, e.bubbles, \
                      e.relatedTarget, e.isTrusted, new MouseEvent('x').button].join()",
                    &origin(),
                    to_change(&mut doc),
                ),
                text("mousedown,3,4.5,2,2,2,true,false,true,,false,0")
            );
        }

        #[test]
        fn an_onclick_property_is_a_listener_and_false_from_it_cancels() {
            let mut host = lending_host();
            let mut doc = parse(CLICKS);

            assert_eq!(
                host.execute_with(
                    "const seen = []; const b = document.getElementById('b'); \
                     seen.push(b.onclick === null); \
                     b.addEventListener('click', () => seen.push('first')); \
                     b.onclick = function (e) { seen.push('handler ' + (this === b)); return false }; \
                     b.addEventListener('click', (e) => seen.push('last ' + e.defaultPrevented)); \
                     b.click(); \
                     b.onclick = () => seen.push('replaced, same place'); b.click(); \
                     b.onclick = null; seen.push(b.onclick); b.click(); \
                     document.onclick = () => seen.push('document'); window.onclick = () => seen.push('window'); \
                     b.click(); seen.join()",
                    &origin(),
                    to_change(&mut doc),
                ),
                text(
                    "true,first,handler true,last true,first,replaced, same place,last false,,first,last false,\
                     first,last false,document,window"
                )
            );
        }

        #[test]
        fn an_onclick_attribute_in_the_markup_runs_before_the_listeners_with_event_and_this() {
            let mut host = lending_host();
            let mut doc = parse(
                "<title>T</title><form><button id=b onclick=\"seen.push(event.type, this === b, id, title, compatMode, typeof element); \
                 return false\">b</button></form>",
            );

            assert_eq!(
                host.execute_with(
                    "globalThis.seen = []; const b = document.getElementById('b'); \
                     b.addEventListener('click', (e) => seen.push('listener ' + e.defaultPrevented)); \
                     b.click(); seen.push(typeof b.onclick); seen.join()",
                    &origin(),
                    to_change(&mut doc),
                ),
                text("click,true,b,,BackCompat,undefined,listener true,function")
            );
        }

        #[test]
        fn an_onclick_attribute_set_by_a_script_runs_after_the_listeners_before_it() {
            let mut host = lending_host();
            let mut doc = parse(CLICKS);

            assert_eq!(
                host.execute_with(
                    "globalThis.seen = []; const b = document.getElementById('b'); \
                     b.addEventListener('click', () => seen.push('listener')); \
                     b.setAttribute('onclick', \"seen.push('attribute')\"); b.click(); \
                     b.onclick = () => seen.push('property'); b.click(); \
                     b.setAttribute('onclick', \"seen.push('again')\"); b.click(); \
                     b.removeAttribute('onclick'); seen.push(b.onclick); b.click(); \
                     seen.join()",
                    &origin(),
                    to_change(&mut doc),
                ),
                text("listener,attribute,listener,property,listener,again,,listener")
            );
        }

        #[test]
        fn a_cloned_onclick_attribute_runs() {
            let mut host = lending_host();
            let mut doc =
                parse("<div id=d><button onclick=\"globalThis.count = (globalThis.count || 0) + 1\">b</button></div>");

            assert_eq!(
                host.execute_with(
                    "const d = document.getElementById('d'); d.cloneNode(true).firstChild.click(); \
                     d.firstChild.click(); count",
                    &origin(),
                    to_change(&mut doc),
                ),
                Ok(ScriptValue::Number(2.0))
            );
        }

        #[test]
        fn a_body_attribute_the_window_does_not_take_stays_the_bodys() {
            let mut host = lending_host();
            let mut doc = parse("<body onclick=\"globalThis.clicks = (globalThis.clicks || 0) + 1\">");

            assert_eq!(
                host.execute_with(
                    "document.body.click(); [window.onclick, typeof document.body.onclick, clicks].join()",
                    &origin(),
                    to_change(&mut doc),
                ),
                text(",function,1")
            );
        }

        #[test]
        fn the_body_onload_attribute_is_the_window_load_handler() {
            let mut host = lending_host();
            let mut doc = parse("<body onload=\"globalThis.loaded = event.type + (this === window)\">");

            assert_eq!(
                host.execute_with(
                    "typeof window.onload + (document.body.onload === window.onload)",
                    &origin(),
                    to_change(&mut doc),
                ),
                text("functiontrue")
            );
            host.document_readiness(DocumentReadiness::Interactive, to_change(&mut doc));
            host.document_readiness(DocumentReadiness::Complete, to_change(&mut doc));
            assert_eq!(
                host.execute_with("loaded", &origin(), to_change(&mut doc)),
                text("loadtrue")
            );
        }

        /// A host lent `doc` whose page keeps what reaches `onerror`, the `error` listeners and
        /// `unhandledrejection` in `seen`, and what is printed in the returned lines.
        fn reporting(doc: &mut Doc) -> (JsHost<V8>, Lines) {
            let (host, lines) = host_and_console();
            let mut host = host.lends(lending());
            host.execute_with(
                "globalThis.seen = []; \
                 window.onerror = function (message, source, line, column, error) { \
                     seen.push(['onerror', message, source, line, column, error && error.message].join(' ')); \
                     return error && error.message === 'handled' }; \
                 window.addEventListener('error', (e) => seen.push('listener ' + e.isTrusted + ' ' + e.cancelable)); \
                 window.addEventListener('unhandledrejection', (e) => { \
                     seen.push('rejection ' + e.reason + ' ' + (e.promise instanceof Promise)); \
                     if (e.reason === 'quiet') { e.preventDefault() } })",
                &origin(),
                to_change(doc),
            )
            .unwrap();
            (host, lines)
        }

        fn seen(host: &mut JsHost<V8>, doc: &mut Doc) -> Result<ScriptValue, ScriptError> {
            host.execute_with("seen.join('|')", &origin(), to_change(doc))
        }

        #[test]
        fn a_script_that_throws_reaches_onerror_and_the_error_listeners() {
            let mut doc = parse(PAGE);
            let (mut host, lines) = reporting(&mut doc);

            let thrown = host.execute_with("\n  throw new Error('inline')", &origin(), to_change(&mut doc));
            assert_eq!(thrown.unwrap_err().message, "Error: inline");
            assert_eq!(
                seen(&mut host, &mut doc),
                text("onerror Uncaught Error: inline https://example.org/ 2 3 inline|listener true true")
            );
            // the error is printed by whoever gets it back, once
            assert!(lines.lock().is_empty());
        }

        /// With no document lent there is no window to fire `error` at: a timer's exception is
        /// only printed, not followed by one about the document.
        #[test]
        fn an_error_without_a_document_lent_is_only_printed() {
            let mut doc = parse(PAGE);
            let (mut host, lines) = reporting(&mut doc);
            host.execute_with(
                "setTimeout(() => { throw new Error('later') })",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            let _ = host.run_timers_with(Lent {
                document: None,
                interaction: None,
                layout: None,
            });
            assert_eq!(
                lines.lock().clone(),
                vec![line(ConsoleLevel::Error, "Uncaught Error: later")]
            );
        }

        #[test]
        fn true_from_onerror_cancels_the_report() {
            let mut doc = parse(PAGE);
            let (mut host, lines) = reporting(&mut doc);

            let _ = host.execute_with("throw new Error('handled')", &origin(), to_change(&mut doc));
            assert!(lines.lock().is_empty());
            assert_eq!(
                host.execute_with("seen.length + ' ' + seen[1]", &origin(), to_change(&mut doc)),
                text("2 listener true true")
            );
        }

        #[test]
        fn a_syntax_error_is_reported() {
            let mut doc = parse(PAGE);
            let (mut host, _) = reporting(&mut doc);

            let _ = host.execute_with("var x = = 1", &origin(), to_change(&mut doc));
            assert_eq!(
                host.execute_with(
                    "seen.length + ' ' + seen[0].split(' ')[2]",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("2 SyntaxError:")
            );
        }

        #[test]
        fn a_throwing_listener_is_reported_and_the_next_one_runs() {
            let mut doc = parse(CLICKS);
            let (mut host, _) = reporting(&mut doc);

            host.execute_with(
                "const b = document.getElementById('b'); \
                 b.addEventListener('click', () => { throw new Error('listener') }); \
                 b.addEventListener('click', () => seen.push('next')); b.click()",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            assert_eq!(
                seen(&mut host, &mut doc),
                text("onerror Uncaught Error: listener https://example.org/ 1 77 listener|listener true true|next")
            );
        }

        #[test]
        fn throws_in_timers_frames_and_jobs_are_reported() {
            let mut doc = parse(PAGE);
            let (mut host, _) = reporting(&mut doc);

            host.execute_with(
                "setTimeout(() => { throw new Error('timer') }); \
                 requestAnimationFrame(() => { throw new Error('frame') }); \
                 queueMicrotask(() => { throw new Error('job') })",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            host.microtask_checkpoint_with(to_change(&mut doc)).unwrap();
            while let Some(wait) = host.next_timer() {
                std::thread::sleep(wait);
                host.run_timers_with(to_change(&mut doc)).unwrap();
            }
            assert_eq!(
                host.execute_with(
                    "seen.filter((s) => s.startsWith('onerror')).map((s) => s.split(' ').pop()).join()",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("job,timer,frame")
            );
        }

        /// HTML "muted errors": the page learns that a script from another origin failed, and
        /// nothing of how, whenever it throws; the console has it whole.
        #[test]
        fn the_errors_of_a_script_from_another_origin_are_muted() {
            let mut doc = parse(CLICKS);
            let (mut host, lines) = reporting(&mut doc);
            let other = ScriptOrigin {
                url: "https://other.test/secret.js".to_owned(),
                muted_errors: true,
                ..origin()
            };
            let muted = "onerror Script error.  0 0 |listener true true";

            for code in ["throw new Error('secret')", "secret = = 1", "throw 'secret'"] {
                let thrown = host.execute_with(code, &other, to_change(&mut doc));
                assert!(
                    thrown.unwrap_err().message.contains("ecret") || code.contains("= ="),
                    "{code}"
                );
                assert_eq!(seen(&mut host, &mut doc), text(muted), "{code}");
                host.execute_with("seen.length = 0", &origin(), to_change(&mut doc))
                    .unwrap();
            }

            // what it leaves behind stays muted, called from the page's own scripts too
            host.execute_with(
                "setTimeout(() => { throw new Error('secret timer') }); \
                 queueMicrotask(() => { throw new Error('secret job') }); \
                 document.getElementById('b').addEventListener('click', () => { throw new Error('secret click') }); \
                 Promise.reject('secret reason'); Promise.reject(new Error('secret error')); \
                 (async () => { await null; throw new Error('secret async') })(); \
                 globalThis.theirs = () => { throw new Error('secret call') }",
                &other,
                to_change(&mut doc),
            )
            .unwrap();
            host.microtask_checkpoint_with(to_change(&mut doc)).unwrap();
            while let Some(wait) = host.next_timer() {
                std::thread::sleep(wait);
                host.run_timers_with(to_change(&mut doc)).unwrap();
            }
            host.execute_with("document.getElementById('b').click()", &origin(), to_change(&mut doc))
                .unwrap();
            let _ = host.execute_with("theirs()", &origin(), to_change(&mut doc));
            assert_eq!(seen(&mut host, &mut doc), text(&[muted; 4].join("|")));
            let printed = format!("{:?}", lines.lock());
            for what in ["timer", "job", "click", "reason", "error", "async"] {
                assert!(printed.contains(&format!("secret {what}")), "{what}: {printed}");
            }

            // the page's own error is its own, in a callback it gave the other script
            host.execute_with("globalThis.call = (f) => f()", &other, to_change(&mut doc))
                .unwrap();
            let _ = host.execute_with(
                "seen.length = 0; call(() => { throw new Error('mine') })",
                &origin(),
                to_change(&mut doc),
            );
            let ScriptValue::String(own) = seen(&mut host, &mut doc).unwrap() else {
                panic!("no text");
            };
            assert!(
                own.starts_with("onerror Uncaught Error: mine https://example.org/"),
                "{own}"
            );
        }

        /// HTML HostPromiseRejectionTracker: a rejection is muted for the script running when it
        /// happens, whoever made the reason, and not when none is running.
        #[test]
        fn a_rejection_is_muted_for_the_script_that_is_running() {
            let mut doc = parse(PAGE);
            let (mut host, lines) = reporting(&mut doc);
            let other = ScriptOrigin {
                url: "https://other.test/lib.js".to_owned(),
                muted_errors: true,
                ..origin()
            };
            host.execute_with(
                "globalThis.lib = { parse() { throw new Error('theirs') }, \
                   load() { return Promise.reject(new Error('theirs')) }, made: new Error('theirs') }",
                &other,
                to_change(&mut doc),
            )
            .unwrap();
            host.execute_with("globalThis.mine = new Error('mine')", &origin(), to_change(&mut doc))
                .unwrap();

            let told = "rejection Error: theirs true";
            for (code, by, expected) in [
                ("(async () => { lib.parse() })()", &origin(), told),
                ("(async () => { await lib.load() })()", &origin(), told),
                (
                    "(async () => { try { lib.parse() } catch (e) { throw e } })()",
                    &origin(),
                    told,
                ),
                ("Promise.reject(lib.made)", &origin(), told),
                ("Promise.resolve().then(() => lib.parse())", &origin(), told),
                ("Promise.reject(lib.made)", &other, ""),
                ("Promise.reject(mine)", &other, ""),
                ("Promise.reject('text')", &other, ""),
                ("new Promise(() => lib.parse())", &other, ""),
                ("(async () => { throw mine })()", &other, ""),
                // the handler has returned when its promise is rejected: no script is running
                ("Promise.resolve().then(() => { throw lib.made })", &other, told),
            ] {
                lines.lock().clear();
                host.execute_with("seen.length = 0", &origin(), to_change(&mut doc))
                    .unwrap();
                host.execute_with(code, by, to_change(&mut doc)).unwrap();
                host.microtask_checkpoint_with(to_change(&mut doc)).unwrap();
                assert_eq!(seen(&mut host, &mut doc), text(expected), "{code} by {}", by.url);
                assert_eq!(lines.lock().len(), 1, "{code} by {} on the console", by.url);
            }
        }

        /// Printing a muted rejection runs none of the page's code: it would get the reason as `this`.
        #[test]
        fn a_muted_rejection_is_printed_without_the_page() {
            let mut doc = parse(PAGE);
            let (mut host, lines) = reporting(&mut doc);
            let other = ScriptOrigin {
                url: "https://other.test/lib.js".to_owned(),
                muted_errors: true,
                ..origin()
            };
            host.execute_with(
                "const take = function () { seen.push('took ' + typeof this); return 'x'; }; \
                 for (const proto of [Error.prototype, TypeError.prototype, Object.prototype]) { \
                   Object.defineProperty(proto, 'toString', { get: take, configurable: true }); \
                   Object.defineProperty(proto, 'name', { get: take, configurable: true }); \
                   Object.defineProperty(proto, 'message', { get: take, configurable: true }); \
                   Object.defineProperty(proto, 'constructor', { get: take, configurable: true }); \
                   Object.defineProperty(proto, Symbol.toStringTag, { get: take, configurable: true }); \
                   Object.defineProperty(proto, Symbol.toPrimitive, { get: take, configurable: true }); } \
                 Error.prepareStackTrace = take",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            // an error's `name` is the page's getter by now, so it is left out
            for (reason, shown) in [
                ("new Error('theirs')", "theirs"),
                ("new TypeError('theirs')", "theirs"),
                ("{ secret: 1 }", "[object Object]"),
                ("new (class Theirs extends Error {})('theirs')", "theirs"),
                (
                    "new Proxy({}, { get: take, getPrototypeOf: take, has: take, getOwnPropertyDescriptor: take })",
                    "[object Object]",
                ),
                ("Symbol('theirs')", "Symbol(theirs)"),
                ("'text'", "text"),
                ("undefined", "undefined"),
            ] {
                lines.lock().clear();
                host.execute_with("seen.length = 0", &origin(), to_change(&mut doc))
                    .unwrap();
                host.execute_with(&format!("Promise.reject({reason})"), &other, to_change(&mut doc))
                    .unwrap();
                host.microtask_checkpoint_with(to_change(&mut doc)).unwrap();
                assert_eq!(seen(&mut host, &mut doc), text(""), "{reason}");
                let lines = lines.lock();
                assert_eq!(lines.len(), 1, "{reason}");
                let printed = format!("{:?}", lines[0]);
                assert!(
                    printed.contains(&format!("\"Uncaught (in promise) {shown}\"")),
                    "{reason}: {printed}"
                );
            }
        }

        /// As a script of the parser's, one a script inserted is muted as its fetch says.
        #[test]
        fn an_inserted_script_from_another_origin_is_muted() {
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/page".parse().ok();
            let (mut host, _) = reporting(&mut doc);
            host.fetch_scripts_with(Arc::new(|url: &str| {
                Some(gosub_interface::script::FetchedScript {
                    source: "throw new Error('secret')".to_owned(),
                    muted_errors: url.starts_with("https://other.test/"),
                })
            }));
            for (src, expected) in [
                (
                    "https://other.test/a.js",
                    "onerror Script error.  0 0 |listener true true",
                ),
                (
                    "/b.js",
                    "onerror Uncaught Error: secret https://example.org/b.js 1 1 secret|listener true true",
                ),
            ] {
                host.execute_with(
                    &format!(
                        "seen.length = 0; var s = document.createElement('script'); s.src = '{src}'; \
                         document.head.appendChild(s)"
                    ),
                    &origin(),
                    to_change(&mut doc),
                )
                .unwrap();
                run_due(&mut host, &mut doc, |host, doc| seen(host, doc) != text(""));
                assert_eq!(seen(&mut host, &mut doc), text(expected), "{src}");
            }
        }

        #[test]
        fn a_rejection_without_a_handler_fires_unhandledrejection() {
            let mut doc = parse(PAGE);
            let (mut host, lines) = reporting(&mut doc);

            host.execute_with(
                "Promise.reject('lost'); Promise.reject('quiet'); Promise.reject('caught').catch(() => {}); \
                 const late = Promise.reject('late'); Promise.resolve().then(() => late.catch(() => {}))",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            host.microtask_checkpoint_with(to_change(&mut doc)).unwrap();
            assert_eq!(
                seen(&mut host, &mut doc),
                text("rejection lost true|rejection quiet true")
            );
            assert_eq!(
                lines.lock().clone(),
                vec![line(ConsoleLevel::Error, "Uncaught (in promise) lost")]
            );
        }

        #[test]
        fn an_error_event_made_by_a_script_reaches_onerror_and_report_error_reports() {
            let mut doc = parse(PAGE);
            let (mut host, _) = reporting(&mut doc);

            host.execute_with(
                "window.dispatchEvent(new ErrorEvent('error', { message: 'm', error: new Error('by hand'), lineno: 3 })); \
                 reportError(new Error('reported'))",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            assert_eq!(
                seen(&mut host, &mut doc),
                text(
                    "onerror m  3 0 by hand|listener false false|\
                     onerror Uncaught Error: reported  0 0 reported|listener true true"
                )
            );
        }

        #[test]
        fn an_onerror_that_throws_is_not_called_for_its_own_error() {
            let mut doc = parse(PAGE);
            let (host, lines) = host_and_console();
            let mut host = host.lends(lending());

            host.execute_with(
                "globalThis.calls = 0; window.onerror = () => { calls++; throw new Error('again') }",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            let _ = host.execute_with("throw new Error('first')", &origin(), to_change(&mut doc));
            assert_eq!(
                host.execute_with("calls", &origin(), to_change(&mut doc)),
                Ok(ScriptValue::Number(1.0))
            );
            assert_eq!(
                lines.lock().clone(),
                vec![line(ConsoleLevel::Error, "Uncaught Error: again")]
            );
        }

        /// HTML 4.10.19.5: a user's click is not fired at a disabled control, nor around it. What is
        /// in the control gets it, and a press goes everywhere.
        #[test]
        fn a_click_by_the_user_stops_before_a_disabled_control() {
            let mut host = lending_host();
            let mut doc = parse(
                "<div id=d><button id=b><span id=in>x</span></button><input id=i><select id=s></select>\
                 <textarea id=t></textarea><button id=m disabled>m</button><p id=p>y</p></div>",
            );
            host.execute_with(
                "globalThis.seen = []; for (const id of ['d', 'b', 'in', 'i', 's', 't', 'm', 'p']) \
                     for (const kind of ['mousedown', 'click']) document.getElementById(id) \
                         .addEventListener(kind, (e) => seen.push(e.type + ' ' + id)); \
                 const set = (off) => { for (const id of ['b', 'i', 's', 't']) document.getElementById(id).disabled = off }",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            for (disabled, target, done, expected) in [
                (false, "b", true, "click b,click d"),
                (false, "in", true, "click in,click b,click d"),
                (true, "b", false, ""),
                (true, "in", false, "click in"),
                (true, "i", false, ""),
                (true, "s", false, ""),
                (true, "t", false, ""),
                (true, "p", true, "click p,click d"),
                (false, "m", false, ""),
                (false, "i", true, "click i,click d"),
            ] {
                let script = format!("seen.length = 0; set({disabled})");
                host.execute_with(&script, &origin(), to_change(&mut doc)).unwrap();
                let mut event = MouseInput {
                    kind: "click",
                    target: doc.node_by_dom_id_in(NodeId::root(), &target.into()).unwrap(),
                    button: 0,
                    client_x: 1.0,
                    client_y: 1.0,
                    detail: 1,
                };
                let case = format!("{target}, disabled: {disabled}");
                assert_eq!(
                    host.dispatch_mouse_with(&event, to_change(&mut doc)),
                    Ok(done),
                    "{case}"
                );
                assert_eq!(
                    host.execute_with("seen.join()", &origin(), to_change(&mut doc)),
                    text(expected),
                    "{case}"
                );
                event.kind = "mousedown";
                assert_eq!(
                    host.dispatch_mouse_with(&event, to_change(&mut doc)),
                    Ok(true),
                    "{case}"
                );
                assert_eq!(
                    host.execute_with("seen[seen.length - 1]", &origin(), to_change(&mut doc)),
                    text("mousedown d"),
                    "{case}"
                );
            }
            // a script's own is not fired at all
            assert_eq!(
                host.execute_with(
                    "set(true); seen.length = 0; document.getElementById('b').click(); seen.length",
                    &origin(),
                    to_change(&mut doc)
                ),
                Ok(ScriptValue::Number(0.0))
            );
        }

        /// What is in a disabled button still does what a click on it does: only the button is
        /// disabled.
        #[test]
        fn a_click_by_the_user_follows_a_link_in_a_disabled_button() {
            let mut host = lending_host();
            let mut doc = parse(
                "<button disabled><a href='/x'><span id=in>x</span></a><b id=text>y</b></button>\
                 <a href='/y'><button disabled><i id=out>z</i></button></a>",
            );
            for (target, done) in [("in", true), ("text", false), ("out", false)] {
                let click = MouseInput {
                    kind: "click",
                    target: doc.node_by_dom_id_in(NodeId::root(), &target.into()).unwrap(),
                    button: 0,
                    client_x: 1.0,
                    client_y: 1.0,
                    detail: 1,
                };
                assert_eq!(
                    host.dispatch_mouse_with(&click, to_change(&mut doc)),
                    Ok(done),
                    "{target}"
                );
            }
        }

        /// A click of the user's that a script kept and dispatches is the script's from then on: a
        /// disabled control does not stop it.
        #[test]
        fn a_kept_click_a_script_dispatches_is_not_trusted() {
            let mut host = lending_host();
            let mut doc = parse("<p id=p>x</p><div id=d><button id=b disabled>y</button></div>");
            host.execute_with(
                "globalThis.seen = []; globalThis.kept = null; \
                 const on = (id) => document.getElementById(id).addEventListener('click', (e) => { \
                     seen.push(id + ' ' + e.isTrusted); kept = e; \
                     try { e.target.dispatchEvent(e) } catch (error) { seen.push(error.name + ' ' + e.isTrusted) } }); \
                 on('p'); on('b'); on('d'); window.addEventListener('click', (e) => seen.push('window ' + e.isTrusted))",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            let click = MouseInput {
                kind: "click",
                target: doc.node_by_dom_id_in(NodeId::root(), &"p".into()).unwrap(),
                button: 0,
                client_x: 1.0,
                client_y: 1.0,
                detail: 1,
            };
            let window = "const click = kept; seen.length = 0; window.dispatchEvent(click); seen.join()";
            assert_eq!(host.dispatch_mouse_with(&click, to_change(&mut doc)), Ok(true));
            assert_eq!(
                host.execute_with("seen.join()", &origin(), to_change(&mut doc)),
                text("p true,InvalidStateError true,window true")
            );
            assert_eq!(
                host.execute_with(window, &origin(), to_change(&mut doc)),
                text("window false")
            );
            assert_eq!(host.dispatch_mouse_with(&click, to_change(&mut doc)), Ok(true));
            assert_eq!(
                host.execute_with(
                    "seen.length = 0; document.getElementById('b').dispatchEvent(kept); seen.join()",
                    &origin(),
                    to_change(&mut doc)
                ),
                text("b false,InvalidStateError false,d false,InvalidStateError false,window false")
            );
        }

        #[test]
        fn a_mouse_event_from_the_engine_is_trusted_and_says_when_it_was_canceled() {
            let mut host = lending_host();
            let mut doc = parse(CLICKS);
            let b = doc.node_by_dom_id_in(NodeId::root(), &"b".into()).unwrap();

            host.execute_with(
                "globalThis.seen = []; document.addEventListener('click', (e) => { \
                     seen.push(e.type + ' ' + e.isTrusted + ' ' + e.clientX + ' ' + e.detail + ' ' + e.target.id); \
                     Promise.resolve().then(() => seen.push('job')); \
                     if (seen.length > 2) e.preventDefault() })",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            let click = MouseInput {
                kind: "click",
                target: b,
                button: 0,
                client_x: 7.0,
                client_y: 8.0,
                detail: 1,
            };
            assert_eq!(host.dispatch_mouse_with(&click, to_change(&mut doc)), Ok(true));
            assert_eq!(host.dispatch_mouse_with(&click, to_change(&mut doc)), Ok(false));
            assert_eq!(
                host.execute_with("seen.join()", &origin(), to_change(&mut doc)),
                text("click true 7 1 b,job,click true 7 1 b,job")
            );
        }

        /// A script that reaches the heap limit is known to have, however it was run: a listener's
        /// error is reported, not returned. The owner drops the host for it
        /// ([`ScriptHost::out_of_memory`]).
        #[test]
        fn a_listener_job_or_timer_that_reaches_the_heap_limit_is_known() {
            const HOARD: &str = "() => { const a = []; for (;;) a.push(new Array(1000).fill(0)); }";
            let set_up = |code: &str| {
                let mut host = lending_host();
                let mut doc = parse(CLICKS);
                host.execute_with(code, &origin(), to_change(&mut doc)).unwrap();
                assert!(!host.out_of_memory());
                (host, doc)
            };

            let (mut host, mut doc) = set_up(&format!("Promise.resolve().then({HOARD})"));
            let checkpoint = host.microtask_checkpoint_with(to_change(&mut doc));
            assert_eq!(checkpoint.map_err(|e| e.kind), Err(ScriptErrorKind::OutOfMemory));
            assert!(host.out_of_memory(), "a promise job");

            let (mut host, mut doc) = set_up(&format!("document.addEventListener('DOMContentLoaded', {HOARD})"));
            host.document_readiness(DocumentReadiness::Complete, to_change(&mut doc));
            assert!(host.out_of_memory(), "a readiness listener");

            let (mut host, mut doc) = set_up(&format!("document.addEventListener('click', {HOARD})"));
            let b = doc.node_by_dom_id_in(NodeId::root(), &"b".into()).unwrap();
            let click = MouseInput {
                kind: "click",
                target: b,
                button: 0,
                client_x: 1.0,
                client_y: 1.0,
                detail: 1,
            };
            let _ = host.dispatch_mouse_with(&click, to_change(&mut doc));
            assert!(host.out_of_memory(), "a mouse listener");

            let (mut host, mut doc) = set_up(&format!("addEventListener('focus', {HOARD})"));
            let focus = DomEvent::new(
                gosub_interface::script::EventTarget::Window,
                "focus",
                false,
                false,
                gosub_interface::script::EventDetail::Plain,
            );
            let _ = host.dispatch_event(&focus, to_change(&mut doc));
            assert!(host.out_of_memory(), "an event listener");

            let (mut host, mut doc) = set_up(&format!("setTimeout({HOARD}, 0)"));
            std::thread::sleep(std::time::Duration::from_millis(10));
            let timers = host.run_timers_with(to_change(&mut doc));
            assert_eq!(timers.map_err(|e| e.kind), Err(ScriptErrorKind::OutOfMemory));
            assert!(host.out_of_memory(), "a timer");
        }

        /// A fetched script that reaches the heap limit ends the turn: the one fetched after it
        /// does not run in it, and the turn answers with the heap limit.
        #[test]
        fn a_fetched_script_that_reaches_the_heap_limit_ends_the_turn() {
            let mut host = lending_host();
            host.fetch_scripts_with(std::sync::Arc::new(|url: &str| match url {
                "https://example.org/a.js" => Some(
                    "globalThis.kept = []; for (;;) kept.push(new Array(1000).fill(0));"
                        .to_owned()
                        .into(),
                ),
                "https://example.org/b.js" => Some("window.ranB = 1".to_owned().into()),
                _ => None,
            }));
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/page".parse().ok();
            host.execute_with(
                "for (const src of ['a.js', 'b.js']) { \
                   const s = document.createElement('script'); s.src = src; s.async = false; \
                   document.head.appendChild(s); \
                 }",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();

            let start = std::time::Instant::now();
            let ended = loop {
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(5),
                    "the turn was not ended"
                );
                match host.next_timer() {
                    Some(wait) if wait.is_zero() => {
                        if let Err(e) = host.run_timers_with(to_change(&mut doc)) {
                            break e;
                        }
                    }
                    Some(wait) => std::thread::sleep(wait),
                    None => panic!("the host is waiting for nothing"),
                }
            };
            assert_eq!(ended.kind, ScriptErrorKind::OutOfMemory);
            assert!(host.out_of_memory());
        }

        #[test]
        fn the_end_of_the_parse_fires_ready_state_changes_dom_content_loaded_and_load() {
            let mut host = lending_host();
            let mut doc = parse(PAGE);

            host.execute_with(
                "globalThis.seen = []; \
                 const note = (e) => seen.push(e.type + ':' + document.readyState + ':' + e.isTrusted); \
                 document.addEventListener('readystatechange', note); \
                 document.addEventListener('DOMContentLoaded', note); \
                 window.addEventListener('DOMContentLoaded', (e) => seen.push('bubbled')); \
                 window.addEventListener('load', (e) => { note(e); Promise.resolve().then(() => seen.push('job')) })",
                &origin(),
                to_change(&mut doc),
            )
            .unwrap();
            host.document_readiness(DocumentReadiness::Interactive, to_change(&mut doc));
            host.document_readiness(DocumentReadiness::Complete, to_change(&mut doc));
            assert_eq!(
                host.execute_with("seen.join(' ')", &origin(), to_change(&mut doc)),
                text(
                    "readystatechange:interactive:true DOMContentLoaded:interactive:true bubbled \
                     readystatechange:complete:true load:complete:true job"
                )
            );
        }

        #[test]
        fn a_shared_document_is_read_only_and_does_not_get_the_realm_its_document() {
            let mut host = lending_host();
            let shared = std::sync::Arc::new(parse(PAGE));
            let read = |host: &mut JsHost<V8>, source: &str| {
                host.execute_with(
                    source,
                    &origin(),
                    Lent {
                        document: Some(LentDocument::Shared(&shared)),
                        interaction: None,
                        layout: None,
                    },
                )
            };

            // the realm claims the document it scripts, which takes a document lent to change
            assert_eq!(read(&mut host, "typeof document"), text("undefined"));

            let mut doc = parse(PAGE);
            host.document_readiness(DocumentReadiness::Complete, to_change(&mut doc));
            assert_eq!(read(&mut host, "document.getElementById('a').textContent"), text("one"));
            let error = read(&mut host, "document.body.textContent = 'x'").unwrap_err();
            assert_eq!(error.message, "Error: the document is in use by the host");
        }

        /// The modules at example.org: anything not here cannot be had.
        fn module_file(url: &str) -> Option<String> {
            let text = match url {
                "https://example.org/m/a.js" => "import '../shared.js'; seen.push('a');",
                "https://example.org/b.js" => "import 'https://example.org/shared.js'; seen.push('b');",
                "https://example.org/shared.js" => "seen.push('shared'); export const shared = 1;",
                "https://example.org/m/broken.js" => "seen.push('broken'",
                "https://example.org/m/imports-broken.js" => "import './broken.js'; seen.push('imports-broken');",
                "https://example.org/m/imports-missing.js" => "import './missing.js'; seen.push('imports-missing');",
                "https://example.org/m/meta.js" => "seen.push(import.meta.url);",
                "https://example.org/m/d.js" => "import '../shared.js'; export const name = 'd';",
                "https://example.org/m/late.js" => "await null; export const name = 'late';",
                "https://example.org/m/throws.js" => "throw new TypeError('in module');",
                _ => return None,
            };
            Some(text.to_owned())
        }

        /// A host with a document at `https://example.org/m/page` and `seen = []`, whose
        /// `import()` fetches go through [`module_file`]; and every URL fetched, in order.
        fn module_host() -> (JsHost<V8>, Doc, Arc<Mutex<Vec<String>>>) {
            let mut host = lending_host();
            let fetched = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&fetched);
            host.fetch_scripts_with(Arc::new(move |url: &str| {
                seen.lock().push(url.to_owned());
                module_file(url).map(Into::into)
            }));
            let mut doc = parse(PAGE);
            doc.url = "https://example.org/m/page".parse().ok();
            host.execute_with("globalThis.seen = []", &page_origin(), to_change(&mut doc))
                .unwrap();
            (host, doc, fetched)
        }

        fn page_origin() -> ScriptOrigin {
            ScriptOrigin {
                url: "https://example.org/m/page".to_owned(),
                line: 0,
                element: None,
                muted_errors: false,
            }
        }

        /// Fetches the graph of `source` (`None`: of the module at `url`) and runs it; `None`
        /// when the graph could not be had.
        fn run_module(
            host: &mut JsHost<V8>,
            doc: &mut Doc,
            fetched: &Arc<Mutex<Vec<String>>>,
            source: Option<&str>,
            url: &str,
        ) -> Option<Result<ScriptValue, ScriptError>> {
            let origin = ScriptOrigin {
                url: url.to_owned(),
                line: 0,
                element: None,
                muted_errors: false,
            };
            let fetch = |url: &str| {
                fetched.lock().push(url.to_owned());
                module_file(url)
            };
            let module = host.fetch_module_graph(source, &origin, &fetch)?;
            let result = host.execute_module_with(&module, &origin, to_change(doc));
            host.microtask_checkpoint_with(to_change(doc)).unwrap();
            Some(result)
        }

        fn modules_seen(host: &mut JsHost<V8>, doc: &mut Doc) -> Result<ScriptValue, ScriptError> {
            host.execute_with("seen.join()", &page_origin(), to_change(doc))
        }

        #[test]
        fn a_module_graph_runs_each_module_once_and_in_order() {
            let (mut host, mut doc, fetched) = module_host();
            let page = "https://example.org/m/page";
            let source = "import './a.js'; import 'https://example.org/b.js'; seen.push('inline');";

            let ran = run_module(&mut host, &mut doc, &fetched, Some(source), page);
            assert_eq!(ran, Some(Ok(ScriptValue::Undefined)));
            assert_eq!(modules_seen(&mut host, &mut doc), text("shared,a,b,inline"));

            // a module the document has is neither fetched nor run again
            let again = "import 'https://example.org/b.js'; seen.push('again');";
            run_module(&mut host, &mut doc, &fetched, Some(again), page);
            assert_eq!(modules_seen(&mut host, &mut doc), text("shared,a,b,inline,again"));
            let external = run_module(&mut host, &mut doc, &fetched, None, "https://example.org/m/a.js");
            assert_eq!(external, Some(Ok(ScriptValue::Undefined)));
            assert_eq!(modules_seen(&mut host, &mut doc), text("shared,a,b,inline,again"));
            let mut urls = fetched.lock().clone();
            urls.sort();
            assert_eq!(
                urls,
                [
                    "https://example.org/b.js",
                    "https://example.org/m/a.js",
                    "https://example.org/shared.js"
                ]
            );
        }

        #[test]
        fn a_graph_with_a_module_that_cannot_be_had_runs_nothing() {
            let (mut host, mut doc, fetched) = module_host();
            let source = "import './imports-missing.js'; seen.push('inline');";

            let ran = run_module(
                &mut host,
                &mut doc,
                &fetched,
                Some(source),
                "https://example.org/m/page",
            );
            assert_eq!(ran, None);
            let external = run_module(&mut host, &mut doc, &fetched, None, "https://example.org/m/none.js");
            assert_eq!(external, None);
            assert_eq!(modules_seen(&mut host, &mut doc), text(""));
        }

        #[test]
        fn a_module_that_does_not_parse_throws_when_its_script_runs() {
            let (mut host, mut doc, fetched) = module_host();

            let ran = run_module(
                &mut host,
                &mut doc,
                &fetched,
                None,
                "https://example.org/m/imports-broken.js",
            );
            let error = ran.expect("a parse error is no fetch failure").unwrap_err();
            assert_eq!(error.kind, ScriptErrorKind::Exception);
            assert!(error.message.starts_with("SyntaxError"), "{error:?}");
            let unresolved = run_module(
                &mut host,
                &mut doc,
                &fetched,
                Some("import 'react';"),
                "https://example.org/m/page",
            );
            let error = unresolved.expect("nothing to fetch").unwrap_err();
            assert!(error.message.starts_with("TypeError"), "{error:?}");
            let thrown = run_module(&mut host, &mut doc, &fetched, None, "https://example.org/m/throws.js");
            assert_eq!(thrown.unwrap().unwrap_err().message, "TypeError: in module");
            assert_eq!(modules_seen(&mut host, &mut doc), text(""));
        }

        #[test]
        fn a_module_knows_its_url_and_awaits_at_top_level() {
            let (mut host, mut doc, fetched) = module_host();
            let source = "import './meta.js'; seen.push(import.meta.url); await null; seen.push('after');";

            let ran = run_module(
                &mut host,
                &mut doc,
                &fetched,
                Some(source),
                "https://example.org/m/page",
            );
            assert_eq!(ran, Some(Ok(ScriptValue::Undefined)));
            assert_eq!(
                modules_seen(&mut host, &mut doc),
                text("https://example.org/m/meta.js,https://example.org/m/page,after")
            );
        }

        /// An import whose rejection handler runs away is ended with it; the imports after it
        /// are still settled, in the next turn.
        #[test]
        fn imports_after_one_whose_handler_was_ended_still_settle() {
            let (mut host, mut doc, _) = module_host();
            let source = "globalThis.done = ''; \
                import('react').catch(() => { for (;;) {} }); \
                import('./d.js').then(ns => done = ns.name);";

            host.execute_with(source, &page_origin(), to_change(&mut doc)).unwrap();
            host.microtask_checkpoint_with(to_change(&mut doc)).unwrap();
            assert_eq!(host.next_timer(), Some(Duration::ZERO));
            let ended = ended_by_time(&mut host, |host| host.run_timers_with(to_change(&mut doc)));
            assert_eq!(ended.unwrap_err().kind, ScriptErrorKind::Terminated);
            let done = |host: &mut JsHost<V8>, doc: &mut Doc| host.execute_with("done", &page_origin(), to_change(doc));
            run_due(&mut host, &mut doc, |host, doc| done(host, doc) != text(""));
            assert_eq!(done(&mut host, &mut doc), text("d"));
        }

        #[test]
        fn import_settles_with_the_namespace_once_the_module_is_loaded() {
            let (mut host, mut doc, fetched) = module_host();
            let source = "globalThis.done = ''; Promise.all([\
                import('./d.js').then(ns => ns.name),\
                import('./late.js').then(ns => ns.name),\
                import('./imports-missing.js').catch(e => e.name),\
                import('react').catch(e => e.name),\
                import('./throws.js').catch(e => e.message),\
            ]).then(all => done = all.join())";

            host.execute_with(source, &page_origin(), to_change(&mut doc)).unwrap();
            host.microtask_checkpoint_with(to_change(&mut doc)).unwrap();
            let done = |host: &mut JsHost<V8>, doc: &mut Doc| host.execute_with("done", &page_origin(), to_change(doc));
            run_due(&mut host, &mut doc, |host, doc| done(host, doc) != text(""));
            assert_eq!(done(&mut host, &mut doc), text("d,late,TypeError,TypeError,in module"));
            // the module the import loaded is the document's: `shared.js` ran once
            assert_eq!(modules_seen(&mut host, &mut doc), text("shared"));
            let shared = fetched.lock().iter().filter(|url| url.ends_with("/shared.js")).count();
            assert_eq!(shared, 1);
        }

        #[test]
        fn a_blob_joins_its_parts_and_slices_them() {
            let (mut host, mut doc, _) = serving();

            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "const b = new Blob(['h\\u00e9', new Uint8Array([33]).buffer, \
                       new Uint8Array([0, 63, 0]).subarray(1, 2), new Blob(['!'])], {type: 'Text/Plain'}); \
                     Promise.all([b.text(), b.slice(-2).arrayBuffer(), b.slice(1, 3, 'X/Y').bytes()]).then(([t, tail, mid]) => { \
                       done = [b.size, b.type, t, new Uint8Array(tail).join('.'), mid.length, b.slice(1, 3, 'X/Y').type, \
                               new Blob(['a\\r\\nb'], {endings: 'native'}).size, new Blob().size, \
                               b.slice(0, Infinity).size, \
                               Object.prototype.toString.call(b)].join() })"
                ),
                text("6,text/plain,h\u{e9}!?!,63.33,2,x/y,3,0,6,[object Blob]")
            );
            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "try { new Blob('abc'); done = 'made' } catch (e) { done = e.name }"
                ),
                text("TypeError")
            );
        }

        #[test]
        fn fetch_reads_a_blob_url_until_it_is_revoked() {
            let (mut host, mut doc, asked) = serving();

            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "const u = URL.createObjectURL(new Blob(['{\"a\":1}'], {type: 'application/json'})); \
                     fetch(u + '#x').then(r => r.json().then(d => { \
                       const got = [u.startsWith('blob:https://example.org/'), r.status, \
                                    r.headers.get('content-type'), r.headers.get('content-length'), d.a].join(); \
                       URL.revokeObjectURL(u); \
                       return fetch(u).then(() => 'fetched', e => e.name) \
                         .then(gone => fetch(URL.createObjectURL(new Blob(['x'])), {method: 'POST', body: 'y'}) \
                           .then(() => 'posted', e => e.name) \
                           .then(posted => { done = [got, gone, posted].join() })) }))"
                ),
                text("true,200,application/json,7,1,TypeError,TypeError")
            );
            // a blob URL never reaches the network
            assert!(asked.lock().iter().all(|request| !request.url.starts_with("blob:")));
        }

        /// The bytes of blob URLs are out of the script heap: the document's store has a limit,
        /// and a revoked URL makes room again.
        #[test]
        fn blob_urls_stop_at_the_store_limit() {
            let (mut host, mut doc, _) = serving();

            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "const b = new Blob([new Uint8Array(1 << 20)]); const urls = []; let full; \
                     try { for (let i = 0; i < 100; i++) { urls.push(URL.createObjectURL(b)) } } \
                     catch (e) { full = e.name } \
                     URL.revokeObjectURL(urls[0]); \
                     fetch(URL.createObjectURL(b)).then(r => r.text()) \
                       .then(body => { done = [urls.length, full, body.length].join() })"
                ),
                text("63,QuotaExceededError,1048576")
            );
        }

        #[test]
        fn a_request_is_what_fetch_sends() {
            let (mut host, mut doc, asked) = serving();

            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "const r = new Request('data.json', {method: 'post', headers: {'X-A': '1'}, body: 'b'}); \
                     const c = r.clone(); \
                     fetch(r).then(() => fetch(new Request(c, {method: 'PUT'}))).then(() => { \
                       let get; try { new Request('x', {body: 'a'}) } catch (e) { get = e.name } \
                       done = [r.url, r.method, r.headers.get('content-type'), r instanceof Request, \
                               c.mode, get].join() })"
                ),
                text("https://example.org/dir/data.json,POST,text/plain;charset=UTF-8,true,cors,TypeError")
            );
            // a body is sent once: fetch and a Request made from one take it; a null body in
            // init keeps the input's
            assert_eq!(
                settled(
                    &mut host,
                    &mut doc,
                    "const once = new Request('data.json', {method: 'POST', body: 'c'}); \
                     const kept = new Request(new Request('data.json', {method: 'POST', body: 'k'}), {body: null}); \
                     let get; try { new Request(kept.clone(), {method: 'GET'}) } catch (e) { get = e.name } \
                     fetch(once).then(() => fetch(once)).then(() => 'again', e => e.name).then(again => \
                       kept.text().then(t => { done = [once.bodyUsed, again, t, get].join() }))"
                ),
                text("true,TypeError,k,TypeError")
            );
            let asked = asked.lock().clone();
            // the second fetch of `once` is refused before it is sent
            assert_eq!(asked.len(), 3);
            assert_eq!(asked[2].body.as_deref(), Some(&b"c"[..]));
            assert_eq!(asked[0].method, "POST");
            assert_eq!(asked[0].body.as_deref(), Some(&b"b"[..]));
            assert!(asked[0].headers.contains(&("x-a".to_owned(), "1".to_owned())));
            assert_eq!(asked[1].method, "PUT");
            assert_eq!(asked[1].body.as_deref(), Some(&b"b"[..]));
        }

        /// The es-module-shims pattern: a module made from a string, importing another one.
        #[test]
        fn import_runs_a_module_from_a_blob_url() {
            let (mut host, mut doc, fetched) = module_host();
            let source = "globalThis.done = ''; \
                const inner = URL.createObjectURL(new Blob([\"seen.push('inner'); export const n = 2;\"], \
                  {type: 'text/javascript'})); \
                const outer = URL.createObjectURL(new Blob([\"import { n } from '\" + inner + \"'; \
                  export const m = n * 21;\"], {type: 'text/javascript'})); \
                import(outer).then(ns => done = ns.m + ' ' + seen.join(), e => done = String(e));";

            host.execute_with(source, &page_origin(), to_change(&mut doc)).unwrap();
            host.microtask_checkpoint_with(to_change(&mut doc)).unwrap();
            let done = |host: &mut JsHost<V8>, doc: &mut Doc| host.execute_with("done", &page_origin(), to_change(doc));
            run_due(&mut host, &mut doc, |host, doc| done(host, doc) != text(""));
            assert_eq!(done(&mut host, &mut doc), text("42 inner"));
            assert!(fetched.lock().is_empty(), "{:?}", fetched.lock());
        }

        #[test]
        fn an_inserted_script_and_a_module_graph_read_blob_urls() {
            let (mut host, mut doc, fetched) = module_host();

            host.execute_with(
                "globalThis.done = ''; const s = document.createElement('script'); \
                 s.src = URL.createObjectURL(new Blob([\"seen.push('classic')\"])); \
                 s.onload = () => done = seen.join(); document.head.appendChild(s);",
                &page_origin(),
                to_change(&mut doc),
            )
            .unwrap();
            let done = |host: &mut JsHost<V8>, doc: &mut Doc| host.execute_with("done", &page_origin(), to_change(doc));
            run_due(&mut host, &mut doc, |host, doc| done(host, doc) != text(""));
            assert_eq!(done(&mut host, &mut doc), text("classic"));

            let Ok(ScriptValue::String(url)) = host.execute_with(
                "URL.createObjectURL(new Blob([\"seen.push('module')\"]))",
                &page_origin(),
                to_change(&mut doc),
            ) else {
                panic!("no blob URL");
            };
            let source = format!("import '{url}'; seen.push('inline');");
            let ran = run_module(
                &mut host,
                &mut doc,
                &fetched,
                Some(&source),
                "https://example.org/m/page",
            );
            assert_eq!(ran, Some(Ok(ScriptValue::Undefined)));
            assert_eq!(modules_seen(&mut host, &mut doc), text("classic,module,inline"));
            assert!(fetched.lock().is_empty(), "{:?}", fetched.lock());
        }
    }
}
