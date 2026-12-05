use crate::engine::events::PendingDownload;
use crate::engine::tab::history::{History, HistoryEntryId};
use crate::engine::types::NavigationId;
use crate::net::security::SecuritySlot;
use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use url::Url;

/// Things shared upwards to the zone
pub struct TabSink {
    /// When the worker thread started
    pub worker_started: OnceLock<Instant>,
    /// How many frames have been drawn
    pub frames_drawn: AtomicU64,
    /// Last reported FPS * 100 (to keep as integer)
    pub last_fps_times100: AtomicU32,
    /// Current navigation ID
    pub nav_id: RwLock<Option<NavigationId>>,
    /// Last time we painted a frame
    pub last_paint: RwLock<Option<Instant>>,
    /// The tab's current document URL (`None` before the first commit)
    pub url: RwLock<Option<Url>>,
    /// The tab's current title
    pub title: RwLock<String>,
    /// Whether session history has an entry behind the current one
    pub can_go_back: AtomicBool,
    /// Whether session history has an entry ahead of the current one
    pub can_go_forward: AtomicBool,
    /// Download offers whose body the tab still holds, oldest first
    pub pending_downloads: RwLock<Vec<PendingDownload>>,
    /// Security state of what the tab shows; the fetch side writes to it too
    pub(crate) security: Arc<SecuritySlot>,
    /// Session history as of its last change
    pub(crate) history: RwLock<History>,
    /// The history entry the shown document belongs to, and its scroll offset now. An
    /// entry's own scroll is only written when the user leaves it.
    pub(crate) scroll: RwLock<Option<(HistoryEntryId, (i32, i32))>>,
}

impl Default for TabSink {
    fn default() -> Self {
        Self::new()
    }
}

impl TabSink {
    pub fn new() -> Self {
        Self {
            worker_started: OnceLock::new(),
            frames_drawn: AtomicU64::new(0),
            last_fps_times100: AtomicU32::new(0),
            nav_id: RwLock::new(None),
            last_paint: RwLock::new(None),
            url: RwLock::new(None),
            title: RwLock::new(String::new()),
            can_go_back: AtomicBool::new(false),
            can_go_forward: AtomicBool::new(false),
            pending_downloads: RwLock::new(Vec::new()),
            security: Arc::new(SecuritySlot::default()),
            history: RwLock::new(History::default()),
            scroll: RwLock::new(None),
        }
    }

    // ---- writers (TabWorker side) ----
    pub fn set_worker_started_now(&self) {
        let _ = self.worker_started.set(Instant::now());
    }
    pub fn inc_frame(&self) {
        self.frames_drawn.fetch_add(1, Ordering::Relaxed);
        *self.last_paint.write() = Some(Instant::now());
    }
    pub fn set_fps(&self, fps: f32) {
        let v = (fps * 100.0).clamp(0.0, u32::MAX as f32) as u32;
        self.last_fps_times100.store(v, Ordering::Relaxed);
    }
    pub fn set_nav(&self, id: NavigationId) {
        *self.nav_id.write() = Some(id);
    }
    pub fn set_url(&self, url: Option<Url>) {
        *self.url.write() = url;
    }
    pub fn set_title(&self, title: String) {
        *self.title.write() = title;
    }
    pub fn set_pending_downloads(&self, pending: Vec<PendingDownload>) {
        *self.pending_downloads.write() = pending;
    }
    pub(crate) fn set_history(&self, history: &History) {
        *self.history.write() = history.clone();
    }
    pub(crate) fn set_scroll(&self, scroll: Option<(HistoryEntryId, (i32, i32))>) {
        if *self.scroll.read() != scroll {
            *self.scroll.write() = scroll;
        }
    }
    pub fn set_history_flags(&self, back: bool, forward: bool) {
        self.can_go_back.store(back, Ordering::Relaxed);
        self.can_go_forward.store(forward, Ordering::Relaxed);
    }
}
