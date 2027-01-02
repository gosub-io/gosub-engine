//! Resident renderers, one per tab.
//!
//! A tab that navigates to another site (Chromium's: scheme + eTLD+1, see [`super::site`]) or
//! closes leaves its process, which is shut down. A process that died is noticed on the next
//! request for it and replaced. Over the memory limit, the renderers of the tabs hidden longest
//! are shut down; such a tab loads its page again when it is shown.

use crate::fork_server::client::{ForkServer, ResidentRenderer};
use crate::tab::TabId;
use crate::zone::ZoneId;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What one renderer process serves.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RendererKey {
    pub zone: ZoneId,
    pub site: String,
}

/// One running renderer, for anyone listing the pool.
#[derive(Clone, Debug)]
pub struct RendererStatus {
    pub key: RendererKey,
    pub tab: TabId,
    pub pid: i32,
    /// Resident set and data segment in KiB, from `/proc`, when readable.
    pub rss_kb: Option<u64>,
    pub data_kb: Option<u64>,
}

/// The fields of `/proc/<pid>/status` or `/proc/meminfo` in KiB, in the order of `names`.
fn read_kb<const N: usize>(path: &str, names: [&str; N]) -> Option<[u64; N]> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut out = [0; N];
    for (value, name) in out.iter_mut().zip(names) {
        *value = text
            .lines()
            .find(|l| l.starts_with(name))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()?;
    }
    Some(out)
}

/// `VmRSS` and `VmData` of a process in KiB, from `/proc/<pid>/status`.
pub fn memory_of(pid: i32) -> Option<(u64, u64)> {
    read_kb(&format!("/proc/{pid}/status"), ["VmRSS:", "VmData:"]).map(|[rss, data]| (rss, data))
}

/// A process's own (anonymous) memory in KiB. Of a renderer that includes the pages it still
/// shares with the fork server; `smaps_rollup`, which tells them apart, is not readable for a
/// process that is not dumpable.
fn anonymous_kb(pid: i32) -> u64 {
    read_kb(&format!("/proc/{pid}/status"), ["RssAnon:"]).map_or(0, |[kb]| kb)
}

/// The default memory limit of the pool in bytes: a quarter of the machine's memory, or none
/// when that is not known.
pub fn default_memory_limit() -> u64 {
    read_kb("/proc/meminfo", ["MemTotal:"]).map_or(u64::MAX, |[kb]| kb * 1024 / 4)
}

pub struct RendererPool {
    fork_server: Arc<Mutex<ForkServer>>,
    state: Mutex<State>,
    /// When [`Self::sweep_dead`] last looked; it is called per frame per tab.
    last_sweep: Mutex<Option<Instant>>,
    /// When the memory limit was last checked.
    last_limit_check: Mutex<Option<Instant>>,
    /// When memory was last reported to the firehose.
    last_memory_report: Mutex<Option<Instant>>,
    /// Where a crash is announced (`EngineEvent::RendererCrashed`), if the
    /// pool belongs to an engine.
    events: Option<crate::engine::types::EventChannel>,
    /// How much memory all renderers together may have, in bytes; read at each check.
    memory_limit: Box<dyn Fn() -> u64 + Send + Sync>,
}

#[derive(Default)]
struct State {
    renderers: HashMap<TabId, Placed>,
    /// The tabs on screen. One that is not in here is hidden.
    shown: HashSet<TabId>,
    /// A renderer was let go of while busy; its exit needs collecting later.
    needs_reap: bool,
}

/// A tab's renderer. `pid` and `dead` are kept next to it so that no one waits on a renderer
/// that is mid-exchange to read them.
struct Placed {
    key: RendererKey,
    renderer: Arc<Mutex<ResidentRenderer>>,
    pid: i32,
    dead: Arc<AtomicBool>,
    /// Since when its tab is not shown, for the memory limit.
    hidden_since: Option<Instant>,
}

/// Whether `interval` has passed since `last`, which is then set to now.
fn due(last: &Mutex<Option<Instant>>, interval: Duration) -> bool {
    let mut last = last.lock();
    if last.is_some_and(|t| t.elapsed() < interval) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

/// The tabs whose renderers go to bring `total` within `limit`: those hidden longest first.
/// `hidden` has each hidden tab, since when, and what its renderer uses.
fn over_limit(mut hidden: Vec<(TabId, Instant, u64)>, mut total: u64, limit: u64) -> Vec<TabId> {
    hidden.sort_by_key(|(_, since, _)| *since);
    let mut out = Vec::new();
    for (tab, _, size) in hidden {
        if total <= limit {
            break;
        }
        total = total.saturating_sub(size);
        out.push(tab);
    }
    out
}

impl std::fmt::Debug for RendererPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RendererPool")
            .field("renderers", &self.state.lock().renderers.len())
            .finish_non_exhaustive()
    }
}

impl RendererPool {
    pub fn new(fork_server: Arc<Mutex<ForkServer>>, events: Option<crate::engine::types::EventChannel>) -> Self {
        Self {
            fork_server,
            state: Mutex::new(State::default()),
            last_sweep: Mutex::new(None),
            last_limit_check: Mutex::new(None),
            last_memory_report: Mutex::new(None),
            events,
            memory_limit: Box::new(default_memory_limit),
        }
    }

    /// With `limit` as the memory limit, in bytes, instead of [`default_memory_limit`].
    pub fn with_memory_limit(mut self, limit: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        self.memory_limit = Box::new(limit);
        self
    }

    pub fn fork_server(&self) -> &Arc<Mutex<ForkServer>> {
        &self.fork_server
    }

    /// The renderer of `tab` for `site`: spawned if it has none, and replaced if it died or is
    /// for another site. Requests to one process are strictly serial: the caller holds the
    /// returned lock for the render.
    pub fn renderer_for(&self, zone: ZoneId, site: &str, tab: TabId) -> anyhow::Result<Arc<Mutex<ResidentRenderer>>> {
        self.renderer_for_live(zone, site, tab, &|| true)
    }

    /// [`Self::renderer_for`] for a caller that may be out of date: a pass
    /// thread the tab started for a page it has since navigated away from,
    /// or before it closed. `current` turns false before the tab replaces
    /// its page or is released, and is read under the pool lock before the
    /// tab's renderer is touched and again right before a new one is
    /// registered (a spawn lets the lock go in between), so a late ask
    /// neither drags the tab back to an old site nor registers a closed one
    /// again (nothing would release it a second time).
    pub fn renderer_for_live(
        &self,
        zone: ZoneId,
        site: &str,
        tab: TabId,
        current: &dyn Fn() -> bool,
    ) -> anyhow::Result<Arc<Mutex<ResidentRenderer>>> {
        let key = RendererKey {
            zone,
            site: site.to_string(),
        };
        let mut state = self.state.lock();
        if !current() {
            anyhow::bail!("the page this was for is gone");
        }
        if let Some(renderer) = self.placed(&mut state, tab, &key) {
            return Ok(renderer);
        }

        // Spawning is a round trip to the fork server: other tabs' lookups must
        // not wait on it, so the pool lock is let go and retaken. Two requests
        // of one tab racing both spawn; the loser's renderer is dropped unused.
        drop(state);
        // The `ps` name wants the host, not the scheme.
        let label = site.rsplit("://").next().unwrap_or(site);
        let spawned = self.fork_server.lock().spawn_renderer(label)?;
        let mut state = self.state.lock();
        // Again under the lock, after the spawn (which let it go).
        if !current() {
            state.needs_reap = true;
            anyhow::bail!("the page this was for is gone");
        }
        if let Some(renderer) = self.placed(&mut state, tab, &key) {
            state.needs_reap = true;
            return Ok(renderer);
        }
        let hidden_since = (!state.shown.contains(&tab)).then(Instant::now);
        let (pid, dead) = (spawned.pid(), spawned.dead_flag());
        let renderer = Arc::new(Mutex::new(spawned));
        state.renderers.insert(
            tab,
            Placed {
                key,
                renderer: Arc::clone(&renderer),
                pid,
                dead,
                hidden_since,
            },
        );
        drop(state);
        self.enforce_memory_limit();
        Ok(renderer)
    }

    /// The live renderer `tab` has for `key`. One that died or is for another site goes.
    fn placed(&self, state: &mut State, tab: TabId, key: &RendererKey) -> Option<Arc<Mutex<ResidentRenderer>>> {
        let placed = state.renderers.get(&tab)?;
        // Lock-free on purpose: the pool lock is held, and a renderer that
        // died mid-exchange is exactly one whose lock is still taken by the
        // failing exchange - it must be replaced now, not handed out again.
        if placed.dead.load(Ordering::Acquire) {
            self.bury(state, tab);
            return None;
        }
        if placed.key != *key {
            self.discard(state, tab);
            return None;
        }
        Some(Arc::clone(&placed.renderer))
    }

    /// Whether `tab` has a renderer.
    pub fn has_renderer(&self, tab: TabId) -> bool {
        self.state.lock().renderers.contains_key(&tab)
    }

    /// `tab` needs its renderer no more: shut it down.
    pub fn release(&self, tab: TabId) {
        self.discard(&mut self.state.lock(), tab);
    }

    /// `tab` came on screen, or left it. A tab that was never shown is hidden, and so is one
    /// that closed.
    pub fn set_shown(&self, tab: TabId, shown: bool) {
        let mut state = self.state.lock();
        let changed = if shown {
            state.shown.insert(tab)
        } else {
            state.shown.remove(&tab)
        };
        if let Some(placed) = state.renderers.get_mut(&tab).filter(|_| changed) {
            placed.hidden_since = (!shown).then(Instant::now);
        }
    }

    /// Shut down the renderers of the tabs hidden longest while all together use more than the
    /// limit. Not one that is in use, nor that of a tab on screen. Looks once a second.
    fn enforce_memory_limit(&self) {
        if !due(&self.last_limit_check, Duration::from_secs(1)) {
            return;
        }
        // The `/proc` reads happen after the lock is released.
        let listed: Vec<(TabId, i32, Option<Instant>)> = {
            let state = self.state.lock();
            let listed = state.renderers.iter().map(|(tab, r)| (*tab, r.pid, r.hidden_since));
            listed.collect()
        };
        let inherited = self.fork_server.lock().pid().map_or(0, |pid| anonymous_kb(pid as i32));
        let mut total = 0;
        let mut hidden = Vec::new();
        for (tab, pid, since) in &listed {
            let size = anonymous_kb(*pid).saturating_sub(inherited) * 1024;
            total += size;
            hidden.extend(since.map(|since| (*tab, since, size)));
        }
        let limit = (self.memory_limit)();
        let mut state = self.state.lock();
        // it may have been shown, replaced or asked for since
        hidden.retain(|(tab, since, _)| {
            state
                .renderers
                .get(tab)
                .is_some_and(|r| r.hidden_since == Some(*since) && Arc::strong_count(&r.renderer) == 1)
        });
        for tab in over_limit(hidden, total, limit) {
            log::info!(
                "the renderers use {} MiB, over the limit of {} MiB: letting go of that of hidden tab {tab:?}",
                total >> 20,
                limit >> 20
            );
            self.discard(&mut state, tab);
        }
    }

    /// Notice renderers that died since the last look - a closed link, seen
    /// without sending anything - and replace them on their tabs' next
    /// request, announcing each now rather than then. Cheap enough to call
    /// per frame: it actually looks at most every quarter second, and skips
    /// a renderer that is busy with an exchange (one that dies mid-exchange
    /// is found by the exchange). Returns how many were found dead.
    pub fn sweep_dead(&self) -> usize {
        if !due(&self.last_sweep, Duration::from_millis(250)) {
            return 0;
        }
        let mut state = self.state.lock();
        let dead: Vec<TabId> = state
            .renderers
            .iter()
            .filter(|(_, placed)| placed.renderer.try_lock().is_some_and(|mut r| !r.check_alive()))
            .map(|(tab, _)| *tab)
            .collect();
        for tab in &dead {
            self.bury(&mut state, *tab);
        }
        if std::mem::take(&mut state.needs_reap) {
            self.fork_server.lock().reap_exited();
        }
        drop(state);
        self.enforce_memory_limit();
        self.report_memory();
        dead.len()
    }

    /// Every renderer's memory onto the firehose, every couple of seconds -
    /// what a long session does to a long-lived process.
    fn report_memory(&self) {
        if !crate::telemetry::enabled() || !due(&self.last_memory_report, Duration::from_secs(2)) {
            return;
        }
        for status in self.snapshot() {
            crate::telemetry::emit(
                "renderer.memory",
                serde_json::json!({
                    "pid": status.pid,
                    "site": status.key.site,
                    "tab": status.tab.to_string(),
                    "rss_kb": status.rss_kb,
                    "data_kb": status.data_kb,
                }),
            );
        }
    }

    /// The renderer of `tab` was found dead: drop it, reap it, and say so.
    fn bury(&self, state: &mut State, tab: TabId) {
        let Some(key) = state.renderers.get(&tab).map(|placed| placed.key.clone()) else {
            return;
        };
        log::warn!(
            "renderer for {} in zone {:?} died; its tab gets a fresh one",
            key.site,
            key.zone
        );
        self.discard(state, tab);
        if let Some(events) = &self.events {
            let _ = events.send(crate::engine::events::EngineEvent::RendererCrashed {
                zone_id: key.zone,
                site: key.site,
                tabs: vec![tab],
                error: "renderer process died".into(),
            });
        }
    }

    /// Kill every renderer serving `site`, in any zone, the way a crash
    /// would; returns how many were told to die. Their tabs recover on their
    /// next render. For tests.
    pub fn crash_renderers_for_test(&self, site: &str) -> usize {
        let state = self.state.lock();
        let mut count = 0;
        for placed in state.renderers.values().filter(|placed| placed.key.site == site) {
            placed.renderer.lock().crash_for_test();
            count += 1;
        }
        count
    }

    /// The escape audit in the fork server, a renderer forked for it, and
    /// every resident renderer, labelled.
    pub fn audit(&self) -> Vec<(String, anyhow::Result<gosub_sandbox::audit::AuditReport>)> {
        let mut out = Vec::new();
        {
            let mut server = self.fork_server.lock();
            out.push(("fork-server".to_string(), server.audit()));
            out.push(("forked renderer".to_string(), server.audit_forked_renderer()));
        }
        let renderers: Vec<(String, Arc<Mutex<ResidentRenderer>>)> = {
            let state = self.state.lock();
            let listed = state.renderers.values();
            listed.map(|r| (r.key.site.clone(), Arc::clone(&r.renderer))).collect()
        };
        for (site, renderer) in renderers {
            out.push((format!("renderer {site}"), renderer.lock().audit()));
        }
        out
    }

    /// Every running renderer and the tab it is for.
    pub fn snapshot(&self) -> Vec<RendererStatus> {
        // The `/proc` reads happen after the lock is released.
        let mut out: Vec<RendererStatus> = {
            let state = self.state.lock();
            let listed = state.renderers.iter().map(|(tab, placed)| RendererStatus {
                key: placed.key.clone(),
                tab: *tab,
                pid: placed.pid,
                rss_kb: None,
                data_kb: None,
            });
            listed.collect()
        };
        for status in &mut out {
            (status.rss_kb, status.data_kb) = memory_of(status.pid).unzip();
        }
        out.sort_by(|a, b| (&a.key.site, a.pid).cmp(&(&b.key.site, b.pid)));
        out
    }

    /// Shut every renderer down (engine shutdown).
    pub fn shutdown_all(&self) {
        let mut state = self.state.lock();
        let tabs: Vec<TabId> = state.renderers.keys().copied().collect();
        for tab in tabs {
            self.discard(&mut state, tab);
        }
    }

    fn discard(&self, state: &mut State, tab: TabId) {
        let Some(placed) = state.renderers.remove(&tab) else {
            return;
        };
        match placed.renderer.try_lock() {
            Some(mut guard) => guard.shutdown(),
            // Busy with an exchange: the thread running it holds the last
            // handle, and dropping that kills the process (see
            // `ResidentRenderer`'s `Drop`). Its exit is collected by the sweep.
            None => {
                state.needs_reap = true;
                return;
            }
        }
        self.fork_server.lock().reap_exited();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_renderers_of_the_tabs_hidden_longest_go_until_the_rest_fits() {
        let start = Instant::now();
        let [a, b, c] = [(); 3].map(|()| TabId::new());
        let at = |secs| start + Duration::from_secs(secs);
        // b was hidden first; 40 is used by tabs on screen
        let hidden = || vec![(a, at(2), 10), (b, at(1), 20), (c, at(3), 30)];
        for (limit, expected) in [
            (100, vec![]),
            (99, vec![b]),
            (80, vec![b]),
            (79, vec![b, a]),
            (41, vec![b, a, c]),
            (10, vec![b, a, c]),
        ] {
            assert_eq!(over_limit(hidden(), 100, limit), expected, "{limit}");
        }
        assert_eq!(over_limit(Vec::new(), 100, 10), vec![], "only tabs on screen");
    }

    #[test]
    fn memory_is_read_from_proc() {
        let me = std::process::id() as i32;
        let (rss, data) = memory_of(me).expect("status");
        assert!(rss > 0 && data > 0);
        assert!((1..=rss).contains(&anonymous_kb(me)));
        assert_eq!(anonymous_kb(-1), 0);
        assert!((1..u64::MAX).contains(&default_memory_limit()));
    }
}
