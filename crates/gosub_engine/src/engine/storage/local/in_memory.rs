use crate::engine::storage::area::{LocalStore, StorageArea};
use crate::engine::storage::local::file_store::{partition_name, within_zone_quota};
use crate::engine::storage::types::PartitionKey;
use crate::zone::ZoneId;
use anyhow::Result;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

type LocalAreaMap = HashMap<(ZoneId, PartitionKey, url::Origin), Arc<InMemoryLocalArea>>;

/// In‑memory local storage (no persistence). Used as a default when no storage is defined by the UA.
#[derive(Default)]
pub struct InMemoryLocalStore {
    areas: Arc<Mutex<LocalAreaMap>>,
}

impl InMemoryLocalStore {
    /// Creates a new instance of the in-memory local store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl LocalStore for InMemoryLocalStore {
    fn area(&self, zone: ZoneId, part: &PartitionKey, origin: &url::Origin) -> Result<Arc<dyn StorageArea>> {
        let key = (zone, part.clone(), origin.clone());
        let mut guard = self.areas.lock();
        let area = guard.entry(key).or_insert_with(|| {
            Arc::new(InMemoryLocalArea {
                map: Mutex::default(),
                store: Arc::downgrade(&self.areas),
                zone,
                partition: partition_name(part),
                origin: origin.ascii_serialization(),
            })
        });
        Ok(Arc::clone(area) as Arc<dyn StorageArea>)
    }

    fn areas(&self, zone: ZoneId) -> Result<Vec<(PartitionKey, url::Origin)>> {
        Ok(self
            .areas
            .lock()
            .iter()
            .filter(|((z, _, origin), area)| *z == zone && origin.is_tuple() && !area.is_empty())
            .map(|((_, part, origin), _)| (part.clone(), origin.clone()))
            .collect())
    }
}

struct InMemoryLocalArea {
    map: Mutex<HashMap<String, String>>,
    /// The store's areas, to hold a first item to the zone's caps.
    store: Weak<Mutex<LocalAreaMap>>,
    zone: ZoneId,
    partition: String,
    origin: String,
}

impl StorageArea for InMemoryLocalArea {
    fn get_item(&self, key: &str) -> Option<String> {
        self.map.lock().get(key).cloned()
    }

    fn set_item(&self, key: &str, value: &str) -> Result<()> {
        {
            let mut map = self.map.lock();
            if !map.is_empty() {
                map.insert(key.to_string(), value.to_string());
                return Ok(());
            }
        }
        // A first item. The zone's other areas are counted under the store's
        // lock, so two first items cannot both take the last place; this
        // area's own lock is not held while waiting for it.
        let store = self.store.upgrade();
        let areas = store.as_ref().map(|store| store.lock());
        if let Some(areas) = &areas {
            let (count, name_bytes) = areas
                .iter()
                // What the listing counts: an opaque origin is never listed.
                .filter(|((zone, _, origin), area)| {
                    *zone == self.zone && origin.is_tuple() && !std::ptr::eq(area.as_ref(), self) && !area.is_empty()
                })
                .fold((0, 0), |(n, b), (_, area)| {
                    (n + 1, b + area.partition.len() + area.origin.len())
                });
            within_zone_quota(count, name_bytes, &self.partition, &self.origin)?;
        }
        self.map.lock().insert(key.to_string(), value.to_string());
        Ok(())
    }

    fn remove_item(&self, key: &str) -> Result<()> {
        self.map.lock().remove(key);
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        self.map.lock().clear();
        Ok(())
    }

    fn len(&self) -> usize {
        self.map.lock().len()
    }

    fn keys(&self) -> Vec<String> {
        let mut v: Vec<String> = self.map.lock().keys().cloned().collect();
        v.sort_unstable(); // stable order if you want deterministic tests
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::storage::local::file_store::{
        MAX_PARTITION_NAME_BYTES, MAX_ZONE_AREAS, MAX_ZONE_AREA_NAME_BYTES,
    };
    use crate::zone::ZoneId;

    fn o(s: &str) -> url::Origin {
        let url = url::Url::parse(s).expect("valid URL");
        url.origin()
    }

    #[test]
    fn area_contract() {
        let store = InMemoryLocalStore::new();
        let zone = ZoneId::new();
        let part = PartitionKey::TopLevel(o("https://example.com"));
        let origin = o("https://example.com");

        let area = store.area(zone, &part, &origin).unwrap();

        assert_eq!(area.len(), 0);
        assert!(area.get_item("missing").is_none());

        area.set_item("a", "1").unwrap();
        area.set_item("b", "2").unwrap();
        assert_eq!(area.len(), 2);
        assert_eq!(area.get_item("a").as_deref(), Some("1"));
        assert_eq!(area.get_item("b").as_deref(), Some("2"));

        // overwrite keeps len
        area.set_item("a", "ONE").unwrap();
        assert_eq!(area.len(), 2);
        assert_eq!(area.get_item("a").as_deref(), Some("ONE"));

        // remove
        area.remove_item("b").unwrap();
        assert_eq!(area.len(), 1);
        assert!(area.get_item("b").is_none());

        // clear
        area.clear().unwrap();
        assert_eq!(area.len(), 0);
        assert!(area.keys().is_empty());
    }

    #[test]
    fn same_tuple_shares_area_different_tuples_isolate() {
        let store = InMemoryLocalStore::new();
        let zone_a = ZoneId::new();
        let zone_b = ZoneId::new();
        let part_a = PartitionKey::TopLevel(o("https://a.test"));
        let part_b = PartitionKey::TopLevel(o("https://b.test"));
        let orig_a = o("https://a.test");
        let orig_b = o("https://b.test");

        let a1 = store.area(zone_a, &part_a, &orig_a).unwrap();
        let a2 = store.area(zone_a, &part_a, &orig_a).unwrap();
        a1.set_item("k", "v").unwrap();
        assert_eq!(a2.get_item("k").as_deref(), Some("v")); // shared

        // different origin
        let a_other_origin = store.area(zone_a, &part_a, &orig_b).unwrap();
        assert!(a_other_origin.get_item("k").is_none());

        // different partition
        let a_other_part = store.area(zone_a, &part_b, &orig_a).unwrap();
        assert!(a_other_part.get_item("k").is_none());

        // different zone
        let b_same_part_origin = store.area(zone_b, &part_a, &orig_a).unwrap();
        assert!(b_same_part_origin.get_item("k").is_none());
    }

    #[test]
    fn a_zone_lists_the_areas_that_hold_items() {
        let store = InMemoryLocalStore::new();
        let zone = ZoneId::new();
        let top = PartitionKey::TopLevel(o("https://top.test"));
        store
            .area(zone, &PartitionKey::None, &o("https://a.test"))
            .unwrap()
            .set_item("k", "v")
            .unwrap();
        store
            .area(zone, &top, &o("https://a.test"))
            .unwrap()
            .set_item("k", "v")
            .unwrap();
        // Handed out only, and emptied again: neither holds anything.
        store
            .area(zone, &PartitionKey::None, &o("https://visited.test"))
            .unwrap();
        // Opaque: no other store can name it again either.
        store
            .area(
                zone,
                &PartitionKey::None,
                &url::Url::parse("data:text/plain,x").unwrap().origin(),
            )
            .unwrap()
            .set_item("k", "v")
            .unwrap();
        let emptied = store
            .area(zone, &PartitionKey::None, &o("https://emptied.test"))
            .unwrap();
        emptied.set_item("k", "v").unwrap();
        emptied.clear().unwrap();
        store
            .area(ZoneId::new(), &PartitionKey::None, &o("https://other-zone.test"))
            .unwrap()
            .set_item("k", "v")
            .unwrap();

        let mut areas: Vec<_> = store
            .areas(zone)
            .unwrap()
            .into_iter()
            .map(|(part, origin)| (part == top, origin.ascii_serialization()))
            .collect();
        areas.sort();
        assert_eq!(
            areas,
            [
                (false, "https://a.test".to_string()),
                (true, "https://a.test".to_string())
            ]
        );
    }

    /// Puts an area with one item into the store, as its first item would.
    fn plant(store: &InMemoryLocalStore, zone: ZoneId, part: PartitionKey, origin: url::Origin) {
        let area = InMemoryLocalArea {
            map: Mutex::new(HashMap::from([("k".to_string(), "v".to_string())])),
            store: Arc::downgrade(&store.areas),
            zone,
            partition: partition_name(&part),
            origin: origin.ascii_serialization(),
        };
        store.areas.lock().insert((zone, part, origin), Arc::new(area));
    }

    /// A zone at its cap of areas refuses a new area's first item; its areas
    /// keep taking items, one cleared makes room, and another zone is not held.
    #[test]
    fn a_full_zone_refuses_a_new_area() {
        let store = InMemoryLocalStore::new();
        let zone = ZoneId::new();
        for i in 0..MAX_ZONE_AREAS {
            plant(&store, zone, PartitionKey::None, o(&format!("https://s{i}.test")));
        }
        let new = store.area(zone, &PartitionKey::None, &o("https://new.test")).unwrap();
        let refused = new.set_item("k", "v").expect_err("the zone is full");
        assert!(refused.to_string().contains("quota"), "{refused}");
        assert!(new.is_empty());
        assert_eq!(store.areas(zone).unwrap().len(), MAX_ZONE_AREAS);
        store
            .area(ZoneId::new(), &PartitionKey::None, &o("https://new.test"))
            .unwrap()
            .set_item("k", "v")
            .expect("another zone");

        let opaque = url::Url::parse("data:text/plain,x").unwrap().origin();
        store
            .areas
            .lock()
            .remove(&(zone, PartitionKey::None, o("https://s1.test")));
        plant(&store, zone, PartitionKey::None, opaque);
        assert!(
            new.set_item("k", "v").is_ok(),
            "an opaque origin's area is not listed, so it takes no place"
        );
        new.clear().unwrap();

        let indexed = store.area(zone, &PartitionKey::None, &o("https://s0.test")).unwrap();
        indexed.set_item("k2", "v").expect("an area with items takes more");
        indexed.clear().unwrap();
        new.set_item("k", "v").expect("the cleared area made room");
    }

    /// The names of a zone's areas are capped in bytes, a partition name on its own.
    #[test]
    fn a_new_area_past_the_name_caps_is_refused() {
        let store = InMemoryLocalStore::new();
        let zone = ZoneId::new();
        let big_origin = o("https://big.test");
        // `custom:` + name + 16-byte origin, leaving 18 bytes: `none` + `https://a.test`.
        let big = PartitionKey::Custom("x".repeat(MAX_ZONE_AREA_NAME_BYTES - 18 - 7 - 16));
        plant(&store, zone, big, big_origin);
        store
            .area(zone, &PartitionKey::None, &o("https://a.test"))
            .unwrap()
            .set_item("k", "v")
            .expect("exactly at the bytes");
        let past = store.area(zone, &PartitionKey::None, &o("https://b.test")).unwrap();
        assert!(past.set_item("k", "v").is_err(), "past the bytes");

        let other = ZoneId::new();
        let at_cap = PartitionKey::Custom("p".repeat(MAX_PARTITION_NAME_BYTES - 7));
        let past_cap = PartitionKey::Custom("p".repeat(MAX_PARTITION_NAME_BYTES - 6));
        store
            .area(other, &at_cap, &o("https://a.test"))
            .unwrap()
            .set_item("k", "v")
            .expect("a partition name at the cap");
        let area = store.area(other, &past_cap, &o("https://a.test")).unwrap();
        assert!(area.set_item("k", "v").is_err(), "a partition name past the cap");
        assert_eq!(store.areas(other).unwrap(), vec![(at_cap, o("https://a.test"))]);
    }
}
