//! SQLite-backed cookie store.
//!
//! `SqliteCookieStore` persists all zones' cookie jars in a single SQLite database
//! (one `cookies` table, one row per cookie); jars are cached in memory and returned
//! wrapped in a [`PersistentCookieJar`](crate::cookies::PersistentCookieJar), so every
//! jar mutation snapshots back to this store.
//!
//! Database access goes through an `r2d2` pool for multi-threaded use. `save_zone`
//! rewrites the zone's cookie set (DELETE + INSERT). Persistence is best-effort:
//! database errors are logged, never panicked on.
//!
//! A save never deletes what the load did not deliver. A zone whose load fails keeps working
//! in memory, but does not persist for this store instance's lifetime: its stored rows stay
//! as they are for the next one. A row that does not read as a cookie is logged and stays in
//! the database, until the site sets that cookie anew or the zone is removed.
//!
//! ```ignore,no_run
//! let store = SqliteCookieStore::new("cookies.sqlite".into())?; // -> Arc<SqliteCookieStore>
//!
//! // New zones will receive a PersistentCookieJar minted by this store.
//! let zone_id = engine.zone().cookie_store(store).create()?;
//! ```

use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use r2d2::{Pool, PooledConnection};
use rusqlite::{params, Connection, Row, TransactionBehavior};

use crate::engine::cookies::cookie_jar::{CookieJar, DefaultCookieJar};
use crate::engine::cookies::cookies::WeakCookieStore;
use crate::engine::cookies::store::CookieStore;
use crate::engine::cookies::{Cookie, CookieJarHandle};
use crate::engine::storage::sqlite_key::{self, SqliteConnectionManager, SqliteKey};
use crate::engine::zone::ZoneId;
use crate::EngineError;

/// The zones whose jars do not hold everything the database does.
#[derive(Default)]
struct LoadState {
    /// The load failed. Sticky for this store's lifetime: even a released jar may still have
    /// live handles.
    session_only_zones: HashSet<ZoneId>,
    /// The load came across rows that do not read as cookies.
    zones_with_unreadable_rows: HashSet<ZoneId>,
}

/// The stored rows of one zone.
#[derive(Default)]
struct ZoneRows {
    jar: DefaultCookieJar,
    /// The rowids of what is in `jar`.
    readable: Vec<i64>,
    /// The rowids of what does not read as a cookie, and why.
    unreadable: Vec<(i64, rusqlite::Error)>,
}

/// A SQLite-based cookie store that persists cookies across sessions.
pub struct SqliteCookieStore {
    /// Connection pool for SQLite database (so it can run multithreaded)
    pool: Pool<SqliteConnectionManager>,
    /// Cookie jars per zone
    jars: RwLock<HashMap<ZoneId, CookieJarHandle>>,
    /// Serializes initial loading through cache insertion, so a losing concurrent load cannot
    /// mark a successfully provisioned zone as session-only. Never taken by persistence callbacks.
    provisioning: Mutex<()>,
    /// Held for a lookup or an insert only, never across database access.
    load_state: Mutex<LoadState>,
    /// Self handle provided to persistent jars for callback persistence. Weak, or the store
    /// would hold itself and never drop (nor the key its pool holds).
    store_self: WeakCookieStore,
}

impl SqliteCookieStore {
    /// Opens (or creates) a SQLite database at `path` and ensures the schema exists.
    ///
    /// Returns an `Arc<Self>` ready to be used as a `CookieStoreHandle`.
    ///
    /// # Errors
    /// Returns [`EngineError::CookieStore`] if the pool cannot be created or the
    /// `cookies` table cannot be created/migrated.
    pub fn new(path: PathBuf) -> Result<Arc<Self>, EngineError> {
        Self::open(path, None)
    }

    /// Like [`new`](Self::new), encrypted with `key` when given.
    pub fn open(path: PathBuf, key: Option<SqliteKey>) -> Result<Arc<Self>, EngineError> {
        let manager = sqlite_key::manager(&path, key).map_err(|e| EngineError::CookieStore(e.into()))?;
        let pool = Pool::new(manager).map_err(|e| EngineError::CookieStore(e.into()))?;

        {
            let conn = pool.get().map_err(|e| EngineError::CookieStore(e.into()))?;

            // Drop table if the expires column is TEXT (pre-i64 schema).
            let old_schema = conn
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('cookies') \
                     WHERE name='expires' AND type='TEXT'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap_or(0)
                > 0;
            if old_schema {
                conn.execute_batch("DROP TABLE IF EXISTS cookies;")
                    .map_err(|e| EngineError::CookieStore(e.into()))?;
            }

            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS cookies (
                    zone_id    TEXT    NOT NULL,
                    origin     TEXT    NOT NULL,
                    name       TEXT    NOT NULL,
                    value      TEXT    NOT NULL,
                    path       TEXT,
                    domain     TEXT,
                    secure     INTEGER NOT NULL,
                    expires    INTEGER,
                    same_site  TEXT,
                    http_only  INTEGER NOT NULL,
                    created_at INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (zone_id, origin, name, path, domain)
                );",
            )
            .map_err(|e| EngineError::CookieStore(e.into()))?;

            // Add created_at to any pre-existing table that lacks it.
            let _ = conn.execute_batch("ALTER TABLE cookies ADD COLUMN created_at INTEGER NOT NULL DEFAULT 0;");
        }

        Ok(Arc::new_cyclic(|store_self| Self {
            pool,
            jars: RwLock::new(HashMap::new()),
            provisioning: Mutex::new(()),
            load_state: Mutex::new(LoadState::default()),
            store_self: store_self.clone() as WeakCookieStore,
        }))
    }

    /// Borrows a pooled SQLite connection, logging on failure.
    fn conn(&self) -> Option<PooledConnection<SqliteConnectionManager>> {
        match self.pool.get() {
            Ok(conn) => Some(conn),
            Err(e) => {
                log::error!("Failed to get cookie DB connection: {e}");
                None
            }
        }
    }

    /// Loads all cookies for `zone_id` from the database into a new [`DefaultCookieJar`].
    ///
    /// Best-effort: on database errors an empty jar is returned, the error is logged, and the
    /// zone does not persist from then on. Rows that do not read as cookies are logged and
    /// left out of the jar; saving the zone keeps them.
    fn load_zone(&self, zone_id: ZoneId) -> DefaultCookieJar {
        let rows = self.conn().and_then(|conn| match read_zone(&conn, zone_id) {
            Ok(rows) => Some(rows),
            Err(e) => {
                log::error!("Failed to load cookies for zone {zone_id}: {e}");
                None
            }
        });
        let Some(ZoneRows {
            mut jar, unreadable, ..
        }) = rows
        else {
            self.load_state.lock().session_only_zones.insert(zone_id);
            return DefaultCookieJar::new();
        };

        if !unreadable.is_empty() {
            for (rowid, e) in &unreadable {
                log::error!("Skipping unreadable cookie row {rowid} of zone {zone_id}: {e}");
            }
            self.load_state.lock().zones_with_unreadable_rows.insert(zone_id);
        }

        // Remove any cookies that expired while the browser was closed.
        jar.purge_expired();
        jar
    }

    /// Replaces the cookies for `zone_id` with the contents of `jar` in a transaction.
    ///
    /// DELETEs the existing rows for the zone and INSERTs the new set, except the rows that
    /// do not read as cookies: `jar` never had those. A zone whose load failed is not saved.
    /// Best-effort: on database errors the snapshot is skipped and the error is logged.
    fn save_zone(&self, zone_id: ZoneId, jar: &DefaultCookieJar) {
        let keep_unreadable = {
            let state = self.load_state.lock();
            if state.session_only_zones.contains(&zone_id) {
                return;
            }
            state.zones_with_unreadable_rows.contains(&zone_id)
        };
        let Some(mut conn) = self.conn() else {
            return;
        };
        // Immediate: reading first and only then asking for the write lock could be refused.
        let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
            Ok(tx) => tx,
            Err(e) => {
                log::error!("Failed to start cookie transaction for zone {zone_id}: {e}");
                return;
            }
        };

        let deleted = if keep_unreadable {
            delete_readable_rows(&tx, zone_id)
        } else {
            tx.execute("DELETE FROM cookies WHERE zone_id = ?1", [zone_id.to_string()])
                .map(|_| ())
        };
        if let Err(e) = deleted {
            log::error!("Failed to delete cookies for zone {zone_id}: {e}");
            return;
        }

        {
            // OR REPLACE: a kept unreadable row gives way to the cookie set anew under its key.
            let mut stmt = match tx.prepare(
                "INSERT OR REPLACE INTO cookies (zone_id, origin, name, value, path, domain, secure, expires, same_site, http_only, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
            ) {
                Ok(stmt) => stmt,
                Err(e) => {
                    log::error!("Failed to prepare cookie INSERT: {e}");
                    return;
                }
            };

            for (origin, cookies) in &jar.entries {
                for cookie in cookies {
                    if let Err(e) = stmt.execute(params![
                        zone_id.to_string(),
                        origin,
                        cookie.name,
                        cookie.value,
                        cookie.path,
                        cookie.domain,
                        cookie.secure as i64,
                        cookie.expires,
                        cookie.same_site,
                        cookie.http_only as i64,
                        cookie.created_at,
                    ]) {
                        log::error!("Failed to insert cookie for zone {zone_id}: {e}");
                        return;
                    }
                }
            }
        }

        if let Err(e) = tx.commit() {
            log::error!("Failed to commit cookie snapshot for zone {zone_id}: {e}");
        }
    }

    /// Deletes all cookies for `zone_id` from the database (best-effort).
    fn remove_zone_from_db(&self, zone_id: ZoneId) {
        let Some(conn) = self.conn() else {
            return;
        };
        if let Err(e) = conn.execute("DELETE FROM cookies WHERE zone_id = ?1", [zone_id.to_string()]) {
            log::error!("Failed to delete cookies for zone {zone_id}: {e}");
        }
    }
}

/// Reads the stored rows of `zone_id`. An error is a failure to read the database, so more
/// rows may be there; a row that merely does not read as a cookie is in `unreadable`.
fn read_zone(conn: &Connection, zone_id: ZoneId) -> rusqlite::Result<ZoneRows> {
    let mut stmt = conn.prepare(
        "SELECT origin, name, value, path, domain, secure, expires, same_site, http_only, created_at, rowid
         FROM cookies WHERE zone_id = ?1",
    )?;
    let mut rows = stmt.query([zone_id.to_string()])?;

    let mut read = ZoneRows::default();
    while let Some(row) = rows.next()? {
        let rowid = row.get(10)?;
        match read_cookie(row) {
            Ok((origin, cookie)) => {
                read.jar.entries.entry(origin).or_default().push(cookie);
                read.readable.push(rowid);
            }
            Err(e) => read.unreadable.push((rowid, e)),
        }
    }
    Ok(read)
}

/// The cookie in a row of [`read_zone`]'s query, and the origin it is stored under.
fn read_cookie(row: &Row) -> rusqlite::Result<(String, Cookie)> {
    let origin = row.get(0)?;
    let cookie = Cookie {
        name: row.get(1)?,
        value: row.get(2)?,
        path: row.get(3)?,
        domain: row.get(4)?,
        secure: row.get::<_, i64>(5)? != 0,
        expires: row.get(6)?,
        same_site: row.get(7)?,
        http_only: row.get::<_, i64>(8)? != 0,
        created_at: row.get(9).unwrap_or(0),
    };
    Ok((origin, cookie))
}

/// Deletes the rows of `zone_id` that read as cookies. Which those are is looked up anew: a
/// rowid noted at load time may be another row's by now.
fn delete_readable_rows(conn: &Connection, zone_id: ZoneId) -> rusqlite::Result<()> {
    let rows = read_zone(conn, zone_id)?;
    let mut stmt = conn.prepare("DELETE FROM cookies WHERE rowid = ?1")?;
    for rowid in rows.readable {
        stmt.execute([rowid])?;
    }
    Ok(())
}

impl CookieStore for SqliteCookieStore {
    /// A failed initial load provisions an empty session-only jar; its zone stays unable to
    /// persist even after release/reopen within this same store instance.
    fn jar_for(&self, zone_id: ZoneId) -> Option<CookieJarHandle> {
        let _provisioning = self.provisioning.lock();
        crate::cookies::store::provision_persistent_jar(&self.jars, &self.store_self, zone_id, || {
            self.load_zone(zone_id)
        })
    }

    fn persist_zone_from_snapshot(&self, zone_id: ZoneId, snapshot: &DefaultCookieJar) {
        self.save_zone(zone_id, snapshot);
    }

    /// Persists a final snapshot for `zone_id` and evicts its cached jar; database rows stay.
    fn release_zone(&self, zone_id: ZoneId) {
        if let Some(snapshot) = crate::cookies::store::evict_and_snapshot(&self.jars, zone_id) {
            self.save_zone(zone_id, &snapshot);
        }
    }

    /// Removes `zone_id` from both the in-memory cache and the database.
    fn remove_zone(&self, zone_id: ZoneId) {
        self.jars.write().remove(&zone_id);
        self.remove_zone_from_db(zone_id);
    }

    /// Only jars of type [`PersistentCookieJar`](crate::cookies::PersistentCookieJar)
    /// wrapping a [`DefaultCookieJar`] are snapshotted, keeping the format stable.
    fn persist_all(&self) {
        let jars = self.jars.read();
        crate::cookies::store::snapshot_cached_jars(&jars, |zone_id, snapshot| self.save_zone(zone_id, snapshot));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderMap;
    use url::Url;

    fn set_cookie(store: &SqliteCookieStore, zone: ZoneId, line: &str) {
        let mut headers = HeaderMap::new();
        headers.append(http::header::SET_COOKIE, line.parse().unwrap());
        store.jar_for(zone).unwrap().write().store_response_cookies(
            &Url::parse("https://example.com/").unwrap(),
            &headers,
            None,
        );
    }

    /// The names of the rows stored for `zone`, readable or not.
    fn stored_names(store: &SqliteCookieStore, zone: ZoneId) -> Vec<String> {
        let conn = store.pool.get().unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM cookies WHERE zone_id = ?1 ORDER BY name")
            .unwrap();
        let names = stmt.query_map([zone.to_string()], |row| row.get(0)).unwrap();
        names.map(Result::unwrap).collect()
    }

    fn sql(store: &SqliteCookieStore, batch: &str) {
        store.pool.get().unwrap().execute_batch(batch).unwrap();
    }

    /// A database at `path` with one cookie, `kept`, for `zone`.
    fn seeded(path: &std::path::Path, zone: ZoneId) {
        let store = SqliteCookieStore::new(path.to_path_buf()).unwrap();
        set_cookie(&store, zone, "kept=1; Max-Age=3600");
        assert_eq!(stored_names(&store, zone), ["kept"]);
    }

    type Save = fn(&SqliteCookieStore, ZoneId);

    /// Every way a jar's contents reach the database.
    fn saves() -> [(&'static str, Save); 3] {
        [
            ("change", |store, zone| set_cookie(store, zone, "new=1; Max-Age=3600")),
            ("flush", |store, _| store.persist_all()),
            ("release", |store, zone| store.release_zone(zone)),
        ]
    }

    /// The jar of a zone that could not be loaded does not hold the zone's cookies, so saving
    /// it must not replace them - not later in the session either, and not from a handle that
    /// outlived the zone. The other zones keep saving, and the store opened again has it all.
    #[test]
    fn a_failed_load_does_not_delete_the_stored_cookies() {
        for (name, save) in saves() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("cookies.sqlite");
            let (zone, other) = (ZoneId::new(), ZoneId::new());
            seeded(&path, zone);

            let store = SqliteCookieStore::new(path.clone()).unwrap();
            sql(&store, "ALTER TABLE cookies RENAME TO away;");
            let jar = store.jar_for(zone).unwrap();
            sql(&store, "ALTER TABLE away RENAME TO cookies;");

            save(&store, zone);
            assert_eq!(stored_names(&store, zone), ["kept"], "{name}");
            store.release_zone(zone);
            jar.write().clear();
            assert_eq!(stored_names(&store, zone), ["kept"], "{name}, then a stale handle");

            set_cookie(&store, other, "other=1; Max-Age=3600");
            assert_eq!(stored_names(&store, other), ["other"], "{name}");

            let reopened = SqliteCookieStore::new(path).unwrap();
            set_cookie(&reopened, zone, "new=1; Max-Age=3600");
            assert_eq!(stored_names(&reopened, zone), ["kept", "new"], "{name}");
        }
    }

    /// The cookies set in a zone that could not be loaded are there for the session.
    #[test]
    fn a_zone_that_failed_to_load_keeps_its_cookies_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let zone = ZoneId::new();
        let store = SqliteCookieStore::new(dir.path().join("cookies.sqlite")).unwrap();
        sql(&store, "ALTER TABLE cookies RENAME TO away;");
        let jar = store.jar_for(zone).unwrap();
        sql(&store, "ALTER TABLE away RENAME TO cookies;");
        set_cookie(&store, zone, "session=1");
        assert_eq!(jar.read().cookies().unwrap().len(), 1);
    }

    /// A row that does not read as a cookie stays in the database, and does not keep the
    /// zone's other cookies from being loaded and saved.
    #[test]
    fn an_unreadable_row_is_kept() {
        for (name, save) in saves() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("cookies.sqlite");
            let zone = ZoneId::new();
            seeded(&path, zone);

            let store = SqliteCookieStore::new(path.clone()).unwrap();
            // A value that is not UTF-8, and one of the wrong type.
            sql(
                &store,
                &format!(
                    "INSERT INTO cookies (zone_id, origin, name, value, path, secure, http_only)
                     VALUES ('{zone}', 'https://example.com', 'blob', X'FF', '/', 0, 0),
                            ('{zone}', 'https://example.com', 'text', 'v', '/', 'yes', 0);"
                ),
            );
            let loaded = store.jar_for(zone).unwrap().read().cookies().unwrap();
            assert_eq!(loaded.len(), 1, "{name}: {loaded:?}");

            save(&store, zone);
            set_cookie(&store, zone, "kept=2; Max-Age=3600");
            set_cookie(&store, zone, "z=1; Max-Age=3600");
            set_cookie(&store, zone, "z=; Max-Age=0");
            let mut want = vec!["blob", "kept", "text"];
            if name == "change" {
                want.insert(2, "new");
            }
            assert_eq!(stored_names(&store, zone), want, "{name}");
        }
    }

    /// The site setting a cookie anew replaces the unreadable row under the same key; the save
    /// does not fail on it.
    #[test]
    fn a_new_cookie_replaces_the_unreadable_row_it_collides_with() {
        let dir = tempfile::tempdir().unwrap();
        let zone = ZoneId::new();
        let store = SqliteCookieStore::new(dir.path().join("cookies.sqlite")).unwrap();
        sql(
            &store,
            &format!(
                "INSERT INTO cookies (zone_id, origin, name, value, path, domain, secure, http_only)
                 VALUES ('{zone}', 'https://example.com', 'id', X'FF', '/', 'example.com', 0, 0);"
            ),
        );
        set_cookie(&store, zone, "id=fresh; Domain=example.com; Max-Age=3600");
        store.release_zone(zone);
        let loaded = store.jar_for(zone).unwrap().read().cookies().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].1.value, "fresh");
        assert_eq!(stored_names(&store, zone), ["id"]);
    }

    /// Removing a zone deletes all it stored, whatever its load made of it.
    #[test]
    fn removing_a_zone_deletes_what_could_not_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.sqlite");
        let zone = ZoneId::new();
        seeded(&path, zone);
        let store = SqliteCookieStore::new(path).unwrap();
        sql(&store, "UPDATE cookies SET value = X'FF';");
        let _ = store.jar_for(zone).unwrap();
        store.remove_zone(zone);
        assert!(stored_names(&store, zone).is_empty());
    }
}
