//! `localStorage` as one JSON file per `(zone, partition, origin)` area.
//!
//! Plain files rather than SQLite because the storage service's filter allows
//! `openat`, the rename that replaces a file whole, and not much else (no
//! locks, no directory listing). Filenames are hex-encoded tuples, so
//! page-controlled strings never reach a path; keys live inside the file.
//! Per-value and per-area size caps, caps on a zone's areas, and a cap on
//! areas kept loaded.
//!
//! Since a name cannot be turned back into its tuple and the directory cannot
//! be listed, each zone keeps an index file of its areas that hold items.

use crate::engine::storage::types::{parse_origin, parse_top_level};
use crate::storage::{LocalStore, PartitionKey, StorageArea};
use crate::zone::ZoneId;
use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const MAX_VALUE_BYTES: usize = 5 * 1024 * 1024;
/// Per-origin quota, in the range browsers use.
pub const MAX_AREA_BYTES: usize = 10 * 1024 * 1024;
/// Areas a store keeps loaded with no handle out on them. Each holds its
/// items in memory, up to the quota; a page naming origins without end would
/// otherwise grow the service to its memory limit. One with a handle out is
/// never let go of (its handle is the live copy), and a let-go area reloads
/// from its file on next use.
pub const MAX_LOADED_AREAS: usize = 64;
/// Areas with items a zone keeps, in every local store kind. A listing of the
/// zone's areas goes to the broker in one 16 MiB frame, and the zone's index
/// file is rewritten whole on each area's first item. Pages name areas by
/// origin and top-level origin, a few hundred bytes at most. Shared by every
/// site in the zone: one site that names enough subdomains fills it for the
/// others until areas are cleared.
pub const MAX_ZONE_AREAS: usize = 10_000;
/// ...and the bytes of their names (partition name and origin): a listing of
/// a full zone stays near a quarter of a frame.
pub const MAX_ZONE_AREA_NAME_BYTES: usize = 4 * 1024 * 1024;
/// A partition name as [`partition_name`] writes it. Only an embedder names a
/// custom partition; a page's top-level origin is far below this. An area
/// stored under a longer name before this cap keeps working until it is
/// emptied; then it takes no first item again.
pub const MAX_PARTITION_NAME_BYTES: usize = 1024;

/// Loaded areas by file path.
type AreaMap = Mutex<HashMap<PathBuf, Arc<FileArea>>>;
type Areas = Arc<AreaMap>;

#[derive(Debug, Clone)]
pub struct FileLocalStore {
    dir: PathBuf,
    /// Loaded areas, so handles to the same area share state (and, through
    /// [`live_area`], with every other store in the process).
    areas: Areas,
}

/// The one live [`FileArea`] of a file, process-wide, or a fresh load. Each
/// area keeps its items in memory and rewrites its file whole, so two copies
/// of one file - two stores on a directory, or a handle that outlived its
/// store and a store reopened since - would write over each other. Weak, so
/// an area goes once no store caches it and no handle holds it.
fn live_area(path: &Path, index: Arc<ZoneIndex>, entry: IndexEntry) -> Result<Arc<FileArea>> {
    static LIVE: std::sync::LazyLock<Mutex<HashMap<PathBuf, std::sync::Weak<FileArea>>>> =
        std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
    let mut live = LIVE.lock();
    if let Some(area) = live.get(path).and_then(std::sync::Weak::upgrade) {
        return Ok(area);
    }
    live.retain(|_, area| area.strong_count() > 0);
    let area = Arc::new(FileArea::load(path.to_path_buf(), index, entry)?);
    // An area with items that the index does not name (written before the zone
    // kept one, or after the index was damaged) goes on it once it is loaded:
    // nothing else could find it again.
    if !area.is_empty() {
        area.index.keep(&area.entry);
    }
    live.insert(path.to_path_buf(), Arc::downgrade(&area));
    Ok(area)
}

/// The one live [`ZoneIndex`] of a file, process-wide, as [`live_area`] is for areas.
fn live_index(path: &Path) -> Arc<ZoneIndex> {
    static LIVE: std::sync::LazyLock<Mutex<HashMap<PathBuf, std::sync::Weak<ZoneIndex>>>> =
        std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
    let mut live = LIVE.lock();
    if let Some(index) = live.get(path).and_then(std::sync::Weak::upgrade) {
        return index;
    }
    live.retain(|_, index| index.strong_count() > 0);
    let index = Arc::new(ZoneIndex::new(path.to_path_buf()));
    live.insert(path.to_path_buf(), Arc::downgrade(&index));
    index
}

/// An area in its zone's index: `(partition name, origin)`.
type IndexEntry = (String, String);

/// The areas of one zone that hold items. A damaged file starts over empty: an
/// area goes back on it when it is next loaded with items. An area with items
/// that is not loaded again stays off it, and unlisted.
///
/// Read on first use. One that exists but cannot be read (its permissions, an
/// I/O error) may be whole, so it is not started over - the next change would
/// write it out with one entry - and is read again on the next use. Until then
/// only what needs it fails: a listing and an area's first item. The areas
/// themselves keep working.
#[derive(Debug)]
struct ZoneIndex {
    path: PathBuf,
    state: Mutex<IndexState>,
}

#[derive(Debug, Default)]
struct IndexState {
    /// `None` until the file has been read.
    entries: Option<BTreeSet<IndexEntry>>,
    /// Areas with items that were loaded or written while the file could not
    /// be read; they go on it with the first read that works.
    pending: BTreeSet<IndexEntry>,
    /// `entries` differ from the file: a write failed. Every later use of the
    /// index tries again.
    unsaved: bool,
}

impl ZoneIndex {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::default(),
        }
    }

    /// The entries, read from the file if they are not yet, with `pending`
    /// moved onto them.
    fn loaded<'a>(&self, state: &'a mut IndexState) -> Result<&'a mut BTreeSet<IndexEntry>> {
        let entries = match state.entries.take() {
            Some(entries) => entries,
            None => {
                let mut entries = self.read()?;
                let before = entries.len();
                entries.append(&mut state.pending);
                state.unsaved |= entries.len() > before;
                entries
            }
        };
        Ok(state.entries.insert(entries))
    }

    fn read(&self) -> Result<BTreeSet<IndexEntry>> {
        match std::fs::read(&self.path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                log::warn!("area index {} is damaged ({e}); starting it over", self.path.display());
                BTreeSet::new()
            })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
            Err(e) => Err(anyhow!("area index {} cannot be read: {e}", self.path.display())),
        }
    }

    /// Writes the loaded entries out; until that works, `unsaved` stays set.
    fn save(&self, state: &mut IndexState) -> Result<()> {
        let written = write_whole(&self.path, &serde_json::to_vec(self.loaded(state)?)?);
        state.unsaved = written.is_err();
        written
    }

    /// The entries; ones the file does not hold yet are written out first.
    fn entries(&self) -> Result<Vec<IndexEntry>> {
        let mut state = self.state.lock();
        self.loaded(&mut state)?;
        if state.unsaved {
            if let Err(e) = self.save(&mut state) {
                log::warn!("area index {} not updated: {e}", self.path.display());
            }
        }
        Ok(self.loaded(&mut state)?.iter().cloned().collect())
    }

    /// Fails when the index cannot be read or written, or is full; the area
    /// must then not take its first item, or it would hold data no listing
    /// finds.
    fn add(&self, entry: &IndexEntry) -> Result<()> {
        let mut state = self.state.lock();
        let entries = self.loaded(&mut state)?;
        if !entries.contains(entry) {
            let name_bytes = entries.iter().map(|(p, o)| p.len() + o.len()).sum();
            within_zone_quota(entries.len(), name_bytes, &entry.0, &entry.1)?;
        }
        let added = entries.insert(entry.clone());
        if !added && !state.unsaved {
            return Ok(());
        }
        let written = self.save(&mut state);
        if written.is_err() && added {
            self.loaded(&mut state)?.remove(entry);
        }
        written
    }

    /// [`Self::add`] for an area that holds items already: one the file cannot
    /// take now goes on it once the file can be read again, and one it cannot
    /// write stays listed and is written by a later use of the index.
    fn keep(&self, entry: &IndexEntry) {
        let mut state = self.state.lock();
        let added = match self.loaded(&mut state) {
            Ok(entries) => entries.insert(entry.clone()),
            Err(e) => {
                if state.pending.insert(entry.clone()) {
                    log::warn!("{e}; an area goes on it once it can be");
                }
                return;
            }
        };
        if !added && !state.unsaved {
            return;
        }
        if let Err(e) = self.save(&mut state) {
            log::warn!("area index {} not updated: {e}", self.path.display());
        }
    }

    /// A failed read or write leaves the area listed, empty: the listing skips
    /// it, and the next use of the index writes it out.
    fn remove(&self, entry: &IndexEntry) {
        let mut state = self.state.lock();
        state.pending.remove(entry);
        let removed = match self.loaded(&mut state) {
            Ok(entries) => entries.remove(entry),
            Err(e) => {
                log::warn!("{e}");
                return;
            }
        };
        if !removed && !state.unsaved {
            return;
        }
        if let Err(e) = self.save(&mut state) {
            log::warn!("area index {} not updated: {e}", self.path.display());
        }
    }
}

/// Refuses a new area named `partition` (as [`partition_name`] writes it) and
/// `origin` in a zone whose areas with items number `areas` and have
/// `name_bytes` of names, past the caps on a zone and on a partition name.
/// Every local store kind applies it to an area's first item.
pub(crate) fn within_zone_quota(areas: usize, name_bytes: usize, partition: &str, origin: &str) -> Result<()> {
    if partition.len() > MAX_PARTITION_NAME_BYTES {
        return Err(anyhow!(
            "partition name of {} bytes exceeds the {MAX_PARTITION_NAME_BYTES}-byte limit",
            partition.len()
        ));
    }
    if areas >= MAX_ZONE_AREAS {
        return Err(anyhow!("storage quota of {MAX_ZONE_AREAS} areas per zone exceeded"));
    }
    if name_bytes + partition.len() + origin.len() > MAX_ZONE_AREA_NAME_BYTES {
        return Err(anyhow!(
            "storage quota of {MAX_ZONE_AREA_NAME_BYTES} bytes of area names per zone exceeded"
        ));
    }
    Ok(())
}

impl FileLocalStore {
    /// Creates `dir`. Only the broker can: the service has no `mkdir`. The
    /// directory is keyed by its canonical path, so two spellings of it share
    /// one set of areas.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        crate::storage::private_dir(&dir)?;
        let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
        Ok(Self {
            dir,
            areas: Areas::default(),
        })
    }

    /// Uses an existing `dir` without touching it - not even to canonicalize
    /// it, which the service's filter may not allow; pass the canonical path
    /// to share areas with an [`Self::open`] store on the same directory.
    pub fn attach(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            areas: Areas::default(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Fails when the area's file exists but cannot be read or parsed; that
    /// is not cached, so the next use tries again.
    pub fn area_for(&self, zone: &str, partition: &str, origin: &str) -> Result<Arc<FileArea>> {
        let path = self.dir.join(area_file_name(zone, partition, origin));
        let mut areas = self.areas.lock();
        if let Some(area) = areas.get(&path) {
            return Ok(Arc::clone(area));
        }
        let index = live_index(&self.dir.join(index_file_name(zone)));
        let area = live_area(&path, index, (partition.to_string(), origin.to_string()))?;
        areas.insert(path, Arc::clone(&area));
        if areas.len() > MAX_LOADED_AREAS {
            // Only what nobody holds: a handle is the one live copy of its
            // area, and this store's clone is what shares it. The one just
            // loaded is held by `area` and stays.
            areas.retain(|_, cached| Arc::strong_count(cached) > 1);
        }
        Ok(area)
    }

    /// The areas of `zone` that hold items, as `(partition name, origin)`, and
    /// any on the index whose file fails to load. An area written before the
    /// zone kept an index is listed once it has been loaded since: in-process
    /// when a page of its origin opened, through the storage service when such
    /// a page used its storage. An empty area still on the index (its first
    /// write failed, or a crash came between) is taken off it here. Fails when
    /// the zone's index cannot be read.
    pub fn areas_for(&self, zone: &str) -> Result<Vec<(String, String)>> {
        let index = live_index(&self.dir.join(index_file_name(zone)));
        Ok(index
            .entries()?
            .into_iter()
            .filter(|(partition, origin)| match self.area_for(zone, partition, origin) {
                Ok(area) => !area.unindex_if_empty(),
                // Listed: it holds something, and a clear of it should fail
                // rather than skip it.
                Err(e) => {
                    log::warn!("{e}");
                    true
                }
            })
            .collect())
    }
}

/// Wire/file form of a `PartitionKey`. Every variant has its own prefix, so
/// no custom string can name another variant's area (`Custom("")` is not
/// `None`, `Custom("top:...")` is not a `TopLevel`).
pub fn partition_name(part: &PartitionKey) -> String {
    match part {
        PartitionKey::None => "none".to_string(),
        PartitionKey::TopLevel(origin) => format!("top:{}", origin.ascii_serialization()),
        PartitionKey::Custom(s) => format!("custom:{s}"),
    }
}

/// The inverse of [`partition_name`]; `None` for a name it does not write.
pub fn partition_from_name(name: &str) -> Option<PartitionKey> {
    if name == "none" {
        return Some(PartitionKey::None);
    }
    if let Some(top) = name.strip_prefix("top:") {
        return parse_top_level(top).map(PartitionKey::TopLevel);
    }
    name.strip_prefix("custom:")
        .map(|s| PartitionKey::Custom(s.to_string()))
}

/// `<sha-256 of the tuple>.json`: a fixed 69 bytes whatever the inputs, since a
/// host alone can run to 253 bytes and a custom partition has no bound at all,
/// and a path component past `NAME_MAX` (255) cannot be created. Each field is
/// length-prefixed before hashing, so two different tuples never feed the hash
/// the same bytes.
pub(crate) fn area_file_name(zone: &str, partition: &str, origin: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for field in [zone, partition, origin] {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{hex}.json")
}

/// `<sha-256 of the zone>.index.json`: never an area's name, which ends in a
/// bare `.json`.
fn index_file_name(zone: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(zone.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{hex}.index.json")
}

impl LocalStore for FileLocalStore {
    fn area(&self, zone: ZoneId, part: &PartitionKey, origin: &url::Origin) -> Result<Arc<dyn StorageArea>> {
        let area = self.area_for(&zone.to_string(), &partition_name(part), &origin.ascii_serialization())?;
        Ok(area)
    }

    fn areas(&self, zone: ZoneId) -> Result<Vec<(PartitionKey, url::Origin)>> {
        Ok(typed_areas(self.areas_for(&zone.to_string())?))
    }

    fn service_directory(&self) -> Option<PathBuf> {
        Some(self.dir.clone())
    }
}

/// `(partition name, origin)` pairs as [`LocalStore::areas`] gives them; a pair
/// that does not parse is left out.
pub fn typed_areas(areas: Vec<(String, String)>) -> Vec<(PartitionKey, url::Origin)> {
    areas
        .into_iter()
        .filter_map(|(partition, origin)| Some((partition_from_name(&partition)?, parse_origin(&origin)?)))
        .collect()
}

/// Written beside `path` and renamed over it, so a crash mid-write leaves the
/// previous state, never a truncated file. The staged file is synced before the
/// rename (or a power loss could leave the new name on empty contents), and the
/// directory after it (the rename lives there).
fn write_whole(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let staged = path.with_extension("json.new");
    let mut file = std::fs::File::create(&staged)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&staged, path)?;
    // The new contents are in place and what reads see; a failure here
    // only leaves the rename undurable, so it is reported, not returned.
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::File::open(dir).and_then(|dir| dir.sync_all()) {
            log::warn!("could not sync {}: {e}", dir.display());
        }
    }
    Ok(())
}

/// Items in memory, file rewritten on every change.
#[derive(Debug)]
pub struct FileArea {
    path: PathBuf,
    items: Mutex<HashMap<String, String>>,
    /// Holds this area's entry while it has items.
    index: Arc<ZoneIndex>,
    entry: IndexEntry,
}

impl FileArea {
    /// Only a missing file is a new, empty area. One that cannot be read or
    /// parsed is an error: handed out empty, the next write would replace it
    /// and erase whatever it held.
    fn load(path: PathBuf, index: Arc<ZoneIndex>, entry: IndexEntry) -> Result<Self> {
        let items = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<HashMap<String, String>>(&bytes)
                .map_err(|e| anyhow!("area file {} is damaged: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(anyhow!("area file {} cannot be read: {e}", path.display())),
        };
        Ok(Self {
            path,
            items: Mutex::new(items),
            index,
            entry,
        })
    }

    /// Takes an empty area off its index; `true` when it was empty. Under the
    /// items lock, so a first item written meanwhile keeps its entry.
    fn unindex_if_empty(&self) -> bool {
        let items = self.items.lock();
        if items.is_empty() {
            self.index.remove(&self.entry);
        }
        items.is_empty()
    }

    /// The area as it goes to disk, refused past the quota. Measured on the
    /// serialized bytes: JSON escapes quotes and backslashes, so the raw string
    /// lengths understate what is written.
    fn serialize_within_quota(items: &HashMap<String, String>) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(items)?;
        if bytes.len() > MAX_AREA_BYTES {
            return Err(anyhow!("storage quota of {MAX_AREA_BYTES} bytes exceeded"));
        }
        Ok(bytes)
    }
}

impl StorageArea for FileArea {
    fn get_item(&self, key: &str) -> Option<String> {
        self.items.lock().get(key).cloned()
    }

    fn set_item(&self, key: &str, value: &str) -> Result<()> {
        if value.len() > MAX_VALUE_BYTES {
            return Err(anyhow!(
                "value of {} bytes exceeds the {MAX_VALUE_BYTES}-byte limit",
                value.len()
            ));
        }
        // Every change is undone when it cannot be written: what reads see is what
        // is on disk, so nothing a restart would lose is ever visible. The index
        // names the area before its first item is on disk.
        let mut items = self.items.lock();
        if items.is_empty() {
            self.index.add(&self.entry)?;
        } else {
            self.index.keep(&self.entry);
        }
        let previous = items.insert(key.to_string(), value.to_string());
        let written = Self::serialize_within_quota(&items).and_then(|bytes| write_whole(&self.path, &bytes));
        if written.is_err() {
            match previous {
                Some(old) => items.insert(key.to_string(), old),
                None => items.remove(key),
            };
            if items.is_empty() {
                self.index.remove(&self.entry);
            }
        }
        written
    }

    fn remove_item(&self, key: &str) -> Result<()> {
        let mut items = self.items.lock();
        let Some(old) = items.remove(key) else {
            return Ok(());
        };
        let written = serde_json::to_vec(&*items)
            .map_err(Into::into)
            .and_then(|bytes| write_whole(&self.path, &bytes));
        match written {
            Ok(()) if items.is_empty() => self.index.remove(&self.entry),
            Ok(()) => {}
            Err(_) => {
                items.insert(key.to_string(), old);
            }
        }
        written
    }

    fn clear(&self) -> Result<()> {
        let mut items = self.items.lock();
        let old = std::mem::take(&mut *items);
        let written = write_whole(&self.path, b"{}");
        match written {
            Ok(()) => self.index.remove(&self.entry),
            Err(_) => *items = old,
        }
        written
    }

    fn len(&self) -> usize {
        self.items.lock().len()
    }

    fn keys(&self) -> Vec<String> {
        self.items.lock().keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(s: &str) -> url::Origin {
        url::Url::parse(s).expect("url").origin()
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("gosub-file-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A 253-byte host is a valid origin; its area file name stays a fixed length.
    #[test]
    fn a_long_origin_still_gets_a_file() {
        let dir = scratch("long");
        let store = FileLocalStore::open(&dir).expect("open");
        let label = "a".repeat(63);
        let host = format!("{label}.{label}.{label}.test") + &".b".repeat(18);
        let area = store
            .area(ZoneId::new(), &PartitionKey::None, &origin(&format!("https://{host}")))
            .expect("area");
        area.set_item("k", "v").expect("a long origin must not fail to persist");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The quota counts what is written: escaped quotes take twice their raw size.
    #[test]
    fn the_quota_is_measured_on_the_serialized_bytes() {
        let dir = scratch("serialized-quota");
        let store = FileLocalStore::open(&dir).expect("open");
        let area = store
            .area(ZoneId::new(), &PartitionKey::None, &origin("https://q.test"))
            .expect("area");
        // Within the per-value limit raw, but twice that once each quote is escaped.
        let quotes = "\"".repeat(MAX_VALUE_BYTES);
        assert!(area.set_item("k", &quotes).is_err(), "escaped, this is past the quota");
        assert!(area.get_item("k").is_none(), "a refused value is not kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A write that fails leaves nothing behind in memory.
    #[test]
    fn a_failed_write_is_rolled_back() {
        let dir = scratch("rollback");
        let store = FileLocalStore::open(&dir).expect("open");
        let area = store.area_for("zone", "", "https://r.test").expect("area");
        area.set_item("kept", "1").expect("set");
        // The staging file's name taken by a directory: every later write fails.
        std::fs::create_dir(area.path.with_extension("json.new")).expect("block staging");

        assert!(area.set_item("new", "2").is_err());
        assert!(area.get_item("new").is_none());
        assert!(area.remove_item("kept").is_err());
        assert_eq!(area.get_item("kept").as_deref(), Some("1"));
        assert!(area.clear().is_err());
        assert_eq!(area.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn areas_are_isolated_and_persist_across_reopen() {
        let dir = scratch("reopen");
        let zone = ZoneId::new();
        {
            let store = FileLocalStore::open(&dir).expect("open");
            let a = store
                .area(zone, &PartitionKey::None, &origin("https://a.test"))
                .expect("area");
            let b = store
                .area(zone, &PartitionKey::None, &origin("https://b.test"))
                .expect("area");
            a.set_item("k", "1").expect("set");
            a.set_item("k2", "2").expect("set");
            assert_eq!(a.get_item("k").as_deref(), Some("1"));
            assert!(b.get_item("k").is_none());
            assert_eq!(a.len(), 2);
            a.remove_item("k2").expect("remove");
            assert_eq!(a.keys(), vec!["k".to_string()]);
            let again = store
                .area(zone, &PartitionKey::None, &origin("https://a.test"))
                .expect("area");
            assert_eq!(again.get_item("k").as_deref(), Some("1"));
        }
        let store = FileLocalStore::open(&dir).expect("reopen");
        let a = store
            .area(zone, &PartitionKey::None, &origin("https://a.test"))
            .expect("area");
        assert_eq!(a.get_item("k").as_deref(), Some("1"));
        assert_eq!(a.len(), 1);
        a.clear().expect("clear");
        assert!(a.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quotas_are_enforced_and_leave_state_intact() {
        let dir = scratch("quota");
        let store = FileLocalStore::open(&dir).expect("open");
        let a = store
            .area(ZoneId::new(), &PartitionKey::None, &origin("https://q.test"))
            .expect("area");
        a.set_item("small", "x").expect("set");
        let huge = "v".repeat(MAX_VALUE_BYTES + 1);
        assert!(a.set_item("huge", &huge).is_err());
        let big = "v".repeat(MAX_VALUE_BYTES);
        assert!(a.set_item("b1", &big).is_ok());
        // Two maximum values exceed the area quota.
        assert!(
            a.set_item("b2", &big).is_err(),
            "second 5 MiB value must exceed the area quota"
        );
        assert_eq!(a.len(), 2);
        assert!(a.get_item("b2").is_none());
        assert_eq!(a.get_item("small").as_deref(), Some("x"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A damaged area file is refused, not handed out empty and overwritten.
    #[test]
    fn a_damaged_area_file_is_not_replaced() {
        let dir = scratch("damaged");
        let store = FileLocalStore::open(&dir).expect("open");
        let path = dir.join(area_file_name("zone", "none", "https://d.test"));
        std::fs::write(&path, b"{not json").expect("write");
        assert!(store.area_for("zone", "none", "https://d.test").is_err());
        assert!(
            store.area_for("zone", "none", "https://d.test").is_err(),
            "a failed load is not cached as an empty area"
        );
        assert_eq!(std::fs::read(&path).expect("read"), b"{not json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two stores on one directory, however it is spelled, write through the
    /// same areas instead of over each other.
    #[test]
    fn stores_on_one_directory_share_their_areas() {
        let dir = scratch("shared");
        let first = FileLocalStore::open(&dir).expect("open");
        let second = FileLocalStore::open(dir.join(".")).expect("open");
        let a = first.area_for("zone", "none", "https://s.test").expect("area");
        let b = second.area_for("zone", "none", "https://s.test").expect("area");
        a.set_item("a", "1").expect("set");
        b.set_item("b", "2").expect("set");
        drop((first, second, a, b));
        let reopened = FileLocalStore::open(&dir).expect("reopen");
        let area = reopened.area_for("zone", "none", "https://s.test").expect("area");
        assert_eq!(
            area.get_item("a").as_deref(),
            Some("1"),
            "the second store wrote over the first"
        );
        assert_eq!(area.get_item("b").as_deref(), Some("2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A handle that outlives its store is the same area a reopened store
    /// hands out, not a second copy that writes over it.
    #[test]
    fn a_handle_that_outlives_its_store_meets_the_reopened_one() {
        let dir = scratch("outlived");
        let store = FileLocalStore::open(&dir).expect("open");
        let kept = store.area_for("zone", "none", "https://o.test").expect("area");
        drop(store);
        let reopened = FileLocalStore::open(&dir).expect("reopen");
        let fresh = reopened.area_for("zone", "none", "https://o.test").expect("area");
        kept.set_item("a", "1").expect("set");
        fresh.set_item("b", "2").expect("set");
        drop((kept, fresh, reopened));
        let area = FileLocalStore::open(&dir)
            .expect("open")
            .area_for("zone", "none", "https://o.test")
            .expect("area");
        assert_eq!(
            area.get_item("a").as_deref(),
            Some("1"),
            "the reopened store wrote over the kept handle"
        );
        assert_eq!(area.get_item("b").as_deref(), Some("2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No custom partition string reaches another variant's area.
    #[test]
    fn partition_variants_never_share_an_area() {
        let top = origin("https://top.test");
        let names = [
            partition_name(&PartitionKey::None),
            partition_name(&PartitionKey::Custom(String::new())),
            partition_name(&PartitionKey::TopLevel(top.clone())),
            partition_name(&PartitionKey::Custom(format!("top:{}", top.ascii_serialization()))),
            partition_name(&PartitionKey::Custom("none".into())),
        ];
        for (i, a) in names.iter().enumerate() {
            for b in &names[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn file_names_are_injective_and_safe() {
        let a = area_file_name("z", "ab", "c");
        let b = area_file_name("z", "a", "bc");
        assert_ne!(a, b);
        let name = area_file_name("z", "top:https://x", "https://../../etc");
        assert!(name.chars().all(|c| c.is_ascii_hexdigit()
            || c == '-'
            || c == '.'
            || c == 'j'
            || c == 's'
            || c == 'o'
            || c == 'n'));
        assert!(!name.contains("/"));
    }

    fn listed(store: &FileLocalStore, zone: ZoneId) -> Vec<(PartitionKey, url::Origin)> {
        let mut areas = store.areas(zone).expect("areas");
        areas.sort_by_key(|(part, origin)| (partition_name(part), origin.ascii_serialization()));
        areas
    }

    /// The zone's areas with items are listed, every partition kind as itself,
    /// and still after the store is reopened.
    #[test]
    fn a_zone_lists_its_areas_across_reopen() {
        let dir = scratch("list");
        let zone = ZoneId::new();
        let top = PartitionKey::TopLevel(origin("https://top.test:8443"));
        let custom = PartitionKey::Custom("profile".into());
        let expected = vec![
            (custom.clone(), origin("https://a.test")),
            (PartitionKey::None, origin("https://a.test")),
            (PartitionKey::None, origin("https://b.test")),
            (top.clone(), origin("https://a.test")),
        ];
        {
            let store = FileLocalStore::open(&dir).expect("open");
            for (part, o) in &expected {
                store
                    .area(zone, part, o)
                    .expect("area")
                    .set_item("k", "v")
                    .expect("set");
            }
            store
                .area(ZoneId::new(), &PartitionKey::None, &origin("https://other-zone.test"))
                .expect("area")
                .set_item("k", "v")
                .expect("set");
            assert_eq!(listed(&store, zone), expected);
        }
        let store = FileLocalStore::open(&dir).expect("reopen");
        assert_eq!(listed(&store, zone), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every page gets an area handed out; one that never stored anything leaves
    /// no trace on disk, and one emptied again leaves the index.
    #[test]
    fn only_areas_with_items_are_on_the_index() {
        let dir = scratch("index-trace");
        let zone = ZoneId::new();
        let store = FileLocalStore::open(&dir).expect("open");
        store
            .area(zone, &PartitionKey::None, &origin("https://visited.test"))
            .expect("area");
        assert_eq!(
            std::fs::read_dir(&dir).expect("dir").count(),
            0,
            "a visit writes nothing"
        );

        let cleared = store
            .area(zone, &PartitionKey::None, &origin("https://cleared.test"))
            .expect("area");
        let removed = store
            .area(zone, &PartitionKey::None, &origin("https://removed.test"))
            .expect("area");
        cleared.set_item("k", "v").expect("set");
        removed.set_item("k", "v").expect("set");
        removed.set_item("k2", "v").expect("set");
        assert_eq!(listed(&store, zone).len(), 2);

        cleared.clear().expect("clear");
        removed.remove_item("k").expect("remove");
        assert_eq!(
            listed(&store, zone),
            vec![(PartitionKey::None, origin("https://removed.test"))]
        );
        removed.remove_item("k2").expect("remove");
        assert!(listed(&store, zone).is_empty());
        let index = std::fs::read_to_string(dir.join(index_file_name(&zone.to_string()))).expect("index");
        assert!(
            !index.contains("removed.test") && !index.contains("cleared.test"),
            "{index}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A first item refused by the quota leaves the area off the index.
    #[test]
    fn a_refused_first_item_leaves_no_index_entry() {
        let dir = scratch("index-refused");
        let zone = ZoneId::new();
        let store = FileLocalStore::open(&dir).expect("open");
        let area = store
            .area(zone, &PartitionKey::None, &origin("https://refused.test"))
            .expect("area");
        let quotes = "\"".repeat(MAX_VALUE_BYTES);
        assert!(area.set_item("k", &quotes).is_err());
        let index = std::fs::read_to_string(dir.join(index_file_name(&zone.to_string()))).unwrap_or_default();
        assert!(!index.contains("refused.test"), "{index}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Writes `entries` as the zone's index, as a zone that holds them would have.
    fn plant_index(dir: &Path, zone: ZoneId, entries: &BTreeSet<IndexEntry>) {
        std::fs::create_dir_all(dir).expect("dir");
        let bytes = serde_json::to_vec(entries).expect("json");
        std::fs::write(dir.join(index_file_name(&zone.to_string())), bytes).expect("write");
    }

    /// A zone at its cap of areas refuses a new area's first item, as an area
    /// refuses one past its quota. Its areas keep taking items, and one
    /// cleared makes room.
    #[test]
    fn a_full_zone_refuses_a_new_area() {
        let dir = scratch("zone-full");
        let zone = ZoneId::new();
        let full: BTreeSet<IndexEntry> = (0..MAX_ZONE_AREAS)
            .map(|i| ("none".to_string(), format!("https://s{i}.test")))
            .collect();
        plant_index(&dir, zone, &full);
        let store = FileLocalStore::open(&dir).expect("open");
        let new = store
            .area(zone, &PartitionKey::None, &origin("https://new.test"))
            .expect("area");
        let refused = new.set_item("k", "v").expect_err("the zone is full");
        assert!(refused.to_string().contains("quota"), "{refused}");
        assert!(new.is_empty());
        let index = std::fs::read_to_string(dir.join(index_file_name(&zone.to_string()))).expect("index");
        assert!(!index.contains("new.test"));

        let indexed = store
            .area(zone, &PartitionKey::None, &origin("https://s0.test"))
            .expect("area");
        indexed.set_item("k", "v").expect("an area on the index takes items");
        indexed.clear().expect("clear");
        new.set_item("k", "v").expect("the cleared area made room");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The names of a zone's areas are capped in bytes too: a listing of them
    /// goes to the broker in one frame.
    #[test]
    fn a_new_area_past_the_zones_name_bytes_is_refused() {
        let dir = scratch("zone-name-bytes");
        let zone = ZoneId::new();
        let big_origin = "https://big.test".to_string();
        let big = "custom:".to_string() + &"x".repeat(MAX_ZONE_AREA_NAME_BYTES - 18 - 7 - big_origin.len());
        plant_index(&dir, zone, &BTreeSet::from([(big, big_origin)]));
        let store = FileLocalStore::open(&dir).expect("open");
        // 4 + 14 bytes: exactly at the cap.
        store
            .area(zone, &PartitionKey::None, &origin("https://a.test"))
            .and_then(|area| area.set_item("k", "v"))
            .expect("at the bytes");
        // Any new area is past it.
        let area = store
            .area(zone, &PartitionKey::None, &origin("https://b.test"))
            .expect("area");
        let refused = area.set_item("k", "v").expect_err("past the bytes");
        assert!(refused.to_string().contains("quota"), "{refused}");
        assert!(area.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A partition name past its cap takes no items; one at the cap does.
    #[test]
    fn a_partition_name_past_its_cap_is_refused() {
        let dir = scratch("partition-name");
        let zone = ZoneId::new();
        let store = FileLocalStore::open(&dir).expect("open");
        let o = origin("https://a.test");
        // `custom:` is 7 bytes of the name.
        let at_cap = PartitionKey::Custom("p".repeat(MAX_PARTITION_NAME_BYTES - 7));
        let past_cap = PartitionKey::Custom("p".repeat(MAX_PARTITION_NAME_BYTES - 6));
        store
            .area(zone, &at_cap, &o)
            .and_then(|area| area.set_item("k", "v"))
            .expect("at the cap");
        let area = store.area(zone, &past_cap, &o).expect("area");
        assert!(area.set_item("k", "v").is_err());
        assert!(area.is_empty());
        assert_eq!(listed(&store, zone), vec![(at_cap, o)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A damaged index starts over, and the zone's areas keep working and are
    /// listed again as they change.
    #[test]
    fn a_damaged_index_starts_over() {
        let dir = scratch("index-damaged");
        let zone = ZoneId::new();
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join(index_file_name(&zone.to_string())), b"{not json").expect("write");
        let store = FileLocalStore::open(&dir).expect("open");
        assert!(listed(&store, zone).is_empty());
        let area = store
            .area(zone, &PartitionKey::None, &origin("https://d.test"))
            .expect("area");
        area.set_item("k", "v").expect("a damaged index must not block writes");
        assert_eq!(
            listed(&store, zone),
            vec![(PartitionKey::None, origin("https://d.test"))]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An area with items that the index lost (or that predates it) is listed
    /// again once it is loaded; one that is not loaded stays unlisted.
    #[test]
    fn an_area_off_the_index_is_listed_once_loaded() {
        let dir = scratch("index-lost");
        let zone = ZoneId::new();
        {
            let store = FileLocalStore::open(&dir).expect("open");
            for o in ["https://old.test", "https://untouched.test"] {
                store
                    .area(zone, &PartitionKey::None, &origin(o))
                    .expect("area")
                    .set_item("k", "v")
                    .expect("set");
            }
        }
        std::fs::remove_file(dir.join(index_file_name(&zone.to_string()))).expect("lose the index");
        let store = FileLocalStore::open(&dir).expect("reopen");
        assert!(listed(&store, zone).is_empty());
        store
            .area(zone, &PartitionKey::None, &origin("https://old.test"))
            .expect("area");
        assert_eq!(
            listed(&store, zone),
            vec![(PartitionKey::None, origin("https://old.test"))]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An entry left for an area that holds nothing (a crash between the index
    /// write and the area's first write) is taken off the index by a listing.
    #[test]
    fn a_listing_takes_an_empty_area_off_the_index() {
        let dir = scratch("index-stale");
        let zone = ZoneId::new();
        std::fs::create_dir_all(&dir).expect("dir");
        let index = dir.join(index_file_name(&zone.to_string()));
        std::fs::write(&index, br#"[["none","https://crashed.test"]]"#).expect("write");
        let store = FileLocalStore::open(&dir).expect("open");
        assert!(listed(&store, zone).is_empty());
        let on_disk = std::fs::read_to_string(&index).expect("index");
        assert!(!on_disk.contains("crashed.test"), "{on_disk}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A damaged area on the index is still listed, and a site clear of it fails
    /// instead of passing over it.
    #[test]
    fn a_damaged_area_is_listed_and_its_clear_fails() {
        let dir = scratch("index-damaged-area");
        let zone = ZoneId::new();
        {
            let store = FileLocalStore::open(&dir).expect("open");
            store
                .area(zone, &PartitionKey::None, &origin("https://d.test"))
                .expect("area")
                .set_item("k", "v")
                .expect("set");
        }
        let file = dir.join(area_file_name(&zone.to_string(), "none", "https://d.test"));
        std::fs::write(&file, b"{not json").expect("damage");
        let store = Arc::new(FileLocalStore::open(&dir).expect("reopen"));
        assert_eq!(
            listed(&store, zone),
            vec![(PartitionKey::None, origin("https://d.test"))]
        );
        let service = crate::storage::StorageService::new(store, Arc::new(crate::storage::InMemorySessionStore::new()));
        assert!(service.clear_local_site(zone, "d.test").is_err());
        assert_eq!(std::fs::read(&file).expect("read"), b"{not json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An index that is there but cannot be read is not started over (the next
    /// write would replace it with one entry). Only what needs it fails - the
    /// zone's listing and an area's first item - and it is read again on the
    /// next use, with the areas loaded meanwhile put on it.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_index_fails_only_what_needs_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("index-unreadable");
        let zone = ZoneId::new();
        {
            let store = FileLocalStore::open(&dir).expect("open");
            for o in ["https://kept.test", "https://old.test"] {
                store
                    .area(zone, &PartitionKey::None, &origin(o))
                    .expect("area")
                    .set_item("k", "v")
                    .expect("set");
            }
        }
        let index = dir.join(index_file_name(&zone.to_string()));
        // old.test holds items but is off the index, as an area from before it.
        std::fs::write(&index, br#"[["none","https://kept.test"]]"#).expect("write");
        let whole = std::fs::read(&index).expect("read");
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        if std::fs::read(&index).is_ok() {
            // Root reads it anyway.
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let store = FileLocalStore::open(&dir).expect("reopen");
        assert!(store.areas(zone).is_err(), "the listing needs the index");

        let kept = store
            .area(zone, &PartitionKey::None, &origin("https://kept.test"))
            .expect("an area with items is still handed out");
        assert_eq!(kept.get_item("k").as_deref(), Some("v"));
        kept.set_item("k2", "v2").expect("a later item needs no index");
        kept.remove_item("k2").expect("remove");
        let old = store
            .area(zone, &PartitionKey::None, &origin("https://old.test"))
            .expect("area");
        assert_eq!(old.get_item("k").as_deref(), Some("v"));
        let fresh = store
            .area(zone, &PartitionKey::None, &origin("https://fresh.test"))
            .expect("an empty area is still handed out");
        assert!(fresh.set_item("k", "v").is_err(), "a first item needs the index");
        assert!(fresh.is_empty());

        let other = ZoneId::new();
        store
            .area(other, &PartitionKey::None, &origin("https://other.test"))
            .expect("area")
            .set_item("k", "v")
            .expect("another zone is untouched");
        assert_eq!(listed(&store, other).len(), 1);

        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        assert_eq!(
            std::fs::read(&index).expect("read"),
            whole,
            "not written while unreadable"
        );
        assert_eq!(
            listed(&store, zone),
            vec![
                (PartitionKey::None, origin("https://kept.test")),
                (PartitionKey::None, origin("https://old.test")),
            ],
            "the area loaded meanwhile is on it, with no write"
        );
        fresh.set_item("k", "v").expect("set once the index reads");
        assert_eq!(listed(&store, zone).len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Areas loaded while the index could not be read, and that the first read
    /// then failed to write out, are written out by a later use of the index.
    #[cfg(unix)]
    #[test]
    fn pending_areas_that_fail_to_write_are_written_later() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("index-pending-unsaved");
        let zone = ZoneId::new();
        {
            let store = FileLocalStore::open(&dir).expect("open");
            for o in ["https://kept.test", "https://old.test"] {
                store
                    .area(zone, &PartitionKey::None, &origin(o))
                    .expect("area")
                    .set_item("k", "v")
                    .expect("set");
            }
        }
        let index = dir.join(index_file_name(&zone.to_string()));
        std::fs::write(&index, br#"[["none","https://kept.test"]]"#).expect("write");
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        if std::fs::read(&index).is_ok() {
            // Root reads it anyway.
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let store = FileLocalStore::open(&dir).expect("reopen");
        let _old = store
            .area(zone, &PartitionKey::None, &origin("https://old.test"))
            .expect("area");
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        // The staging file's name taken by a directory: the index cannot be written.
        let staging = index.with_extension("json.new");
        std::fs::create_dir(&staging).expect("block staging");
        assert_eq!(listed(&store, zone).len(), 2);
        assert!(!std::fs::read_to_string(&index).expect("index").contains("old.test"));

        std::fs::remove_dir(&staging).expect("unblock staging");
        assert_eq!(listed(&store, zone).len(), 2);
        let on_disk = std::fs::read_to_string(&index).expect("index");
        assert!(on_disk.contains("old.test"), "written once it can be: {on_disk}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An area with items loaded while the index cannot be written is still
    /// listed, and goes on the file once it can be written.
    #[test]
    fn an_area_the_index_fails_to_take_is_still_listed() {
        let dir = scratch("index-keep-unsaved");
        let zone = ZoneId::new();
        {
            let store = FileLocalStore::open(&dir).expect("open");
            store
                .area(zone, &PartitionKey::None, &origin("https://old.test"))
                .expect("area")
                .set_item("k", "v")
                .expect("set");
        }
        let index = dir.join(index_file_name(&zone.to_string()));
        // As an area from before the index.
        std::fs::remove_file(&index).expect("lose the index");
        let staging = index.with_extension("json.new");
        std::fs::create_dir(&staging).expect("block staging");
        let store = FileLocalStore::open(&dir).expect("reopen");
        let _old = store
            .area(zone, &PartitionKey::None, &origin("https://old.test"))
            .expect("area");
        assert_eq!(
            listed(&store, zone),
            vec![(PartitionKey::None, origin("https://old.test"))]
        );

        std::fs::remove_dir(&staging).expect("unblock staging");
        assert_eq!(listed(&store, zone).len(), 1);
        let on_disk = std::fs::read_to_string(&index).expect("index");
        assert!(on_disk.contains("old.test"), "{on_disk}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partition_names_read_back() {
        for part in [
            PartitionKey::None,
            PartitionKey::TopLevel(origin("https://top.test:8443")),
            PartitionKey::Custom(String::new()),
            PartitionKey::Custom("top:https://x.test".into()),
        ] {
            assert_eq!(partition_from_name(&partition_name(&part)), Some(part));
        }
        assert_eq!(partition_from_name("bogus"), None);
    }
}
