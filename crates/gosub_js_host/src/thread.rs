//! The thread a page's scripts run on.
//!
//! A page's [`ScriptHost`] lives on a thread of its own, which also parses the page's
//! document: a script engine ties its global scope to the thread that made it, and the
//! scripts of a parse run there with no thread between them and the parser. A script runs
//! for as long as it likes, which a tab worker cannot afford to wait for. The worker hands
//! over source text and gets the result back as data; a script that runs past its time
//! limit is terminated from here. The engine runs tasks there too, in turn with the
//! scripts, on what it keeps on the thread for the page ([`Slot`]).

use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gosub_interface::script::{
    DocumentReadiness, DomEvent, Lent, ModuleScript, MouseInput, ScriptError, ScriptErrorKind, ScriptHost,
    ScriptOrigin, ScriptTerminator, ScriptValue,
};
use parking_lot::Mutex;
use tokio::sync::oneshot;

/// How often a script that is over its time limit is told to stop, until it has.
const TERMINATE_RETRY: Duration = Duration::from_millis(50);
/// The shortest wait between two looks at the running script. A limit of 0 ends a script at
/// the first look; it does not make the watch look without ever sleeping.
const MIN_WAIT: Duration = Duration::from_millis(10);

type ScriptResult = Result<ScriptValue, ScriptError>;
/// Makes the host of a page, on its script thread.
pub type HostFactory = Box<dyn FnOnce() -> Result<Box<dyn ScriptHost>, ScriptError> + Send>;
/// Where the scripts of a parse that fail are reported. Called on the script thread while the
/// script still counts as running, so it must not block: its time is the script's.
pub type ErrorSink = Arc<dyn Fn(&ScriptError) + Send + Sync>;
/// The parse of a document, run on its script thread with the page's host.
pub type DocumentParse = Box<dyn FnOnce(Box<dyn ScriptHost>) + Send>;
/// What a page keeps on its script thread from one task to the next. Never leaves the thread,
/// and goes with it.
pub type Slot = Option<Box<dyn std::any::Any>>;
/// Work on what the page keeps on its script thread, run there in turn with its scripts.
pub type Task = Box<dyn FnOnce(&mut Slot) + Send>;
/// A [`Task`] that also reaches the page's scripts.
pub type ScriptTask = Box<dyn FnOnce(&mut Slot, &mut Scripts<'_>) + Send>;
/// Lends a script that is not the parse's what the page keeps on its script thread: calls the
/// runner it is given once, with the page's document and interaction state, or with nothing. One
/// that does not call it leaves the script unrun, which then fails, and the due timers unrun
/// until the next work.
pub type Lender = Box<dyn Fn(&mut Slot, &mut dyn FnMut(Lent<'_>)) + Send>;

/// What [`run_script`] runs.
#[derive(Clone, Copy)]
enum Source<'a> {
    Classic(&'a str),
    /// A module script whose graph was fetched.
    Module(&'a ModuleScript),
}

/// A script that could not be run, and why.
pub fn unavailable(why: &str) -> ScriptError {
    ScriptError::new(ScriptErrorKind::Unavailable, why)
}

struct Job {
    id: u64,
    source: String,
    origin: ScriptOrigin,
    reply: Box<dyn FnOnce(ScriptResult) + Send>,
}

/// The parse of the page's document, which runs its scripts on this thread as it finds them.
struct ParseJob {
    parse: DocumentParse,
    on_error: ErrorSink,
    /// Dropped when `parse` has returned.
    finished: oneshot::Sender<()>,
}

enum Work {
    Script(Job),
    Parse(ParseJob),
    Task(Task),
    ScriptTask(ScriptTask),
}

/// The page's scripts as a [`ScriptTask`] reaches them.
pub struct Scripts<'a> {
    /// Borrowed for each dispatch only: what the task does in between may fire events too
    /// (see [`fire_event`]).
    host: &'a RefCell<Host>,
    shared: &'a Shared,
}

impl Scripts<'_> {
    /// Whether the page has scripts: a host was made for them.
    pub fn active(&self) -> bool {
        matches!(self.host.borrow().made, Some(Ok(_)))
    }

    /// [`ScriptHost::dispatch_mouse_with`], timed as a timer is: the watch ends a listener
    /// that runs past the limit. Without scripts nothing listens: true.
    pub fn dispatch_mouse(&mut self, event: &MouseInput, lent: Lent<'_>) -> Result<bool, ScriptError> {
        self.dispatch(|host| host.dispatch_mouse_with(event, lent))
    }

    /// [`ScriptHost::dispatch_event`], timed as [`Self::dispatch_mouse`] is.
    pub fn dispatch_event(&mut self, event: &DomEvent, lent: Lent<'_>) -> Result<bool, ScriptError> {
        self.dispatch(|host| host.dispatch_event(event, lent))
    }

    /// Runs `fire` with the page's host, marked as running. Without a host, or while a script
    /// runs (a listener's own dispatch), nothing fires: true.
    fn dispatch(
        &mut self,
        fire: impl FnOnce(&mut dyn ScriptHost) -> Result<bool, ScriptError>,
    ) -> Result<bool, ScriptError> {
        let Ok(mut kept) = self.host.try_borrow_mut() else {
            return Ok(true);
        };
        let Some(Ok(host)) = kept.made.as_mut() else {
            return Ok(true);
        };
        let running = Running {
            id: self.shared.next_id(),
            since: Instant::now(),
            by_parse: false,
            by_task: true,
        };
        let fired = self.shared.running(host.as_mut(), running, fire);
        kept.end_if_out_of_memory();
        fired
    }
}

/// The script the thread is running.
#[derive(Clone, Copy)]
struct Running {
    id: u64,
    since: std::time::Instant,
    /// Run by a parse, and ended by the watch ([`start_watch`]).
    by_parse: bool,
    /// Run by the thread on its own (a timer), and ended by the watch ([`start_watch`]).
    by_task: bool,
}

struct Shared {
    /// The script the thread is running. A script is only terminated with this held and
    /// naming it, so that a request never lands on the script after it.
    running: Mutex<Option<Running>>,
    /// Set once the host exists.
    terminator: std::sync::OnceLock<ScriptTerminator>,
    /// URL of the script that is running, or ran last.
    origin: Arc<Mutex<String>>,
    next_id: std::sync::atomic::AtomicU64,
    /// Makes the host, on the thread, for the first script or the parse's first readiness
    /// step (the realm claims the document then). Taken then.
    make: Mutex<Option<HostFactory>>,
    /// The time limit of the page's scripts, set by its parse. The watch that holds them to it
    /// starts with the host: a page whose scripts never run has nothing to watch.
    limit: std::sync::OnceLock<Duration>,
}

impl Shared {
    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Marks `running` as what runs for `run`. A request to stop that came too late for what ran
    /// before is forgotten first, as in [`run_script`].
    fn running<T>(&self, host: &mut dyn ScriptHost, running: Running, run: impl FnOnce(&mut dyn ScriptHost) -> T) -> T {
        host.forget_termination();
        *self.running.lock() = Some(running);
        let out = run(host);
        *self.running.lock() = None;
        out
    }

    /// Terminates the running script if `ours` says it is the one watched and it has run
    /// for `limit`, and returns how long to wait before looking again, at least `MIN_WAIT`.
    fn check(&self, ours: impl Fn(&Running) -> bool, limit: Duration) -> Duration {
        let running = self.running.lock();
        let wait = match *running {
            Some(running) if ours(&running) => {
                let ran = running.since.elapsed();
                if ran < limit {
                    limit - ran
                } else {
                    if let Some(terminator) = self.terminator.get() {
                        terminator.terminate();
                    }
                    // Asked again until the script has ended: this thread keeps a request made
                    // while the script is named, but a `ScriptHost` is not held to. No later
                    // than `limit`, as the next script of a parse may start right after this
                    // one.
                    TERMINATE_RETRY.min(limit)
                }
            }
            // still queued behind other work, or between the scripts of a parse: its time
            // has not started
            _ => limit,
        };

        wait.max(MIN_WAIT)
    }
}

enum Queue {
    /// No thread: nothing queued yet. Holds the lender the thread starts with.
    Idle(Lender),
    Started(mpsc::Sender<Work>),
}

/// The script thread of one page: it parses the page's document and runs its scripts and
/// tasks. It starts with the first work queued, makes the host for the first script
/// (or when a parse with scripting on is done), and stays
/// for as long as the page: a script after the parse runs where the parse did. Dropping this
/// ends the thread once the work queued before has run: queued scripts still run and get
/// their reply, queued tasks still run.
pub struct ScriptThread {
    queue: Mutex<Queue>,
    shared: Arc<Shared>,
}

impl ScriptThread {
    /// `make` runs on the script thread. If it fails, every script fails with its error.
    /// `lender` lends each script that is not the parse's, and the page's timers, what the page
    /// keeps on the thread. `origin` is kept at the URL of the script that is running.
    pub fn new(make: HostFactory, lender: Lender, origin: Arc<Mutex<String>>) -> Self {
        Self {
            queue: Mutex::new(Queue::Idle(lender)),
            shared: Arc::new(Shared {
                running: Mutex::new(None),
                terminator: std::sync::OnceLock::new(),
                origin,
                next_id: std::sync::atomic::AtomicU64::new(1),
                make: Mutex::new(Some(make)),
                limit: std::sync::OnceLock::new(),
            }),
        }
    }

    /// Queues a script and returns its id. Scripts run in the order they are queued, and
    /// `reply` gets each result on the script thread, so in that order too.
    pub fn submit(
        &self,
        source: String,
        origin: ScriptOrigin,
        reply: Box<dyn FnOnce(ScriptResult) + Send>,
    ) -> Result<u64, ScriptError> {
        let id = self.shared.next_id();
        self.queue(Work::Script(Job {
            id,
            source,
            origin,
            reply,
        }))?;

        Ok(id)
    }

    /// Runs the parse of the page's document on the script thread, with the page's host:
    /// each script it runs there and then. A script of the parse that runs longer than
    /// `limit` is ended, and `on_error` gets the scripts that fail. The future is ready
    /// when the parse has returned; dropping it does not stop the parse or its watch.
    ///
    /// One parse per thread: the watch tells the scripts of a parse from other scripts, not
    /// one parse from another.
    pub fn parse_on_thread(
        &self,
        parse: DocumentParse,
        limit: Duration,
        on_error: ErrorSink,
    ) -> Result<impl Future<Output = ()> + Send + 'static, ScriptError> {
        // the watch starts with the host, if the page gets one (see `start_watch`)
        let _ = self.shared.limit.set(limit);
        let (finished, done) = oneshot::channel();
        self.submit_parse(parse, on_error, finished)?;

        Ok(async move {
            let _ = done.await;
        })
    }

    /// Queues `task`, which runs on the script thread with the page's [`Slot`], after the work
    /// queued before it and before what is queued after it, scripts and parse included. It is
    /// not a script: no time limit ends it.
    pub fn run_task(&self, task: Task) -> Result<(), ScriptError> {
        self.queue(Work::Task(task))
    }

    /// [`run_task`](Self::run_task) for a task that also reaches the page's scripts. It does
    /// not make a host for them: a page whose scripts never ran has none.
    pub fn run_task_with_scripts(&self, task: ScriptTask) -> Result<(), ScriptError> {
        self.queue(Work::ScriptTask(task))
    }

    /// Queues the parse of the page's document: `parse` runs on the script thread with the
    /// page's host, and `on_error` gets the scripts that fail. `finished` is dropped when
    /// `parse` has returned.
    fn submit_parse(
        &self,
        parse: DocumentParse,
        on_error: ErrorSink,
        finished: oneshot::Sender<()>,
    ) -> Result<(), ScriptError> {
        self.queue(Work::Parse(ParseJob {
            parse,
            on_error,
            finished,
        }))
    }

    fn queue(&self, work: Work) -> Result<(), ScriptError> {
        let mut queue = self.queue.lock();
        if let Queue::Idle(_) = &*queue {
            let (jobs, incoming) = mpsc::channel::<Work>();
            // the lender goes to the thread once it has started: a start that failed leaves it
            // here, for the next work to try again with
            let (hand, handed) = mpsc::sync_channel::<Lender>(1);
            let shared = Arc::clone(&self.shared);
            std::thread::Builder::new()
                .name("gosub-script".to_owned())
                .spawn(move || {
                    if let Ok(lender) = handed.recv() {
                        run_jobs(&incoming, &shared, &lender);
                    }
                })
                .map_err(|e| unavailable(&format!("no script thread: {e}")))?;
            if let Queue::Idle(lender) = std::mem::replace(&mut *queue, Queue::Started(jobs)) {
                let _ = hand.send(lender);
            }
        }

        match &*queue {
            Queue::Started(jobs) if jobs.send(work).is_ok() => Ok(()),
            _ => Err(unavailable("the script thread is gone")),
        }
    }

    /// Ends script `id` if it is still running `limit` after it started. Returns when
    /// `done` does, which is for the script's `reply` to arrange.
    pub async fn watch(&self, id: u64, limit: Duration, mut done: oneshot::Receiver<()>) {
        let mut wait = limit;
        while tokio::time::timeout(wait, &mut done).await.is_err() {
            wait = self.shared.check(|running| running.id == id, limit);
        }
    }

    /// Runs `source`, then the promise jobs it queued. A script still running `limit`
    /// after it started is terminated.
    #[cfg(test)]
    pub async fn execute(&self, source: String, origin: ScriptOrigin, limit: Duration) -> ScriptResult {
        let (reply, result) = oneshot::channel();
        let (finished, done) = oneshot::channel();
        let id = self.submit(
            source,
            origin,
            Box::new(move |result| {
                let _ = reply.send(result);
                let _ = finished.send(());
            }),
        )?;
        self.watch(id, limit, done).await;

        result.await.map_err(|_| unavailable("the script thread is gone"))?
    }
}

/// The page's host, made for the first script or the parse's first readiness step.
struct Host {
    made: Option<Result<Box<dyn ScriptHost>, ScriptError>>,
}

impl Host {
    fn get(&mut self, shared: &Arc<Shared>) -> &mut Result<Box<dyn ScriptHost>, ScriptError> {
        self.made.get_or_insert_with(|| {
            let make = shared.make.lock().take();
            let host = make.map_or_else(|| Err(unavailable("the script thread did not start")), |make| make());
            if let Ok(host) = &host {
                let _ = shared.terminator.set(host.terminator());
            }
            // after a parse, no script runs unwatched: a watch that cannot start leaves the
            // page without scripts
            match shared.limit.get() {
                Some(&limit) => host.and_then(|host| start_watch(shared, limit).map(|()| host)),
                None => host,
            }
        })
    }

    /// Drops the host once one of its scripts reached the heap limit
    /// ([`ScriptHost::out_of_memory`]): the page's scripts are ended for good, and what they
    /// kept is freed. Every script after that fails, and no timer, listener or job runs.
    fn end_if_out_of_memory(&mut self) {
        if matches!(&self.made, Some(Ok(host)) if host.out_of_memory()) {
            log::warn!("the page's scripts reached the heap limit; none of them runs again");
            self.made = Some(Err(unavailable(
                "the page's scripts were ended: they reached the heap limit",
            )));
        }
    }
}

/// Starts the watch: a thread of its own, as the parse is, that ends a script of the parse or
/// a timer still running `limit` after it started, whether or not anyone waits for it, until
/// the script thread is gone. Scripts queued with [`ScriptThread::submit`] have a watch each.
fn start_watch(shared: &Arc<Shared>, limit: Duration) -> Result<(), ScriptError> {
    let shared = Arc::downgrade(shared);
    std::thread::Builder::new()
        .name("gosub-script-watch".to_owned())
        .spawn(move || {
            while let Some(watched) = shared.upgrade() {
                let wait = watched.check(|running| running.by_parse || running.by_task, limit);
                drop(watched);
                std::thread::sleep(wait);
            }
        })
        .map(drop)
        .map_err(|e| unavailable(&format!("no script watch: {e}")))
}

/// The page's host and what the thread shares with its watches.
type Page = (Rc<RefCell<Host>>, Arc<Shared>);

thread_local! {
    /// The page, on its script thread: what [`fire_event`] reaches.
    static PAGE: RefCell<Option<Page>> = const { RefCell::new(None) };
}

/// Whether the page on this thread has scripts to tell of an event: its host is made and no
/// script runs. When not, [`fire_event`] fires nothing, so the document need not be lent.
pub fn page_listens() -> bool {
    PAGE.with(|page| {
        page.borrow()
            .as_ref()
            .is_some_and(|(host, _)| host.try_borrow().is_ok_and(|host| matches!(host.made, Some(Ok(_)))))
    })
}

/// Fires `event` at the page's listeners, from the document half on the page's script thread,
/// as the user acts on the page. Timed as [`Scripts::dispatch_mouse`] is. False when a listener
/// canceled it. A page whose host is not made yet has run no script, so it has no listener:
/// nothing is made for it. Off the script thread, or while a script runs there, nothing fires.
pub fn fire_event(event: &DomEvent, lent: Lent<'_>) -> bool {
    let Some((host, shared)) = PAGE.with(|page| page.borrow().clone()) else {
        return true;
    };
    let fired = Scripts {
        host: &host,
        shared: &shared,
    }
    .dispatch_event(event, lent);
    match fired {
        Ok(fired) => fired,
        Err(e) => {
            log::debug!("a {} listener was ended: {e}", event.kind);
            true
        }
    }
}

fn run_jobs(incoming: &mpsc::Receiver<Work>, shared: &Arc<Shared>, lender: &Lender) {
    let host = Rc::new(RefCell::new(Host { made: None }));
    PAGE.with(|page| *page.borrow_mut() = Some((Rc::clone(&host), Arc::clone(shared))));
    // Declared after the host, so dropped before it: what the page keeps may hold values of the
    // host's engine, which have to go before the engine does.
    let mut slot: Slot = None;
    // when the next timer of the page's scripts is due
    let mut wake: Option<Instant> = None;

    loop {
        let work = match wake {
            None => match incoming.recv() {
                Ok(work) => work,
                Err(_) => break,
            },
            Some(at) => match incoming.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(work) => work,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    wake = run_timers(&host, shared, &mut slot, lender);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };
        match work {
            Work::Script(job) => {
                let mut result = None;
                let mut runner = |lent: Lent<'_>| {
                    result = Some(run_script(
                        &host,
                        shared,
                        job.id,
                        false,
                        Source::Classic(&job.source),
                        &job.origin,
                        &|_| {},
                        lent,
                    ));
                };
                lender(&mut slot, &mut runner);
                // a lender that did not call the runner leaves the script unrun
                let result =
                    result.unwrap_or_else(|| Err(unavailable("the page did not lend the script its document")));
                // the reply is the script's one answer
                (job.reply)(result);
            }
            Work::Parse(job) => {
                (job.parse)(Box::new(ParseHost {
                    host: Rc::clone(&host),
                    shared: Arc::clone(shared),
                    on_error: job.on_error,
                }));
                drop(job.finished);
            }
            Work::Task(task) => task(&mut slot),
            Work::ScriptTask(task) => {
                let mut scripts = Scripts { host: &host, shared };
                task(&mut slot, &mut scripts);
            }
        }
        wake = run_timers(&host, shared, &mut slot, lender);
    }
    // the slot and then the host go with this call, in that order
    PAGE.with(|page| page.borrow_mut().take());
}

/// Runs the timers of the page's scripts that are due, lent what the page keeps on the thread,
/// and returns when the next one is due. Not before the page is kept here, nor without a host:
/// the parse's scripts set timers before there is a page to lend them. Timers the lender did not
/// lend anything to are left until the next work: they are still due, and would wake the thread
/// at once, for nothing.
fn run_timers(host: &RefCell<Host>, shared: &Shared, slot: &mut Slot, lender: &Lender) -> Option<Instant> {
    if slot.is_none() {
        return None;
    }
    let mut kept = host.borrow_mut();
    let host = kept.made.as_mut()?.as_mut().ok()?;
    if host.next_timer()?.is_zero() {
        let running = Running {
            id: shared.next_id(),
            since: Instant::now(),
            by_parse: false,
            by_task: true,
        };
        let mut lent = false;
        shared.running(host.as_mut(), running, |host| {
            lender(slot, &mut |given| {
                lent = true;
                if let Err(e) = host.run_timers_with(given) {
                    log::debug!("the page's timers were ended: {e}");
                }
            });
        });
        kept.end_if_out_of_memory();
        if !lent {
            return None;
        }
    }
    let host = kept.made.as_mut()?.as_mut().ok()?;
    host.next_timer().map(|wait| Instant::now() + wait)
}

/// Runs one script on the script thread, marked as running while it does. `report` gets
/// each failure as it happens, see [`run`].
// what one run needs: the host, which script, where its errors go and what it is lent
#[allow(clippy::too_many_arguments)]
fn run_script(
    host: &RefCell<Host>,
    shared: &Arc<Shared>,
    id: u64,
    by_parse: bool,
    source: Source<'_>,
    origin: &ScriptOrigin,
    report: &dyn Fn(&ScriptError),
    lent: Lent<'_>,
) -> ScriptResult {
    let mut kept = host.borrow_mut();
    let host = kept.get(shared);
    // A request to stop that came too late for the previous script is not for this one: its
    // watch only asks while `running` names it. Dropped before this script is named, so that
    // one made after that is kept.
    if let Ok(host) = host.as_mut() {
        host.forget_termination();
    }
    shared.origin.lock().clone_from(&origin.url);
    *shared.running.lock() = Some(Running {
        id,
        since: std::time::Instant::now(),
        by_parse,
        by_task: false,
    });
    let result = match host {
        Ok(host) => run(host.as_mut(), source, origin, report, lent),
        Err(e) => {
            report(e);
            Err(e.clone())
        }
    };
    *shared.running.lock() = None;
    kept.end_if_out_of_memory();

    result
}

/// Runs `source`, then the promise jobs it queued. `report` gets the script's error before
/// its jobs run (HTML 8.1.4.4, "run a classic script": the exception is reported, then the
/// checkpoint), and then the ending of the jobs, so a script that threw and whose jobs were
/// ended reports both.
fn run(
    host: &mut dyn ScriptHost,
    source: Source<'_>,
    origin: &ScriptOrigin,
    report: &dyn Fn(&ScriptError),
    mut lent: Lent<'_>,
) -> ScriptResult {
    let result = match source {
        Source::Classic(source) => host.execute_with(source, origin, lent.reborrow()),
        Source::Module(module) => host.execute_module_with(module, origin, lent.reborrow()),
    };
    if let Err(e) = &result {
        report(e);
    }
    // A script that threw still has the promise jobs it queued run now, before the next
    // script. One that was ended does not: there is no telling what its jobs would do. The
    // host dropped them with it.
    // The jobs run in the script's time: a request made after its JS returned ends them.
    if matches!(&result, Err(e) if e.kind != ScriptErrorKind::Exception) {
        return result;
    }
    // Only an ending (time or memory) fails the checkpoint. It is returned over the script's
    // own exception: it is how the caller learns that the script was ended.
    if let Err(e) = host.microtask_checkpoint_with(lent) {
        report(&e);
        return Err(e);
    }

    result
}

/// The page's host as the parser holds it, on the script thread: each script runs there and
/// then, with no thread between the parse and the host.
struct ParseHost {
    host: Rc<RefCell<Host>>,
    shared: Arc<Shared>,
    on_error: ErrorSink,
}

impl ScriptHost for ParseHost {
    fn execute_with(&mut self, source: &str, origin: &ScriptOrigin, lent: Lent<'_>) -> ScriptResult {
        let id = self.shared.next_id();
        run_script(
            &self.host,
            &self.shared,
            id,
            true,
            Source::Classic(source),
            origin,
            &*self.on_error,
            lent,
        )
    }

    /// Not a script's time: what the fetch waits for is the network. The modules are parsed
    /// here, which runs none of them.
    fn fetch_module_graph(
        &mut self,
        source: Option<&str>,
        origin: &ScriptOrigin,
        fetch: &(dyn Fn(&str) -> Option<String> + Sync),
    ) -> Option<ModuleScript> {
        let mut kept = self.host.borrow_mut();
        let module = match kept.get(&self.shared) {
            Ok(host) => host.fetch_module_graph(source, origin, fetch),
            Err(_) => None,
        };
        kept.end_if_out_of_memory();
        module
    }

    /// Timed and reported as a classic script of the parse is, its promise jobs included.
    fn execute_module_with(&mut self, module: &ModuleScript, origin: &ScriptOrigin, lent: Lent<'_>) -> ScriptResult {
        let id = self.shared.next_id();
        run_script(
            &self.host,
            &self.shared,
            id,
            true,
            Source::Module(module),
            origin,
            &*self.on_error,
            lent,
        )
    }

    /// Nothing to do: a script's promise jobs run right after it.
    fn microtask_checkpoint_with(&mut self, _lent: Lent<'_>) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Runs the listeners it fires as a script of the parse, which the parse's watch ends.
    fn document_readiness(&mut self, readiness: DocumentReadiness, lent: Lent<'_>) {
        let mut kept = self.host.borrow_mut();
        if let Ok(host) = kept.get(&self.shared) {
            let running = Running {
                id: self.shared.next_id(),
                since: Instant::now(),
                by_parse: true,
                by_task: false,
            };
            self.shared
                .running(host.as_mut(), running, |host| host.document_readiness(readiness, lent));
            kept.end_if_out_of_memory();
        }
    }

    /// Runs the listeners as a script of the parse, as [`Self::document_readiness`] does.
    fn dispatch_event(&mut self, event: &DomEvent, lent: Lent<'_>) -> Result<bool, ScriptError> {
        let mut kept = self.host.borrow_mut();
        let Ok(host) = kept.get(&self.shared) else {
            return Ok(true);
        };
        let running = Running {
            id: self.shared.next_id(),
            since: Instant::now(),
            by_parse: true,
            by_task: false,
        };
        let result = self
            .shared
            .running(host.as_mut(), running, |host| host.dispatch_event(event, lent));
        kept.end_if_out_of_memory();
        if let Err(e) = &result {
            (self.on_error)(e);
        }
        result
    }

    fn fetch_scripts_with(&mut self, fetch: gosub_interface::script::ScriptFetch) {
        if let Ok(host) = self.host.borrow_mut().get(&self.shared) {
            host.fetch_scripts_with(fetch);
        }
    }

    fn fetch_requests_with(&mut self, fetch: gosub_interface::script::PageFetch) {
        if let Ok(host) = self.host.borrow_mut().get(&self.shared) {
            host.fetch_requests_with(fetch);
        }
    }

    fn fetch_images_with(&mut self, fetch: gosub_interface::script::ImageFetch) {
        if let Ok(host) = self.host.borrow_mut().get(&self.shared) {
            host.fetch_images_with(fetch);
        }
    }

    /// The parse's watch ends a script that runs past the limit; nothing else stops one.
    fn terminator(&self) -> ScriptTerminator {
        ScriptTerminator::noop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Weak;

    /// Spins until terminated or sleeps, for sources that say so; else answers with the
    /// source length. A sleep that was asked to end says so when it wakes. As the real host,
    /// it keeps a request to stop until a script or the promise jobs are ended by it, or
    /// until it is told to forget it. Its checkpoint stands for one with jobs queued: the
    /// real one enters no JS, and so is not ended, when there are none.
    struct StubHost {
        stop: Arc<AtomicBool>,
        checkpoints: Arc<AtomicUsize>,
        /// Asked whether a script is marked running each time the host forgets a request.
        forgets: Arc<Forgets>,
    }

    impl StubHost {
        fn ended(&self) -> Option<ScriptError> {
            self.stop
                .swap(false, Ordering::SeqCst)
                .then(|| ScriptError::new(ScriptErrorKind::Terminated, "terminated"))
        }
    }

    impl ScriptHost for StubHost {
        fn execute_with(&mut self, source: &str, _origin: &ScriptOrigin, _lent: Lent<'_>) -> ScriptResult {
            // a script whose time runs out just as its JS returns: the watch's request is
            // made after it
            let (source, late) = match source.strip_suffix(" late") {
                Some(source) => (source, true),
                None => (source, false),
            };
            let result = if source == "throw" {
                Err(ScriptError::new(ScriptErrorKind::Exception, "thrown"))
            } else if let Some(ms) = source.strip_prefix("sleep ") {
                std::thread::sleep(Duration::from_millis(ms.parse().unwrap()));
                self.ended().map_or(Ok(ScriptValue::Null), Err)
            } else if source == "spin" {
                loop {
                    if let Some(ended) = self.ended() {
                        break Err(ended);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            } else {
                Ok(ScriptValue::Number(source.len() as f64))
            };
            if late {
                self.stop.store(true, Ordering::SeqCst);
            }

            result
        }

        fn microtask_checkpoint_with(&mut self, _lent: Lent<'_>) -> Result<(), ScriptError> {
            if let Some(ended) = self.ended() {
                return Err(ended);
            }
            self.checkpoints.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn terminator(&self) -> ScriptTerminator {
            let stop = Arc::clone(&self.stop);
            ScriptTerminator::new(move || stop.store(true, Ordering::SeqCst))
        }

        fn forget_termination(&mut self) {
            if let Some(shared) = self.forgets.shared.get().and_then(Weak::upgrade) {
                if shared.running.lock().is_some() {
                    self.forgets.while_running.fetch_add(1, Ordering::SeqCst);
                }
            }
            self.stop.store(false, Ordering::SeqCst);
        }
    }

    /// How often a [`StubHost`] forgot a request while a script was marked running, once
    /// `shared` is set.
    #[derive(Default)]
    struct Forgets {
        /// Weak: the host factory, which `Shared` holds, holds this.
        shared: std::sync::OnceLock<Weak<Shared>>,
        while_running: AtomicUsize,
    }

    /// A lender for a thread with no page: each script and timer is lent nothing.
    fn lend_nothing() -> Lender {
        Box::new(|_, run| run(Lent::default()))
    }

    fn stub_thread() -> (ScriptThread, Arc<AtomicUsize>) {
        let (thread, checkpoints, _) = stub_thread_with_forgets();
        (thread, checkpoints)
    }

    fn stub_thread_with_forgets() -> (ScriptThread, Arc<AtomicUsize>, Arc<Forgets>) {
        let checkpoints = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&checkpoints);
        let forgets = Arc::new(Forgets::default());
        let seen = Arc::clone(&forgets);
        let thread = ScriptThread::new(
            Box::new(move || {
                Ok(Box::new(StubHost {
                    stop: Arc::new(AtomicBool::new(false)),
                    checkpoints: counted,
                    forgets: seen,
                }) as Box<dyn ScriptHost>)
            }),
            lend_nothing(),
            Arc::default(),
        );
        let _ = forgets.shared.set(Arc::downgrade(&thread.shared));

        (thread, checkpoints, forgets)
    }

    const LONG: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn a_script_runs_and_its_promise_jobs_after_it() {
        let (thread, checkpoints) = stub_thread();

        let value = thread.execute("abc".to_owned(), ScriptOrigin::default(), LONG).await;
        assert_eq!(value, Ok(ScriptValue::Number(3.0)));
        assert_eq!(checkpoints.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_script_over_its_limit_is_terminated_and_the_next_one_runs() {
        let (thread, checkpoints) = stub_thread();

        let spin = thread
            .execute("spin".to_owned(), ScriptOrigin::default(), Duration::from_millis(50))
            .await;
        assert_eq!(spin.map_err(|e| e.kind), Err(ScriptErrorKind::Terminated));
        // no promise jobs for a script that did not finish
        assert_eq!(checkpoints.load(Ordering::SeqCst), 0);

        let value = thread.execute("ab".to_owned(), ScriptOrigin::default(), LONG).await;
        assert_eq!(value, Ok(ScriptValue::Number(2.0)));
    }

    #[tokio::test]
    async fn a_script_queued_behind_a_runaway_is_not_terminated_with_it() {
        let (thread, _) = stub_thread();
        let thread = Arc::new(thread);

        let runaway = Arc::clone(&thread);
        let spin = tokio::spawn(async move {
            runaway
                .execute("spin".to_owned(), ScriptOrigin::default(), Duration::from_millis(100))
                .await
        });
        // queued while the first still spins; its own limit is far away
        tokio::time::sleep(Duration::from_millis(20)).await;
        let value = thread.execute("abcd".to_owned(), ScriptOrigin::default(), LONG).await;

        assert_eq!(value, Ok(ScriptValue::Number(4.0)));
        assert_eq!(
            spin.await.unwrap().map_err(|e| e.kind),
            Err(ScriptErrorKind::Terminated)
        );
    }

    #[tokio::test]
    async fn a_script_that_throws_still_has_its_promise_jobs_run() {
        let (thread, checkpoints) = stub_thread();

        let thrown = thread.execute("throw".to_owned(), ScriptOrigin::default(), LONG).await;
        assert_eq!(thrown.map_err(|e| e.kind), Err(ScriptErrorKind::Exception));
        assert_eq!(checkpoints.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_request_made_after_a_script_returned_ends_its_promise_jobs() {
        let (thread, checkpoints) = stub_thread();

        let late = thread
            .execute("abc late".to_owned(), ScriptOrigin::default(), LONG)
            .await;
        assert_eq!(late.map_err(|e| e.kind), Err(ScriptErrorKind::Terminated));
        assert_eq!(checkpoints.load(Ordering::SeqCst), 0);

        // and is not left for the next script
        let value = thread.execute("ab".to_owned(), ScriptOrigin::default(), LONG).await;
        assert_eq!(value, Ok(ScriptValue::Number(2.0)));
        assert_eq!(checkpoints.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_script_that_threw_and_whose_promise_jobs_were_ended_reports_the_ending() {
        let (thread, checkpoints) = stub_thread();

        let thrown = thread
            .execute("throw late".to_owned(), ScriptOrigin::default(), LONG)
            .await;
        assert_eq!(thrown.map_err(|e| e.kind), Err(ScriptErrorKind::Terminated));
        assert_eq!(checkpoints.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_stale_request_is_forgotten_before_the_script_is_marked_running() {
        let (thread, checkpoints, forgets) = stub_thread_with_forgets();

        thread
            .execute("a".to_owned(), ScriptOrigin::default(), LONG)
            .await
            .unwrap();
        // a request that comes after the script it was meant for
        thread.shared.terminator.get().unwrap().terminate();
        let value = thread.execute("ab".to_owned(), ScriptOrigin::default(), LONG).await;
        assert_eq!(value, Ok(ScriptValue::Number(2.0)));
        assert_eq!(checkpoints.load(Ordering::SeqCst), 2);

        // the scripts of a parse too
        let (source, _) = document_scripts(thread, LONG);
        let parsed = parse_with(&source, |host| host.execute("abc", &ScriptOrigin::default())).await;
        assert_eq!(parsed, Ok(ScriptValue::Number(3.0)));

        // a request made once the script is marked running is for it, so none was dropped
        // then
        assert_eq!(forgets.while_running.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn the_time_limit_counts_from_when_a_script_starts() {
        let (thread, _) = stub_thread();
        let thread = Arc::new(thread);

        // 300 ms ahead in the queue, then 300 ms of its own: over a 500 ms limit only if
        // the wait counted. The first look at the limit, 500 ms after it was queued, comes
        // while it runs. Both leave 200 ms for a sleep that overshoots, as on the macOS CI
        // runners, where 150 ms under 200 was ended.
        let first = Arc::clone(&thread);
        let ahead = tokio::spawn(async move {
            first
                .execute("sleep 300".to_owned(), ScriptOrigin::default(), LONG)
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let queued = thread
            .execute(
                "sleep 300".to_owned(),
                ScriptOrigin::default(),
                Duration::from_millis(500),
            )
            .await;

        assert_eq!(queued, Ok(ScriptValue::Null));
        assert_eq!(ahead.await.unwrap(), Ok(ScriptValue::Null));
    }

    #[test]
    fn results_come_in_the_order_the_scripts_were_queued() {
        let (thread, _) = stub_thread();
        let (results, received) = mpsc::channel();

        for n in 0..50usize {
            let results = results.clone();
            thread
                .submit(
                    "x".repeat(n),
                    ScriptOrigin::default(),
                    Box::new(move |result| {
                        let _ = results.send(result);
                    }),
                )
                .unwrap();
        }

        // only the replies hold a sender now, so a missing one ends the wait
        drop(results);
        let order: Vec<ScriptResult> = (0..50)
            .map(|n| {
                received
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap_or_else(|e| panic!("no reply for script {n}: {e}"))
            })
            .collect();
        let expected: Vec<ScriptResult> = (0..50).map(|n| Ok(ScriptValue::Number(f64::from(n)))).collect();
        assert_eq!(order, expected);
    }

    #[tokio::test]
    async fn without_a_host_every_script_fails_with_the_reason() {
        let thread = ScriptThread::new(
            Box::new(|| Err(unavailable("no engine"))),
            lend_nothing(),
            Arc::default(),
        );

        for _ in 0..2 {
            let error = thread
                .execute("1".to_owned(), ScriptOrigin::default(), LONG)
                .await
                .unwrap_err();
            assert_eq!(error.kind, ScriptErrorKind::Unavailable);
            assert_eq!(error.message, "no engine");
        }
    }

    /// A page's script thread as the parse of its document sees it, as the engine has it.
    struct DocumentScripts {
        thread: Arc<ScriptThread>,
        limit: Duration,
        on_error: ErrorSink,
    }

    impl DocumentScripts {
        fn parse_on_thread(&self, parse: DocumentParse) -> Result<impl Future<Output = ()>, ScriptError> {
            self.thread
                .parse_on_thread(parse, self.limit, Arc::clone(&self.on_error))
        }
    }

    /// Runs `parse` the way the parse of a document is run, and returns what it returned.
    async fn parse_with<T: Send + 'static>(
        source: &DocumentScripts,
        parse: impl FnOnce(&mut dyn ScriptHost) -> T + Send + 'static,
    ) -> T {
        let (parsed, result) = oneshot::channel();
        let watch = source
            .parse_on_thread(Box::new(move |mut host| {
                let _ = parsed.send(parse(host.as_mut()));
            }))
            .unwrap();
        watch.await;

        result.await.unwrap()
    }

    fn document_scripts(thread: ScriptThread, limit: Duration) -> (DocumentScripts, Arc<AtomicUsize>) {
        let failures = Arc::new(AtomicUsize::new(0));
        let failed = Arc::clone(&failures);
        let source = DocumentScripts {
            thread: Arc::new(thread),
            limit,
            on_error: Arc::new(move |_| {
                failed.fetch_add(1, Ordering::SeqCst);
            }),
        };

        (source, failures)
    }

    /// A script thread with the engine's host on V8.
    fn v8_thread() -> ScriptThread {
        ScriptThread::new(
            Box::new(|| {
                let limits = crate::ScriptLimits {
                    heap_bytes: 32 * 1024 * 1024,
                    single_threaded: false,
                };
                crate::JsHost::<gosub_js_v8::V8>::new(limits, Arc::new(|_, _| {}))
                    .map(|host| Box::new(host) as Box<dyn ScriptHost>)
            }),
            lend_nothing(),
            Arc::default(),
        )
    }

    #[tokio::test]
    async fn on_v8_the_runaway_promise_job_of_a_script_that_was_ended_is_not_charged_to_the_next() {
        let thread = v8_thread();
        let limit = Duration::from_millis(200);

        let spin = "Promise.resolve().then(() => { for (;;) {} }); for (;;) {}";
        let ended = thread.execute(spin.to_owned(), ScriptOrigin::default(), limit).await;
        assert_eq!(ended.map_err(|e| e.kind), Err(ScriptErrorKind::Terminated));
        let value = thread.execute("1 + 1".to_owned(), ScriptOrigin::default(), limit).await;
        assert_eq!(value, Ok(ScriptValue::Number(2.0)));
    }

    /// The page's realm goes with the script that ran out of memory, its promise jobs with it:
    /// what the page keeps would have it reach the limit again.
    #[tokio::test]
    async fn on_v8_a_script_that_ran_out_of_memory_ends_the_pages_scripts_for_good() {
        let thread = v8_thread();
        let run = |source: &str| thread.execute(source.to_owned(), ScriptOrigin::default(), LONG);

        let hoard = "globalThis.ran = []; Promise.resolve().then(() => ran.push('job')); \
                     (function () { const a = []; for (;;) a.push(new Array(1000).fill(0)); })()";
        assert_eq!(run(hoard).await.map_err(|e| e.kind), Err(ScriptErrorKind::OutOfMemory));
        assert_eq!(
            run("1 + 1").await.map_err(|e| e.kind),
            Err(ScriptErrorKind::Unavailable)
        );
        assert_eq!(
            run("ran.join()").await.map_err(|e| e.kind),
            Err(ScriptErrorKind::Unavailable)
        );
    }

    /// A timer that keeps what it allocates reaches the limit each time it runs. V8 aborts the
    /// process after a few of those, so the first one ends the page's scripts.
    #[tokio::test]
    async fn on_v8_a_page_that_keeps_reaching_the_heap_limit_is_ended_for_good() {
        let thread = v8_page_thread(LONG).await;
        let run = |source: &str| thread.execute(source.to_owned(), ScriptOrigin::default(), LONG);

        let hog = "globalThis.hog = []; \
                   setInterval(() => { for (;;) hog.push(new Array(100000).fill(0.5)); }, 20); 1";
        assert_eq!(run(hog).await, Ok(ScriptValue::Number(1.0)));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(
            run("hog.length").await.map_err(|e| e.kind),
            Err(ScriptErrorKind::Unavailable)
        );
    }

    #[tokio::test]
    async fn on_v8_the_promise_jobs_of_a_script_of_a_parse_that_was_ended_never_run() {
        let (source, failures) = document_scripts(v8_thread(), Duration::from_millis(200));

        let results = parse_with(&source, |host| {
            let origin = ScriptOrigin::default();
            let spin = "globalThis.ran = []; Promise.resolve().then(() => ran.push('job')); for (;;) {}";
            [
                host.execute(spin, &origin),
                // as the parser has it after each script
                host.microtask_checkpoint().map(|()| ScriptValue::Undefined),
                host.execute("1", &origin),
                host.execute("ran.join()", &origin),
            ]
        })
        .await;

        assert_eq!(results[0].clone().map_err(|e| e.kind), Err(ScriptErrorKind::Terminated));
        assert_eq!(results[1], Ok(ScriptValue::Undefined));
        assert_eq!(results[2], Ok(ScriptValue::Number(1.0)));
        assert_eq!(results[3], Ok(ScriptValue::String(String::new())));
        assert_eq!(failures.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn on_v8_the_promise_jobs_of_a_script_that_returned_or_threw_run() {
        let thread = v8_thread();
        let run = |source: &str| thread.execute(source.to_owned(), ScriptOrigin::default(), LONG);

        let returns = "globalThis.ran = []; Promise.resolve().then(() => ran.push('returned')); 1";
        assert_eq!(run(returns).await, Ok(ScriptValue::Number(1.0)));
        let throws = "Promise.resolve().then(() => ran.push('threw')); missing()";
        assert_eq!(run(throws).await.map_err(|e| e.kind), Err(ScriptErrorKind::Exception));
        assert_eq!(
            run("ran.join()").await,
            Ok(ScriptValue::String("returned,threw".to_owned()))
        );
    }

    /// Runs scripts; a listener, a readiness step or a timer reaches the heap limit. Says
    /// when it is dropped.
    struct HogHost {
        hit: bool,
        dropped: Arc<AtomicBool>,
    }

    impl HogHost {
        fn hit<T>(&mut self) -> Result<T, ScriptError> {
            self.hit = true;
            Err(ScriptError::new(ScriptErrorKind::OutOfMemory, "out of memory"))
        }
    }

    impl Drop for HogHost {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl ScriptHost for HogHost {
        fn execute_with(&mut self, _source: &str, _origin: &ScriptOrigin, _lent: Lent<'_>) -> ScriptResult {
            Ok(ScriptValue::Number(1.0))
        }

        fn microtask_checkpoint_with(&mut self, _lent: Lent<'_>) -> Result<(), ScriptError> {
            Ok(())
        }

        fn document_readiness(&mut self, _readiness: DocumentReadiness, _lent: Lent<'_>) {
            let _ = self.hit::<()>();
        }

        fn next_timer(&mut self) -> Option<Duration> {
            Some(Duration::ZERO)
        }

        fn run_timers_with(&mut self, _lent: Lent<'_>) -> Result<(), ScriptError> {
            self.hit()
        }

        fn dispatch_event(&mut self, _event: &DomEvent, _lent: Lent<'_>) -> Result<bool, ScriptError> {
            self.hit()
        }

        fn terminator(&self) -> ScriptTerminator {
            ScriptTerminator::noop()
        }

        fn out_of_memory(&self) -> bool {
            self.hit
        }
    }

    fn hog_thread() -> (ScriptThread, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&dropped);
        let thread = ScriptThread::new(
            Box::new(move || {
                Ok(Box::new(HogHost {
                    hit: false,
                    dropped: flag,
                }) as Box<dyn ScriptHost>)
            }),
            lend_nothing(),
            Arc::default(),
        );
        (thread, dropped)
    }

    async fn ended_for_good(thread: &ScriptThread, dropped: &AtomicBool) {
        let next = thread.execute("1".to_owned(), ScriptOrigin::default(), LONG).await;
        assert_eq!(next.map_err(|e| e.kind), Err(ScriptErrorKind::Unavailable));
        assert!(dropped.load(Ordering::SeqCst), "the host is dropped");
    }

    #[tokio::test]
    async fn a_listener_that_reaches_the_heap_limit_ends_the_pages_scripts_for_good() {
        let (thread, dropped) = hog_thread();
        let first = thread.execute("1".to_owned(), ScriptOrigin::default(), LONG).await;
        assert_eq!(first, Ok(ScriptValue::Number(1.0)));

        let (seen, active) = oneshot::channel();
        thread
            .run_task_with_scripts(Box::new(move |_, scripts| {
                use gosub_interface::script::{EventDetail, EventTarget};
                let event = DomEvent::new(EventTarget::Window, "click", false, false, EventDetail::Plain);
                let fired = scripts.dispatch_event(&event, Lent::default());
                assert_eq!(fired.map_err(|e| e.kind), Err(ScriptErrorKind::OutOfMemory));
                let _ = seen.send(scripts.active());
            }))
            .unwrap();
        assert!(!active.await.unwrap(), "no scripts are left to fire at");
        ended_for_good(&thread, &dropped).await;
    }

    #[tokio::test]
    async fn a_readiness_listener_that_reaches_the_heap_limit_ends_the_pages_scripts_for_good() {
        let (thread, dropped) = hog_thread();
        let (source, _) = document_scripts(thread, LONG);
        parse_with(&source, |host| {
            host.document_readiness(DocumentReadiness::Complete, Lent::default());
        })
        .await;
        ended_for_good(&source.thread, &dropped).await;
    }

    /// A script's `load` or `error` listener, which the parse fires.
    #[tokio::test]
    async fn a_listener_of_the_parse_that_reaches_the_heap_limit_ends_the_pages_scripts_for_good() {
        use gosub_interface::script::{EventDetail, EventTarget};

        let (thread, dropped) = hog_thread();
        let (source, _) = document_scripts(thread, LONG);
        let fired = parse_with(&source, |host| {
            let event = DomEvent::new(EventTarget::Window, "load", false, false, EventDetail::Plain);
            host.dispatch_event(&event, Lent::default())
        })
        .await;
        assert_eq!(fired.map_err(|e| e.kind), Err(ScriptErrorKind::OutOfMemory));
        ended_for_good(&source.thread, &dropped).await;
    }

    #[tokio::test]
    async fn a_timer_that_reaches_the_heap_limit_ends_the_pages_scripts_for_good() {
        let (thread, dropped) = hog_thread();
        thread.run_task(Box::new(|slot| *slot = Some(Box::new(())))).unwrap();
        // makes the host; its timer is due at once
        let first = thread.execute("1".to_owned(), ScriptOrigin::default(), LONG).await;
        assert_eq!(first, Ok(ScriptValue::Number(1.0)));
        ended_for_good(&thread, &dropped).await;
    }

    /// A timer a script of the parse set before the page was kept on the thread fires once the
    /// task that keeps it there has run, with no other work to wake the thread.
    #[tokio::test]
    async fn on_v8_a_due_timer_fires_once_the_page_is_kept() {
        let (said, heard) = std::sync::mpsc::channel();
        let thread = ScriptThread::new(
            Box::new(move || {
                let limits = crate::ScriptLimits {
                    heap_bytes: 32 * 1024 * 1024,
                    single_threaded: false,
                };
                let sink: crate::ConsoleSink = Arc::new(move |_, text| {
                    let _ = said.send(text);
                });
                crate::JsHost::<gosub_js_v8::V8>::new(limits, sink).map(|host| Box::new(host) as Box<dyn ScriptHost>)
            }),
            lend_nothing(),
            Arc::default(),
        );
        let set = thread
            .execute(
                "setTimeout(() => console.log('fired'), 0); 1".to_owned(),
                ScriptOrigin::default(),
                LONG,
            )
            .await;
        assert_eq!(set, Ok(ScriptValue::Number(1.0)));
        // no page to lend the timer yet
        assert!(heard.recv_timeout(Duration::from_millis(200)).is_err());

        thread.run_task(Box::new(|slot| *slot = Some(Box::new(())))).unwrap();

        assert_eq!(heard.recv_timeout(LONG).as_deref(), Ok("fired"));
    }

    /// Answers every script; its timers are always due. Counts the looks at them.
    struct DueHost(Arc<AtomicUsize>);

    impl ScriptHost for DueHost {
        fn execute_with(&mut self, _source: &str, _origin: &ScriptOrigin, _lent: Lent<'_>) -> ScriptResult {
            Ok(ScriptValue::Null)
        }
        fn microtask_checkpoint_with(&mut self, _lent: Lent<'_>) -> Result<(), ScriptError> {
            Ok(())
        }
        fn next_timer(&mut self) -> Option<Duration> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Some(Duration::ZERO)
        }
        fn terminator(&self) -> ScriptTerminator {
            ScriptTerminator::noop()
        }
    }

    /// A lender that finds nothing it can lend the due timers leaves them until the next work:
    /// the thread does not wake for them again and again.
    #[test]
    fn due_timers_the_lender_lends_nothing_to_leave_the_thread_asleep() {
        let looks = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&looks);
        let thread = ScriptThread::new(
            Box::new(move || Ok(Box::new(DueHost(counted)) as Box<dyn ScriptHost>)),
            // lends to a page that has nothing kept yet, and to no other
            Box::new(|slot, run| {
                if slot.is_none() {
                    run(Lent::default());
                }
            }),
            Arc::default(),
        );
        let (reply, result) = mpsc::channel();
        thread
            .submit(
                "1".to_owned(),
                ScriptOrigin::default(),
                Box::new(move |result| {
                    let _ = reply.send(result);
                }),
            )
            .unwrap();
        assert_eq!(result.recv_timeout(LONG), Ok(Ok(ScriptValue::Null)), "the host is made");
        let (kept, done) = mpsc::channel();
        thread
            .run_task(Box::new(move |slot| {
                *slot = Some(Box::new(()));
                let _ = kept.send(());
            }))
            .unwrap();
        done.recv_timeout(LONG).unwrap();

        std::thread::sleep(Duration::from_millis(200));
        let looked = looks.load(Ordering::SeqCst);
        assert!(looked < 10, "the timers were looked at {looked} times");
    }

    /// A thread with a page kept on it (an empty one) and a lender that lends nothing, after a
    /// parse with `limit` that runs nothing.
    async fn v8_page_thread(limit: Duration) -> ScriptThread {
        let thread = v8_thread();
        let parsed = thread
            .parse_on_thread(Box::new(|_| {}), limit, Arc::new(|_| {}))
            .unwrap();
        parsed.await;
        thread.run_task(Box::new(|slot| *slot = Some(Box::new(())))).unwrap();
        thread
    }

    #[tokio::test]
    async fn on_v8_a_timer_fires_on_its_own_when_it_is_due() {
        let thread = v8_page_thread(LONG).await;
        let run = |source: &str| thread.execute(source.to_owned(), ScriptOrigin::default(), LONG);

        let set = "globalThis.seen = []; setTimeout(() => seen.push('b'), 600); \
                   setTimeout(() => seen.push('a'), 300); queueMicrotask(() => seen.push('job')); 1";
        assert_eq!(run(set).await, Ok(ScriptValue::Number(1.0)));
        assert_eq!(run("seen.join()").await, Ok(ScriptValue::String("job".to_owned())));
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(run("seen.join()").await, Ok(ScriptValue::String("job,a,b".to_owned())));
    }

    #[tokio::test]
    async fn on_v8_a_timer_that_runs_away_is_ended_and_the_thread_goes_on() {
        let thread = v8_page_thread(Duration::from_millis(100)).await;
        let run = |source: &str| thread.execute(source.to_owned(), ScriptOrigin::default(), LONG);

        let runaway = "setTimeout(() => { for (;;) {} }, 0); setTimeout(() => globalThis.after = 1, 30); 1";
        assert_eq!(run(runaway).await, Ok(ScriptValue::Number(1.0)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let next = tokio::time::timeout(Duration::from_secs(10), run("typeof after"));
        assert!(next.await.is_ok(), "the runaway timer was ended");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(run("after").await, Ok(ScriptValue::Number(1.0)));
    }

    #[tokio::test]
    async fn a_parse_runs_its_scripts_on_its_own_thread_and_reports_the_failures() {
        let (thread, checkpoints) = stub_thread();
        let origin_cell = Arc::clone(&thread.shared.origin);
        let (source, failures) = document_scripts(thread, Duration::from_millis(50));
        let origin = ScriptOrigin {
            url: "https://example.test/page".to_owned(),
            line: 3,
            element: None,
        };

        let (results, parsed_on) = parse_with(&source, move |host| {
            let results = [
                host.execute("abc", &origin),
                // the promise jobs ran with the script; the parser's checkpoint adds nothing
                host.microtask_checkpoint().map(|()| ScriptValue::Undefined),
                // over the limit: terminated, and reported
                host.execute("spin", &origin),
                host.execute("ab", &origin),
            ];
            (results, std::thread::current().name().map(str::to_owned))
        })
        .await;

        assert_eq!(parsed_on.as_deref(), Some("gosub-script"));
        assert_eq!(results[0], Ok(ScriptValue::Number(3.0)));
        assert_eq!(results[1], Ok(ScriptValue::Undefined));
        assert_eq!(results[2].clone().map_err(|e| e.kind), Err(ScriptErrorKind::Terminated));
        assert_eq!(results[3], Ok(ScriptValue::Number(2.0)));
        assert_eq!(*origin_cell.lock(), "https://example.test/page");
        assert_eq!(checkpoints.load(Ordering::SeqCst), 2);
        assert_eq!(failures.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_parse_nobody_waits_for_still_has_its_runaway_script_ended() {
        let (thread, _) = stub_thread();
        let (source, _) = document_scripts(thread, Duration::from_millis(50));
        let (parsed, result) = oneshot::channel();

        let watch = source
            .parse_on_thread(Box::new(move |mut host| {
                let _ = parsed.send(host.execute("spin", &ScriptOrigin::default()));
            }))
            .unwrap();
        drop(watch);

        let spin = tokio::time::timeout(Duration::from_secs(5), result)
            .await
            .expect("the script was not ended")
            .unwrap();
        assert_eq!(spin.map_err(|e| e.kind), Err(ScriptErrorKind::Terminated));
    }

    #[tokio::test]
    async fn a_request_made_after_a_script_of_a_parse_returned_ends_its_promise_jobs() {
        let (thread, checkpoints) = stub_thread();
        let (source, failures) = document_scripts(thread, LONG);

        let late = parse_with(&source, |host| host.execute("abc late", &ScriptOrigin::default())).await;
        assert_eq!(late.map_err(|e| e.kind), Err(ScriptErrorKind::Terminated));
        assert_eq!(checkpoints.load(Ordering::SeqCst), 0);
        assert_eq!(failures.load(Ordering::SeqCst), 1);
    }

    /// The kind of each failure `on_error` got, with the number of checkpoints that had run
    /// when it came.
    type Reported = Arc<Mutex<Vec<(ScriptErrorKind, usize)>>>;

    /// A parse on a stub thread that keeps what its `on_error` gets.
    fn reported_parse() -> (DocumentScripts, Reported) {
        let (thread, checkpoints) = stub_thread();
        let reported = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&reported);
        let source = DocumentScripts {
            thread: Arc::new(thread),
            limit: LONG,
            on_error: Arc::new(move |e| kept.lock().push((e.kind, checkpoints.load(Ordering::SeqCst)))),
        };

        (source, reported)
    }

    #[tokio::test]
    async fn a_script_of_a_parse_that_threw_and_whose_promise_jobs_were_ended_reports_both() {
        let (source, reported) = reported_parse();

        let thrown = parse_with(&source, |host| host.execute("throw late", &ScriptOrigin::default())).await;
        // the answer is the ending, as for a script sent to the page
        assert_eq!(thrown.map_err(|e| e.kind), Err(ScriptErrorKind::Terminated));
        assert_eq!(
            *reported.lock(),
            [(ScriptErrorKind::Exception, 0), (ScriptErrorKind::Terminated, 0)]
        );
    }

    #[tokio::test]
    async fn a_script_of_a_parse_that_threw_is_reported_before_its_promise_jobs_run() {
        let (source, reported) = reported_parse();

        let thrown = parse_with(&source, |host| host.execute("throw", &ScriptOrigin::default())).await;
        assert_eq!(thrown.map_err(|e| e.kind), Err(ScriptErrorKind::Exception));
        // no checkpoint had run when it was reported; its jobs ran after and failed nothing
        assert_eq!(*reported.lock(), [(ScriptErrorKind::Exception, 0)]);
    }

    #[tokio::test]
    async fn the_time_limit_of_a_parse_counts_per_script() {
        let (thread, _) = stub_thread();
        let (source, failures) = document_scripts(thread, Duration::from_millis(300));

        // a parse that waits for a stylesheet longer than a script may run, then runs one
        // that keeps well within it
        let result = parse_with(&source, |host| {
            std::thread::sleep(Duration::from_millis(400));
            host.execute("sleep 50", &ScriptOrigin::default())
        })
        .await;

        assert_eq!(result, Ok(ScriptValue::Null));
        assert_eq!(failures.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn the_page_scripts_run_after_the_parse_on_the_same_host() {
        let (thread, _) = stub_thread();
        let (source, _) = document_scripts(thread, LONG);

        let parsed_on = parse_with(&source, |host| {
            host.execute("y", &ScriptOrigin::default()).unwrap();
            std::thread::current().id()
        })
        .await;
        let (reply, result) = oneshot::channel();
        source
            .thread
            .submit(
                "x".to_owned(),
                ScriptOrigin::default(),
                Box::new(move |_| {
                    let _ = reply.send(std::thread::current().id());
                }),
            )
            .unwrap();

        assert_eq!(result.await.unwrap(), parsed_on);
    }

    #[tokio::test]
    async fn a_parse_without_scripts_keeps_its_thread_and_makes_no_host() {
        let made = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&made);
        let thread = ScriptThread::new(
            Box::new(move || {
                *seen.lock() = Some(std::thread::current().id());
                Err(unavailable("unused"))
            }),
            lend_nothing(),
            Arc::default(),
        );
        let (source, _) = document_scripts(thread, LONG);

        let parsed_on = parse_with(&source, |_| std::thread::current().id()).await;
        assert!(made.lock().is_none(), "the parse made a host");
        // time enough for a thread that ends after its parse to have ended
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            matches!(&*source.thread.queue.lock(), Queue::Started(_)),
            "the thread let go"
        );
        // The first script after it makes the host, on the thread the parse ran on.
        let error = source
            .thread
            .execute("1".to_owned(), ScriptOrigin::default(), LONG)
            .await
            .unwrap_err();
        assert_eq!(error.message, "unused");
        assert_eq!(*made.lock(), Some(parsed_on), "the script ran on another thread");
    }

    /// The watch starts with the page's host: a page whose parse ran no script has no thread
    /// watching it until its first script. The watch holds the page weakly (the stub keeps a
    /// weak hold of its own).
    #[tokio::test]
    async fn a_page_is_watched_from_its_first_script() {
        let (thread, _) = stub_thread();
        let held = Arc::weak_count(&thread.shared);
        let (source, _) = document_scripts(thread, LONG);
        parse_with(&source, |_| {}).await;
        let shared = Arc::clone(&source.thread.shared);
        // time for a watch, if there were one, to take its hold
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(Arc::weak_count(&shared), held, "a page without scripts is watched");

        let ran = source
            .thread
            .execute("1".to_owned(), ScriptOrigin::default(), LONG)
            .await;
        assert!(ran.is_ok(), "{ran:?}");
        assert_eq!(Arc::weak_count(&shared), held + 1, "a page with scripts is not watched");
    }

    /// A parse that runs a script brings the watch with it.
    #[tokio::test]
    async fn a_page_whose_parse_runs_a_script_is_watched() {
        let (thread, _) = stub_thread();
        let held = Arc::weak_count(&thread.shared);
        let (source, _) = document_scripts(thread, LONG);
        let parsed = parse_with(&source, |host| host.execute("abc", &ScriptOrigin::default())).await;
        assert!(parsed.is_ok(), "{parsed:?}");
        assert_eq!(
            Arc::weak_count(&source.thread.shared),
            held + 1,
            "the parse's script is not watched"
        );
    }

    /// A thread kept after a parse that made no host ends when the page lets go of it.
    #[tokio::test]
    async fn a_thread_kept_after_a_parse_without_scripts_ends_with_its_page() {
        /// Dropped when the thread that holds it ends.
        struct Ends(std::sync::mpsc::Sender<()>);
        impl Drop for Ends {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        thread_local! {
            static ENDS: std::cell::RefCell<Option<Ends>> = const { std::cell::RefCell::new(None) };
        }

        let (thread, _) = stub_thread();
        let (source, _) = document_scripts(thread, LONG);
        let (ended, ends) = std::sync::mpsc::channel();
        parse_with(&source, move |_| {
            ENDS.with(|slot| *slot.borrow_mut() = Some(Ends(ended)))
        })
        .await;
        assert!(
            ends.recv_timeout(Duration::from_millis(100)).is_err(),
            "the thread ended with the page still there"
        );

        drop(source);
        ends.recv_timeout(Duration::from_secs(5))
            .expect("the thread outlived its page");
    }

    #[test]
    fn a_parse_has_its_runaway_script_ended_without_a_runtime() {
        let (thread, _) = stub_thread();
        let (source, _) = document_scripts(thread, Duration::from_millis(50));
        let (parsed, result) = mpsc::channel();

        let watch = source
            .parse_on_thread(Box::new(move |mut host| {
                let _ = parsed.send(host.execute("spin", &ScriptOrigin::default()));
            }))
            .unwrap();
        drop(watch);

        let spin = result
            .recv_timeout(Duration::from_secs(5))
            .expect("the script was not ended");
        assert_eq!(spin.map_err(|e| e.kind), Err(ScriptErrorKind::Terminated));
    }

    #[test]
    fn a_script_over_its_limit_is_asked_again_no_later_than_the_limit() {
        let (thread, _) = stub_thread();
        let shared = &thread.shared;
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let _ = shared.terminator.set(ScriptTerminator::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        let started = |ago: Duration| {
            *shared.running.lock() = Some(Running {
                id: 1,
                since: std::time::Instant::now() - ago,
                by_parse: true,
                by_task: false,
            });
        };
        let parse = |running: &Running| running.by_parse;

        // within the limit: looked at again when it is up, not stopped
        started(Duration::from_millis(100));
        let wait = shared.check(parse, Duration::from_secs(10));
        assert!(
            wait <= Duration::from_millis(9900) && wait > Duration::from_secs(9),
            "{wait:?}"
        );
        assert_eq!(asked.load(Ordering::SeqCst), 0);

        // over it: stopped, and asked again after the retry interval
        started(Duration::from_secs(2));
        assert_eq!(shared.check(parse, Duration::from_secs(1)), TERMINATE_RETRY);
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        // a limit below that interval: the next script of a parse, starting right after
        // this one, is looked at within its own limit
        let short = TERMINATE_RETRY / 5;
        assert_eq!(shared.check(parse, short), short);
        assert_eq!(asked.load(Ordering::SeqCst), 2);

        // not the watched script, or none running: its time has not started
        assert_eq!(shared.check(|running| running.id == 2, short), short);
        *shared.running.lock() = None;
        assert_eq!(shared.check(parse, Duration::from_secs(1)), Duration::from_secs(1));
        assert_eq!(asked.load(Ordering::SeqCst), 2);

        // a limit of 0: stopped at once, and still looked at no more often than `MIN_WAIT`
        assert_eq!(shared.check(parse, Duration::ZERO), MIN_WAIT);
        started(Duration::ZERO);
        assert_eq!(shared.check(parse, Duration::ZERO), MIN_WAIT);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
    }

    /// CPU time, user and system, that the thread whose `/proc` directory is `task` has used
    /// so far. None once the thread has ended.
    #[cfg(target_os = "linux")]
    fn cpu_of(task: &std::path::Path) -> Option<Duration> {
        let stat = std::fs::read_to_string(task.join("stat")).ok()?;
        // utime and stime are fields 14 and 15; the name before them may hold spaces
        let fields: Vec<&str> = stat[stat.rfind(')')? + 2..].split(' ').collect();
        let ticks: u64 = fields[11].parse::<u64>().ok()? + fields[12].parse::<u64>().ok()?;
        // in USER_HZ, which is 100 on Linux whatever the kernel's own tick rate
        Some(Duration::from_millis(ticks * 10))
    }

    /// The same for the threads of this process named `name`, by thread id.
    #[cfg(target_os = "linux")]
    fn cpu_by_thread(name: &str) -> std::collections::HashMap<std::ffi::OsString, Duration> {
        let mut cpu = std::collections::HashMap::new();
        for task in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
            let path = task.path();
            // the kernel keeps 15 bytes of a thread's name
            let named = std::fs::read_to_string(path.join("comm"))
                .is_ok_and(|comm| comm.trim_end() == &name[..name.len().min(15)]);
            if let Some(used) = cpu_of(&path).filter(|_| named) {
                cpu.insert(task.file_name(), used);
            }
        }

        cpu
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_watch_of_a_parse_with_a_limit_of_0_sleeps_between_looks() {
        let (thread, _) = stub_thread();
        let (source, _) = document_scripts(thread, Duration::ZERO);

        // A parse that ran a script, which starts the watch, and then runs none for a while,
        // as one waiting for a stylesheet. Measured from inside it. Other tests' watches may
        // count too, which only makes this stricter.
        let (used, took) = parse_with(&source, |host| {
            assert!(host.execute("abc", &ScriptOrigin::default()).is_ok());
            std::thread::sleep(Duration::from_millis(100));
            let before = cpu_by_thread("gosub-script-watch");
            let since = std::time::Instant::now();
            std::thread::sleep(Duration::from_millis(1500));
            let after = cpu_by_thread("gosub-script-watch");
            let used: Duration = after
                .iter()
                .map(|(id, cpu)| cpu.saturating_sub(before.get(id).copied().unwrap_or_default()))
                .sum();
            (used, since.elapsed())
        })
        .await;

        assert!(used < took / 4, "the watch used {used:?} of CPU in {took:?}");
    }

    #[test]
    fn no_thread_starts_before_the_first_script() {
        let made = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&made);
        let thread = ScriptThread::new(
            Box::new(move || {
                seen.store(true, Ordering::SeqCst);
                Err(unavailable("unused"))
            }),
            lend_nothing(),
            Arc::default(),
        );

        assert!(matches!(&*thread.queue.lock(), Queue::Idle(_)));
        let (reply, result) = mpsc::channel();
        thread
            .submit(
                "1".to_owned(),
                ScriptOrigin::default(),
                Box::new(move |result| {
                    let _ = reply.send(result);
                }),
            )
            .unwrap();
        let _ = result.recv();
        assert!(made.load(Ordering::SeqCst));
    }

    /// Answers every script; says when it is dropped.
    struct DropHost(Arc<AtomicBool>);

    impl ScriptHost for DropHost {
        fn execute_with(&mut self, _source: &str, _origin: &ScriptOrigin, _lent: Lent<'_>) -> ScriptResult {
            Ok(ScriptValue::Null)
        }
        fn microtask_checkpoint_with(&mut self, _lent: Lent<'_>) -> Result<(), ScriptError> {
            Ok(())
        }
        fn terminator(&self) -> ScriptTerminator {
            ScriptTerminator::noop()
        }
    }

    impl Drop for DropHost {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn drop_host_thread() -> (ScriptThread, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&dropped);
        let thread = ScriptThread::new(
            Box::new(move || Ok(Box::new(DropHost(flag)) as Box<dyn ScriptHost>)),
            lend_nothing(),
            Arc::default(),
        );

        (thread, dropped)
    }

    fn assert_goes(dropped: &AtomicBool) {
        let since = std::time::Instant::now();
        while !dropped.load(Ordering::SeqCst) {
            assert!(since.elapsed() < Duration::from_secs(5), "the host outlived its page");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[tokio::test]
    async fn the_thread_and_its_host_go_with_the_page_after_a_script() {
        let (thread, dropped) = drop_host_thread();

        thread
            .execute("1".to_owned(), ScriptOrigin::default(), LONG)
            .await
            .unwrap();
        assert!(!dropped.load(Ordering::SeqCst));
        drop(thread);
        assert_goes(&dropped);
    }

    #[tokio::test]
    async fn the_thread_and_its_host_go_with_the_page_after_a_parse_that_ran_a_script() {
        let (thread, dropped) = drop_host_thread();
        let (source, _) = document_scripts(thread, LONG);

        parse_with(&source, |host| host.execute("1", &ScriptOrigin::default()))
            .await
            .unwrap();
        assert!(!dropped.load(Ordering::SeqCst));
        drop(source);
        assert_goes(&dropped);
    }

    #[test]
    fn a_task_runs_in_turn_with_the_scripts() {
        let (thread, _) = stub_thread();
        let (order, received) = mpsc::channel();

        for n in 0..3usize {
            let scripts = order.clone();
            thread
                .submit(
                    "x".repeat(n),
                    ScriptOrigin::default(),
                    Box::new(move |result| {
                        let _ = scripts.send(format!("script {result:?}"));
                    }),
                )
                .unwrap();
            let tasks = order.clone();
            thread
                .run_task(Box::new(move |_| {
                    let _ = tasks.send(format!("task {n}"));
                }))
                .unwrap();
        }

        drop(order);
        let seen: Vec<String> = received.iter().collect();
        assert_eq!(
            seen,
            [
                "script Ok(Number(0.0))",
                "task 0",
                "script Ok(Number(1.0))",
                "task 1",
                "script Ok(Number(2.0))",
                "task 2"
            ]
        );
    }

    #[test]
    fn the_slot_is_kept_from_one_task_to_the_next() {
        let (thread, _) = stub_thread();
        let (answer, received) = mpsc::channel();

        thread
            .run_task(Box::new(|slot| *slot = Some(Box::new(Rc::new(41u32)))))
            .unwrap();
        thread
            .run_task(Box::new(move |slot| {
                let kept = slot.as_ref().and_then(|kept| kept.downcast_ref::<Rc<u32>>());
                let _ = answer.send(kept.map(|n| **n + 1));
            }))
            .unwrap();

        assert_eq!(received.recv_timeout(LONG), Ok(Some(42)));
    }

    #[test]
    fn the_slot_goes_with_the_page_on_its_thread() {
        struct Kept(Arc<AtomicBool>, mpsc::Sender<Option<String>>);

        impl Drop for Kept {
            fn drop(&mut self) {
                let _ = self.1.send(std::thread::current().name().map(str::to_owned));
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let (thread, _) = stub_thread();
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&dropped);
        let (dropped_on, thread_name) = mpsc::channel();
        thread
            .run_task(Box::new(move |slot| *slot = Some(Box::new(Kept(flag, dropped_on)))))
            .unwrap();
        drop(thread);
        assert_goes(&dropped);
        assert_eq!(thread_name.recv_timeout(LONG), Ok(Some("gosub-script".to_owned())));
    }

    #[test]
    fn a_task_runs_after_the_parse_queued_before_it() {
        let (thread, _) = stub_thread();
        let (order, received) = mpsc::channel();

        let parsed = order.clone();
        let _watch = thread
            .parse_on_thread(
                Box::new(move |_| {
                    std::thread::sleep(Duration::from_millis(50));
                    let _ = parsed.send("parse");
                }),
                LONG,
                Arc::new(|_| {}),
            )
            .unwrap();
        let task = order.clone();
        thread
            .run_task(Box::new(move |_| {
                let _ = task.send("task");
            }))
            .unwrap();

        drop(order);
        let seen: Vec<&str> = received.iter().collect();
        assert_eq!(seen, ["parse", "task"]);
    }

    #[test]
    fn a_task_makes_no_host() {
        let made = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&made);
        let thread = ScriptThread::new(
            Box::new(move || {
                flag.store(true, Ordering::SeqCst);
                Err(unavailable("not asked for"))
            }),
            lend_nothing(),
            Arc::default(),
        );
        let (ran, done) = mpsc::channel();

        thread
            .run_task(Box::new(move |_| {
                let _ = ran.send(());
            }))
            .unwrap();

        assert_eq!(done.recv_timeout(LONG), Ok(()));
        assert!(!made.load(Ordering::SeqCst));
    }

    /// [`v8_thread`] whose host takes `Doc`s lent, and lends a script what it finds in the slot:
    /// a `Doc` there, or nothing, without calling the runner when it holds a `String`.
    fn lending_v8_thread() -> ScriptThread {
        use crate::host::tests::lent::{lending, to_change, Doc};

        ScriptThread::new(
            Box::new(|| {
                let limits = crate::ScriptLimits {
                    heap_bytes: 32 * 1024 * 1024,
                    single_threaded: false,
                };
                crate::JsHost::<gosub_js_v8::V8>::new(limits, Arc::new(|_, _| {}))
                    .map(|host| Box::new(host.lends(lending())) as Box<dyn ScriptHost>)
            }),
            Box::new(|slot, run| {
                let Some(kept) = slot.as_mut() else {
                    return run(Lent::default());
                };
                if let Some(doc) = kept.downcast_mut::<Doc>() {
                    run(to_change(doc));
                }
            }),
            Arc::default(),
        )
    }

    #[tokio::test]
    async fn a_script_sent_to_the_thread_runs_on_what_the_lender_finds_in_the_slot() {
        use crate::host::tests::lent::parse;

        let thread = lending_v8_thread();
        let run = |source: &str| thread.execute(source.to_owned(), ScriptOrigin::default(), LONG);

        assert_eq!(
            run("typeof document").await,
            Ok(ScriptValue::String("undefined".to_owned()))
        );
        thread
            .run_task(Box::new(|slot| *slot = Some(Box::new(parse("<p id=a>one</p>")))))
            .unwrap();
        assert_eq!(
            run("document.getElementById('a').textContent").await,
            Ok(ScriptValue::String("one".to_owned()))
        );

        // a lender that does not call the runner leaves the script unrun
        thread
            .run_task(Box::new(|slot| *slot = Some(Box::new(String::new()))))
            .unwrap();
        let error = run("1").await.unwrap_err();
        assert_eq!(error.kind, ScriptErrorKind::Unavailable);
    }
}
