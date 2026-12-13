//! The document half on the document's own thread: the script thread its scripts run on
//! (`ScriptThread::run_task`). The tab half posts work to it and gets each answer back on a
//! channel, with what the document half says of itself after it ([`PageFacts`]) and the frame
//! of a render it made.

use super::document::{DocumentState, Frame, PageFacts};
use super::BrowsingContext;
use crate::engine::script::ScriptThread;
use crate::html::RenderConfiguration;
use gosub_interface::script::ScriptError;
use std::sync::Arc;
use tokio::sync::mpsc;

/// What the tab half does with a task's answer.
pub(super) type Then<C> = Box<dyn FnOnce(&mut BrowsingContext<C>) + Send>;

/// The answer to one posted task.
pub(super) struct PageReply<C: RenderConfiguration> {
    pub facts: PageFacts,
    /// A render the task made: its scene epoch and the frame it left.
    pub frame: Option<(u64, Option<Frame>)>,
    pub then: Then<C>,
}

/// An install the thread refused, and the document half when it was not dropped with the task.
pub(super) type Refused<C> = (ScriptError, Option<Box<DocumentState<C>>>);

/// What the script thread keeps of the page between tasks.
struct Resident<C: RenderConfiguration> {
    page: DocumentState<C>,
    /// The scene epoch of the last frame sent back.
    sent_epoch: u64,
    replies: mpsc::UnboundedSender<PageReply<C>>,
}

/// The tab half's end of a document half that lives on its script thread.
pub(super) struct PageThread<C: RenderConfiguration> {
    thread: Arc<ScriptThread>,
    replies: mpsc::UnboundedReceiver<PageReply<C>>,
    /// Posted and not answered yet.
    owed: usize,
    /// Posted so far.
    posts: u64,
    /// Answered and not handed out yet: what a `settle` that was dropped had taken.
    taken: Vec<PageReply<C>>,
}

/// The replies taken; `Err` with them when the thread is gone and nothing more will come.
pub(super) type Replies<C> = Result<Vec<PageReply<C>>, Vec<PageReply<C>>>;

impl<C: RenderConfiguration> PageThread<C> {
    /// Move `page` onto `thread`. It stays there, after the work queued before it, until the
    /// thread ends, and goes before the thread's script host does. The tab half holds the frame
    /// of the page's scene epoch already: only a later render's comes back.
    ///
    /// One document half per thread: a thread that holds one keeps it, and the handle of the
    /// second finds the thread gone. A thread that refuses the task at once (it has ended)
    /// gives `page` back with the error: a refused task is dropped unrun.
    pub fn install(thread: Arc<ScriptThread>, page: Box<DocumentState<C>>) -> Result<Self, Refused<C>> {
        let (sender, replies) = mpsc::unbounded_channel();
        let sent_epoch = page.scene_epoch;
        // shared with the task until it runs, so a refused task does not take the page with it
        let moving = Arc::new(parking_lot::Mutex::new(Some(page)));
        let carried = Arc::clone(&moving);
        let queued = thread.run_task(Box::new(move |slot| {
            let Some(page) = carried.lock().take() else {
                return;
            };
            if slot.is_some() {
                return;
            }
            *slot = Some(Box::new(Resident {
                page: *page,
                sent_epoch,
                replies: sender,
            }));
        }));
        if let Err(error) = queued {
            return Err((error, moving.lock().take()));
        }
        Ok(Self {
            thread,
            replies,
            owed: 0,
            posts: 0,
            taken: Vec::new(),
        })
    }

    /// Run `call` on the document half, in turn with the page's scripts, and `then` on the tab
    /// half with its answer once the reply is taken.
    pub fn post<R: Send + 'static>(
        &mut self,
        call: impl FnOnce(&mut DocumentState<C>) -> R + Send + 'static,
        then: impl FnOnce(&mut BrowsingContext<C>, R) + Send + 'static,
    ) -> Result<(), ScriptError> {
        self.thread.run_task(Box::new(move |slot| {
            // Without a document half here this handle's install was refused, and its channel
            // is closed: the handle finds the thread gone.
            let Some(resident) = slot.as_mut().and_then(|kept| kept.downcast_mut::<Resident<C>>()) else {
                return;
            };
            let out = call(&mut resident.page);
            let epoch = resident.page.scene_epoch;
            let frame = (epoch != resident.sent_epoch).then(|| (epoch, resident.page.frame()));
            resident.sent_epoch = epoch;
            let _ = resident.replies.send(PageReply {
                facts: resident.page.facts(),
                frame,
                then: Box::new(move |ctx| then(ctx, out)),
            });
        }))?;
        self.owed += 1;
        self.posts += 1;
        Ok(())
    }

    /// How many tasks were posted: a number that moves with each post.
    pub fn posts(&self) -> u64 {
        self.posts
    }

    /// The replies that are in, without waiting.
    pub fn take_replies(&mut self) -> Replies<C> {
        loop {
            match self.replies.try_recv() {
                Ok(reply) => self.took(reply),
                Err(mpsc::error::TryRecvError::Empty) => return Ok(std::mem::take(&mut self.taken)),
                Err(mpsc::error::TryRecvError::Disconnected) => return Err(self.gone()),
            }
        }
    }

    /// Wait for the reply to everything posted. Cancel safe: what a dropped call had taken is
    /// handed out by the next.
    pub async fn settle(&mut self) -> Replies<C> {
        while self.owed > 0 {
            match self.replies.recv().await {
                Some(reply) => self.took(reply),
                None => return Err(self.gone()),
            }
        }
        // nothing owed: whether the thread is still there
        self.take_replies()
    }

    /// Whether replies are still to be handed out: posted and not answered, or answered and not
    /// taken.
    pub fn waiting(&self) -> bool {
        self.owed > 0 || !self.taken.is_empty()
    }

    /// Wait until a reply is in, or the thread is gone; [`Self::take_replies`] hands it out.
    /// Cancel safe. At once when nothing is owed.
    pub async fn ready(&mut self) {
        if self.owed == 0 || !self.taken.is_empty() {
            return;
        }
        // `None`: the thread is gone, which `take_replies` reports
        if let Some(reply) = self.replies.recv().await {
            self.took(reply);
        }
    }

    fn took(&mut self, reply: PageReply<C>) {
        debug_assert!(self.owed > 0, "a reply to nothing posted");
        self.owed = self.owed.saturating_sub(1);
        self.taken.push(reply);
    }

    /// The thread ended: nothing posted will be answered.
    fn gone(&mut self) -> Vec<PageReply<C>> {
        self.owed = 0;
        std::mem::take(&mut self.taken)
    }
}

#[cfg(test)]
#[allow(clippy::unreachable)]
mod tests {
    use super::*;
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
        fn rasterize(&self, _tile: &Tile, _store: &mut TextureStore, _media: &MediaStore) -> Option<TextureId> {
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
        fn execute(&mut self, _source: &str, _origin: &ScriptOrigin) -> Result<ScriptValue, ScriptError> {
            note(&self.seen, "script");
            Ok(ScriptValue::Undefined)
        }
        fn microtask_checkpoint(&mut self) -> Result<(), ScriptError> {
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
        /// Held by the document half only, once it is installed.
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
            Arc::default(),
        ));
        Fixture {
            thread,
            seen,
            page_gone_first,
            marker,
        }
    }

    /// A context with a document laid out at 800x600, and the document half taken out of it.
    fn context_and_page(body: &str) -> (Ctx, DocumentState<DefaultRenderConfig>) {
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
        ctx.set_document(Arc::new(doc), None);
        let Some(crate::engine::context::PageHandle::Here(page)) = ctx.page.take() else {
            unreachable!()
        };
        (ctx, *page)
    }

    fn origin() -> ScriptOrigin {
        ScriptOrigin {
            url: "http://test.local/".to_owned(),
            line: 1,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_posted_task_runs_on_the_script_thread_in_turn_with_scripts() {
        let f = fixture();
        let (mut ctx, page) = context_and_page("<p>x</p>");
        let mut handle = PageThread::install(Arc::clone(&f.thread), Box::new(page)).unwrap_or_else(|_| unreachable!());

        let (first, second) = (Arc::clone(&f.seen), Arc::clone(&f.seen));
        handle
            .post(move |_| note(&first, "task"), |_, ()| {})
            .unwrap_or_else(|_| unreachable!());
        f.thread
            .submit("1".to_owned(), origin(), Box::new(|_| {}))
            .unwrap_or_else(|_| unreachable!());
        handle
            .post(move |_| note(&second, "task"), |_, ()| {})
            .unwrap_or_else(|_| unreachable!());
        let replies = handle.settle().await.unwrap_or_else(|_| unreachable!());
        for reply in replies {
            (reply.then)(&mut ctx);
        }

        let seen = f.seen.lock().clone();
        let order: Vec<_> = seen.iter().map(|(what, _)| *what).collect();
        assert_eq!(order, ["task", "script", "task"]);
        assert!(seen.iter().all(|(_, id)| *id == seen[0].1), "one thread");
        assert_ne!(seen[0].1, std::thread::current().id(), "not the tab's");
    }

    /// Each reply says what the document half is after the task, and hands back the frame of a
    /// render the task made, once.
    #[tokio::test(flavor = "current_thread")]
    async fn a_reply_carries_the_facts_and_a_new_frame() {
        let f = fixture();
        let (mut ctx, page) = context_and_page("<p>x</p>");
        let mut handle = PageThread::install(Arc::clone(&f.thread), Box::new(page)).unwrap_or_else(|_| unreachable!());

        handle.post(|_| (), |_, ()| {}).unwrap_or_else(|_| unreachable!());
        handle
            .post(DocumentState::rebuild_pipeline_cache_if_needed, |_, ()| {})
            .unwrap_or_else(|_| unreachable!());
        handle
            .post(DocumentState::rebuild_pipeline_cache_if_needed, |ctx, ()| {
                ctx.page_epoch = u64::MAX;
            })
            .unwrap_or_else(|_| unreachable!());
        let replies = handle.settle().await.unwrap_or_else(|_| unreachable!());

        assert_eq!(replies.len(), 3);
        assert!(replies[0].facts.needs_render, "nothing rendered yet");
        assert!(replies[0].frame.is_none());
        assert!(!replies[1].facts.needs_render);
        assert!(
            matches!(&replies[1].frame, Some((_, Some(frame))) if frame.page_height > 0.0),
            "the first render's frame"
        );
        assert!(replies[2].frame.is_none(), "nothing new rendered");
        for reply in replies {
            (reply.then)(&mut ctx);
        }
        assert_eq!(ctx.page_epoch, u64::MAX, "the answer is applied on the tab half");
    }

    /// The document half goes with its thread, before the script host: what it holds may hold
    /// values of the host's engine.
    #[tokio::test(flavor = "current_thread")]
    async fn the_document_half_goes_before_the_host() {
        let f = fixture();
        let (_ctx, mut page) = context_and_page("<p>x</p>");
        page.set_rasterizer(
            Arc::clone(&f.marker) as Arc<dyn Rasterable + Send + Sync>,
            RasterStrategy::ParallelCached,
        );
        let marker = Arc::downgrade(&f.marker);
        drop(f.marker);
        let mut handle = PageThread::install(Arc::clone(&f.thread), Box::new(page)).unwrap_or_else(|_| unreachable!());
        f.thread
            .submit("1".to_owned(), origin(), Box::new(|_| {}))
            .unwrap_or_else(|_| unreachable!());
        handle.post(|_| (), |_, ()| {}).unwrap_or_else(|_| unreachable!());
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
        let mut handle = PageThread::install(Arc::clone(&f.thread), Box::new(page)).unwrap_or_else(|_| unreachable!());
        let (release, held) = std::sync::mpsc::channel::<()>();

        handle
            .post(move |_| held.recv().is_ok(), |_, _| {})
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
        let (mut ctx, page) = context_and_page("<p>x</p>");
        let mut handle = PageThread::install(Arc::clone(&f.thread), Box::new(page)).unwrap_or_else(|_| unreachable!());
        let (release, held) = std::sync::mpsc::channel::<()>();

        handle
            .post(DocumentState::rebuild_pipeline_cache_if_needed, |ctx, ()| {
                ctx.page_epoch = 77;
            })
            .unwrap_or_else(|_| unreachable!());
        handle
            .post(move |_| held.recv().is_ok(), |_, _| {})
            .unwrap_or_else(|_| unreachable!());
        let dropped = tokio::time::timeout(std::time::Duration::from_millis(200), handle.settle()).await;
        assert!(dropped.is_err(), "the second task is held");
        let _ = release.send(());
        let replies = within(handle.settle()).await.unwrap_or_else(|_| unreachable!());

        assert_eq!(replies.len(), 2);
        assert!(replies[0].frame.is_some(), "the render's frame");
        for reply in replies {
            (reply.then)(&mut ctx);
        }
        assert_eq!(ctx.page_epoch, 77);
    }

    /// A page rendered before it moves sends no frame for that render: the tab half has it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_render_from_before_the_move_is_not_sent_again() {
        let f = fixture();
        let (_ctx, mut page) = context_and_page("<p>x</p>");
        page.rebuild_pipeline_cache_if_needed();
        assert_ne!(page.scene_epoch, 0, "rendered");
        let mut handle = PageThread::install(Arc::clone(&f.thread), Box::new(page)).unwrap_or_else(|_| unreachable!());

        handle.post(|_| (), |_, ()| {}).unwrap_or_else(|_| unreachable!());
        let replies = within(handle.settle()).await.unwrap_or_else(|_| unreachable!());

        assert!(replies[0].frame.is_none());
    }

    /// A second document half for a thread that has one is refused: the first goes on, the
    /// second's handle finds the thread gone.
    #[tokio::test(flavor = "current_thread")]
    async fn a_thread_takes_one_document_half() {
        let f = fixture();
        let (_ctx, page) = context_and_page("<p>x</p>");
        let (_other_ctx, other) = context_and_page("<p>y</p>");
        let mut first = PageThread::install(Arc::clone(&f.thread), Box::new(page)).unwrap_or_else(|_| unreachable!());
        let mut second = PageThread::install(Arc::clone(&f.thread), Box::new(other)).unwrap_or_else(|_| unreachable!());

        first.post(|_| (), |_, ()| {}).unwrap_or_else(|_| unreachable!());
        let replies = within(first.settle()).await.unwrap_or_else(|_| unreachable!());
        assert_eq!(replies.len(), 1);

        // the second install ran before the first's post: refused, with nothing posted on it
        assert!(within(second.settle()).await.is_err(), "refused");
        assert!(second.take_replies().is_err());
        second.post(|_| (), |_, ()| {}).unwrap_or_else(|_| unreachable!());
        assert!(within(second.settle()).await.is_err());
    }

    /// A task that panics ends the thread: what is owed is reported gone, not waited for, by
    /// `settle` and by `take_replies`, and nothing more can be posted.
    #[tokio::test(flavor = "current_thread")]
    async fn a_panicking_task_leaves_the_thread_gone() {
        let f = fixture();
        let (_ctx, page) = context_and_page("<p>x</p>");
        let mut handle = PageThread::install(Arc::clone(&f.thread), Box::new(page)).unwrap_or_else(|_| unreachable!());
        let (release, held) = std::sync::mpsc::channel::<()>();

        // held until all three are queued, so none is posted to a thread already gone
        handle
            .post(move |_| held.recv().is_ok(), |_, _| {})
            .unwrap_or_else(|_| unreachable!());
        handle
            .post(|_| -> u8 { panic!("a task that fails") }, |_, _| {})
            .unwrap_or_else(|_| unreachable!());
        handle.post(|_| 3, |_, _| {}).unwrap_or_else(|_| unreachable!());
        let _ = release.send(());
        let settled = within(handle.settle()).await;

        let Err(before) = settled else { unreachable!() };
        assert_eq!(before.len(), 1, "the reply of the task before it");
        assert!(handle.take_replies().is_err());
        assert!(within(handle.settle()).await.is_err(), "nothing owed, still gone");
        // the thread is gone once its queue is
        within(async {
            loop {
                if handle.post(|_| (), |_, ()| {}).is_err() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
    }
}
