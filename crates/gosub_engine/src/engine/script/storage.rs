//! A page's `localStorage` and `sessionStorage`: the areas of the tab's storage service, as
//! the browsing context gets them, handed to the page's realm.

use std::cell::Cell;
use std::sync::Arc;

use gosub_js_api::storage::{Areas, Opener, StorageArea as PageArea, StorageError, DEFAULT_QUOTA};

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
                local: Box::new(EngineArea::new(local)),
                session: Box::new(EngineArea::new(session)),
            }),
            (Err(e), _) | (_, Err(e)) => {
                log::warn!("no storage for the scripts of {href}: {e:#}");
                None
            }
        }
    })
}

/// An engine storage area as the realm reads it.
struct EngineArea(Arc<dyn StorageArea>, Cell<Option<usize>>);

impl EngineArea {
    fn new(area: Arc<dyn StorageArea>) -> Self {
        Self(area, Cell::new(None))
    }

    /// The UTF-16 units of keys and values the area holds: counted on the area at the first
    /// write, then kept up with this handle's writes. A page opened later counts again, so a
    /// reload does not start from zero; what other pages of the origin write meanwhile is not
    /// seen, which leaves each of them its own quota at most.
    fn held(&self) -> usize {
        if let Some(held) = self.1.get() {
            return held;
        }
        let held = (self.0.keys().iter())
            .map(|key| units(key) + self.0.get_item(key).map_or(0, |value| units(&value)))
            .sum();
        self.1.set(Some(held));
        held
    }

    /// What `key` and its value take now, when the area has it.
    fn taken_by(&self, key: &str) -> usize {
        self.0.get_item(key).map_or(0, |value| units(key) + units(&value))
    }
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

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
    /// what a page sees as a full quota. The area holds at most [`DEFAULT_QUOTA`] UTF-16
    /// units of keys and values ([`EngineArea::held`]): the in-memory stores have no cap of
    /// their own.
    fn set_item(&self, key: &str, value: &str) -> Result<(), StorageError> {
        // saturating: another page of the origin may have grown `key` since the count
        let held = self.held().saturating_sub(self.taken_by(key));
        let after = held + units(key) + units(value);
        if after > DEFAULT_QUOTA {
            log::debug!("storage refused {key}: past the quota");
            return Err(StorageError::QuotaExceeded);
        }
        self.0.set_item(key, value).map_err(|e| {
            log::debug!("storage refused {key}: {e:#}");
            StorageError::QuotaExceeded
        })?;
        self.1.set(Some(after));
        Ok(())
    }

    fn remove_item(&self, key: &str) {
        let taken = self.taken_by(key);
        match self.0.remove_item(key) {
            Ok(()) => self.1.set(self.1.get().map(|held| held.saturating_sub(taken))),
            Err(e) => log::warn!("storage could not remove {key}: {e:#}"),
        }
    }

    fn clear(&self) {
        match self.0.clear() {
            Ok(()) => self.1.set(Some(0)),
            Err(e) => log::warn!("storage could not be cleared: {e:#}"),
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

    /// The quota holds across handles and reloads: it is counted on the area, not the realm.
    #[test]
    fn a_page_cannot_write_past_the_quota() {
        let opener = page_storage(service(), PartitionPolicy::TopLevelOrigin, ZoneId::new(), TabId::new());
        let half = "v".repeat(DEFAULT_QUOTA / 2);
        let areas = open(&opener, "https://a.test/");
        for (name, area) in [("local", &areas.local), ("session", &areas.session)] {
            area.set_item("a", &half).unwrap();
            assert_eq!(area.set_item("b", &half), Err(StorageError::QuotaExceeded), "{name}");
            assert_eq!(area.get_item("b"), None, "{name}: a refused write changes nothing");
            area.set_item("a", &half).unwrap();
            area.set_item("b", "small").unwrap();
            area.remove_item("a");
            area.set_item("c", &half).unwrap();
            area.clear();
            area.set_item("a", &half).unwrap();
            area.set_item("b", "small").unwrap();
        }

        let reloaded = open(&opener, "https://a.test/");
        for (name, area) in [("local", &reloaded.local), ("session", &reloaded.session)] {
            assert_eq!(area.set_item("c", &half), Err(StorageError::QuotaExceeded), "{name}");
        }
    }

    #[test]
    fn an_opaque_origin_gets_no_storage() {
        let opener = page_storage(service(), PartitionPolicy::TopLevelOrigin, ZoneId::new(), TabId::new());
        for href in ["about:blank", "data:text/html,x", "gosub://zones", "not a url"] {
            assert!(opener(href).is_none(), "{href}");
        }
    }
}
