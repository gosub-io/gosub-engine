//! Answers kept until they expire, whichever upstream gave them.

use crate::{Answer, Name, Purpose, ResolveError, Resolver, Resolving};
use futures_util::future::{FutureExt, Shared};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// How long an answer without a TTL is kept: getaddrinfo gives none.
const NO_TTL: Duration = Duration::from_secs(60);
/// How long "no such name" and "no addresses" are kept.
const NEGATIVE: Duration = Duration::from_secs(30);

/// What the cache keeps, and for how long (`dns.cache.*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CacheRules {
    /// The most names kept; the oldest goes first. 0 keeps nothing.
    pub(crate) max_entries: usize,
    /// How long every answer is kept instead of its TTL; 0 keeps none. Not for the
    /// negative entries, which are kept 30s, nor for an answer expired on arrival, which is
    /// not kept.
    pub(crate) ttl_override: Option<Duration>,
}

impl Default for CacheRules {
    fn default() -> CacheRules {
        CacheRules {
            max_entries: 1000,
            ttl_override: None,
        }
    }
}

/// Keeps what `upstream` answers, by name, and asks it once for lookups of one name that run
/// at the same time. A cached answer says so in `cached` and keeps its `source`.
pub(crate) struct Cache {
    inner: Arc<Inner>,
}

struct Inner {
    upstream: Arc<dyn Resolver>,
    rules: CacheRules,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    entries: HashMap<Key, Entry>,
    /// The names by when they were stored, oldest first.
    order: BTreeMap<u64, Key>,
    /// Counts up for every entry and every query, so each has an id of its own.
    next: u64,
    /// Raised by a flush: a query started before it is not stored.
    generation: u64,
    /// Queries running now. By purpose too: a `Proxy` lookup must not wait on a `Page` lookup
    /// of the same name, which may go through that proxy.
    in_flight: HashMap<(Key, Purpose), (u64, Shared<Resolving>)>,
}

/// A name as the cache keeps it: with its trailing dot apart from without, which a search
/// list may make into another name (`Name` compares the two equal, for the overrides).
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key(Name, bool);

impl Key {
    fn of(name: &Name) -> Key {
        Key(name.clone(), name.is_rooted())
    }
}

struct Entry {
    found: Result<Answer, ResolveError>,
    until: Instant,
    id: u64,
}

impl Cache {
    pub(crate) fn new(upstream: Arc<dyn Resolver>, rules: CacheRules) -> Cache {
        Cache {
            inner: Arc::new(Inner {
                upstream,
                rules,
                state: Mutex::default(),
            }),
        }
    }
}

impl Resolver for Cache {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        let mut state = self.inner.state.lock();
        if let Some(found) = state.get(&Key::of(name), now()) {
            return Box::pin(async move { found });
        }
        let key = (Key::of(name), purpose);
        if let Some((_, running)) = state.in_flight.get(&key) {
            return Box::pin(running.clone());
        }
        state.next += 1;
        let (id, generation) = (state.next, state.generation);
        let query = self.inner.upstream.resolve(name, purpose);
        // Weak: the query sits in `in_flight`, which must not keep the cache alive.
        let inner = Arc::downgrade(&self.inner);
        let guard = Running {
            inner: inner.clone(),
            key: key.clone(),
            id,
        };
        let entry = Key::of(name);
        let settled = async move {
            let found = query.await;
            match inner.upgrade() {
                Some(inner) => inner.settle(entry, purpose, id, generation, found),
                None => found,
            }
        };
        // A task of its own where there is a runtime, so a query whose callers all went away
        // still ends, is stored and leaves `in_flight`. The guard goes with the task: it leaves
        // `in_flight` however the task ends, also when its runtime drops it before it ran.
        let (running, task): (Resolving, _) = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let task = async move {
                    let _guard = guard;
                    let _ = tx.send(settled.await);
                };
                let running = Box::pin(async move {
                    rx.await
                        .unwrap_or_else(|_| Err(ResolveError::Upstream("the lookup did not end".to_string())))
                });
                (running, Some((runtime, task)))
            }
            Err(_) => (
                Box::pin(async move {
                    let _guard = guard;
                    settled.await
                }),
                None,
            ),
        };
        let running = running.shared();
        state.in_flight.insert(key, (id, running.clone()));
        drop(state);
        // Spawned once the lock is let go: a runtime that has shut down drops the task, and so
        // its guard, right here.
        if let Some((runtime, task)) = task {
            drop(runtime.spawn(task));
        }
        Box::pin(running)
    }

    fn blocks(&self, name: &Name) -> bool {
        self.inner.upstream.blocks(name)
    }

    fn flush(&self) {
        let running = {
            let mut state = self.inner.state.lock();
            state.entries.clear();
            state.order.clear();
            state.generation += 1;
            std::mem::take(&mut state.in_flight)
        };
        // Outside the lock: dropping a query drops its guard, which takes the lock.
        drop(running);
        self.inner.upstream.flush();
    }
}

/// Takes a query out of `in_flight` however it ends: answered, failed, panicked or dropped.
/// Otherwise one that never settled would hand its end to every later lookup of the name.
/// A query is only dropped outside the lock, as this takes it.
struct Running {
    inner: Weak<Inner>,
    key: (Key, Purpose),
    id: u64,
}

impl Drop for Running {
    fn drop(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let running = inner.state.lock().take(&self.key, self.id);
        drop(running);
    }
}

impl Inner {
    /// Stores what the query `id` found, if it is kept, and gives it to its callers with the
    /// expiry the cache uses.
    fn settle(
        &self,
        key: Key,
        purpose: Purpose,
        id: u64,
        generation: u64,
        found: Result<Answer, ResolveError>,
    ) -> Result<Answer, ResolveError> {
        let now = now();
        let (found, until) = match found {
            // `lookup` gives this as `NoAddresses`; kept as one.
            Ok(answer) if answer.addrs.is_empty() => (Err(ResolveError::NoAddresses), Some(now + NEGATIVE)),
            // Expired already, as half an answer (one family failed) and a fallback answer are:
            // not kept, override or not.
            Ok(answer) if answer.valid_until.is_some_and(|until| until <= now) => (Ok(answer), None),
            Ok(mut answer) => {
                let until = match self.rules.ttl_override {
                    Some(ttl) => now + ttl,
                    None => answer.valid_until.unwrap_or(now + NO_TTL),
                };
                answer.valid_until = Some(until);
                (Ok(answer), Some(until))
            }
            Err(e @ (ResolveError::NotFound | ResolveError::NoAddresses)) => (Err(e), Some(now + NEGATIVE)),
            // An outage, a setting or the user's block: asked again next time.
            Err(e) => (Err(e), None),
        };
        let mut state = self.state.lock();
        if state.generation != generation {
            return found;
        }
        let running = state.take(&(key.clone(), purpose), id);
        if let Some(until) = until.filter(|until| *until > now) {
            state.insert(key, found.clone(), until, self.rules.max_entries);
        }
        drop(state);
        drop(running);
        found
    }
}

impl State {
    /// Takes the query `id` out of `in_flight`, for the caller to drop once it let go of the
    /// lock.
    fn take(&mut self, key: &(Key, Purpose), id: u64) -> Option<Shared<Resolving>> {
        if self.in_flight.get(key).is_some_and(|(running_id, _)| *running_id == id) {
            return self.in_flight.remove(key).map(|(_, running)| running);
        }
        None
    }

    /// What is kept for `key` and has not expired, marked as cached.
    fn get(&mut self, key: &Key, now: Instant) -> Option<Result<Answer, ResolveError>> {
        let entry = self.entries.get(key)?;
        if entry.until <= now {
            let id = entry.id;
            self.entries.remove(key);
            self.order.remove(&id);
            return None;
        }
        Some(entry.found.clone().map(|answer| Answer { cached: true, ..answer }))
    }

    fn insert(&mut self, key: Key, found: Result<Answer, ResolveError>, until: Instant, max_entries: usize) {
        if max_entries == 0 {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.order.remove(&old.id);
        }
        while self.entries.len() >= max_entries {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.next += 1;
        self.order.insert(self.next, key.clone());
        self.entries.insert(
            key,
            Entry {
                found,
                until,
                id: self.next,
            },
        );
    }
}

/// The time, from tokio's clock: the system's, except in a test that stops it.
fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{name, pending};
    use crate::{lookup, FallbackReason, Source};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Answers every name with what `found` gives, after `gate` opens if there is one, and
    /// counts what it was asked.
    struct Upstream {
        found: Box<dyn Fn() -> Result<Answer, ResolveError> + Send + Sync>,
        gate: Option<Arc<tokio::sync::Semaphore>>,
        asked: Mutex<Vec<(String, Purpose)>>,
        flushed: AtomicUsize,
    }

    impl Upstream {
        fn new(found: impl Fn() -> Result<Answer, ResolveError> + Send + Sync + 'static) -> Arc<Upstream> {
            Arc::new(Upstream {
                found: Box::new(found),
                gate: None,
                asked: Mutex::default(),
                flushed: AtomicUsize::new(0),
            })
        }

        /// Answers 192.0.2.1 with `ttl`, as a DoH server would.
        fn ttl(ttl: Option<Duration>) -> Arc<Upstream> {
            Upstream::new(move || Ok(answer(ttl.map(|ttl| now() + ttl))))
        }

        fn failing(error: ResolveError) -> Arc<Upstream> {
            Upstream::new(move || Err(error.clone()))
        }

        /// As `self`, answering only once the test lets it.
        fn gated(self: Arc<Upstream>) -> (Arc<Upstream>, Arc<tokio::sync::Semaphore>) {
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let mut upstream = Arc::into_inner(self).unwrap();
            upstream.gate = Some(Arc::clone(&gate));
            (Arc::new(upstream), gate)
        }

        fn asked(&self) -> usize {
            self.asked.lock().len()
        }
    }

    impl Resolver for Upstream {
        fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
            self.asked.lock().push((name.to_string(), purpose));
            let (found, gate) = ((self.found)(), self.gate.clone());
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.acquire().await.unwrap().forget();
                }
                found
            })
        }

        fn blocks(&self, _name: &Name) -> bool {
            false
        }

        fn flush(&self) {
            self.flushed.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn answer(valid_until: Option<Instant>) -> Answer {
        Answer {
            addrs: vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 0)],
            valid_until,
            source: Source::Doh,
            cached: false,
        }
    }

    fn cache(upstream: &Arc<Upstream>, max_entries: usize, ttl_override: Option<u64>) -> Cache {
        Cache::new(
            upstream.clone(),
            CacheRules {
                max_entries,
                ttl_override: ttl_override.map(Duration::from_secs),
            },
        )
    }

    async fn advance(secs: u64) {
        tokio::time::advance(Duration::from_secs(secs)).await;
    }

    /// How often `upstream` is asked for a.test by a lookup now, and after `later` seconds.
    async fn asked_after(cache: &Cache, upstream: &Upstream, later: &[u64]) -> Vec<usize> {
        let mut asked = Vec::new();
        for secs in later {
            advance(*secs).await;
            let _ = lookup(cache, "a.test", Purpose::Page).await;
            asked.push(upstream.asked());
        }
        asked
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_is_kept_until_its_ttl_runs_out() {
        let upstream = Upstream::ttl(Some(Duration::from_secs(5)));
        let cache = cache(&upstream, 1000, None);
        // At 0, 4 and 5 seconds: the TTL ends at 5.
        assert_eq!(asked_after(&cache, &upstream, &[0, 4, 1]).await, [1, 1, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_without_a_ttl_is_kept_60s() {
        let upstream = Upstream::ttl(None);
        let cache = cache(&upstream, 1000, None);
        assert_eq!(asked_after(&cache, &upstream, &[0, 59, 1]).await, [1, 1, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cached_answer_says_so_and_keeps_its_source() {
        let upstream = Upstream::ttl(Some(Duration::from_secs(300)));
        let cache = cache(&upstream, 1000, None);
        let first = lookup(&cache, "a.test", Purpose::Page).await.unwrap();
        assert!(!first.cached);
        advance(10).await;
        let again = lookup(&cache, "a.test", Purpose::Page).await.unwrap();
        assert!(again.cached);
        assert_eq!(again.source, Source::Doh);
        assert_eq!(again.addrs, first.addrs);
        assert_eq!(again.valid_until, first.valid_until);
        // The proxy's own lookup of the name reads the same entry.
        assert!(lookup(&cache, "a.test", Purpose::Proxy).await.unwrap().cached);
        assert_eq!(upstream.asked(), 1);
    }

    /// With the override on every answer lives as long as it says, whatever its TTL, and a
    /// cached one says when that is.
    #[tokio::test(start_paused = true)]
    async fn the_ttl_override_replaces_every_ttl() {
        for ttl in [Some(Duration::from_secs(300)), Some(Duration::from_secs(1)), None] {
            let upstream = Upstream::ttl(ttl);
            let cache = cache(&upstream, 1000, Some(10));
            let start = now();
            assert_eq!(asked_after(&cache, &upstream, &[0, 9, 1]).await, [1, 1, 2], "{ttl:?}");
            let answer = lookup(&cache, "a.test", Purpose::Page).await.unwrap();
            assert!(answer.cached, "{ttl:?}");
            assert_eq!(answer.valid_until, Some(start + Duration::from_secs(20)), "{ttl:?}");
        }
    }

    /// An answer that has expired when it comes in is not kept, also with an override.
    #[tokio::test(start_paused = true)]
    async fn an_answer_expired_on_arrival_is_not_kept() {
        for ttl_override in [None, Some(3600)] {
            let upstream = Upstream::ttl(Some(Duration::ZERO));
            let cache = cache(&upstream, 1000, ttl_override);
            assert_eq!(
                asked_after(&cache, &upstream, &[0, 0, 0]).await,
                [1, 2, 3],
                "{ttl_override:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_ttl_override_of_0_keeps_nothing() {
        let upstream = Upstream::ttl(Some(Duration::from_secs(300)));
        let cache = cache(&upstream, 1000, Some(0));
        assert_eq!(asked_after(&cache, &upstream, &[0, 0, 0]).await, [1, 2, 3]);
    }

    /// The override is for answers: "no such name" is kept its 30s, also with an override
    /// of 0 or of an hour.
    #[tokio::test(start_paused = true)]
    async fn the_ttl_override_leaves_a_negative_answer_at_30s() {
        for ttl_override in [Some(0), Some(3600)] {
            let upstream = Upstream::failing(ResolveError::NotFound);
            let cache = cache(&upstream, 1000, ttl_override);
            assert_eq!(
                asked_after(&cache, &upstream, &[0, 29, 1]).await,
                [1, 1, 2],
                "{ttl_override:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_such_name_and_no_addresses_are_kept_30s() {
        for error in [ResolveError::NotFound, ResolveError::NoAddresses] {
            let upstream = Upstream::failing(error.clone());
            let cache = cache(&upstream, 1000, None);
            assert_eq!(lookup(&cache, "a.test", Purpose::Page).await, Err(error.clone()));
            assert_eq!(asked_after(&cache, &upstream, &[29, 1]).await, [1, 2], "{error:?}");
            assert_eq!(lookup(&cache, "a.test", Purpose::Page).await, Err(error));
        }
        // An answer with no addresses in it is the same thing.
        let upstream = Upstream::new(|| {
            Ok(Answer {
                addrs: Vec::new(),
                ..answer(None)
            })
        });
        let cache = cache(&upstream, 1000, None);
        assert_eq!(
            lookup(&cache, "a.test", Purpose::Page).await,
            Err(ResolveError::NoAddresses)
        );
        assert_eq!(asked_after(&cache, &upstream, &[29, 1]).await, [1, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_outage_a_setting_or_a_block_is_not_kept() {
        for error in [
            ResolveError::Timeout,
            ResolveError::Upstream("refused".into()),
            ResolveError::Misconfigured("dns.mode: x".into()),
            ResolveError::Blocked,
            ResolveError::InvalidName,
            // Not kept: it would hide the answer once the user gave it.
            pending(FallbackReason::Unreachable),
        ] {
            let upstream = Upstream::failing(error.clone());
            let cache = cache(&upstream, 1000, Some(3600));
            assert_eq!(asked_after(&cache, &upstream, &[0, 0, 1]).await, [1, 2, 3], "{error:?}");
        }
    }

    /// Past `max_entries` the name stored first goes, even when it was asked for since.
    #[tokio::test(start_paused = true)]
    async fn the_oldest_name_goes_first_past_the_size() {
        let upstream = Upstream::ttl(None);
        let cache = cache(&upstream, 2, None);
        for host in ["a.test", "b.test", "a.test", "c.test", "b.test", "c.test"] {
            lookup(&cache, host, Purpose::Page).await.unwrap();
        }
        let asked: Vec<String> = upstream.asked.lock().iter().map(|(name, _)| name.clone()).collect();
        assert_eq!(asked, ["a.test", "b.test", "c.test"]);
        lookup(&cache, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(upstream.asked(), 4, "a.test was not dropped for c.test");
    }

    #[tokio::test(start_paused = true)]
    async fn a_size_of_0_keeps_nothing() {
        let upstream = Upstream::ttl(None);
        let cache = cache(&upstream, 0, None);
        assert_eq!(asked_after(&cache, &upstream, &[0, 0]).await, [1, 2]);
    }

    /// Lookups of one name at the same time reach the upstream once, and each gets the
    /// answer or the error; also with a size of 0, which keeps nothing.
    #[tokio::test(start_paused = true)]
    async fn lookups_of_one_name_at_once_share_one_query() {
        for (found, max_entries) in [
            (Ok(answer(None)), 1000),
            (Ok(answer(None)), 0),
            (Err(ResolveError::Timeout), 1000),
        ] {
            let expect = found.clone();
            let (upstream, gate) = Upstream::new(move || found.clone()).gated();
            let cache = Arc::new(cache(&upstream, max_entries, None));
            let lookups: Vec<_> = (0..30)
                .map(|_| {
                    let cache = Arc::clone(&cache);
                    tokio::spawn(async move { lookup(&*cache, "a.test", Purpose::Page).await })
                })
                .collect();
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            // Enough for every lookup, so one that went upstream on its own fails the count
            // below instead of hanging.
            gate.add_permits(30);
            for lookup in lookups {
                let got = lookup.await.unwrap();
                assert_eq!(got.as_ref().map(|a| &a.addrs), expect.as_ref().map(|a| &a.addrs));
            }
            assert_eq!(upstream.asked(), 1, "{expect:?} size {max_entries}");
        }
    }

    /// The proxy's own lookup does not wait on a page's lookup of the same name, which may
    /// go through that proxy.
    #[tokio::test(start_paused = true)]
    async fn a_proxy_lookup_does_not_wait_on_a_page_lookup() {
        let (upstream, gate) = Upstream::ttl(None).gated();
        let cache = Arc::new(cache(&upstream, 1000, None));
        let page = tokio::spawn({
            let cache = Arc::clone(&cache);
            async move { lookup(&*cache, "proxy.test", Purpose::Page).await }
        });
        tokio::task::yield_now().await;
        let proxy = tokio::spawn({
            let cache = Arc::clone(&cache);
            async move { lookup(&*cache, "proxy.test", Purpose::Proxy).await }
        });
        tokio::task::yield_now().await;
        assert_eq!(
            *upstream.asked.lock(),
            [
                ("proxy.test".to_string(), Purpose::Page),
                ("proxy.test".to_string(), Purpose::Proxy)
            ]
        );
        gate.add_permits(2);
        assert!(proxy.await.unwrap().is_ok());
        assert!(page.await.unwrap().is_ok());
    }

    /// A lookup whose caller went away still ends and is kept.
    #[tokio::test(start_paused = true)]
    async fn a_query_whose_caller_went_away_is_still_kept() {
        let (upstream, gate) = Upstream::ttl(None).gated();
        let cache = cache(&upstream, 1000, None);
        let gone = cache.resolve(&name("a.test"), Purpose::Page);
        drop(gone);
        gate.add_permits(2);
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(lookup(&cache, "a.test", Purpose::Page).await.unwrap().cached);
        assert_eq!(upstream.asked(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn flush_empties_the_cache_and_is_passed_on() {
        let upstream = Upstream::ttl(None);
        let cache = cache(&upstream, 1000, None);
        lookup(&cache, "a.test", Purpose::Page).await.unwrap();
        cache.flush();
        assert_eq!(upstream.flushed.load(Ordering::SeqCst), 1);
        assert!(!lookup(&cache, "a.test", Purpose::Page).await.unwrap().cached);
        assert_eq!(upstream.asked(), 2);
    }

    /// An answer asked for before a flush is not stored after it: the flush may be for a
    /// change it predates.
    #[tokio::test(start_paused = true)]
    async fn an_answer_from_before_a_flush_is_not_kept() {
        let (upstream, gate) = Upstream::ttl(None).gated();
        let cache = Arc::new(cache(&upstream, 1000, None));
        let running = tokio::spawn({
            let cache = Arc::clone(&cache);
            async move { lookup(&*cache, "a.test", Purpose::Page).await }
        });
        tokio::task::yield_now().await;
        cache.flush();
        gate.add_permits(2);
        assert!(running.await.unwrap().is_ok());
        assert!(!lookup(&*cache, "a.test", Purpose::Page).await.unwrap().cached);
        assert_eq!(upstream.asked(), 2);
    }

    /// Fails its first lookup by panicking, as a bug in a resolver below would, and answers
    /// after that.
    #[derive(Default)]
    struct PanicsOnce {
        asked: AtomicUsize,
    }

    impl Resolver for PanicsOnce {
        fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
            let first = self.asked.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move {
                assert!(!first, "the first lookup panics");
                Ok(answer(None))
            })
        }

        fn blocks(&self, _name: &Name) -> bool {
            false
        }

        fn flush(&self) {}
    }

    /// A query that ends without an answer, here by a panic, is not handed to the next lookup
    /// of the name: that one asks again.
    #[tokio::test(start_paused = true)]
    async fn a_query_that_panicked_is_asked_again() {
        let upstream = Arc::new(PanicsOnce::default());
        let cache = Cache::new(upstream.clone(), CacheRules::default());
        let first = lookup(&cache, "a.test", Purpose::Page).await;
        assert!(matches!(first, Err(ResolveError::Upstream(_))), "{first:?}");
        let again = lookup(&cache, "a.test", Purpose::Page).await.unwrap();
        assert!(!again.cached);
        assert_eq!(upstream.asked.load(Ordering::SeqCst), 2);
    }

    /// Without a runtime the query runs in the caller's future, which `in_flight` holds until
    /// it ends. A query left there does not keep the cache alive.
    #[test]
    fn a_query_left_without_a_runtime_does_not_keep_the_cache() {
        let (upstream, _gate) = Upstream::ttl(None).gated();
        let cache = cache(&upstream, 1000, None);
        let held = Arc::downgrade(&cache.inner);
        drop(cache.resolve(&name("a.test"), Purpose::Page));
        assert_eq!(cache.inner.state.lock().in_flight.len(), 1);
        drop(cache);
        assert_eq!(held.strong_count(), 0, "the query kept the cache alive");
    }

    /// A flush drops the queries running, and a query's guard takes the lock when it goes:
    /// that must not happen with the lock held. Without a runtime the flush is what drops it.
    #[test]
    fn a_flush_that_drops_a_running_query_does_not_hang() {
        let (upstream, _gate) = Upstream::ttl(None).gated();
        let cache = cache(&upstream, 1000, None);
        let mut gone = cache.resolve(&name("a.test"), Purpose::Page);
        assert!((&mut gone).now_or_never().is_none());
        drop(gone);
        let (done, flushed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            cache.flush();
            done.send(()).unwrap();
        });
        assert!(
            flushed.recv_timeout(Duration::from_secs(10)).is_ok(),
            "the flush hangs on the lock"
        );
    }

    /// A query whose runtime went away before it ran leaves `in_flight` with its task: the
    /// first lookup on another runtime asks again instead of getting its error.
    #[test]
    fn a_query_whose_runtime_went_away_is_asked_again() {
        let upstream = Upstream::ttl(None);
        let cache = cache(&upstream, 1000, None);
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let never_ran = {
            let _runtime = runtime.enter();
            cache.resolve(&name("a.test"), Purpose::Page)
        };
        drop(runtime);
        drop(never_ran);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let again = lookup(&cache, "a.test", Purpose::Page).await.unwrap();
            assert!(!again.cached);
        });
        assert_eq!(upstream.asked(), 2);
    }

    /// A lookup on a runtime that has shut down: the task is dropped as it is spawned, and
    /// with it the guard, which takes the lock `resolve` held.
    #[test]
    fn a_lookup_on_a_runtime_that_shut_down_does_not_hang() {
        let upstream = Upstream::ttl(None);
        let cache = cache(&upstream, 1000, None);
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let handle = runtime.handle().clone();
        drop(runtime);
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _runtime = handle.enter();
            let found = cache.resolve(&name("a.test"), Purpose::Page).now_or_never();
            done.send(found).unwrap();
        });
        let found = ended
            .recv_timeout(Duration::from_secs(10))
            .expect("the lookup hangs on the lock");
        assert!(matches!(found, Some(Err(ResolveError::Upstream(_)))), "{found:?}");
    }

    /// `a.test.` and `a.test` are kept apart: a search list may make the second into another
    /// name. `A.test.` and `a.test.` are one.
    #[tokio::test(start_paused = true)]
    async fn a_rooted_name_is_kept_apart_from_the_name_without_its_dot() {
        let upstream = Upstream::ttl(None);
        let cache = cache(&upstream, 1000, None);
        lookup(&cache, "A.test.", Purpose::Page).await.unwrap();
        assert!(!lookup(&cache, "a.test", Purpose::Page).await.unwrap().cached);
        assert!(lookup(&cache, "a.test.", Purpose::Page).await.unwrap().cached);
        assert!(lookup(&cache, "a.test", Purpose::Page).await.unwrap().cached);
        assert_eq!(upstream.asked(), 2);
    }

    /// Nor does one wait on a query for the other that is still running.
    #[tokio::test(start_paused = true)]
    async fn a_rooted_name_does_not_share_a_running_query() {
        let (upstream, gate) = Upstream::ttl(None).gated();
        let cache = cache(&upstream, 1000, None);
        let plain = cache.resolve(&name("a.test"), Purpose::Page);
        let rooted = cache.resolve(&name("a.test."), Purpose::Page);
        assert_eq!(upstream.asked(), 2);
        gate.add_permits(2);
        assert!(!plain.await.unwrap().cached);
        assert!(!rooted.await.unwrap().cached);
    }
}
