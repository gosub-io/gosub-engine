//! Cookie store infrastructure.
//!
//! A cookie store is a persistence backend for per-zone cookie jars
//! ([`JsonCookieStore`], [`SqliteCookieStore`], [`InMemoryCookieStore`]). Zones only
//! hold a [`CookieJarHandle`]; they never hold a store. Providing a `cookie_store` in
//! `ZoneServices` makes the engine wrap the zone's jar (via [`CookieStore::jar_for`])
//! in a [`PersistentCookieJar`](crate::engine::cookies::PersistentCookieJar) that
//! snapshots to the store on every mutation; providing a `cookie_jar` directly gives
//! an ephemeral/private zone with no persistence.
//!
//! Persistent cookies (SQLite):
//! ```rust,no_run
//! use std::sync::Arc;
//! use gosub_engine::GosubEngine;
//! use gosub_engine::zone::{DnsCache, ZoneConfig, ZoneServices};
//! use gosub_engine::storage::{StorageService, InMemoryLocalStore, InMemorySessionStore, PartitionPolicy};
//! use gosub_engine::cookies::SqliteCookieStore;
//! # use tokio::sync::mpsc;
//!
//! # async fn demo(mut engine: GosubEngine) -> anyhow::Result<()> {
//! let services = ZoneServices {
//!     storage: Arc::new(StorageService::new(
//!         Arc::new(InMemoryLocalStore::new()),
//!         Arc::new(InMemorySessionStore::new()),
//!     )),
//!     cookie_store: Some(SqliteCookieStore::new("cookies.db".into())?.into()),
//!     cookie_jar: None, // engine will attach a PersistentCookieJar that snapshots to the store
//!     partition_policy: PartitionPolicy::None,
//!     places: None,
//!     dns_cache: DnsCache::Shared,
//! };
//! let _zone = engine.zone_builder().services(services).create()?;
//! # Ok(()) }
//! ```
//!
//! Ephemeral/private cookies (in-memory jar, no persistence):
//! ```rust,no_run
//! use std::sync::Arc;
//! use gosub_engine::GosubEngine;
//! use gosub_engine::zone::{DnsCache, ZoneConfig, ZoneServices};
//! use gosub_engine::storage::{StorageService, InMemoryLocalStore, InMemorySessionStore, PartitionPolicy};
//! use gosub_engine::cookies::DefaultCookieJar;
//! # use tokio::sync::mpsc;
//!
//! # async fn demo(mut engine: GosubEngine) -> anyhow::Result<()> {
//! let services = ZoneServices {
//!     storage: Arc::new(StorageService::new(
//!         Arc::new(InMemoryLocalStore::new()),
//!         Arc::new(InMemorySessionStore::new()),
//!     )),
//!     cookie_store: None,
//!     cookie_jar: Some(DefaultCookieJar::new().into()),
//!     partition_policy: PartitionPolicy::None,
//!     places: None,
//!     dns_cache: DnsCache::Shared,
//! };
//! let _zone = engine.zone_builder().services(services).create()?;
//! # Ok(()) }
//! ```
//!
//! Per-zone override (e.g. a JSON file for a "private" profile):
//! ```rust,no_run
//! use std::sync::Arc;
//! use gosub_engine::GosubEngine;
//! use gosub_engine::zone::{DnsCache, ZoneConfig, ZoneServices};
//! use gosub_engine::storage::{StorageService, InMemoryLocalStore, InMemorySessionStore, PartitionPolicy};
//! use gosub_engine::cookies::JsonCookieStore;
//! # use tokio::sync::mpsc;
//!
//! # async fn demo(mut engine: GosubEngine) -> anyhow::Result<()> {
//! let services = ZoneServices {
//!     storage: Arc::new(StorageService::new(
//!         Arc::new(InMemoryLocalStore::new()),
//!         Arc::new(InMemorySessionStore::new()),
//!     )),
//!     cookie_store: Some(JsonCookieStore::new("private-cookies.json".into())?.into()),
//!     cookie_jar: None,
//!     partition_policy: PartitionPolicy::None,
//!     places: None,
//!     dns_cache: DnsCache::Shared,
//! };
//! let _zone = engine.zone_builder().services(services).create()?;
//! # Ok(()) }
//! ```
mod in_memory;
mod json;
mod sqlite;

use crate::engine::cookies::cookie_jar::DefaultCookieJar;
use crate::engine::cookies::cookies::{CookieJarHandle, WeakCookieStore};
use crate::engine::cookies::persistent_cookie_jar::PersistentCookieJar;
use crate::engine::zone::ZoneId;
use parking_lot::RwLock;
use std::collections::HashMap;

/// In-memory cookie store
pub use in_memory::InMemoryCookieStore;
/// File-backed JSON cookie store (one file for all zones).
pub use json::JsonCookieStore;
/// SQLite-backed cookie store (one database for all zones).
pub use sqlite::SqliteCookieStore;

/// A cookie store mints per-zone cookie jars and (optionally) persists them.
///
/// Zones never store a `CookieStore`; they only hold a [`CookieJarHandle`].
/// Implementations must be `Send + Sync` and safe for concurrent use.
pub trait CookieStore: Send + Sync {
    /// Returns (or lazily creates) the cookie jar handle for `zone_id`.
    ///
    /// Must return the same logical jar instance for a given `zone_id` across calls
    /// so all holders observe consistent state; after `remove_zone`/`release_zone` a
    /// subsequent call provisions a fresh jar. Returns `None` only when provisioning
    /// fails irrecoverably.
    fn jar_for(&self, zone_id: ZoneId) -> Option<CookieJarHandle>;

    /// Persists the cookie state for `zone_id` from a snapshot, so the store needs
    /// no reference to the live jar. Best-effort; must not panic.
    fn persist_zone_from_snapshot(&self, zone_id: ZoneId, snapshot: &DefaultCookieJar);

    /// Removes all persisted cookie data for `zone_id`, including any internal cache
    /// for the zone. Idempotent; must not panic.
    fn remove_zone(&self, zone_id: ZoneId);

    /// Releases the in-memory jar for a closed zone: persists a final snapshot and
    /// evicts the cache entry, leaving durable data intact for when the zone reopens.
    /// Contrast with [`CookieStore::remove_zone`], which deletes the persisted data.
    /// Idempotent; must not panic.
    fn release_zone(&self, zone_id: ZoneId);

    /// Persists all known zone jars; called during graceful shutdown or at explicit
    /// flush points. Best-effort; must not panic.
    fn persist_all(&self);
}

/// Shared `jar_for` implementation for persisting stores (JSON, SQLite).
///
/// Returns the cached jar for `zone_id` when present; otherwise calls `load` for the
/// zone's persisted state, holds it to a jar's limits (see
/// [`DefaultCookieJar::enforce_limits`]), wraps it in a [`PersistentCookieJar`] bound to
/// `store_self` (so every mutation writes back to the store), and caches the handle.
pub(crate) fn provision_persistent_jar(
    jars: &RwLock<HashMap<ZoneId, CookieJarHandle>>,
    store_self: &WeakCookieStore,
    zone_id: ZoneId,
    load: impl FnOnce() -> DefaultCookieJar,
) -> Option<CookieJarHandle> {
    if let Some(jar) = jars.read().get(&zone_id) {
        return Some(jar.clone());
    }

    let mut loaded = load();
    loaded.enforce_limits();
    let inner: CookieJarHandle = loaded.into();
    let handle = CookieJarHandle::new(PersistentCookieJar::bound_to(zone_id, inner, store_self.clone()));

    // Re-check under the write lock: another thread may have provisioned this zone's jar between
    // our read miss and now. Every `PersistentCookieJar` snapshots the whole jar back to the store,
    // so two live handles for one zone would make concurrent mutations last-write-wins and drop
    // cookies. Return the already-cached handle if present; only the loser's `load()` is wasted.
    let mut guard = jars.write();
    if let Some(existing) = guard.get(&zone_id) {
        return Some(existing.clone());
    }
    guard.insert(zone_id, handle.clone());
    Some(handle)
}

/// Shared `release_zone` cache eviction for persisting stores (JSON, SQLite).
///
/// Removes the zone's jar from the cache and returns a final snapshot to persist,
/// when the cached jar has the [`PersistentCookieJar`]-around-[`DefaultCookieJar`] shape.
pub(crate) fn evict_and_snapshot(
    jars: &RwLock<HashMap<ZoneId, CookieJarHandle>>,
    zone_id: ZoneId,
) -> Option<DefaultCookieJar> {
    let handle = jars.write().remove(&zone_id)?;
    let jar = handle.read();
    let persist = jar.as_any().downcast_ref::<PersistentCookieJar>()?;
    let inner = persist.inner.read();
    inner.as_any().downcast_ref::<DefaultCookieJar>().cloned()
}

/// Shared `persist_all` snapshot loop for persisting stores (JSON, SQLite).
///
/// Calls `save` with a snapshot of every cached jar that is a [`PersistentCookieJar`]
/// wrapping a [`DefaultCookieJar`] - the only shape these stores mint, and the only one
/// with a stable serialization.
pub(crate) fn snapshot_cached_jars(
    jars: &HashMap<ZoneId, CookieJarHandle>,
    mut save: impl FnMut(ZoneId, &DefaultCookieJar),
) {
    for (zone_id, jar_handle) in jars {
        if let Some(snapshot) = persisted_snapshot(&**jar_handle.read()) {
            save(*zone_id, &snapshot);
        }
    }
}

/// The snapshot a persisting store saves for `jar`: its [`DefaultCookieJar`],
/// when it is a [`PersistentCookieJar`] around one.
pub(crate) fn persisted_snapshot(jar: &(dyn crate::cookies::CookieJar + Send + Sync)) -> Option<DefaultCookieJar> {
    let persist = jar.as_any().downcast_ref::<PersistentCookieJar>()?;
    let inner = persist.inner.read();
    inner.as_any().downcast_ref::<DefaultCookieJar>().cloned()
}

#[cfg(test)]
mod tests {
    use super::{CookieStore, JsonCookieStore, SqliteCookieStore};
    use crate::engine::zone::ZoneId;
    use std::sync::{Arc, Weak};
    use url::Url;

    /// A store and the jar it handed out do not keep each other alive: once the embedder
    /// drops the store, it goes (and a keyed store's pool with its key), and the jar still
    /// takes cookies without writing them anywhere.
    fn drops_with_a_jar_still_out(store: Arc<dyn CookieStore + Send + Sync>) {
        let zone = ZoneId::new();
        let jar = store.jar_for(zone).expect("a jar");
        let url = Url::parse("https://example.com/").unwrap();
        let mut headers = http::HeaderMap::new();
        headers.append(http::header::SET_COOKIE, "id=1; Max-Age=3600".parse().unwrap());
        jar.write().store_response_cookies(&url, &headers, None);

        let gone: Weak<dyn CookieStore + Send + Sync> = Arc::downgrade(&store);
        drop(store);
        assert!(gone.upgrade().is_none(), "the store outlived its last handle");

        headers.insert(http::header::SET_COOKIE, "id=2; Max-Age=3600".parse().unwrap());
        jar.write().store_response_cookies(&url, &headers, None);
        assert!(jar.read().get_all_cookies().iter().any(|(_, c)| c.contains("id=2")));
    }

    /// A site clear through a persisting jar is written through: the store
    /// reopened lists only the other site's cookies, with their attributes.
    #[test]
    fn a_site_clear_is_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.sqlite");
        let zone = ZoneId::new();
        {
            let store = SqliteCookieStore::new(path.clone()).unwrap();
            let jar = store.jar_for(zone).expect("a jar");
            let mut headers = http::HeaderMap::new();
            headers.append(
                http::header::SET_COOKIE,
                "id=1; Max-Age=3600; HttpOnly".parse().unwrap(),
            );
            for site in ["https://www.gone.test/", "https://kept.test/"] {
                jar.write()
                    .store_response_cookies(&Url::parse(site).unwrap(), &headers, None);
            }
            jar.write().remove_cookies_for_site("gone.test");
        }
        let store = SqliteCookieStore::new(path).unwrap();
        let listed = store.jar_for(zone).expect("a jar").read().cookies().unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].0.as_str(), "https://kept.test/");
        assert!(listed[0].1.http_only);
    }

    #[test]
    fn a_sqlite_store_drops_with_a_jar_still_out() {
        let dir = tempfile::tempdir().unwrap();
        drops_with_a_jar_still_out(SqliteCookieStore::new(dir.path().join("cookies.sqlite")).unwrap());
    }

    #[test]
    fn a_json_store_drops_with_a_jar_still_out() {
        let dir = tempfile::tempdir().unwrap();
        drops_with_a_jar_still_out(JsonCookieStore::new(dir.path().join("cookies.json")).unwrap());
    }
}
