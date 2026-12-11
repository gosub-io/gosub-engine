use anyhow::Result;
use r2d2::{Pool, PooledConnection};
use rusqlite::{params, Connection, OpenFlags};
use std::sync::Arc;
use std::time::Duration;

use crate::engine::storage::area::{LocalStore, StorageArea};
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
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO local_storage(zone,partition,origin,key,value) VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(zone,partition,origin,key) DO UPDATE
             SET value=excluded.value, updated_at=strftime('%s','now')",
            params![self.zone.to_string(), self.partition, self.origin, key, value],
        )?;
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
}
