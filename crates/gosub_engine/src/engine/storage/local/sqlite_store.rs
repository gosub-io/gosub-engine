use anyhow::Result;
use r2d2::{Pool, PooledConnection};
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use std::sync::Arc;
use std::time::Duration;

use crate::engine::storage::area::{LocalStore, StorageArea};
use crate::engine::storage::local::file_store::{partition_name, within_zone_quota};
use crate::engine::storage::sqlite_key::{SqliteConnectionManager, SqliteKey};
use crate::engine::storage::types::{parse_origin, parse_top_level, PartitionKey};
use crate::zone::ZoneId;

/// How long a statement waits for another connection's lock before failing. Another process
/// on the same profile (a second browser instance) can hold it for a while.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// SQLite-based local storage implementation
pub struct SqliteLocalStore {
    pool: Pool<SqliteConnectionManager>,
}

impl SqliteLocalStore {
    /// Creates a new SQLite local store with the specified database file path.
    pub fn new(path: &str) -> Result<Self> {
        Self::open(path, None)
    }

    /// Like [`new`](Self::new), encrypted with `key` when given.
    pub fn open(path: &str, key: Option<SqliteKey>) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_URI;

        // One-time setup on a single connection, before the pool exists. Both steps take the
        // write lock, and the pool opens all its connections at once: done per connection,
        // they queued on each other, and any that outwaited the busy timeout failed and were
        // logged by r2d2 as a bare "database is locked" before it retried. WAL mode is a
        // property of the file, so setting it once is enough.
        let setup = Connection::open_with_flags(path, flags)?;
        if let Some(key) = &key {
            key.apply(&setup)?;
        }
        setup.busy_timeout(BUSY_TIMEOUT)?;
        setup.pragma_update(None, "journal_mode", "WAL")?;
        setup.execute_batch(
            "CREATE TABLE IF NOT EXISTS local_storage (
                zone TEXT NOT NULL,
                partition TEXT NOT NULL,
                origin TEXT NOT NULL,
                key TEXT NOT NULL,
                value TEXT NOT NULL,
                updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
                PRIMARY KEY(zone, partition, origin, key)
            );",
        )?;
        drop(setup);

        // Per-connection settings only; none takes a lock. The key goes first.
        let manager = SqliteConnectionManager::file(path)
            .with_flags(flags)
            .with_init(move |c| {
                if let Some(key) = &key {
                    key.apply(c)?;
                }
                c.busy_timeout(BUSY_TIMEOUT)?;
                c.pragma_update(None, "foreign_keys", "ON")
            });

        let pool = Pool::builder()
            .max_size(16)
            .connection_timeout(std::time::Duration::from_secs(5))
            .build(manager)?;

        Ok(Self { pool })
    }
}

impl LocalStore for SqliteLocalStore {
    fn area(&self, zone: ZoneId, part: &PartitionKey, origin: &url::Origin) -> Result<Arc<dyn StorageArea>> {
        Ok(Arc::new(SqliteLocalArea {
            pool: self.pool.clone(),
            zone,
            partition: match part {
                PartitionKey::None => "".to_string(),
                PartitionKey::TopLevel(o) => format!("top:{}", o.ascii_serialization()),
                PartitionKey::Custom(s) => s.to_string(),
            },
            partition_name: partition_name(part),
            origin: origin.ascii_serialization(),
        }))
    }

    fn areas(&self, zone: ZoneId) -> Result<Vec<(PartitionKey, url::Origin)>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT DISTINCT partition, origin FROM local_storage WHERE zone=?1")?;
        let rows = stmt.query_map(params![zone.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut areas = Vec::new();
        for row in rows {
            let (partition, origin) = row?;
            let Some(origin) = parse_origin(&origin) else {
                continue;
            };
            // The inverse of the encoding in `area`.
            let part = if partition.is_empty() {
                PartitionKey::None
            } else if let Some(top) = partition.strip_prefix("top:").and_then(parse_top_level) {
                PartitionKey::TopLevel(top)
            } else {
                PartitionKey::Custom(partition)
            };
            areas.push((part, origin));
        }
        Ok(areas)
    }
}

struct SqliteLocalArea {
    pool: Pool<SqliteConnectionManager>,
    zone: ZoneId,
    partition: String,
    /// The partition as the file store names it, which its cap measures.
    partition_name: String,
    origin: String,
}

impl SqliteLocalArea {
    fn conn(&self) -> Result<PooledConnection<SqliteConnectionManager>> {
        Ok(self.pool.get()?)
    }
}

impl StorageArea for SqliteLocalArea {
    fn get_item(&self, key: &str) -> Option<String> {
        let conn = self.conn().ok()?;
        conn.query_row(
            "SELECT value FROM local_storage WHERE zone=?1 AND partition=?2 AND origin=?3 AND key=?4",
            params![self.zone.to_string(), self.partition, self.origin, key],
            |row| row.get::<_, String>(0),
        )
        .ok()
    }

    fn set_item(&self, key: &str, value: &str) -> Result<()> {
        let mut conn = self.conn()?;
        // Immediate: the write lock is taken before the zone is counted, so two
        // first items cannot both take the last place.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let zone = self.zone.to_string();
        let holds_items: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM local_storage WHERE zone=?1 AND partition=?2 AND origin=?3)",
            params![zone, self.partition, self.origin],
            |row| row.get(0),
        )?;
        if !holds_items {
            // Names as stored here; within a few bytes per area of the file store's.
            let (areas, name_bytes): (i64, i64) = tx.query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(partition AS BLOB)) + LENGTH(CAST(origin AS BLOB))), 0)
                 FROM (SELECT DISTINCT partition, origin FROM local_storage WHERE zone=?1)",
                params![zone],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            within_zone_quota(areas as usize, name_bytes as usize, &self.partition_name, &self.origin)?;
        }
        tx.execute(
            "INSERT INTO local_storage(zone,partition,origin,key,value) VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(zone,partition,origin,key) DO UPDATE
             SET value=excluded.value, updated_at=strftime('%s','now')",
            params![zone, self.partition, self.origin, key, value],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn remove_item(&self, key: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM local_storage WHERE zone=?1 AND partition=?2 AND origin=?3 AND key=?4",
            params![self.zone.to_string(), self.partition, self.origin, key],
        )?;
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM local_storage WHERE zone=?1 AND partition=?2 AND origin=?3",
            params![self.zone.to_string(), self.partition, self.origin],
        )?;
        Ok(())
    }

    fn len(&self) -> usize {
        let conn = match self.conn() {
            Ok(c) => c,
            Err(_) => return 0,
        };
        conn.query_row::<u32, _, _>(
            "SELECT COUNT(*) FROM local_storage WHERE zone=?1 AND partition=?2 AND origin=?3",
            params![self.zone.to_string(), self.partition, self.origin],
            |row| row.get(0),
        )
        .unwrap_or(0) as usize
    }

    fn keys(&self) -> Vec<String> {
        let conn = match self.conn() {
            Ok(c) => c,
            Err(_) => return vec![],
        };
        let mut stmt = match conn
            .prepare("SELECT key FROM local_storage WHERE zone=?1 AND partition=?2 AND origin=?3 ORDER BY key")
        {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = match stmt.query_map(params![self.zone.to_string(), self.partition, self.origin], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(r) => r,
            Err(_) => return vec![],
        };

        rows.filter_map(Result::ok).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::storage::local::file_store::{
        MAX_PARTITION_NAME_BYTES, MAX_ZONE_AREAS, MAX_ZONE_AREA_NAME_BYTES,
    };

    fn o(s: &str) -> url::Origin {
        url::Url::parse(s).expect("valid URL").origin()
    }

    /// Every partition kind reads back as itself; areas with no items, and other
    /// zones' areas, are not listed.
    #[test]
    fn a_zone_lists_the_areas_that_hold_items() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteLocalStore::new(dir.path().join("local.db").to_str().unwrap()).unwrap();
        let zone = ZoneId::new();
        let parts = [
            PartitionKey::None,
            PartitionKey::TopLevel(o("https://top.test:8443")),
            PartitionKey::Custom("profile".into()),
            PartitionKey::Custom("top:work".into()),
            PartitionKey::Custom("top:https://example.com/work".into()),
        ];
        for part in &parts {
            store
                .area(zone, part, &o("https://a.test"))
                .unwrap()
                .set_item("k", "v")
                .unwrap();
        }
        store
            .area(zone, &PartitionKey::None, &o("https://visited.test"))
            .unwrap();
        let emptied = store
            .area(zone, &PartitionKey::None, &o("https://emptied.test"))
            .unwrap();
        emptied.set_item("k", "v").unwrap();
        emptied.remove_item("k").unwrap();
        store
            .area(ZoneId::new(), &PartitionKey::None, &o("https://other-zone.test"))
            .unwrap()
            .set_item("k", "v")
            .unwrap();

        let areas = store.areas(zone).unwrap();
        assert_eq!(areas.len(), parts.len(), "{areas:?}");
        for part in &parts {
            assert!(
                areas.contains(&(part.clone(), o("https://a.test"))),
                "{part:?} in {areas:?}"
            );
        }
    }

    /// Rows for `areas` as `(partition, origin)` in the stored form, one item each.
    fn plant(store: &SqliteLocalStore, zone: ZoneId, areas: impl Iterator<Item = (String, String)>) {
        let mut conn = store.pool.get().unwrap();
        let tx = conn.transaction().unwrap();
        for (partition, origin) in areas {
            tx.execute(
                "INSERT INTO local_storage(zone,partition,origin,key,value) VALUES (?1,?2,?3,'k','v')",
                params![zone.to_string(), partition, origin],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    /// A zone at its cap of areas refuses a new area's first item; its areas
    /// keep taking items, one cleared makes room, and another zone is not held.
    #[test]
    fn a_full_zone_refuses_a_new_area() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteLocalStore::new(dir.path().join("local.db").to_str().unwrap()).unwrap();
        let zone = ZoneId::new();
        plant(
            &store,
            zone,
            (0..MAX_ZONE_AREAS).map(|i| (String::new(), format!("https://s{i}.test"))),
        );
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

        let indexed = store.area(zone, &PartitionKey::None, &o("https://s0.test")).unwrap();
        indexed.set_item("k2", "v").expect("an area with items takes more");
        indexed.clear().unwrap();
        new.set_item("k", "v").expect("the cleared area made room");
    }

    /// The names of a zone's areas are capped in bytes, a partition name on its own.
    #[test]
    fn a_new_area_past_the_name_caps_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteLocalStore::new(dir.path().join("local.db").to_str().unwrap()).unwrap();
        let zone = ZoneId::new();
        // Stored name + 16-byte origin, leaving 18 bytes: `none` + `https://a.test`.
        let big = "x".repeat(MAX_ZONE_AREA_NAME_BYTES - 18 - 16);
        plant(&store, zone, std::iter::once((big, "https://big.test".to_string())));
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
