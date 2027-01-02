//! The document half on the document's own thread: the script thread its scripts run on
//! (`ScriptThread::run_task`). The tab half sends it commands, each numbered (its `seq`),
//! and gets each answer back on a channel, with what the document half says of itself after
//! it ([`PageFacts`]), the frame of a render it made and the number of the last post it took
//! (`acked`).

use super::document::{DocumentState, Frame, PageFacts};
use super::page_command::{PageCommand, PageLocal};
use super::page_update::PageUpdate;
use crate::engine::script::{Lender, ScriptThread, Scripts};
use crate::html::RenderConfiguration;
use gosub_interface::script::{Lent, ScriptError};
use std::any::Any;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Numbers each set-up, so a task runs only on the document half its handle set up.
static SETUPS: AtomicU64 = AtomicU64::new(0);

/// The answer to one posted task, or news nothing posted asked for: a script the thread ran on
/// its own (a timer) changed the document.
pub(super) struct PageReply {
    /// The number of the last post the document half took: the one this answers, or for news
    /// the one it comes after.
    pub acked: u64,
    pub facts: PageFacts,
    /// A render the task made: its scene epoch and the frame it left.
    pub frame: Option<(u64, Option<Frame>)>,
    /// What the task answered, for the tab half to apply.
    pub update: PageUpdate,
}

/// What the script thread keeps of the page between tasks.
struct Resident<C: RenderConfiguration> {
    /// The set-up that put the page there.
    setup: u64,
    page: DocumentState<C>,
    /// The scene epoch of the last frame sent back.
    sent_epoch: u64,
    /// The number of the last post it took.
    acked: u64,
    replies: mpsc::UnboundedSender<PageReply>,
}

/// What a thread that holds a document half of `C` lends a script it runs on its own
/// (a timer, a script queued before there was a page): the document half it holds, whichever
/// set-up put it there, or nothing before one is there. What the script changed goes to the tab
/// half as news. A thread that holds something else is a bug: the script is not run, and fails.
pub(crate) fn lender<C: RenderConfiguration>() -> Lender {
    Box::new(|slot, run| match slot.as_mut() {
        None => run(Lent::default()),
        Some(kept) => match kept.downcast_mut::<Resident<C>>() {
            Some(resident) => {
                if resident.page.lend_to_scripts(run) {
                    let _ = resident.replies.send(PageReply {
                        acked: resident.acked,
                        facts: resident.page.facts(),
                        frame: None,
                        update: PageUpdate::Nothing,
                    });
                }
            }
            None => log::error!(
                "the script thread holds something that is not a document half of {}: its script is not run",
                std::any::type_name::<C>()
            ),
        },
    })
}

/// The document half the set-up numbered `setup` put in the thread's slot, if that is what the
/// slot holds.
fn resident<C: RenderConfiguration>(slot: &mut Option<Box<dyn Any>>, setup: u64) -> Option<&mut Resident<C>> {
    slot.as_mut()
        .and_then(|kept| kept.downcast_mut::<Resident<C>>())
        .filter(|resident| resident.setup == setup)
}

/// The tab half's end of a document half that lives on its script thread.
pub(super) struct PageThread<C: RenderConfiguration> {
    thread: Arc<ScriptThread>,
    /// This handle's set-up: its tasks run only on the document half it put there.
    setup: u64,
    replies: mpsc::UnboundedReceiver<PageReply>,
    /// The number of the last post.
    sent: u64,
    /// The `acked` of the last reply received: the last post answered.
    answered: u64,
    /// Answered and not handed out yet: what a `settle` that was dropped had taken.
    taken: Vec<PageReply>,
    /// What a task that panicked there said: the thread ended with it.
    panicked: Arc<parking_lot::Mutex<Option<String>>>,
    /// The thread is known to be gone: it refused a post, or its channel closed.
    ended: bool,
    /// The type of the document half its tasks are run on.
    page: PhantomData<fn(&mut DocumentState<C>)>,
}

/// The replies taken; `Err` with them, and why, when the thread is gone and nothing more will
/// come.
pub(super) type Replies = Result<Vec<PageReply>, (Vec<PageReply>, String)>;

impl<C: RenderConfiguration> PageThread<C> {
    /// Set the document half up on `thread`, from `make`, run there after the work queued
    /// before it. It stays there until the thread ends, and goes before the thread's script
    /// host does. Its first reply, to the set-up, says what it is ([`PageUpdate::SetUp`]).
    ///
    /// One document half per thread: a thread that holds one keeps it, and the handle of the
    /// second finds the thread gone, as does the handle of a thread that has ended.
    ///
    /// The scripts the thread runs on its own reach the page only when the thread was made with
    /// [`lender::<C>`](lender).
    ///
    /// `seq`, above 0, is the number of the set-up among the commands the tab half gives the
    /// page: the posts on this handle are numbered on from it.
    pub fn set_up(
        thread: Arc<ScriptThread>,
        seq: u64,
        make: impl FnOnce() -> DocumentState<C> + Send + 'static,
    ) -> Self {
        let (sender, replies) = mpsc::unbounded_channel();
        let setup = SETUPS.fetch_add(1, Ordering::Relaxed);
        let panicked: Arc<parking_lot::Mutex<Option<String>>> = Arc::default();
        let said = Arc::clone(&panicked);
        // A thread that has ended drops the task, and the reply channel with it: the handle finds
        // it gone.
        let _ = thread.run_task(Box::new(move |slot| {
            if slot.is_some() {
                return;
            }
            // The thread ends with a panic of `make`; what it said is kept for the tab half
            // before the reply channel closes.
            let page = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(make)) {
                Ok(page) => page,
                Err(payload) => {
                    *said.lock() = Some(crate::engine::script::panic_message(payload.as_ref()));
                    std::panic::resume_unwind(payload);
                }
            };
            let _ = sender.send(PageReply {
                acked: seq,
                facts: page.facts(),
                frame: None,
                update: PageUpdate::SetUp,
            });
            *slot = Some(Box::new(Resident {
                setup,
                sent_epoch: page.scene_epoch,
                page,
                acked: seq,
                replies: sender,
            }));
        }));
        Self {
            thread,
            setup,
            replies,
            sent: seq,
            answered: seq.saturating_sub(1),
            taken: Vec::new(),
            panicked,
            ended: false,
            page: PhantomData,
        }
    }

    /// Have the document half run `command`, in turn with the page's scripts. The update it
    /// answers goes back with the reply, for the tab half to apply once it is taken. Returns the
    /// command's number.
    pub fn send(&mut self, command: PageCommand) -> Result<u64, ScriptError> {
        self.post_task(move |page, scripts| page.run(command, scripts))
    }

    /// [`Self::send`] for what only this process can hand over; answered with nothing.
    pub fn send_local(&mut self, local: PageLocal) -> Result<u64, ScriptError> {
        self.post_task(move |page, _| {
            page.take_local(local);
            PageUpdate::Nothing
        })
    }

    /// Run `call` on the document half, as a command: a test reaches what no command does.
    #[cfg(test)]
    pub fn post(
        &mut self,
        call: impl FnOnce(&mut DocumentState<C>) -> PageUpdate + Send + 'static,
    ) -> Result<u64, ScriptError> {
        self.post_task(move |page, _| call(page))
    }

    fn post_task(
        &mut self,
        call: impl FnOnce(&mut DocumentState<C>, &mut Scripts<'_>) -> PageUpdate + Send + 'static,
    ) -> Result<u64, ScriptError> {
        let panicked = Arc::clone(&self.panicked);
        let setup = self.setup;
        let seq = self.sent + 1;
        let queued = self.thread.run_task_with_scripts(Box::new(move |slot, scripts| {
            // Without this handle's document half in the slot its set-up was refused, and its channel
            // is closed: the handle finds the thread gone. The half another set-up put there is
            // not this handle's to call or answer for.
            let Some(resident) = resident::<C>(slot, setup) else {
                return;
            };
            // The thread still ends with a panic of the call or of the reply (the frame, the
            // facts); what it said is kept for the tab half.
            let run = std::panic::AssertUnwindSafe(move || {
                resident.acked = seq;
                let update = call(&mut resident.page, scripts);
                let epoch = resident.page.scene_epoch;
                let frame = (epoch != resident.sent_epoch).then(|| (epoch, resident.page.frame()));
                resident.sent_epoch = epoch;
                let _ = resident.replies.send(PageReply {
                    acked: seq,
                    facts: resident.page.facts(),
                    frame,
                    update,
                });
            });
            if let Err(payload) = std::panic::catch_unwind(run) {
                *panicked.lock() = Some(crate::engine::script::panic_message(payload.as_ref()));
                std::panic::resume_unwind(payload);
            }
        }));
        if let Err(error) = queued {
            // The reply channel closes with the thread, but its queue may be shut a moment
            // before: the refusal says the same.
            self.ended = true;
            return Err(error);
        }
        self.sent = seq;
        Ok(seq)
    }

    /// What `call` reads of the document half, after everything posted before it: the test
    /// waits for it here. Not a post: nothing is answered for it, and the tab half is left as
    /// it is.
    #[cfg(test)]
    pub fn peek<R: Send + 'static>(&self, call: impl FnOnce(&DocumentState<C>) -> R + Send + 'static) -> R {
        let (answer, answered) = std::sync::mpsc::channel();
        let setup = self.setup;
        self.thread
            .run_task(Box::new(move |slot| {
                if let Some(resident) = resident::<C>(slot, setup) {
                    let _ = answer.send(call(&resident.page));
                }
            }))
            .expect("the document thread takes the task");
        answered
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the document half answers")
    }

    /// The replies that are in, without waiting.
    pub fn take_replies(&mut self) -> Replies {
        self.take_replies_through(u64::MAX)
    }

    /// The replies that are in to the posts up to the one numbered `through`, and the news
    /// after it, without waiting; the rest are handed out later. All of them once the thread
    /// is gone.
    pub fn take_replies_through(&mut self, through: u64) -> Replies {
        loop {
            match self.replies.try_recv() {
                Ok(reply) => self.took(reply),
                Err(mpsc::error::TryRecvError::Empty) if !self.ended => break,
                Err(_) => return Err(self.gone()),
            }
        }
        let end = self.taken.partition_point(|reply| reply.acked <= through);
        Ok(self.taken.drain(..end).collect())
    }

    /// Wait for the reply to everything posted. Cancel safe: what a dropped call had taken is
    /// handed out by the next.
    pub async fn settle(&mut self) -> Replies {
        while self.answered < self.sent {
            match self.replies.recv().await {
                Some(reply) => self.took(reply),
                None => return Err(self.gone()),
            }
        }
        // nothing owed: whether the thread is still there
        self.take_replies()
    }

    /// Whether something is still to be handed out: replies posted and not answered, or
    /// answered and not taken, or that the thread is gone.
    pub fn waiting(&self) -> bool {
        self.answered < self.sent || !self.taken.is_empty() || self.ended
    }

    /// Wait until a reply is in, or the thread is gone, also with nothing owed: a thread can
    /// end outside a posted call (a script, the parse). [`Self::take_replies`] hands it out.
    /// Cancel safe.
    pub async fn ready(&mut self) {
        if !self.taken.is_empty() || self.ended {
            return;
        }
        match self.replies.recv().await {
            Some(reply) => self.took(reply),
            None => self.ended = true,
        }
    }

    fn took(&mut self, reply: PageReply) {
        debug_assert!(reply.acked <= self.sent, "a reply to nothing posted");
        self.answered = reply.acked;
        self.taken.push(reply);
    }

    /// The thread ended: nothing posted will be answered.
    fn gone(&mut self) -> (Vec<PageReply>, String) {
        self.answered = self.sent;
        self.ended = true;
        let why = self
            .panicked
            .lock()
            .clone()
            .unwrap_or_else(|| "the document thread ended".to_owned());
        (std::mem::take(&mut self.taken), why)
    }
}

#[cfg(test)]
#[allow(clippy::unreachable)]
mod tests {
    use super::super::page_command::RenderKind;
    use super::*;
    use crate::engine::context::BrowsingContext;
    use crate::engine::settings_store;
    use crate::html::DefaultRenderConfig;
    use gosub_css3::system::Css3System;
    use gosub_interface::css3::CssSystem as _;
    use gosub_interface::document::Document as _;
    use gosub_interface::script::{ScriptHost, ScriptOrigin, ScriptTerminator, ScriptValue};
    use gosub_render_pipeline::common::media::MediaStore;
    use gosub_render_pipeline::common::texture::TextureId;
    use gosub_render_pipeline::common::texture_store::TextureStore;
    use gosub_render_pipeline::rasterizer::{RasterStrategy, Rasterable};
    use gosub_render_pipeline::render::Viewport;
    use gosub_render_pipeline::tiler::Tile;
    use std::sync::Weak;
    use std::thread::ThreadId;

    type Ctx = BrowsingContext<DefaultRenderConfig>;
    type Seen = Arc<parking_lot::Mutex<Vec<(&'static str, ThreadId)>>>;

    fn note(seen: &Seen, what: &'static str) {
        seen.lock().push((what, std::thread::current().id()));
    }

    /// Something only the document half holds: its rasterizer.
    struct Marker;
    impl Rasterable for Marker {
        fn rasterize(
            &self,
            _tile: &Tile,
            _scale: f64,
            _store: &mut TextureStore,
            _media: &MediaStore,
        ) -> Option<TextureId> {
            None
        }
    }

    /// A host that notes each script and, when it goes, whether `page` (held only by the
    /// document half) was gone already.
    struct Recording {
        seen: Seen,
        page: Weak<Marker>,
        page_gone_first: Arc<parking_lot::Mutex<Option<bool>>>,
    }
    impl ScriptHost for Recording {
        fn execute_with(
            &mut self,
            _source: &str,
            _origin: &ScriptOrigin,
            _lent: Lent<'_>,
        ) -> Result<ScriptValue, ScriptError> {
            note(&self.seen, "script");
            Ok(ScriptValue::Undefined)
        }
        fn microtask_checkpoint_with(&mut self, _lent: Lent<'_>) -> Result<(), ScriptError> {
            Ok(())
        }
        fn terminator(&self) -> ScriptTerminator {
            ScriptTerminator::noop()
        }
    }
    impl Drop for Recording {
        fn drop(&mut self) {
            *self.page_gone_first.lock() = Some(self.page.upgrade().is_none());
        }
    }

    struct Fixture {
        thread: Arc<ScriptThread>,
        seen: Seen,
        page_gone_first: Arc<parking_lot::Mutex<Option<bool>>>,
        /// Held by the document half only, once it is set up.
        marker: Arc<Marker>,
    }

    fn fixture() -> Fixture {
        let seen = Seen::default();
        let marker = Arc::new(Marker);
        let page_gone_first = Arc::new(parking_lot::Mutex::new(None));
        let host = Recording {
            seen: Arc::clone(&seen),
            page: Arc::downgrade(&marker),
            page_gone_first: Arc::clone(&page_gone_first),
        };
        let thread = Arc::new(ScriptThread::new(
            Box::new(move || Ok(Box::new(host) as Box<dyn ScriptHost>)),
            lender::<DefaultRenderConfig>(),
            Arc::default(),
        ));
        Fixture {
            thread,
            seen,
            page_gone_first,
            marker,
        }
    }

    type Make = Box<dyn FnOnce() -> DocumentState<DefaultRenderConfig> + Send>;

    /// A context at 800x600, and what makes the document half of `body` for it.
    fn context_and_page(body: &str) -> (Ctx, Make) {
        let mut ctx: Ctx = BrowsingContext::new(settings_store::default_config());
        ctx.set_viewport(Viewport {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        });
        let html = format!("<!DOCTYPE html><html><body>{body}</body></html>");
        let mut doc = gosub_html5::html_compile::<DefaultRenderConfig>(&html);
        doc.add_stylesheet(Css3System::load_default_useragent_stylesheet());
        doc.url = Some(url::Url::parse("http://test.local/").unwrap_or_else(|_| unreachable!()));
        let doc = Arc::new(doc);
        let (setup, resources) = ctx.document_setup(super::super::PageInput::default());
        (ctx, Box::new(move || DocumentState::new(doc, setup, resources)))
    }

    /// A handle with its set-up answered.
    async fn set_up(thread: &Arc<ScriptThread>, page: Make) -> PageThread<DefaultRenderConfig> {
        let mut handle = PageThread::set_up(Arc::clone(thread), 1, page);
        let replies = within(handle.settle()).await.unwrap_or_else(|_| unreachable!());
        assert!(matches!(
            replies[..],
            [PageReply {
                acked: 1,
                update: PageUpdate::SetUp,
                ..
            }]
        ));
        handle
    }

    fn origin() -> ScriptOrigin {
        ScriptOrigin {
            url: "http://test.local/".to_owned(),
            line: 1,
            element: None,
            muted_errors: false,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_posted_task_runs_on_the_script_thread_in_turn_with_scripts() {
        let f = fixture();
        let (mut ctx, page) = context_and_page("<p>x</p>");
        let mut handle = set_up(&f.thread, page).await;

        let (first, second) = (Arc::clone(&f.seen), Arc::clone(&f.seen));
        handle
            .post(move |_| {
                note(&first, "task");
                PageUpdate::Nothing
            })
            .unwrap_or_else(|_| unreachable!());
        f.thread
            .submit("1".to_owned(), origin(), Box::new(|_| {}))
            .unwrap_or_else(|_| unreachable!());
        handle
            .post(move |_| {
                note(&second, "task");
                PageUpdate::Nothing
            })
            .unwrap_or_else(|_| unreachable!());
        let replies = handle.settle().await.unwrap_or_else(|_| unreachable!());
        for reply in replies {
            ctx.apply_update(reply.update);
        }

        let seen = f.seen.lock().clone();
        let order: Vec<_> = seen.iter().map(|(what, _)| *what).collect();
        assert_eq!(order, ["task", "script", "task"]);
        assert!(seen.iter().all(|(_, id)| *id == seen[0].1), "one thread");
        assert_ne!(seen[0].1, std::thread::current().id(), "not the tab's");
    }

    /// A script the thread runs before a document half is there runs with nothing lent. One on a
    /// thread that holds something other than a document half is not run, and fails.
    #[tokio::test(flavor = "current_thread")]
    async fn a_script_on_a_thread_that_holds_something_else_than_a_document_half_fails() {
        let f = fixture();
        let run = || async {
            let (reply, result) = tokio::sync::oneshot::channel();
            f.thread
                .submit(
                    "1".to_owned(),
                    origin(),
                    Box::new(move |result| {
                        let _ = reply.send(result);
                    }),
                )
                .unwrap_or_else(|_| unreachable!());
            within(result).await.unwrap_or_else(|_| unreachable!())
        };

        assert_eq!(run().await, Ok(ScriptValue::Undefined));
        f.thread
            .run_task(Box::new(|slot| *slot = Some(Box::new(String::new()))))
            .unwrap_or_else(|_| unreachable!());
        let error = run().await.map_err(|e| e.kind);

        assert_eq!(error, Err(gosub_interface::script::ScriptErrorKind::Unavailable));
        let order: Vec<_> = f.seen.lock().iter().map(|(what, _)| *what).collect();
        assert_eq!(order, ["script"], "the second was not run");
    }

    /// Each reply says what the document half is after the task, and hands back the frame of a
    /// render the task made, once.
    #[tokio::test(flavor = "current_thread")]
    async fn a_reply_carries_the_facts_and_a_new_frame() {
        let f = fixture();
        let (mut ctx, page) = context_and_page("<p>x</p>");
        let mut handle = PageThread::set_up(Arc::clone(&f.thread), 1, page);

        handle
            .post(|page| {
                page.rebuild_pipeline_cache_if_needed();
                PageUpdate::Nothing
            })
            .unwrap_or_else(|_| unreachable!());
        handle
            .post(|page| {
                page.rebuild_pipeline_cache_if_needed();
                PageUpdate::Autofocused(true)
            })
            .unwrap_or_else(|_| unreachable!());
        let replies = handle.settle().await.unwrap_or_else(|_| unreachable!());

        assert_eq!(replies.len(), 3);
        assert!(matches!(replies[0].update, PageUpdate::SetUp), "the set-up's");
        assert!(replies[0].facts.needs_render, "nothing rendered yet");
        assert!(replies[0].frame.is_none());
        assert!(!replies[1].facts.needs_render);
        assert!(
            matches!(&replies[1].frame, Some((_, Some(frame))) if frame.page_height > 0.0),
            "the first render's frame"
        );
        assert!(replies[2].frame.is_none(), "nothing new rendered");
        for reply in replies {
            ctx.apply_update(reply.update);
        }
        assert!(ctx.page_notes.focus_moved, "the answer is applied on the tab half");
    }

    /// The document half goes with its thread, before the script host: what it holds may hold
    /// values of the host's engine.
    #[tokio::test(flavor = "current_thread")]
    async fn the_document_half_goes_before_the_host() {
        let f = fixture();
        let (_ctx, make) = context_and_page("<p>x</p>");
        let held = Arc::clone(&f.marker) as Arc<dyn Rasterable + Send + Sync>;
        let marker = Arc::downgrade(&f.marker);
        drop(f.marker);
        let page: Make = Box::new(move || {
            let mut page = make();
            page.set_rasterizer(held, RasterStrategy::ParallelCached);
            page
        });
        let mut handle = set_up(&f.thread, page).await;
        f.thread
            .submit("1".to_owned(), origin(), Box::new(|_| {}))
            .unwrap_or_else(|_| unreachable!());
        handle.post(|_| PageUpdate::Nothing).unwrap_or_else(|_| unreachable!());
        handle.settle().await.unwrap_or_else(|_| unreachable!());
        assert!(marker.upgrade().is_some(), "held on the thread");

        drop(handle);
        drop(f.thread);
        let gone_first = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(first) = *f.page_gone_first.lock() {
                    return first;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| unreachable!());
        assert!(gone_first, "the document half went before the host");
    }

    async fn within<T>(wait: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(10), wait)
            .await
            .unwrap_or_else(|_| unreachable!())
    }

    /// What is in is taken without waiting for the rest; what was taken is not owed any more.
    #[tokio::test(flavor = "current_thread")]
    async fn replies_are_taken_as_they_come_in() {
        let f = fixture();
        let (_ctx, page) = context_and_page("<p>x</p>");
        let mut handle = set_up(&f.thread, page).await;
        let (release, held) = std::sync::mpsc::channel::<()>();

        handle
            .post(move |_| {
                let _ = held.recv();
                PageUpdate::Nothing
            })
            .unwrap_or_else(|_| unreachable!());
        assert!(
            handle.take_replies().is_ok_and(|taken| taken.is_empty()),
            "the task is still running"
        );
        let _ = release.send(());
        let taken = within(async {
            loop {
                let taken = handle.take_replies().unwrap_or_else(|_| unreachable!());
                if !taken.is_empty() {
                    return taken.len();
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;

        assert_eq!(taken, 1);
        let rest = within(handle.settle()).await.unwrap_or_else(|_| unreachable!());
        assert!(rest.is_empty(), "nothing owed");
    }

    /// A `settle` dropped half way loses nothing: the next hands out what it had taken.
    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_settle_keeps_what_it_took() {
        let f = fixture();
        let (_ctx, page) = context_and_page("<p>x</p>");
        let mut handle = set_up(&f.thread, page).await;
        let (release, held) = std::sync::mpsc::channel::<()>();

        handle
            .post(|page| {
                page.rebuild_pipeline_cache_if_needed();
                PageUpdate::Autofocused(true)
            })
            .unwrap_or_else(|_| unreachable!());
        handle
            .post(move |_| {
                let _ = held.recv();
                PageUpdate::Nothing
            })
            .unwrap_or_else(|_| unreachable!());
        let dropped = tokio::time::timeout(std::time::Duration::from_millis(200), handle.settle()).await;
        assert!(dropped.is_err(), "the second task is held");
        let _ = release.send(());
        let replies = within(handle.settle()).await.unwrap_or_else(|_| unreachable!());

        assert_eq!(replies.len(), 2);
        assert!(replies[0].frame.is_some(), "the render's frame");
        assert!(
            matches!(replies[0].update, PageUpdate::Autofocused(true)),
            "the first answer, taken by the dropped settle"
        );
    }

    /// The document half is made on its thread, not on the tab's.
    #[tokio::test(flavor = "current_thread")]
    async fn the_document_half_is_made_on_its_thread() {
        let f = fixture();
        let (_ctx, make) = context_and_page("<p>x</p>");
        let seen = Arc::clone(&f.seen);
        let page: Make = Box::new(move || {
            note(&seen, "made");
            make()
        });
        let mut handle = set_up(&f.thread, page).await;
        let ran = Arc::clone(&f.seen);
        handle
            .post(move |_| {
                note(&ran, "task");
                PageUpdate::Nothing
            })
            .unwrap_or_else(|_| unreachable!());
        within(handle.settle()).await.unwrap_or_else(|_| unreachable!());

        let seen = f.seen.lock().clone();
        assert_eq!(seen.iter().map(|(what, _)| *what).collect::<Vec<_>>(), ["made", "task"]);
        assert_eq!(seen[0].1, seen[1].1, "where its tasks run");
        assert_ne!(seen[0].1, std::thread::current().id(), "not the tab's");
    }

    /// A thread that has ended refuses the set-up: the handle finds it gone, with nothing
    /// posted.
    #[tokio::test(flavor = "current_thread")]
    async fn a_set_up_on_a_thread_that_has_ended_finds_it_gone() {
        let f = fixture();
        let (_ctx, page) = context_and_page("<p>x</p>");
        f.thread
            .run_task(Box::new(|_| panic!("the thread ends")))
            .unwrap_or_else(|_| unreachable!());
        within(async {
            while f.thread.run_task(Box::new(|_| {})).is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;

        let mut handle = PageThread::set_up(Arc::clone(&f.thread), 1, page);
        assert!(handle.waiting(), "that it is gone");
        let Err((replies, _)) = within(handle.settle()).await else {
            unreachable!()
        };
        assert!(replies.is_empty());
    }

    /// A set-up that panics ends the thread, and the handle is told what it said.
    #[tokio::test(flavor = "current_thread")]
    async fn a_set_up_that_panics_says_why_the_thread_is_gone() {
        let f = fixture();
        let page: Make = Box::new(|| panic!("a document that fails"));
        let mut handle = PageThread::set_up(Arc::clone(&f.thread), 1, page);
        let Err((replies, why)) = within(handle.settle()).await else {
            unreachable!()
        };
        assert!(replies.is_empty());
        assert_eq!(why, "a document that fails");
    }

    /// `command` after a trip through its wire form.
    fn over_the_wire(command: &PageCommand) -> PageCommand {
        let wire = serde_json::to_string(command).unwrap_or_else(|_| unreachable!());
        serde_json::from_str(&wire).unwrap_or_else(|_| unreachable!())
    }

    /// Each command, with values other than the defaults.
    fn every_command() -> Vec<PageCommand> {
        let screen = Viewport {
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        };
        let node = |id: usize| gosub_shared::node::NodeId::from(id);
        let hover = super::super::document::Hover {
            leaf: Some(node(7)),
            element: Some(gosub_render_pipeline::layouter::LayoutElementId::new(9)),
            link: Some("http://test.local/a".to_owned()),
            link_policy: Some(gosub_sonar::ReferrerPolicy::Origin),
            cursor: crate::engine::events::CursorShape::Pointer,
        };
        vec![
            PageCommand::Viewport(screen),
            PageCommand::Scale(1.5),
            PageCommand::Media(crate::tab::MediaOverrides {
                color_scheme: Some(gosub_css3::media_query::ColorScheme::Dark),
                ..Default::default()
            }),
            PageCommand::Preferences(super::super::MediaPreferences {
                color_scheme: gosub_css3::media_query::ColorScheme::Dark,
                reduced_motion: gosub_css3::media_query::ReducedMotion::Reduce,
            }),
            PageCommand::ExecuteScript {
                source: "1 + 1".to_owned(),
                url: "http://test.local/".to_owned(),
                limit: std::time::Duration::from_millis(200),
            },
            PageCommand::DevicePixelRatio(Some(2.0)),
            PageCommand::Scroll { x: 3.0, y: 40.5 },
            PageCommand::ScrollScale(2.0),
            PageCommand::ResetScroll,
            PageCommand::TimingScope(Some(gosub_shared::timing::ScopeId(uuid::Uuid::from_u128(5)))),
            PageCommand::InvalidateRender,
            PageCommand::MediaLanded,
            PageCommand::FontsLanded,
            PageCommand::Input(crate::fork_server::protocol::InputEvent::KeyDown {
                key: "a".to_owned(),
                modifiers: 1,
            }),
            PageCommand::Wheel {
                x: 1.0,
                y: 2.0,
                wheel: super::super::PageWheel {
                    delta_x: 0.0,
                    delta_y: -120.0,
                    precise: true,
                },
            },
            PageCommand::EndDrag,
            PageCommand::Pointer(hover),
            PageCommand::Render(RenderKind::List),
            PageCommand::Render(RenderKind::Scene),
            PageCommand::ZoomFill {
                view: gosub_render_pipeline::render::backend::CompositeView {
                    scroll: (0.0, 10.0),
                    origin: (1.0, 2.0),
                    size: (320.0, 240.0),
                    scale: 3.0,
                },
                settled: true,
            },
            PageCommand::SubmitForm {
                form: node(3),
                submitter: Some(node(4)),
            },
            PageCommand::SameDocument {
                old_url: "http://test.local/#a".to_owned(),
                new_url: "http://test.local/#b".to_owned(),
                state: Some(2),
            },
            PageCommand::FlushAutofocus,
            PageCommand::Diagnostics,
        ]
    }

    /// The variant of `command`, by a match the compiler checks: a new variant is added here, and
    /// to [`every_command`].
    fn variant(command: &PageCommand) -> usize {
        match command {
            PageCommand::Viewport(_) => 0,
            PageCommand::Scale(_) => 1,
            PageCommand::Media(_) => 2,
            PageCommand::DevicePixelRatio(_) => 3,
            PageCommand::Scroll { .. } => 4,
            PageCommand::ScrollScale(_) => 5,
            PageCommand::ResetScroll => 6,
            PageCommand::TimingScope(_) => 7,
            PageCommand::InvalidateRender => 8,
            PageCommand::MediaLanded => 9,
            PageCommand::FontsLanded => 10,
            PageCommand::Input(_) => 11,
            PageCommand::Wheel { .. } => 12,
            PageCommand::EndDrag => 13,
            PageCommand::Pointer(_) => 14,
            PageCommand::Render(_) => 15,
            PageCommand::ZoomFill { .. } => 16,
            PageCommand::SubmitForm { .. } => 17,
            PageCommand::SameDocument { .. } => 18,
            PageCommand::FlushAutofocus => 19,
            PageCommand::Diagnostics => 20,
            PageCommand::Preferences(_) => 21,
            PageCommand::ExecuteScript { .. } => 22,
        }
    }

    /// What a renderer process will be sent comes back from its serde form as it went. JSON,
    /// which checks the shape and not the wire codec (postcard): it has no non-finite floats,
    /// which postcard keeps.
    #[test]
    fn a_command_comes_back_from_its_wire_form_as_it_went() {
        let commands = every_command();
        let mut seen: Vec<_> = commands.iter().map(variant).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen, (0..23).collect::<Vec<_>>(), "each variant");
        for command in commands {
            assert_eq!(format!("{:?}", over_the_wire(&command)), format!("{command:?}"));
        }
    }

    /// What a document half is set up from comes back from its serde form as it went, and sets
    /// up the same half. JSON, as for the commands.
    #[test]
    fn a_set_up_comes_back_from_its_wire_form_as_it_went() {
        use gosub_config::settings::Setting;
        use gosub_css3::media_query::{ColorScheme, MediaType};

        let config = settings_store::default_config();
        for (key, value) in [
            ("useragent.viewport.mobile", Setting::Bool(true)),
            ("renderer.prefers_color_scheme", Setting::String("dark".into())),
            ("renderer.prefers_reduced_motion", Setting::Bool(true)),
            ("renderer.tile.size", Setting::UInt(128)),
            ("renderer.tile.cache_budget_bytes", Setting::UInt(4096)),
        ] {
            config.set_transient(key, value).unwrap_or_else(|_| unreachable!());
        }
        let mut ctx: Ctx = BrowsingContext::new(config);
        ctx.set_viewport(Viewport {
            x: 0,
            y: 0,
            width: 360,
            height: 640,
        });
        ctx.set_display_scale(2.0);
        ctx.set_media_overrides(crate::tab::MediaOverrides {
            media_type: Some(MediaType::Print),
            ..Default::default()
        });
        ctx.set_device_pixel_ratio(Some(1.5));

        let (setup, resources) = ctx.document_setup(super::super::PageInput::default());
        let wire = serde_json::to_string(&setup).unwrap_or_else(|_| unreachable!());
        let back: super::super::PageSetup = serde_json::from_str(&wire).unwrap_or_else(|_| unreachable!());
        assert_eq!(format!("{back:?}"), format!("{setup:?}"));

        let doc = gosub_html5::html_compile::<DefaultRenderConfig>("<p>x</p>");
        let page = DocumentState::new(Arc::new(doc), back, resources);
        let env = page.media_environment();
        assert_eq!(page.viewport.width, 980, "mobile viewport handling");
        assert_eq!(
            (env.media_type, env.color_scheme),
            (MediaType::Print, ColorScheme::Dark)
        );
        assert_eq!(env.device_pixel_ratio, 1.5);
        assert_eq!(
            (page.settings.tile_size, page.settings.tile_cache_budget),
            (128.0, 4096)
        );
    }

    /// A command that went through its wire form is run on the document half as sent: a render,
    /// then a scroll past the end of the page, which comes back clamped.
    #[tokio::test(flavor = "current_thread")]
    async fn a_command_from_its_wire_form_runs_on_the_document_half() {
        let f = fixture();
        let (_ctx, page) = context_and_page("<div style='height: 2000px'>x</div>");
        let mut handle = set_up(&f.thread, page).await;

        handle
            .send(over_the_wire(&PageCommand::Render(RenderKind::List)))
            .unwrap_or_else(|_| unreachable!());
        handle
            .send(over_the_wire(&PageCommand::Scroll { x: 0.0, y: 5000.0 }))
            .unwrap_or_else(|_| unreachable!());
        let replies = within(handle.settle()).await.unwrap_or_else(|_| unreachable!());

        assert_eq!(replies.len(), 2);
        assert!(matches!(&replies[0].frame, Some((_, Some(_)))), "the render's frame");
        let PageUpdate::Clamped((_, y)) = replies[1].update else {
            unreachable!()
        };
        assert!(y > 0.0 && y < 5000.0, "clamped to the page: {y}");
    }

    /// What only this process can hand over reaches the document half on the same queue.
    #[tokio::test(flavor = "current_thread")]
    async fn a_rasterizer_handed_over_in_process_is_held_by_the_document_half() {
        let f = fixture();
        let (_ctx, page) = context_and_page("<p>x</p>");
        let mut handle = set_up(&f.thread, page).await;
        assert!(!handle.peek(|page| page.rasterizer.is_some()), "none to start with");

        let marker = Arc::downgrade(&f.marker);
        let held = f.marker as Arc<dyn Rasterable + Send + Sync>;
        let seq = handle
            .send_local(PageLocal::Rasterizer(held, RasterStrategy::ParallelCached))
            .unwrap_or_else(|_| unreachable!());
        let replies = within(handle.settle()).await.unwrap_or_else(|_| unreachable!());

        assert!(matches!(replies[..], [PageReply { acked, update: PageUpdate::Nothing, .. }] if acked == seq));
        assert!(handle.peek(|page| page.rasterizer.is_some()));
        assert!(marker.upgrade().is_some(), "held on the thread");
    }

    /// A second document half for a thread that has one is refused: the first goes on, the
    /// second's handle finds the thread gone.
    #[tokio::test(flavor = "current_thread")]
    async fn a_thread_takes_one_document_half() {
        let f = fixture();
        let (_ctx, page) = context_and_page("<p>x</p>");
        let (_other_ctx, other) = context_and_page("<p>y</p>");
        let mut first = set_up(&f.thread, page).await;
        let mut second = PageThread::set_up(Arc::clone(&f.thread), 1, other);

        first.post(|_| PageUpdate::Nothing).unwrap_or_else(|_| unreachable!());
        let replies = within(first.settle()).await.unwrap_or_else(|_| unreachable!());
        assert_eq!(replies.len(), 1);

        // the second set-up ran before the first's post: refused, with nothing posted on it
        assert!(within(second.settle()).await.is_err(), "refused");
        assert!(second.take_replies().is_err());
        // a task of the refused handle does not run on the first's document half, nor is it
        // answered to the first
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&ran);
        second
            .post(move |_| {
                seen.store(true, Ordering::SeqCst);
                PageUpdate::Nothing
            })
            .unwrap_or_else(|_| unreachable!());
        assert!(within(second.settle()).await.is_err());
        first.post(|_| PageUpdate::Nothing).unwrap_or_else(|_| unreachable!());
        let replies = within(first.settle()).await.unwrap_or_else(|_| unreachable!());
        assert_eq!(replies.len(), 1, "its own answer only");
        assert!(!ran.load(Ordering::SeqCst), "not run on the first's page");
    }

    /// A task that panics ends the thread: what is owed is reported gone, not waited for, by
    /// `settle` and by `take_replies`, and nothing more can be posted.
    #[tokio::test(flavor = "current_thread")]
    async fn a_panicking_task_leaves_the_thread_gone() {
        let f = fixture();
        let (_ctx, page) = context_and_page("<p>x</p>");
        let mut handle = set_up(&f.thread, page).await;
        let (release, held) = std::sync::mpsc::channel::<()>();

        // held until all three are queued, so none is posted to a thread already gone
        handle
            .post(move |_| {
                let _ = held.recv();
                PageUpdate::Nothing
            })
            .unwrap_or_else(|_| unreachable!());
        handle
            .post(|_| -> PageUpdate { panic!("a task that fails") })
            .unwrap_or_else(|_| unreachable!());
        handle.post(|_| PageUpdate::Nothing).unwrap_or_else(|_| unreachable!());
        let _ = release.send(());
        let settled = within(handle.settle()).await;

        let Err((before, why)) = settled else { unreachable!() };
        assert_eq!(before.len(), 1, "the reply of the task before it");
        assert_eq!(why, "a task that fails", "what the task said");
        assert!(handle.take_replies().is_err());
        assert!(within(handle.settle()).await.is_err(), "nothing owed, still gone");
        // the thread is gone once its queue is
        within(async {
            loop {
                if handle.post(|_| PageUpdate::Nothing).is_err() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
    }

    /// A thread that ends outside a posted call, with nothing owed, is found gone by a wait
    /// for replies: the handle does not need a post to notice.
    #[tokio::test(flavor = "current_thread")]
    async fn a_thread_that_ends_with_nothing_owed_is_found_gone() {
        let f = fixture();
        let (_ctx, page) = context_and_page("<p>x</p>");
        let mut handle = set_up(&f.thread, page).await;
        handle.post(|_| PageUpdate::Nothing).unwrap_or_else(|_| unreachable!());
        assert!(within(handle.settle()).await.is_ok());
        assert!(!handle.waiting());

        let _ = f.thread.run_task(Box::new(|_| panic!("a script that panics")));
        within(handle.ready()).await;
        assert!(handle.waiting(), "something to hand out: that it is gone");
        let Err((replies, why)) = handle.take_replies() else {
            unreachable!()
        };
        assert!(replies.is_empty());
        assert_eq!(why, "the document thread ended");
    }

    /// Replies are handed out up to a post's number, in order, with the news that came after
    /// that post's answer; the rest wait for the next.
    #[tokio::test(flavor = "current_thread")]
    async fn replies_are_handed_out_up_to_a_post() {
        let f = fixture();
        let (_ctx, page) = context_and_page("<p>x</p>");
        let mut handle = PageThread::set_up(Arc::clone(&f.thread), 7, page);
        let mut numbers = Vec::new();
        for _ in 0..2 {
            numbers.push(handle.post(|_| PageUpdate::Nothing).unwrap_or_else(|_| unreachable!()));
        }
        // news after the second answer, as the lender sends it for a script the thread ran on
        // its own
        f.thread
            .run_task(Box::new(|slot| {
                let Some(resident) = slot
                    .as_mut()
                    .and_then(|kept| kept.downcast_mut::<Resident<DefaultRenderConfig>>())
                else {
                    unreachable!()
                };
                let _ = resident.replies.send(PageReply {
                    acked: resident.acked,
                    facts: resident.page.facts(),
                    frame: None,
                    update: PageUpdate::Nothing,
                });
            }))
            .unwrap_or_else(|_| unreachable!());
        numbers.push(handle.post(|_| PageUpdate::Nothing).unwrap_or_else(|_| unreachable!()));
        assert_eq!(numbers, [8, 9, 10], "numbered on from the set-up's");
        within(async {
            while handle.answered < handle.sent {
                let reply = handle.replies.recv().await.expect("a reply");
                handle.took(reply);
            }
        })
        .await;

        let Ok(first) = handle.take_replies_through(9) else {
            unreachable!()
        };
        let acked: Vec<_> = first.iter().map(|reply| reply.acked).collect();
        assert_eq!(acked, [7, 8, 9, 9], "the news after the second answer goes with it");
        assert!(handle.waiting(), "the third is still to be handed out");
        let Ok(rest) = handle.take_replies() else {
            unreachable!()
        };
        assert_eq!(rest.iter().map(|reply| reply.acked).collect::<Vec<_>>(), [10]);
        assert!(!handle.waiting());
    }
}
