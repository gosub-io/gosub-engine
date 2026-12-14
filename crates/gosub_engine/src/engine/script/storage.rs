//! A page's `localStorage` and `sessionStorage`: the areas of the tab's storage service, as
//! the browsing context gets them, handed to the page's realm.

use std::sync::Arc;

use gosub_js_api::storage::{Areas, Opener, StorageArea as PageArea, StorageError};

use crate::storage::types::compute_partition_key;
use crate::storage::{PartitionPolicy, StorageArea, StorageService};
use crate::tab::TabId;
use crate::zone::ZoneId;

/// The areas for the document at a URL, keyed as the tab keys its own (zone, partition,
/// origin; the tab too for session storage), so a script and the engine see the same items.
/// A document whose origin is opaque gets none.
pub(crate) fn page_storage(storage: Arc<StorageService>, policy: PartitionPolicy, zone: ZoneId, tab: TabId) -> Opener {
    Box::new(move |href| {
        let url = url::Url::parse(href).ok()?;
        let origin = url.origin();
        if !origin.is_tuple() {
            return None;
        }
        let partition = compute_partition_key(&url, policy);
        let local = storage.local_for(zone, &partition, &origin);
        let session = storage.session_for(zone, tab, &partition, &origin);
        match (local, session) {
            (Ok(local), Ok(session)) => Some(Areas {
                local: Box::new(EngineArea(local)),
                session: Box::new(EngineArea(session)),
            }),
            (Err(e), _) | (_, Err(e)) => {
                log::warn!("no storage for the scripts of {href}: {e:#}");
                None
            }
        }
    })
}

/// An engine storage area as the realm reads it.
struct EngineArea(Arc<dyn StorageArea>);

impl PageArea for EngineArea {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn key(&self, index: usize) -> Option<String> {
        self.0.keys().into_iter().nth(index)
    }

    fn get_item(&self, key: &str) -> Option<String> {
        self.0.get_item(key)
    }

    /// Whatever the store refuses a write for (its size cap, a store that cannot write) is
    /// what a page sees as a full quota.
    fn set_item(&self, key: &str, value: &str) -> Result<(), StorageError> {
        self.0.set_item(key, value).map_err(|e| {
            log::debug!("storage refused {key}: {e:#}");
            StorageError::QuotaExceeded
        })
    }

    fn remove_item(&self, key: &str) {
        if let Err(e) = self.0.remove_item(key) {
            log::warn!("storage could not remove {key}: {e:#}");
        }
    }

    fn clear(&self) {
        if let Err(e) = self.0.clear() {
            log::warn!("storage could not be cleared: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{InMemoryLocalStore, InMemorySessionStore};

    fn service() -> Arc<StorageService> {
        Arc::new(StorageService::new(
            Arc::new(InMemoryLocalStore::new()),
            Arc::new(InMemorySessionStore::new()),
        ))
    }

    fn open(opener: &Opener, href: &str) -> Areas {
        opener(href).unwrap_or_else(|| panic!("no storage for {href}"))
    }

    /// What a page writes is in the area the tab binds for its URL, so the engine reads it,
    /// and a reload gets it back.
    #[test]
    fn a_page_writes_the_areas_the_tab_reads() {
        let storage = service();
        let (zone, tab) = (ZoneId::new(), TabId::new());
        let opener = page_storage(Arc::clone(&storage), PartitionPolicy::TopLevelOrigin, zone, tab);
        let areas = open(&opener, "https://a.test/one");
        areas.local.set_item("k", "local").unwrap();
        areas.session.set_item("k", "session").unwrap();

        let url = url::Url::parse("https://a.test/two").unwrap();
        let part = compute_partition_key(&url, PartitionPolicy::TopLevelOrigin);
        let local = storage.local_for(zone, &part, &url.origin()).unwrap();
        let session = storage.session_for(zone, tab, &part, &url.origin()).unwrap();
        assert_eq!(local.get_item("k").as_deref(), Some("local"));
        assert_eq!(session.get_item("k").as_deref(), Some("session"));

        let reloaded = open(&opener, "https://a.test/one");
        assert_eq!(reloaded.local.get_item("k").as_deref(), Some("local"));
        assert_eq!(reloaded.local.key(0).as_deref(), Some("k"));
        assert_eq!(reloaded.local.len(), 1);
    }

    #[test]
    fn origins_zones_and_tabs_are_kept_apart() {
        let storage = service();
        let (zone, tab) = (ZoneId::new(), TabId::new());
        let policy = PartitionPolicy::TopLevelOrigin;
        let first = open(
            &page_storage(Arc::clone(&storage), policy, zone, tab),
            "https://a.test/",
        );
        first.local.set_item("k", "a").unwrap();
        first.session.set_item("k", "a").unwrap();

        let other_origin = open(
            &page_storage(Arc::clone(&storage), policy, zone, tab),
            "https://b.test/",
        );
        assert_eq!(other_origin.local.get_item("k"), None);
        assert_eq!(other_origin.session.get_item("k"), None);
        let other_port = open(
            &page_storage(Arc::clone(&storage), policy, zone, tab),
            "https://a.test:8443/",
        );
        assert_eq!(other_port.local.get_item("k"), None);

        let other_zone = open(
            &page_storage(Arc::clone(&storage), policy, ZoneId::new(), tab),
            "https://a.test/",
        );
        assert_eq!(other_zone.local.get_item("k"), None);

        let other_tab = open(
            &page_storage(Arc::clone(&storage), policy, zone, TabId::new()),
            "https://a.test/",
        );
        assert_eq!(
            other_tab.local.get_item("k").as_deref(),
            Some("a"),
            "local is per origin"
        );
        assert_eq!(other_tab.session.get_item("k"), None, "session is per tab");
    }

    #[test]
    fn an_opaque_origin_gets_no_storage() {
        let opener = page_storage(service(), PartitionPolicy::TopLevelOrigin, ZoneId::new(), TabId::new());
        for href in ["about:blank", "data:text/html,x", "gosub://zones", "not a url"] {
            assert!(opener(href).is_none(), "{href}");
        }
    }
}
