//! Running scripts for a tab's page.
//!
//! A page's [`ScriptHost`] lives on a thread of its own, which also parses the page's
//! document: a script engine ties its global scope to the thread that made it, and the
//! scripts of a parse run there with no thread between them and the parser. A script runs
//! for as long as it likes, which a tab worker cannot afford to wait for. The worker hands
//! over source text and gets the result back as data; a script that runs past its time
//! limit is terminated from here.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::future::BoxFuture;

use gosub_interface::script::{
    ConsoleLevel, ScriptError, ScriptErrorKind, ScriptHost, ScriptOrigin, ScriptTerminator, ScriptValue,
};
use parking_lot::Mutex;
use tokio::sync::oneshot;

use crate::html::DocumentParse;

#[cfg(feature = "js")]
mod console;
#[cfg(all(test, feature = "js"))]
pub(crate) mod test_gate;
#[cfg(feature = "js")]
mod v8;

/// Where a page's console output goes. Called on the script thread.
pub(crate) type ConsoleSink = Arc<dyn Fn(ConsoleLevel, String) + Send + Sync>;

/// How often a script that is over its time limit is told to stop, until it has.
const TERMINATE_RETRY: Duration = Duration::from_millis(50);
/// The shortest wait between two looks at the running script. A limit of 0 ends a script at
/// the first look; it does not make the watch look without ever sleeping.
const MIN_WAIT: Duration = Duration::from_millis(10);

type ScriptResult = Result<ScriptValue, ScriptError>;
type HostFactory = Box<dyn FnOnce() -> Result<Box<dyn ScriptHost>, ScriptError> + Send>;
/// Where the scripts of a parse that fail are reported.
pub(crate) type ErrorSink = Arc<dyn Fn(&ScriptError) + Send + Sync>;

/// Limits for the host of one page.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ScriptLimits {
    /// Heap size in bytes at which a script is ended.
    #[cfg_attr(not(feature = "js"), allow(dead_code))] // read by the host only
    pub heap_bytes: usize,
    /// The engine starts no thread of its own. For a renderer process, which may not
    /// start any. Decided by the first host of the process.
    #[cfg_attr(not(feature = "js"), allow(dead_code))]
    pub single_threaded: bool,
}

/// The engine's script host, or why there is none.
#[cfg(feature = "js")]
pub(crate) fn page_host(limits: ScriptLimits, console: ConsoleSink) -> Result<Box<dyn ScriptHost>, ScriptError> {
    Ok(Box::new(v8::V8ScriptHost::new(limits, console)?))
}

#[cfg(not(feature = "js"))]
pub(crate) fn page_host(_limits: ScriptLimits, _console: ConsoleSink) -> Result<Box<dyn ScriptHost>, ScriptError> {
    Err(unavailable("this build has no JavaScript engine (cargo feature `js`)"))
}

pub(crate) fn unavailable(why: &str) -> ScriptError {
    ScriptError::new(ScriptErrorKind::Unavailable, why)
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
    finished: mpsc::Sender<()>,
}

enum Work {
    Script(Job),
    Parse(ParseJob),
}

/// The script the thread is running.
#[derive(Clone, Copy)]
struct Running {
    id: u64,
    since: std::time::Instant,
    /// Run by a parse, whose watch ends it (see [`Shared::watch_parse`]).
    by_parse: bool,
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
    /// Makes the host, on the thread, for the first script. Taken then.
    make: Mutex<Option<HostFactory>>,
    /// Work sent to the thread and not yet taken up by it. Counted up, and the work sent,
    /// with the queue held, as is the check that lets the thread go; the thread counts it
    /// down without the lock as it takes work up.
    pending: std::sync::atomic::AtomicUsize,
}

impl Shared {
    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Ends each script of a parse that is still running `limit` after it started, until
    /// `done` says the parse has returned.
    fn watch_parse(&self, limit: Duration, done: &mpsc::Receiver<()>) {
        let mut wait = limit;
        while let Err(mpsc::RecvTimeoutError::Timeout) = done.recv_timeout(wait) {
            wait = self.check(|running| running.by_parse, limit);
        }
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
                    // Asked again until the script has ended: a request can arrive just before
                    // the script starts, where the host drops it. No later than `limit`, as
                    // the next script of a parse may start right after this one.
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
    /// No thread: nothing queued yet, or the thread let go after a parse that ran no script.
    Idle,
    Started(mpsc::Sender<Work>),
}

/// The script thread of one page: it parses the page's document and runs its scripts. It
/// starts with the parse or the first script, and makes the host for the first script. A
/// parse that ran no script lets it go again. Dropping this ends the thread once the work it
/// is doing returns.
pub(crate) struct ScriptThread {
    queue: Arc<Mutex<Queue>>,
    shared: Arc<Shared>,
}

impl ScriptThread {
    /// `make` runs on the script thread. If it fails, every script fails with its error.
    /// `origin` is kept at the URL of the script that is running.
    pub(crate) fn new(make: HostFactory, origin: Arc<Mutex<String>>) -> Self {
        Self {
            queue: Arc::new(Mutex::new(Queue::Idle)),
            shared: Arc::new(Shared {
                running: Mutex::new(None),
                terminator: std::sync::OnceLock::new(),
                origin,
                next_id: std::sync::atomic::AtomicU64::new(1),
                make: Mutex::new(Some(make)),
                pending: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    /// Queues a script and returns its id. Scripts run in the order they are queued, and
    /// `reply` gets each result on the script thread, so in that order too.
    pub(crate) fn submit(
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

    /// Queues the parse of the page's document: `parse` runs on the script thread with the
    /// page's host, and `on_error` gets the scripts that fail. `finished` is dropped when
    /// `parse` has returned.
    fn submit_parse(
        &self,
        parse: DocumentParse,
        on_error: ErrorSink,
        finished: mpsc::Sender<()>,
    ) -> Result<(), ScriptError> {
        self.queue(Work::Parse(ParseJob {
            parse,
            on_error,
            finished,
        }))
    }

    fn queue(&self, work: Work) -> Result<(), ScriptError> {
        let mut queue = self.queue.lock();
        if let Queue::Idle = &*queue {
            let (jobs, incoming) = mpsc::channel::<Work>();
            let shared = Arc::clone(&self.shared);
            // weak: the queue holds the sender, and a thread that kept it would never see
            // its page go
            let retire = Arc::downgrade(&self.queue);
            std::thread::Builder::new()
                .name("gosub-script".to_owned())
                .spawn(move || run_jobs(&incoming, &shared, &retire))
                .map_err(|e| unavailable(&format!("no script thread: {e}")))?;
            *queue = Queue::Started(jobs);
        }

        // counted before it is sent, so that the thread never counts it down first
        self.shared.pending.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match &*queue {
            Queue::Started(jobs) if jobs.send(work).is_ok() => Ok(()),
            _ => {
                self.shared.pending.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                Err(unavailable("the script thread is gone"))
            }
        }
    }

    /// Ends script `id` if it is still running `limit` after it started. Returns when
    /// `done` does, which is for the script's `reply` to arrange.
    pub(crate) async fn watch(&self, id: u64, limit: Duration, mut done: oneshot::Receiver<()>) {
        let mut wait = limit;
        while tokio::time::timeout(wait, &mut done).await.is_err() {
            wait = self.shared.check(|running| running.id == id, limit);
        }
    }

    /// Runs `source`, then the promise jobs it queued. A script still running `limit`
    /// after it started is terminated.
    #[cfg(test)]
    pub(crate) async fn execute(&self, source: String, origin: ScriptOrigin, limit: Duration) -> ScriptResult {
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

/// The page's host, made for the first script.
struct Host {
    made: Option<Result<Box<dyn ScriptHost>, ScriptError>>,
}

impl Host {
    fn get(&mut self, shared: &Shared) -> &mut Result<Box<dyn ScriptHost>, ScriptError> {
        self.made.get_or_insert_with(|| {
            let make = shared.make.lock().take();
            let host = make.map_or_else(|| Err(unavailable("the script thread did not start")), |make| make());
            if let Ok(host) = &host {
                let _ = shared.terminator.set(host.terminator());
            }
            host
        })
    }
}

fn run_jobs(incoming: &mpsc::Receiver<Work>, shared: &Arc<Shared>, queue: &Weak<Mutex<Queue>>) {
    let host = Rc::new(RefCell::new(Host { made: None }));

    for work in incoming {
        shared.pending.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        match work {
            Work::Script(job) => {
                let result = run_script(&host, shared, job.id, false, &job.source, &job.origin);
                (job.reply)(result);
            }
            Work::Parse(job) => {
                (job.parse)(Box::new(ParseHost {
                    host: Rc::clone(&host),
                    shared: Arc::clone(shared),
                    on_error: job.on_error,
                }));
                drop(job.finished);
                // A page without scripts keeps no thread; one starts again for its first.
                if host.borrow().made.is_none() {
                    // gone with the page: the sender went with it, and the loop ends
                    let Some(queue) = queue.upgrade() else {
                        continue;
                    };
                    let mut queue = queue.lock();
                    if shared.pending.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                        *queue = Queue::Idle;
                        return;
                    }
                }
            }
        }
    }
}

/// Runs one script on the script thread, marked as running while it does.
fn run_script(
    host: &RefCell<Host>,
    shared: &Shared,
    id: u64,
    by_parse: bool,
    source: &str,
    origin: &ScriptOrigin,
) -> ScriptResult {
    let mut host = host.borrow_mut();
    let host = host.get(shared);
    shared.origin.lock().clone_from(&origin.url);
    *shared.running.lock() = Some(Running {
        id,
        since: std::time::Instant::now(),
        by_parse,
    });
    let result = match host {
        Ok(host) => run(host.as_mut(), source, origin),
        Err(e) => Err(e.clone()),
    };
    *shared.running.lock() = None;

    result
}

fn run(host: &mut dyn ScriptHost, source: &str, origin: &ScriptOrigin) -> ScriptResult {
    // A request to stop that came too late for the previous script is not for this one.
    // One that is still meant is made again (`TERMINATE_RETRY`).
    host.forget_termination();
    let result = host.execute(source, origin);
    // A script that threw still has the promise jobs it queued run now, before the next
    // script. One that was ended does not: there is no telling what its jobs would do.
    if matches!(&result, Err(e) if e.kind != ScriptErrorKind::Exception) {
        return result;
    }
    host.forget_termination();
    let jobs = host.microtask_checkpoint();

    let value = result?;
    jobs?;
    Ok(value)
}

/// The page's host as the parser holds it, on the script thread: each script runs there and
/// then, with no thread between the parse and the host.
struct ParseHost {
    host: Rc<RefCell<Host>>,
    shared: Arc<Shared>,
    on_error: ErrorSink,
}

impl ScriptHost for ParseHost {
    fn execute(&mut self, source: &str, origin: &ScriptOrigin) -> ScriptResult {
        let id = self.shared.next_id();
        let result = run_script(&self.host, &self.shared, id, true, source, origin);
        if let Err(e) = &result {
            (self.on_error)(e);
        }

        result
    }

    /// Nothing to do: a script's promise jobs run right after it.
    fn microtask_checkpoint(&mut self) -> Result<(), ScriptError> {
        Ok(())
    }

    /// The parse's watch ends a script that runs past the limit; nothing else stops one.
    fn terminator(&self) -> ScriptTerminator {
        ScriptTerminator::noop()
    }
}

/// A page's script thread as the parse of its document sees it: the parse runs there.
/// `on_error` gets the scripts that fail.
#[derive(Clone)]
pub(crate) struct DocumentScripts {
    pub thread: Arc<ScriptThread>,
    /// How long one script may run.
    pub limit: Duration,
    pub on_error: ErrorSink,
}

impl std::fmt::Debug for DocumentScripts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocumentScripts").field("limit", &self.limit).finish()
    }
}

impl crate::html::ScriptHostSource for DocumentScripts {
    fn parse_on_thread(&self, parse: DocumentParse) -> Result<BoxFuture<'static, ()>, ScriptError> {
        // The watch is a thread of its own, as the parse is: it ends a runaway script of the
        // parse whether or not anyone still waits for it, runtime or not.
        let (finished, done) = mpsc::channel();
        let (watched, ended) = oneshot::channel();
        let shared = Arc::clone(&self.thread.shared);
        let limit = self.limit;
        std::thread::Builder::new()
            .name("gosub-script-watch".to_owned())
            .spawn(move || {
                shared.watch_parse(limit, &done);
                let _ = watched.send(());
            })
            .map_err(|e| unavailable(&format!("no script watch: {e}")))?;
        // not queued: `finished` goes, and with it the watch
        self.thread.submit_parse(parse, Arc::clone(&self.on_error), finished)?;

        Ok(Box::pin(async move {
            let _ = ended.await;
        }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Spins until terminated or sleeps, for sources that say so; else answers with the
    /// source length. A sleep that was asked to end says so when it wakes.
    struct StubHost {
        stop: Arc<AtomicBool>,
        checkpoints: Arc<AtomicUsize>,
    }

    impl ScriptHost for StubHost {
        fn execute(&mut self, source: &str, _origin: &ScriptOrigin) -> ScriptResult {
            // like the real host: a request from before this script is not for it
            self.stop.store(false, Ordering::SeqCst);
            if source == "throw" {
                return Err(ScriptError::new(ScriptErrorKind::Exception, "thrown"));
            }
            if let Some(ms) = source.strip_prefix("sleep ") {
                std::thread::sleep(Duration::from_millis(ms.parse().unwrap()));
                if self.stop.load(Ordering::SeqCst) {
                    return Err(ScriptError::new(ScriptErrorKind::Terminated, "terminated"));
                }
                return Ok(ScriptValue::Null);
            }
            if source == "spin" {
                while !self.stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                return Err(ScriptError::new(ScriptErrorKind::Terminated, "terminated"));
            }
            Ok(ScriptValue::Number(source.len() as f64))
        }

        fn microtask_checkpoint(&mut self) -> Result<(), ScriptError> {
            self.checkpoints.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn terminator(&self) -> ScriptTerminator {
            let stop = Arc::clone(&self.stop);
            ScriptTerminator::new(move || stop.store(true, Ordering::SeqCst))
        }
    }

    fn stub_thread() -> (ScriptThread, Arc<AtomicUsize>) {
        let checkpoints = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&checkpoints);
        let thread = ScriptThread::new(
            Box::new(move || {
                Ok(Box::new(StubHost {
                    stop: Arc::new(AtomicBool::new(false)),
                    checkpoints: counted,
                }) as Box<dyn ScriptHost>)
            }),
            Arc::default(),
        );

        (thread, checkpoints)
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

        let order: Vec<ScriptResult> = received.iter().take(50).collect();
        let expected: Vec<ScriptResult> = (0..50).map(|n| Ok(ScriptValue::Number(f64::from(n)))).collect();
        assert_eq!(order, expected);
    }

    #[tokio::test]
    async fn without_a_host_every_script_fails_with_the_reason() {
        let thread = ScriptThread::new(Box::new(|| Err(unavailable("no engine"))), Arc::default());

        for _ in 0..2 {
            let error = thread
                .execute("1".to_owned(), ScriptOrigin::default(), LONG)
                .await
                .unwrap_err();
            assert_eq!(error.kind, ScriptErrorKind::Unavailable);
            assert_eq!(error.message, "no engine");
        }
    }

    /// Runs `parse` the way the parse of a document is run, and returns what it returned.
    async fn parse_with<T: Send + 'static>(
        source: &DocumentScripts,
        parse: impl FnOnce(&mut dyn ScriptHost) -> T + Send + 'static,
    ) -> T {
        let (parsed, result) = oneshot::channel();
        let watch = crate::html::ScriptHostSource::parse_on_thread(
            source,
            Box::new(move |mut host| {
                let _ = parsed.send(parse(host.as_mut()));
            }),
        )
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

    #[tokio::test]
    async fn a_parse_runs_its_scripts_on_its_own_thread_and_reports_the_failures() {
        let (thread, checkpoints) = stub_thread();
        let origin_cell = Arc::clone(&thread.shared.origin);
        let (source, failures) = document_scripts(thread, Duration::from_millis(50));
        let origin = ScriptOrigin {
            url: "https://example.test/page".to_owned(),
            line: 3,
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

        let watch = crate::html::ScriptHostSource::parse_on_thread(
            &source,
            Box::new(move |mut host| {
                let _ = parsed.send(host.execute("spin", &ScriptOrigin::default()));
            }),
        )
        .unwrap();
        drop(watch);

        let spin = tokio::time::timeout(Duration::from_secs(5), result)
            .await
            .expect("the script was not ended")
            .unwrap();
        assert_eq!(spin.map_err(|e| e.kind), Err(ScriptErrorKind::Terminated));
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
    async fn a_parse_without_scripts_makes_no_host() {
        let made = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&made);
        let thread = ScriptThread::new(
            Box::new(move || {
                seen.store(true, Ordering::SeqCst);
                Err(unavailable("unused"))
            }),
            Arc::default(),
        );
        let (source, _) = document_scripts(thread, LONG);

        parse_with(&source, |_| ()).await;
        assert!(!made.load(Ordering::SeqCst));
        // and keeps no thread: one starts again for the first script, which gets the host
        let let_go = std::time::Instant::now();
        while !matches!(&*source.thread.queue.lock(), Queue::Idle) {
            assert!(let_go.elapsed() < Duration::from_secs(5), "the thread stayed");
            std::thread::sleep(Duration::from_millis(5));
        }
        let error = source
            .thread
            .execute("1".to_owned(), ScriptOrigin::default(), LONG)
            .await
            .unwrap_err();
        assert_eq!(error.message, "unused");
        assert!(made.load(Ordering::SeqCst));
    }

    #[test]
    fn a_parse_has_its_runaway_script_ended_without_a_runtime() {
        let (thread, _) = stub_thread();
        let (source, _) = document_scripts(thread, Duration::from_millis(50));
        let (parsed, result) = mpsc::channel();

        let watch = crate::html::ScriptHostSource::parse_on_thread(
            &source,
            Box::new(move |mut host| {
                let _ = parsed.send(host.execute("spin", &ScriptOrigin::default()));
            }),
        )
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

        // A parse that runs no script for a while, as one waiting for a stylesheet. Measured
        // from inside it, when the watch has started. Other tests' watches may count too,
        // which only makes this stricter.
        let (used, took) = parse_with(&source, |_| {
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
            Arc::default(),
        );

        assert!(matches!(&*thread.queue.lock(), Queue::Idle));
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
        fn execute(&mut self, _source: &str, _origin: &ScriptOrigin) -> ScriptResult {
            Ok(ScriptValue::Null)
        }
        fn microtask_checkpoint(&mut self) -> Result<(), ScriptError> {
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

    #[cfg(not(feature = "js"))]
    #[test]
    fn a_build_without_js_has_no_host() {
        let error = page_host(
            ScriptLimits {
                heap_bytes: 1 << 20,
                single_threaded: false,
            },
            Arc::new(|_, _| {}),
        )
        .err()
        .unwrap();
        assert_eq!(error.kind, ScriptErrorKind::Unavailable);
    }
}
