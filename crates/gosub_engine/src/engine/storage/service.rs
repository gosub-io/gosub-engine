use super::area::{LocalStore, SessionStore, StorageArea};
use super::event::{StorageEvent, StorageScope};
use super::local::file_store::partition_name;
use super::types::PartitionKey;
use crate::engine::cookies::same_site;
use crate::engine::DEFAULT_CHANNEL_CAPACITY;
use crate::tab::TabId;
use crate::zone::ZoneId;
use anyhow::Result;
use std::fmt::Debug;
use std::sync::Arc;
use tokio::sync::broadcast;

/// A handle for receiving storage change notifications.
pub type Subscription = broadcast::Receiver<StorageEvent>;

#[derive(Debug)]
struct StorageBus {
    tx: broadcast::Sender<StorageEvent>,
}

impl Default for StorageBus {
    fn default() -> Self {
        let (tx, _rx) = broadcast::channel(DEFAULT_CHANNEL_CAPACITY);
        Self { tx }
    }
}

impl StorageBus {
    fn subscribe(&self) -> Subscription {
        self.tx.subscribe()
    }
    fn publish(&self, ev: StorageEvent) {
        // broadcast::Sender::send() fails only when there are 0 receivers.
        // That’s fine: if nobody listens, we can ignore the error.
        let _ = self.tx.send(ev);
    }
}

#[derive(Clone)]
pub struct StorageService {
    /// Behind a lock so the engine can route it through the storage service
    /// process after the embedder built this; clones share the routing.
    local: Arc<parking_lot::RwLock<Arc<dyn LocalStore>>>,
    session: Arc<dyn SessionStore>,
    bus: Arc<StorageBus>,
    /// Set once a local area has been handed out. From then on the store is
    /// fixed: two stores over the same files would each keep their own copy of
    /// an area and overwrite each other's writes.
    handed_out: Arc<std::sync::atomic::AtomicBool>,
}

impl Debug for StorageService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageService").finish_non_exhaustive()
    }
}

impl StorageService {
    pub fn new(local: Arc<dyn LocalStore>, session: Arc<dyn SessionStore>) -> Self {
        Self {
            local: Arc::new(parking_lot::RwLock::new(local)),
            session,
            bus: Arc::new(StorageBus::default()),
            handed_out: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn local_store(&self) -> Arc<dyn LocalStore> {
        Arc::clone(&self.local.read())
    }

    /// Serve local areas from `store` instead (the engine's storage service over
    /// the same files). Only before the first area is handed out: after that the
    /// old store holds live copies of areas the new one would load again and
    /// write over, so the routing is refused and `false` returned.
    pub fn route_local_through(&self, store: Arc<dyn LocalStore>) -> bool {
        let mut local = self.local.write();
        // The store already in place is routed, not refused: a service shared
        // by several zones is routed by the first and offered the same
        // process's store by each later one. Refusing those undid their
        // count on the process, which the first zone's close then shut down
        // under them.
        if std::ptr::addr_eq(Arc::as_ptr(&*local), Arc::as_ptr(&store)) {
            return true;
        }
        if self.handed_out.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        *local = store;
        true
    }

    pub fn subscribe(&self) -> Subscription {
        self.bus.subscribe()
    }

    pub fn local_for(&self, zone: ZoneId, part: &PartitionKey, origin: &url::Origin) -> Result<Arc<dyn StorageArea>> {
        let inner = {
            // Held across the hand-out, so a concurrent `route_local_through`
            // either lands before it or sees it.
            let local = self.local.read();
            self.handed_out.store(true, std::sync::atomic::Ordering::Release);
            local.area(zone, part, origin)?
        };
        Ok(self.wrap_notifying(inner, zone, None, part.clone(), origin.clone(), StorageScope::Local))
    }

    /// The zone's local areas that hold items (as [`LocalStore::areas`] lists them),
    /// sorted by origin, then partition.
    pub fn local_areas(&self, zone: ZoneId) -> Result<Vec<(PartitionKey, url::Origin)>> {
        let mut areas = {
            // Listing loads areas, as handing one out does.
            let local = self.local.read();
            self.handed_out.store(true, std::sync::atomic::Ordering::Release);
            local.areas(zone)?
        };
        areas.sort_by_key(|(part, origin)| (origin.ascii_serialization(), partition_name(part)));
        Ok(areas)
    }

    /// Clears every local area of the zone whose origin is on the same site as `host`,
    /// and every area stored under a top-level origin on that site (a third party's,
    /// partitioned there). `host` is a host name or IP address. Clearing is the user
    /// agent's, so no storage event is sent.
    ///
    /// Only areas [`LocalStore::areas`] lists are cleared: on a file store, one written
    /// before it kept an index and not loaded since stays. An area that fails to clear
    /// does not stop the rest; the first error is returned.
    pub fn clear_local_site(&self, zone: ZoneId, host: &str) -> Result<()> {
        let on_site = |origin: &url::Origin| match origin {
            url::Origin::Tuple(_, origin_host, _) => same_site(&origin_host.to_string(), host),
            url::Origin::Opaque(_) => false,
        };
        let local = self.local.read();
        self.handed_out.store(true, std::sync::atomic::Ordering::Release);
        let mut first_error = None;
        for (part, origin) in local.areas(zone)? {
            let under_site = matches!(&part, PartitionKey::TopLevel(top) if on_site(top));
            if on_site(&origin) || under_site {
                if let Err(e) = local.area(zone, &part, &origin).and_then(|area| area.clear()) {
                    first_error.get_or_insert(e);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub fn session_for(
        &self,
        zone: ZoneId,
        tab: TabId,
        part: &PartitionKey,
        origin: &url::Origin,
    ) -> Result<Arc<dyn StorageArea>> {
        let inner = self.session.area(zone, tab, part, origin);
        Ok(self.wrap_notifying(
            inner,
            zone,
            Some(tab),
            part.clone(),
            origin.clone(),
            StorageScope::Session,
        ))
    }

    pub fn drop_tab(&self, zone: ZoneId, tab: TabId) {
        self.session.drop_tab(zone, tab);
    }

    fn wrap_notifying(
        &self,
        inner: Arc<dyn StorageArea>,
        zone: ZoneId,
        source_tab: Option<TabId>,
        partition: PartitionKey,
        origin: url::Origin,
        scope: StorageScope,
    ) -> Arc<dyn StorageArea> {
        Arc::new(NotifyingArea {
            inner,
            zone,
            partition,
            origin,
            source_tab,
            bus: self.bus.clone(),
            scope,
        })
    }
}

struct NotifyingArea {
    inner: Arc<dyn StorageArea>,
    zone: ZoneId,
    partition: PartitionKey,
    origin: url::Origin,
    source_tab: Option<TabId>,
    bus: Arc<StorageBus>,
    scope: StorageScope,
}

impl StorageArea for NotifyingArea {
    fn get_item(&self, key: &str) -> Option<String> {
        self.inner.get_item(key)
    }
    fn set_item(&self, key: &str, value: &str) -> Result<()> {
        // The old value is only for the event; with a remote store it is a round trip.
        let old = (self.bus.tx.receiver_count() > 0)
            .then(|| self.inner.get_item(key))
            .flatten();
        self.inner.set_item(key, value)?;
        self.bus.publish(StorageEvent {
            zone: self.zone,
            partition: self.partition.clone(),
            origin: self.origin.clone(),
            key: Some(key.to_string()),
            old_value: old,
            new_value: Some(value.to_string()),
            source_tab: self.source_tab,
            scope: self.scope,
        });
        Ok(())
    }
    fn remove_item(&self, key: &str) -> Result<()> {
        let old = self.inner.get_item(key);
        self.inner.remove_item(key)?;
        self.bus.publish(StorageEvent {
            zone: self.zone,
            partition: self.partition.clone(),
            origin: self.origin.clone(),
            key: Some(key.to_string()),
            old_value: old,
            new_value: None,
            source_tab: self.source_tab,
            scope: self.scope,
        });
        Ok(())
    }
    fn clear(&self) -> Result<()> {
        self.inner.clear()?;
        self.bus.publish(StorageEvent {
            zone: self.zone,
            partition: self.partition.clone(),
            origin: self.origin.clone(),
            key: None,
            old_value: None,
            new_value: None,
            source_tab: self.source_tab,
            scope: self.scope,
        });
        Ok(())
    }
    fn len(&self) -> usize {
        self.inner.len()
    }
    fn keys(&self) -> Vec<String> {
        self.inner.keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{InMemoryLocalStore, InMemorySessionStore};

    /// Routing is for before anything reads or writes: once an area is out, a
    /// second store over the same data would keep its own copy and lose writes.
    #[test]
    fn local_storage_cannot_be_rerouted_once_an_area_is_out() {
        let service = StorageService::new(
            Arc::new(InMemoryLocalStore::new()),
            Arc::new(InMemorySessionStore::new()),
        );
        assert!(service.route_local_through(Arc::new(InMemoryLocalStore::new())));

        let origin = url::Url::parse("https://a.test").unwrap().origin();
        let _area = service
            .local_for(ZoneId::new(), &PartitionKey::None, &origin)
            .expect("area");
        assert!(!service.route_local_through(Arc::new(InMemoryLocalStore::new())));
    }

    fn o(s: &str) -> url::Origin {
        url::Url::parse(s).unwrap().origin()
    }

    /// A site clear takes the site's origins in every partition, and what third
    /// parties stored while the site was the top-level page; nothing else.
    fn a_site_clear_takes_the_sites_areas_and_those_partitioned_under_it(local: Arc<dyn LocalStore>) {
        let service = StorageService::new(local, Arc::new(InMemorySessionStore::new()));
        let zone = ZoneId::new();
        let under = |s: &str| PartitionKey::TopLevel(o(s));
        let kept = [
            (PartitionKey::None, o("https://example.org")),
            (PartitionKey::None, o("https://notexample.com")),
            (under("https://example.org"), o("https://ads.test")),
        ];
        let cleared = [
            (PartitionKey::None, o("https://example.com")),
            (PartitionKey::None, o("http://www.example.com:8080")),
            (under("https://example.org"), o("https://cdn.example.com")),
            (under("https://www.example.com"), o("https://ads.test")),
            // Under an opaque top-level page (a `data:` URL).
            (under("data:text/plain,x"), o("https://cdn.example.com")),
        ];
        for (part, origin) in kept.iter().chain(&cleared) {
            service
                .local_for(zone, part, origin)
                .unwrap()
                .set_item("k", "v")
                .unwrap();
        }
        let other_zone = ZoneId::new();
        service
            .local_for(other_zone, &PartitionKey::None, &o("https://example.com"))
            .unwrap()
            .set_item("k", "v")
            .unwrap();
        let listed = service.local_areas(zone).unwrap();
        assert_eq!(listed.len(), kept.len() + cleared.len(), "{listed:?}");
        assert!(
            listed.iter().any(|(part, origin)| {
                matches!(part, PartitionKey::TopLevel(top) if !top.is_tuple())
                    && *origin == o("https://cdn.example.com")
            }),
            "listed under an opaque top-level origin: {listed:?}"
        );

        service.clear_local_site(zone, "example.com").unwrap();

        let left = service.local_areas(zone).unwrap();
        assert_eq!(left.len(), kept.len(), "{left:?}");
        for area in &kept {
            assert!(left.contains(area), "{area:?} kept");
        }
        assert_eq!(
            service.local_areas(other_zone).unwrap().len(),
            1,
            "another zone is untouched"
        );
        for (part, origin) in &cleared {
            let area = service.local_for(zone, part, origin).unwrap();
            assert!(area.is_empty(), "{origin:?} under {part:?} cleared");
        }
    }

    #[test]
    fn a_site_clear_over_memory() {
        a_site_clear_takes_the_sites_areas_and_those_partitioned_under_it(Arc::new(InMemoryLocalStore::new()));
    }

    #[test]
    fn a_site_clear_over_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::storage::FileLocalStore::open(dir.path()).unwrap();
        a_site_clear_takes_the_sites_areas_and_those_partitioned_under_it(Arc::new(store));
    }

    #[test]
    fn a_site_clear_over_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::storage::SqliteLocalStore::new(dir.path().join("local.db").to_str().unwrap()).unwrap();
        a_site_clear_takes_the_sites_areas_and_those_partitioned_under_it(Arc::new(store));
    }

    /// Partitions of one origin come in a fixed order, whatever the store keeps.
    #[test]
    fn an_origins_partitions_are_listed_in_order() {
        let service = StorageService::new(
            Arc::new(InMemoryLocalStore::new()),
            Arc::new(InMemorySessionStore::new()),
        );
        let zone = ZoneId::new();
        let parts = [
            PartitionKey::Custom("b".into()),
            PartitionKey::None,
            PartitionKey::TopLevel(o("https://top.test")),
            PartitionKey::Custom("a".into()),
        ];
        for part in &parts {
            service
                .local_for(zone, part, &o("https://a.test"))
                .unwrap()
                .set_item("k", "v")
                .unwrap();
        }
        let listed: Vec<String> = service
            .local_areas(zone)
            .unwrap()
            .iter()
            .map(|(part, _)| partition_name(part))
            .collect();
        assert_eq!(listed, ["custom:a", "custom:b", "none", "top:https://top.test"]);
    }

    /// Listing loads areas: once it ran, the store is fixed as after a hand-out.
    #[test]
    fn listing_fixes_the_store() {
        let service = StorageService::new(
            Arc::new(InMemoryLocalStore::new()),
            Arc::new(InMemorySessionStore::new()),
        );
        service.local_areas(ZoneId::new()).unwrap();
        assert!(!service.route_local_through(Arc::new(InMemoryLocalStore::new())));
    }

    /// A service shared by several zones is routed once; each later zone
    /// offers the same store and is counted, not refused.
    #[test]
    fn routing_the_store_already_in_place_is_not_a_refusal() {
        let service = StorageService::new(
            Arc::new(InMemoryLocalStore::new()),
            Arc::new(InMemorySessionStore::new()),
        );
        let shared: Arc<dyn LocalStore> = Arc::new(InMemoryLocalStore::new());
        assert!(service.route_local_through(Arc::clone(&shared)));
        let origin = url::Url::parse("https://a.test").unwrap().origin();
        let _area = service
            .local_for(ZoneId::new(), &PartitionKey::None, &origin)
            .expect("area");
        assert!(service.route_local_through(Arc::clone(&shared)), "the same store again");
        assert!(
            !service.route_local_through(Arc::new(InMemoryLocalStore::new())),
            "another store"
        );
    }
}
