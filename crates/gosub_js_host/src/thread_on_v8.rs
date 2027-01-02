//! [`ScriptThread`] with the engine's host on V8: what the stub hosts of `gosub_script_thread`
//! cannot show (promise jobs, the heap limit, timers a real realm sets, a lent document).

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gosub_interface::script::{Lent, ScriptError, ScriptErrorKind, ScriptHost, ScriptOrigin, ScriptValue};
use gosub_script_thread::{DocumentParse, ErrorSink, Lender, ScriptThread};
use tokio::sync::oneshot;

const LONG: Duration = Duration::from_secs(30);

/// A lender for a thread with no page: each script and timer is lent nothing.
fn lend_nothing() -> Lender {
    Box::new(|_, run| run(Lent::default()))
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
