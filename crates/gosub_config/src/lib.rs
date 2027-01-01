pub mod errors;
pub mod settings;
pub mod storage;

pub use errors::Error;
pub(crate) type Result<T> = std::result::Result<T, Error>;

use crate::settings::{Setting, SettingInfo};
use crate::storage::MemoryStorageAdapter;
use log::warn;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::mem;
use std::sync::Arc;
use wildmatch::WildMatch;

/// `StoreAdapter` is the interface for storing and retrieving settings
/// This can be used to storage settings in a database, json file, etc
/// Note that we need to implement Send so we can send the storage adapter
/// to other threads.
pub trait StorageAdapter: Send + Sync {
    /// Retrieves a setting from the storage. Returns `Ok(None)` when the key does not exist.
    fn get(&self, key: &str) -> Result<Option<Setting>>;

    /// Stores a given setting to the storage. Note that "self" is self and not "mut self". We need to be able
    /// to storage settings in a non-mutable way. That is mostly possible it seems with a mutex lock that we
    /// can get mutable.
    fn set(&self, key: &str, value: Setting) -> Result<()>;

    /// Removes a stored setting from the storage. Removing a key that does not exist is not an error
    /// (the operation is idempotent). This is used to revert a setting back to its default value.
    fn remove(&self, key: &str) -> Result<()>;

    /// Retrieves all the settings in the storage in one go. This is used for preloading the settings
    /// into the `ConfigStore` and is more performant normally than calling `get_setting` manually for each
    /// setting.
    fn all(&self) -> Result<HashMap<String, Setting>>;

    /// Flushes any buffered writes to the backing store. Adapters that persist eagerly on every
    /// `set` (or not at all, like the in-memory adapter) treat this as a no-op.
    fn flush(&self) -> Result<()> {
        Ok(())
    }
}

/// Identifies a registered subscription so it can later be removed via [`Config::unsubscribe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SubscriptionId(u64);

/// Callback invoked when a watched setting changes. It receives the setting key and the new value.
///
/// The callback is invoked after the store's internal lock has been released, so it MAY read or
/// write the same [`Config`] without deadlocking. Beware infinite recursion if a callback sets a
/// key it also subscribes to.
pub type SubscriptionCallback = Arc<dyn Fn(&str, &Setting) + Send + Sync>;

struct Subscription {
    id: SubscriptionId,
    matcher: WildMatch,
    callback: SubscriptionCallback,
}

/// A shareable handle to a configuration store. Cloning is cheap (an `Arc` bump); all clones refer
/// to the same underlying store, so subscriptions and writes made through one clone are visible to
/// the others.
#[derive(Clone)]
pub struct Config(Arc<RwLock<ConfigStore>>);

impl Config {
    /// Creates a config from the given settings schema, backed by a volatile in-memory store.
    ///
    /// `gosub_config` is agnostic of which settings exist: the caller (e.g. the engine) supplies
    /// the schema - the set of known keys with their defaults and constraints. Only keys present
    /// in the schema can be read or written.
    #[must_use]
    pub fn new(schema: impl IntoIterator<Item = SettingInfo>) -> Self {
        Config(Arc::new(RwLock::new(ConfigStore::new(schema))))
    }

    /// Creates a config from the given schema, backed by `storage` and preloading its settings.
    #[must_use]
    pub fn with_storage(schema: impl IntoIterator<Item = SettingInfo>, storage: Box<dyn StorageAdapter>) -> Self {
        let config = Self::new(schema);
        config.set_storage(storage);
        config
    }

    /// Swaps in a new storage adapter, loading its persisted settings over the current ones and
    /// notifying matching subscribers of each value that changes. A setting the storage does not
    /// hold keeps its current value.
    pub fn set_storage(&self, storage: Box<dyn StorageAdapter>) {
        let changed = self.0.write().set_storage(storage);
        for (key, value) in changed {
            // Looked up per key: an earlier callback may have set this one again, which has
            // notified already, or changed the subscriptions.
            let callbacks = {
                let store = self.0.read();
                if store.settings.lock().get(&key) != Some(&value) {
                    continue;
                }
                store.matching_callbacks(&key)
            };
            for callback in callbacks {
                callback(&key, &value);
            }
        }
    }

    /// Merges every setting from `other` into this config under an optional namespace.
    ///
    /// Each of `other`'s settings is registered here as `"{namespace}.{key}"` (or bare `key` when
    /// `namespace` is empty), carrying over its description, default, constraint and current value.
    /// One-time snapshot, not a live link: later changes in `other` are not reflected here. Keys
    /// that already exist are left untouched (and logged). Merged settings are not written to this
    /// config's storage adapter unless later `set`. Returns the number of settings merged.
    pub fn merge(&self, other: &Config, namespace: &str) -> usize {
        // Snapshot `other` first (its read guard is released at the end of this statement) so that
        // acquiring our own write lock can never overlap with it - safe even if `other` is a clone
        // of `self`.
        let entries = other.0.read().snapshot();
        self.0.write().absorb(entries, namespace)
    }

    /// Returns the setting for the given key, falling back to the default, or `Ok(None)` when the
    /// key is unknown. See [`ConfigStore::get`].
    pub fn get(&self, key: &str) -> Result<Option<Setting>> {
        self.0.read().get(key)
    }

    /// Sets a setting, persisting it and notifying any matching subscribers when the value changes.
    pub fn set(&self, key: &str, value: Setting) -> Result<()> {
        // Mutate under the lock, collect the callbacks to fire, then release the lock *before*
        // invoking them so callbacks can freely re-enter the store.
        let fire = {
            let store = self.0.write();
            store.set(key, value)?.map(|value| {
                let callbacks = store.matching_callbacks(key);
                (value, callbacks)
            })
        };
        if let Some((value, callbacks)) = fire {
            for callback in callbacks {
                callback(key, &value);
            }
        }
        Ok(())
    }

    /// Sets a setting for this run only: validated and subscribers notified like [`set`](Self::set),
    /// but never written to storage. For values the engine resolves per process/platform, which
    /// must not become the user's persisted choice.
    pub fn set_transient(&self, key: &str, value: Setting) -> Result<()> {
        let fire = {
            let store = self.0.write();
            store.set_transient(key, value)?.map(|value| {
                let callbacks = store.matching_callbacks(key);
                (value, callbacks)
            })
        };
        if let Some((value, callbacks)) = fire {
            for callback in callbacks {
                callback(key, &value);
            }
        }
        Ok(())
    }

    /// Removes the override for a key, reverting to its default and notifying matching subscribers
    /// when the value changes.
    pub fn remove(&self, key: &str) -> Result<()> {
        let fire = {
            let store = self.0.write();
            store.remove(key)?.map(|default| {
                let callbacks = store.matching_callbacks(key);
                (default, callbacks)
            })
        };
        if let Some((value, callbacks)) = fire {
            for callback in callbacks {
                callback(key, &value);
            }
        }
        Ok(())
    }

    /// Flushes any buffered writes in the underlying storage adapter.
    pub fn flush(&self) -> Result<()> {
        self.0.read().flush()
    }

    /// Returns true when the store knows about the given key.
    #[must_use]
    pub fn has(&self, key: &str) -> bool {
        self.0.read().has(key)
    }

    /// Returns true when the given key was explicitly set (or loaded from
    /// storage), even to a value equal to its default.
    #[must_use]
    pub fn is_overridden(&self, key: &str) -> bool {
        self.0.read().is_overridden(key)
    }

    /// Returns the keys matching the given wildcard search (`*`/`?`).
    #[must_use]
    pub fn find(&self, search: &str) -> Vec<String> {
        self.0.read().find(search)
    }

    /// Returns metadata (description, default, constraint) for the given key.
    #[must_use]
    pub fn get_info(&self, key: &str) -> Option<SettingInfo> {
        self.0.read().get_info(key)
    }

    /// Subscribes to changes on settings whose key matches `pattern` (a [`WildMatch`] pattern, so
    /// `*`/`?` wildcards work, e.g. `dns.*` or `*`). The callback fires whenever a matching
    /// setting's value actually changes, also when `set_storage` loads another one. Returns an id
    /// used to unsubscribe.
    pub fn subscribe<F>(&self, pattern: &str, callback: F) -> SubscriptionId
    where
        F: Fn(&str, &Setting) + Send + Sync + 'static,
    {
        self.0.write().subscribe(pattern, callback)
    }

    /// Removes a previously registered subscription. Returns true when a subscription was removed.
    pub fn unsubscribe(&self, id: SubscriptionId) -> bool {
        self.0.write().unsubscribe(id)
    }

    /// Reads a boolean setting, returning `false` when the key is unknown or a storage error occurs.
    #[must_use]
    pub fn get_bool(&self, key: &str) -> bool {
        self.typed_get(key, false, Setting::to_bool)
    }

    /// Reads an unsigned integer setting, returning `0` on unknown key or storage error.
    #[must_use]
    pub fn get_uint(&self, key: &str) -> usize {
        self.typed_get(key, 0, Setting::to_uint)
    }

    /// Reads a signed integer setting, returning `0` on unknown key or storage error.
    #[must_use]
    pub fn get_sint(&self, key: &str) -> isize {
        self.typed_get(key, 0, Setting::to_sint)
    }

    /// Reads a float setting, returning `0.0` on unknown key or storage error.
    #[must_use]
    pub fn get_float(&self, key: &str) -> f64 {
        self.typed_get(key, 0.0, Setting::to_float)
    }

    /// Reads a string setting, returning an empty string on unknown key or storage error.
    #[must_use]
    pub fn get_string(&self, key: &str) -> String {
        self.typed_get(key, String::new(), Setting::to_string)
    }

    /// Reads a map setting, returning an empty vector on unknown key or storage error.
    #[must_use]
    pub fn get_map(&self, key: &str) -> Vec<String> {
        self.typed_get(key, Vec::new(), Setting::to_map)
    }

    /// Shared helper for the typed getters: reads the setting, applies `convert`, or returns
    /// `default` when the key is unknown (logging on a storage error).
    fn typed_get<T>(&self, key: &str, default: T, convert: impl Fn(&Setting) -> T) -> T {
        match self.get(key) {
            Ok(Some(setting)) => convert(&setting),
            Ok(None) => default,
            Err(err) => {
                warn!("config error: {err}");
                default
            }
        }
    }
}

/// Grants access to a [`Config`] handle. Subsystems that only need to read or watch settings
/// should bound on `T: HasConfig` rather than taking a concrete context type, so they stay
/// decoupled from how the engine is assembled.
pub trait HasConfig {
    /// Returns the configuration handle.
    fn config(&self) -> &Config;
}

impl HasConfig for Config {
    fn config(&self) -> &Config {
        self
    }
}

/// Configuration storage is the place where the gosub engine can find all configurable options
pub struct ConfigStore {
    settings: parking_lot::Mutex<HashMap<String, Setting>>,
    /// A hashmap of all setting descriptions, default values and type information
    settings_info: HashMap<String, SettingInfo>,
    /// Keys of all settings so we can iterate keys easily
    setting_keys: Vec<String>,
    /// The storage adapter used for persisting and loading keys
    storage: Box<dyn StorageAdapter>,
    /// Registered change subscriptions, notified when a matching setting changes
    subscriptions: Vec<Subscription>,
    /// Monotonic counter used to hand out unique `SubscriptionId`s
    next_subscription_id: u64,
}

impl ConfigStore {
    /// Builds a store from the given settings schema. Each [`SettingInfo`] registers a known key
    /// with its default value (seeded into the live settings) and optional constraint.
    fn new(schema: impl IntoIterator<Item = SettingInfo>) -> Self {
        let mut store = ConfigStore {
            settings: parking_lot::Mutex::new(HashMap::new()),
            settings_info: HashMap::new(),
            setting_keys: Vec::new(),
            storage: Box::new(MemoryStorageAdapter::new()),
            subscriptions: Vec::new(),
            next_subscription_id: 0,
        };

        for info in schema {
            let key = info.key.clone();
            store.settings.lock().insert(key.clone(), info.default.clone());
            store.setting_keys.push(key.clone());
            store.settings_info.insert(key, info);
        }

        store
    }

    /// Sets a new storage engine and updates all settings in the config store according to what
    /// is written in the storage. Note that it will overwrite any current settings in the config
    /// store. Take this into consideration when using this function to switch storage engines.
    /// Returns the known settings whose value changed, with the new value.
    pub fn set_storage(&mut self, storage: Box<dyn StorageAdapter>) -> Vec<(String, Setting)> {
        let before = self.settings.lock().clone();
        self.storage = storage;

        // Find all keys, and add them to the configuration store
        if let Ok(all_settings) = self.storage.all() {
            for (key, value) in &all_settings {
                self.settings.lock().insert(key.clone(), value.clone());
            }
            self.migrate_replaced(&all_settings);
        }

        let settings = self.settings.lock();
        self.setting_keys
            .iter()
            .filter_map(|key| {
                let value = settings.get(key)?;
                (before.get(key) != Some(value)).then(|| (key.clone(), value.clone()))
            })
            .collect()
    }

    /// Returns true when the storage knows about the given key
    pub fn has(&self, key: &str) -> bool {
        self.settings.lock().contains_key(key)
    }

    /// Returns true when the given key holds a value that was set (or loaded
    /// from storage), not just its schema default. `get` and `has` cannot tell
    /// the two apart: every default is seeded into the live settings, and an
    /// explicit value can equal the default.
    pub fn is_overridden(&self, key: &str) -> bool {
        matches!(self.storage.get(key), Ok(Some(_)))
    }

    /// Returns a list of keys that matches the given search string (can use ? and *) for search
    /// wildcards.
    pub fn find(&self, search: &str) -> Vec<String> {
        let search = WildMatch::new(search);

        let mut keys = Vec::new();
        for key in &self.setting_keys {
            if search.matches(key) {
                let key = key.clone();
                keys.push(key);
            }
        }

        keys
    }

    /// Retrieves information about the given key, or returns None when key is unknown
    pub fn get_info(&self, key: &str) -> Option<SettingInfo> {
        self.settings_info.get(key).cloned()
    }

    /// Returns the setting with the given key. If the setting is not found in the current
    /// storage, it will load the key from the storage. If the key is still not found, it will
    /// return the default value for the given key. Returns `Ok(None)` when the key is unknown.
    pub fn get(&self, key: &str) -> Result<Option<Setting>> {
        if let Some(setting) = self.settings.lock().get(key) {
            return Ok(Some(setting.clone()));
        }

        // Setting not found, try and load it from the storage adapter
        if let Some(setting) = self.storage.get(key)? {
            self.settings.lock().insert(key.to_string(), setting.clone());
            return Ok(Some(setting.clone()));
        }

        // Return the default value for the setting when nothing is found
        if let Some(info) = self.settings_info.get(key) {
            return Ok(Some(info.default.clone()));
        }

        Ok(None)
    }

    /// Sets the given setting to the given value and persists it. The setting MUST have a
    /// settings-info entry and satisfy its type and constraint, otherwise an error is returned.
    /// Returns `Ok(Some(value))` when the value actually changed (so the caller should notify
    /// subscribers), or `Ok(None)` when the value was already set to `value`.
    ///
    /// Storage is written before the live value changes: when it fails, nothing changed, so
    /// no caller reads a value that was never persisted and that subscribers never heard of.
    pub fn set(&self, key: &str, value: Setting) -> Result<Option<Setting>> {
        self.validate(key, &value)?;
        self.storage.set(key, value.clone())?;
        Ok(self.set_in_memory(key, value))
    }

    /// [`set`](Self::set) without the write to storage: the value holds until the process exits
    /// or the key is set again.
    pub fn set_transient(&self, key: &str, value: Setting) -> Result<Option<Setting>> {
        self.validate(key, &value)?;
        Ok(self.set_in_memory(key, value))
    }

    /// Whether `value` may be stored under `key`: a known key, the right type, and within
    /// its constraint.
    fn validate(&self, key: &str, value: &Setting) -> Result<()> {
        let info = if let Some(info) = self.settings_info.get(key) {
            info
        } else {
            warn!("config: Setting {key} is not known");
            return Err(Error::Config(format!("Setting {key} is not known")));
        };

        if mem::discriminant(&info.default) != mem::discriminant(value) {
            warn!("config: Setting {key} is of different type than setting expects");
            return Err(Error::Config(format!(
                "Setting {key} is of different type than expected"
            )));
        }

        if let Some(constraint) = &info.constraint {
            if !constraint.allows(value) {
                warn!("config: Setting {key} value {value} violates its constraint");
                return Err(Error::Config(format!(
                    "Setting {key} value is not allowed by its constraint"
                )));
            }
        }

        if let Some(kind) = info.kind {
            if !kind.allows(value) {
                warn!("config: Setting {key} value {value} is not a valid {}", kind.name());
                return Err(Error::Config(format!(
                    "Setting {key} value is not a valid {}",
                    kind.name()
                )));
            }
        }

        Ok(())
    }

    /// Moves values stored under a key that a setting replaces (`SettingInfo::replaces`) to
    /// that setting, once. A value already stored under the new key wins; the old key is
    /// dropped either way. A converted value the new key refuses stays where it is, with a
    /// warning, so nothing the user chose is lost.
    fn migrate_replaced(&self, stored: &HashMap<String, Setting>) {
        for info in self.settings_info.values() {
            let Some(replaces) = &info.replaces else { continue };
            let Some(old) = stored.get(&replaces.key) else { continue };

            if !stored.contains_key(&info.key) {
                let new = match old {
                    Setting::UInt(v) => match v.checked_mul(replaces.scale) {
                        Some(v) => Setting::UInt(v),
                        None => {
                            warn!("config: cannot move {} to {}: {v} overflows", replaces.key, info.key);
                            continue;
                        }
                    },
                    other => other.clone(),
                };
                if let Err(err) = self.validate(&info.key, &new) {
                    warn!("config: cannot move {} to {}: {err}", replaces.key, info.key);
                    continue;
                }
                if let Err(err) = self.storage.set(&info.key, new.clone()) {
                    warn!("config: cannot move {} to {}: {err}", replaces.key, info.key);
                    continue;
                }
                self.settings.lock().insert(info.key.clone(), new);
            }

            if let Err(err) = self.storage.remove(&replaces.key) {
                warn!("config: cannot remove replaced setting {}: {err}", replaces.key);
            }
            self.settings.lock().remove(&replaces.key);
        }
    }

    /// Install an already validated value; `Some(value)` when it differs from what was there.
    fn set_in_memory(&self, key: &str, value: Setting) -> Option<Setting> {
        let changed = {
            let mut settings = self.settings.lock();
            let changed = settings.get(key) != Some(&value);
            settings.insert(key.to_owned(), value.clone());
            changed
        };
        changed.then_some(value)
    }

    /// Removes the stored override for the given key, reverting it back to its default value. The key
    /// MUST have a settings-info entry, otherwise this function returns an error and does nothing.
    /// Returns `Ok(Some(default))` when the value actually changed, or `Ok(None)` otherwise.
    pub fn remove(&self, key: &str) -> Result<Option<Setting>> {
        let info = if let Some(info) = self.settings_info.get(key) {
            info
        } else {
            warn!("config: Setting {key} is not known");
            return Err(Error::Config(format!("Setting {key} is not known")));
        };

        // A key this one replaced goes too, first: one left behind would be moved here again
        // on the next load and bring the override back.
        if let Some(replaces) = &info.replaces {
            self.storage.remove(&replaces.key)?;
        }
        self.storage.remove(key)?;

        // Revert the in-memory value back to the default so subsequent reads return the default.
        let default = info.default.clone();
        let changed = {
            let mut settings = self.settings.lock();
            let changed = settings.get(key) != Some(&default);
            settings.insert(key.to_owned(), default.clone());
            changed
        };

        Ok(changed.then_some(default))
    }

    /// Flushes any buffered writes in the underlying storage adapter to its backing store.
    pub fn flush(&self) -> Result<()> {
        self.storage.flush()
    }

    /// Subscribes to changes on settings whose key matches `pattern` (a [`WildMatch`] pattern, so
    /// `*`/`?` wildcards work). Returns an id that can be passed to [`ConfigStore::unsubscribe`].
    /// See [`SubscriptionCallback`] for the constraints that apply to the callback.
    pub fn subscribe<F>(&mut self, pattern: &str, callback: F) -> SubscriptionId
    where
        F: Fn(&str, &Setting) + Send + Sync + 'static,
    {
        let id = SubscriptionId(self.next_subscription_id);
        self.next_subscription_id += 1;
        self.subscriptions.push(Subscription {
            id,
            matcher: WildMatch::new(pattern),
            callback: Arc::new(callback),
        });
        id
    }

    /// Removes a previously registered subscription. Returns true when a subscription was removed.
    pub fn unsubscribe(&mut self, id: SubscriptionId) -> bool {
        let before = self.subscriptions.len();
        self.subscriptions.retain(|sub| sub.id != id);
        self.subscriptions.len() != before
    }

    /// Returns clones of the callbacks for every subscription whose pattern matches `key`. The
    /// caller invokes these after releasing the store lock so callbacks may re-enter the store.
    fn matching_callbacks(&self, key: &str) -> Vec<SubscriptionCallback> {
        self.subscriptions
            .iter()
            .filter(|sub| sub.matcher.matches(key))
            .map(|sub| sub.callback.clone())
            .collect()
    }

    /// Captures every known setting as `(info, current_value)`, used by [`Config::merge`].
    fn snapshot(&self) -> Vec<(SettingInfo, Setting)> {
        let settings = self.settings.lock();
        self.setting_keys
            .iter()
            .filter_map(|key| {
                let info = self.settings_info.get(key)?.clone();
                let value = settings.get(key).cloned().unwrap_or_else(|| info.default.clone());
                Some((info, value))
            })
            .collect()
    }

    /// Registers a set of snapshotted settings under an optional namespace prefix, skipping keys
    /// that already exist. Returns the number of settings added.
    fn absorb(&mut self, entries: Vec<(SettingInfo, Setting)>, namespace: &str) -> usize {
        let namespace = namespace.trim_end_matches('.');
        let mut merged = 0;

        for (mut info, value) in entries {
            let key = if namespace.is_empty() {
                info.key.clone()
            } else {
                format!("{namespace}.{}", info.key)
            };

            if self.settings_info.contains_key(&key) {
                warn!("config: merge skipped already-known key {key}");
                continue;
            }

            info.key = key.clone();
            if let Some(replaces) = info.replaces.as_mut() {
                if !namespace.is_empty() {
                    replaces.key = format!("{namespace}.{}", replaces.key);
                }
            }
            self.settings.lock().insert(key.clone(), value);
            self.setting_keys.push(key.clone());
            self.settings_info.insert(key, info);
            merged += 1;
        }

        merged
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::settings::{Constraint, Replaces, SettingKind};
    use parking_lot::Mutex;
    use std::str::FromStr;
    use std::sync::Arc;

    /// Builds a `SettingInfo` from a key, a wire-format default (e.g. `b:true`), and an optional
    /// constraint spec (e.g. `left,right`).
    fn info(key: &str, default: &str, values: Option<&str>) -> SettingInfo {
        let default = Setting::from_str(default).unwrap();
        SettingInfo {
            constraint: values.and_then(|v| Constraint::parse_for(v, &default)),
            ..SettingInfo::new(key, "", default)
        }
    }

    /// A small, self-contained schema for the tests. `gosub_config` no longer ships any settings of
    /// its own, so the tests define exactly the keys they exercise.
    fn test_config() -> Config {
        Config::new([
            info("dns.local.enabled", "b:true", None),
            info("dns.cache.max_entries", "u:1000", None),
            info("dns.cache.ttl.override.seconds", "u:0", None),
            info("dns.remote.retries", "u:3", None),
            info("dns.remote.timeout", "u:5", None),
            info("dns.remote.doh.enabled", "b:false", None),
            info("dns.remote.dot.enabled", "b:false", None),
            info("useragent.default_page", "s:about:blank", None),
            info("useragent.tab.close_button", "m:left", Some("left,right")),
            info("useragent.tab.max_opened", "i:-1", Some("-1,0-9999")),
            info("renderer.opengl.enabled", "b:true", None),
        ])
    }

    /// A transient value is live for this process and notifies subscribers, but a store
    /// attached to the same storage afterwards must not see it: it was never persisted.
    #[test]
    fn set_transient_does_not_reach_storage() {
        let storage = Arc::new(MemoryStorageAdapter::new());
        let cfg = Config::with_storage(
            [info("dns.local.enabled", "b:true", None)],
            Box::new(SharedStorage(storage.clone())),
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        cfg.subscribe("dns.*", move |key, value| {
            seen_cb.lock().push((key.to_string(), value.clone()))
        });

        cfg.set_transient("dns.local.enabled", Setting::Bool(false)).unwrap();
        assert_eq!(cfg.get("dns.local.enabled").unwrap().unwrap(), Setting::Bool(false));
        assert_eq!(seen.lock().len(), 1);
        assert!(storage.get("dns.local.enabled").unwrap().is_none(), "must not persist");

        // Still validated like a real set.
        assert!(cfg.set_transient("dns.local.enabled", Setting::UInt(1)).is_err());
    }

    /// A failed write to storage changes nothing: the live value stays what it was, and no
    /// subscriber hears of a value that was never persisted.
    #[test]
    fn a_failed_storage_write_leaves_the_setting_unchanged() {
        struct FailingStorage;
        impl StorageAdapter for FailingStorage {
            fn get(&self, _key: &str) -> Result<Option<Setting>> {
                Ok(None)
            }
            fn set(&self, _key: &str, _value: Setting) -> Result<()> {
                Err(Error::Config("disk full".into()))
            }
            fn remove(&self, _key: &str) -> Result<()> {
                Ok(())
            }
            fn all(&self) -> Result<HashMap<String, Setting>> {
                Ok(HashMap::new())
            }
        }

        let cfg = Config::with_storage([info("dns.local.enabled", "b:true", None)], Box::new(FailingStorage));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        cfg.subscribe("dns.*", move |key, value| {
            seen_cb.lock().push((key.to_string(), value.clone()))
        });

        assert!(cfg.set("dns.local.enabled", Setting::Bool(false)).is_err());
        assert_eq!(cfg.get("dns.local.enabled").unwrap().unwrap(), Setting::Bool(true));
        assert!(seen.lock().is_empty());
    }

    /// Forwards to a shared adapter so a test can inspect what a store persisted.
    struct SharedStorage(Arc<MemoryStorageAdapter>);
    impl StorageAdapter for SharedStorage {
        fn get(&self, key: &str) -> Result<Option<Setting>> {
            self.0.get(key)
        }
        fn set(&self, key: &str, value: Setting) -> Result<()> {
            self.0.set(key, value)
        }
        fn remove(&self, key: &str) -> Result<()> {
            self.0.remove(key)
        }
        fn all(&self) -> Result<HashMap<String, Setting>> {
            self.0.all()
        }
    }

    #[test]
    fn get_and_set() {
        let cfg = test_config();

        let setting = cfg.get("dns.local.enabled").unwrap().unwrap();
        assert_eq!(setting, Setting::Bool(true));

        cfg.set("dns.local.enabled", Setting::Bool(false)).unwrap();
        assert_eq!(cfg.get("dns.local.enabled").unwrap().unwrap(), Setting::Bool(false));
    }

    #[test]
    fn an_explicit_value_equal_to_the_default_is_an_override() {
        let cfg = test_config();
        assert!(
            !cfg.is_overridden("dns.local.enabled"),
            "a schema default is not an override"
        );

        cfg.set("dns.local.enabled", Setting::Bool(true)).unwrap();
        assert!(
            cfg.is_overridden("dns.local.enabled"),
            "set to its default, still chosen"
        );

        cfg.remove("dns.local.enabled").unwrap();
        assert!(
            !cfg.is_overridden("dns.local.enabled"),
            "removed reverts to the default"
        );
    }

    #[test]
    fn invalid_setting() {
        testing_logger::setup();

        testing_logger::validate(|captured_logs| {
            assert_eq!(captured_logs.len(), 0);
        });

        let cfg = test_config();
        let result = cfg.set("dns.local.enabled", Setting::String("wont accept strings".into()));
        assert!(result.is_err());

        testing_logger::validate(|captured_logs| {
            assert_eq!(captured_logs.len(), 1);
            assert_eq!(captured_logs[0].level, log::Level::Warn);
        });
    }

    #[test]
    fn typed_accessors() {
        let cfg = test_config();

        cfg.set("dns.cache.max_entries", Setting::UInt(9432)).unwrap();
        assert_eq!(cfg.get_uint("dns.cache.max_entries"), 9432);

        assert!(cfg.get_bool("dns.local.enabled"));
        assert_eq!(cfg.get_string("useragent.default_page"), "about:blank");
    }

    #[test]
    fn typed_getter_unknown_returns_default() {
        let cfg = test_config();
        assert_eq!(cfg.get_string("this.key.doesnt.exist"), "");
        assert_eq!(cfg.get_uint("this.key.doesnt.exist"), 0);
        assert!(!cfg.get_bool("this.key.doesnt.exist"));
    }

    #[test]
    fn remove_reverts_to_default() {
        let cfg = test_config();

        cfg.set("dns.remote.retries", Setting::UInt(42)).unwrap();
        assert_eq!(cfg.get("dns.remote.retries").unwrap().unwrap(), Setting::UInt(42));

        cfg.remove("dns.remote.retries").unwrap();
        assert_eq!(cfg.get("dns.remote.retries").unwrap().unwrap(), Setting::UInt(3));
    }

    #[test]
    fn remove_unknown_key_errors() {
        let cfg = test_config();
        assert!(cfg.remove("this.key.doesnt.exist").is_err());
    }

    #[test]
    fn flush_is_ok() {
        let cfg = test_config();
        assert!(cfg.flush().is_ok());
    }

    #[test]
    fn unknown_key_returns_none() {
        let cfg = test_config();
        assert!(cfg.get("this.key.doesnt.exist").unwrap().is_none());
    }

    #[test]
    fn merge_namespaces_keys_and_values() {
        let engine = test_config();

        // A separate user-agent config with its own setting, overridden from its default.
        let ua = Config::new([info("tabs.close_position", "m:left", Some("left,right"))]);
        ua.set("tabs.close_position", Setting::Map(vec!["right".into()]))
            .unwrap();

        let merged = engine.merge(&ua, "user_agent");
        assert_eq!(merged, 1);

        // Registered under the namespace, carrying the current (overridden) value and constraint.
        assert_eq!(
            engine.get("user_agent.tabs.close_position").unwrap().unwrap(),
            Setting::Map(vec!["right".into()])
        );
        let info = engine.get_info("user_agent.tabs.close_position").unwrap();
        assert_eq!(info.key, "user_agent.tabs.close_position");
        assert!(info.constraint.is_some());

        // The merged key is now a normal, constraint-checked setting of the engine config.
        assert!(engine
            .set("user_agent.tabs.close_position", Setting::Map(vec!["nope".into()]))
            .is_err());
    }

    #[test]
    fn merge_without_namespace_keeps_keys() {
        let engine = test_config();
        let other = Config::new([info("custom.flag", "b:true", None)]);

        assert_eq!(engine.merge(&other, ""), 1);
        assert!(engine.get_bool("custom.flag"));
    }

    #[test]
    fn merge_skips_existing_keys() {
        let engine = test_config();
        // `renderer.opengl.enabled` already exists in the engine schema.
        let other = Config::new([info("renderer.opengl.enabled", "b:false", None)]);

        assert_eq!(engine.merge(&other, ""), 0);
        // Original value is untouched.
        assert!(engine.get_bool("renderer.opengl.enabled"));
    }

    #[test]
    fn has_config_accessor() {
        // A subsystem bounded on `HasConfig` can read settings without knowing the concrete type.
        fn retries<T: HasConfig>(ctx: &T) -> usize {
            ctx.config().get_uint("dns.remote.retries")
        }

        let cfg = test_config();
        cfg.set("dns.remote.retries", Setting::UInt(11)).unwrap();
        assert_eq!(retries(&cfg), 11);
    }

    #[test]
    fn separate_configs_are_isolated() {
        let a = test_config();
        let b = test_config();

        a.set("dns.local.enabled", Setting::Bool(false)).unwrap();

        // `b` is a wholly separate store and keeps the default.
        assert!(!a.get_bool("dns.local.enabled"));
        assert!(b.get_bool("dns.local.enabled"));
    }

    /// Captures `(key, value)` pairs delivered to a subscription callback.
    #[allow(clippy::type_complexity)]
    fn capturing_callback() -> (
        Arc<Mutex<Vec<(String, Setting)>>>,
        impl Fn(&str, &Setting) + Send + Sync,
    ) {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let sink = captured.clone();
        let cb = move |key: &str, value: &Setting| {
            sink.lock().push((key.to_string(), value.clone()));
        };
        (captured, cb)
    }

    #[test]
    fn subscribe_fires_on_change() {
        let cfg = test_config();
        let (captured, cb) = capturing_callback();
        cfg.subscribe("dns.remote.doh.enabled", cb);

        // default is false -> setting true is a real change
        cfg.set("dns.remote.doh.enabled", Setting::Bool(true)).unwrap();

        assert_eq!(
            *captured.lock(),
            vec![("dns.remote.doh.enabled".to_string(), Setting::Bool(true))]
        );
    }

    #[test]
    fn subscribe_only_fires_on_actual_change() {
        let cfg = test_config();
        let (captured, cb) = capturing_callback();
        cfg.subscribe("dns.remote.timeout", cb);

        // default is u:5 -> setting 5 again is not a change, 7 is
        cfg.set("dns.remote.timeout", Setting::UInt(5)).unwrap();
        cfg.set("dns.remote.timeout", Setting::UInt(7)).unwrap();

        assert_eq!(
            *captured.lock(),
            vec![("dns.remote.timeout".to_string(), Setting::UInt(7))]
        );
    }

    #[test]
    fn subscribe_wildcard_matches() {
        let cfg = test_config();
        let (captured, cb) = capturing_callback();
        cfg.subscribe("*", cb);

        cfg.set("renderer.opengl.enabled", Setting::Bool(false)).unwrap();
        cfg.set("dns.remote.retries", Setting::UInt(9)).unwrap();

        assert_eq!(
            *captured.lock(),
            vec![
                ("renderer.opengl.enabled".to_string(), Setting::Bool(false)),
                ("dns.remote.retries".to_string(), Setting::UInt(9)),
            ]
        );
    }

    #[test]
    fn remove_notifies_with_default() {
        let cfg = test_config();
        let (captured, cb) = capturing_callback();
        cfg.subscribe("dns.cache.ttl.override.seconds", cb);

        // default u:0 -> set 99 (change), then remove (revert to default 0, also a change)
        cfg.set("dns.cache.ttl.override.seconds", Setting::UInt(99)).unwrap();
        cfg.remove("dns.cache.ttl.override.seconds").unwrap();

        assert_eq!(
            *captured.lock(),
            vec![
                ("dns.cache.ttl.override.seconds".to_string(), Setting::UInt(99)),
                ("dns.cache.ttl.override.seconds".to_string(), Setting::UInt(0)),
            ]
        );
    }

    #[test]
    fn unsubscribe_stops_notifications() {
        let cfg = test_config();
        let (captured, cb) = capturing_callback();
        let id = cfg.subscribe("useragent.default_page", cb);
        assert!(cfg.unsubscribe(id));

        cfg.set("useragent.default_page", Setting::String("about:config".into()))
            .unwrap();

        assert!(captured.lock().is_empty());
    }

    #[test]
    fn callback_can_reenter_the_store() {
        // The callback writes a *different* key from within the notification. This only works
        // because notifications fire after the store lock is released.
        let cfg = test_config();
        let inner = cfg.clone();
        cfg.subscribe("dns.remote.doh.enabled", move |_key, _value| {
            inner.set("dns.remote.dot.enabled", Setting::Bool(true)).unwrap();
        });

        cfg.set("dns.remote.doh.enabled", Setting::Bool(true)).unwrap();

        assert!(cfg.get_bool("dns.remote.dot.enabled"));
    }

    /// A storage adapter that holds `entries`.
    fn stored(entries: &[(&str, Setting)]) -> Box<MemoryStorageAdapter> {
        let storage = MemoryStorageAdapter::new();
        for (key, value) in entries {
            storage.set(key, value.clone()).unwrap();
        }
        Box::new(storage)
    }

    /// One notification per setting the storage changes. A value that is already there, a
    /// setting the storage does not hold, and a key the schema does not know give none.
    #[test]
    fn set_storage_notifies_of_the_values_it_changes() {
        let cfg = test_config();
        cfg.set("dns.remote.retries", Setting::UInt(9)).unwrap();
        cfg.set("dns.cache.max_entries", Setting::UInt(50)).unwrap();
        let (captured, cb) = capturing_callback();
        cfg.subscribe("*", cb);

        cfg.set_storage(stored(&[
            ("dns.local.enabled", Setting::Bool(false)),
            ("dns.cache.max_entries", Setting::UInt(1000)),
            ("dns.remote.timeout", Setting::UInt(5)),
            ("dns.no_such_setting", Setting::Bool(true)),
        ]));

        // In schema order. `max_entries` is stored as its default, which is a change too.
        assert_eq!(
            *captured.lock(),
            vec![
                ("dns.local.enabled".to_string(), Setting::Bool(false)),
                ("dns.cache.max_entries".to_string(), Setting::UInt(1000)),
            ]
        );
        assert_eq!(cfg.get_uint("dns.remote.retries"), 9, "not in the storage, so kept");
    }

    #[test]
    fn set_storage_notifies_only_matching_subscribers() {
        let cfg = test_config();
        let (dns, dns_cb) = capturing_callback();
        let (page, page_cb) = capturing_callback();
        let (tab, tab_cb) = capturing_callback();
        cfg.subscribe("dns.*", dns_cb);
        cfg.subscribe("useragent.default_page", page_cb);
        cfg.subscribe("useragent.tab.*", tab_cb);

        let home = Setting::String("gosub://home".into());
        cfg.set_storage(stored(&[
            ("dns.remote.retries", Setting::UInt(7)),
            ("useragent.default_page", home.clone()),
        ]));

        assert_eq!(*dns.lock(), vec![("dns.remote.retries".to_string(), Setting::UInt(7))]);
        assert_eq!(*page.lock(), vec![("useragent.default_page".to_string(), home)]);
        assert!(tab.lock().is_empty());
    }

    /// The callback reads another loaded setting and writes a third, without a deadlock.
    #[test]
    fn a_callback_from_set_storage_can_reenter_the_store() {
        let cfg = test_config();
        let inner = cfg.clone();
        cfg.subscribe("dns.local.enabled", move |_key, _value| {
            let retries = inner.get("dns.remote.retries").unwrap().unwrap();
            inner.set("dns.remote.timeout", retries).unwrap();
        });

        cfg.set_storage(stored(&[
            ("dns.local.enabled", Setting::Bool(false)),
            ("dns.remote.retries", Setting::UInt(7)),
        ]));

        assert_eq!(cfg.get_uint("dns.remote.timeout"), 7);
    }

    /// A callback sets a key that the same load changed: the last value subscribers hear of is
    /// the live one.
    #[test]
    fn a_value_set_during_set_storage_is_the_last_one_notified() {
        let cfg = test_config();
        let (captured, cb) = capturing_callback();
        let inner = cfg.clone();
        cfg.subscribe("dns.*", move |key, value| {
            cb(key, value);
            if key == "dns.local.enabled" {
                inner.set("dns.remote.retries", Setting::UInt(10)).unwrap();
            }
        });

        cfg.set_storage(stored(&[
            ("dns.local.enabled", Setting::Bool(false)),
            ("dns.remote.retries", Setting::UInt(7)),
        ]));

        assert_eq!(
            *captured.lock(),
            vec![
                ("dns.local.enabled".to_string(), Setting::Bool(false)),
                ("dns.remote.retries".to_string(), Setting::UInt(10)),
            ]
        );
        assert_eq!(cfg.get_uint("dns.remote.retries"), 10);
    }

    #[test]
    fn a_callback_that_unsubscribes_during_set_storage_is_not_called_again() {
        let cfg = test_config();
        let (captured, cb) = capturing_callback();
        let inner = cfg.clone();
        let id = Arc::new(Mutex::new(None));
        let own_id = id.clone();
        *id.lock() = Some(cfg.subscribe("dns.*", move |key, value| {
            cb(key, value);
            assert!(inner.unsubscribe(own_id.lock().unwrap()));
        }));

        cfg.set_storage(stored(&[
            ("dns.local.enabled", Setting::Bool(false)),
            ("dns.remote.retries", Setting::UInt(7)),
        ]));

        assert_eq!(
            *captured.lock(),
            vec![("dns.local.enabled".to_string(), Setting::Bool(false))]
        );
    }

    #[test]
    fn set_storage_notifies_of_a_replaced_key_under_its_new_name() {
        let cfg = renamed(Arc::new(MemoryStorageAdapter::new()));
        let (captured, cb) = capturing_callback();
        cfg.subscribe("tile.*", cb);

        cfg.set_storage(stored(&[("tile.old_mb", Setting::UInt(64))]));

        assert_eq!(
            *captured.lock(),
            vec![("tile.new_bytes".to_string(), Setting::UInt(64 * 1024 * 1024))]
        );
    }

    #[test]
    fn constraint_enum_enforced() {
        let cfg = test_config();

        // `useragent.tab.close_button` is constrained to `left,right`.
        assert!(cfg
            .set("useragent.tab.close_button", Setting::Map(vec!["right".into()]))
            .is_ok());
        assert!(cfg
            .set("useragent.tab.close_button", Setting::Map(vec!["middle".into()]))
            .is_err());
    }

    #[test]
    fn constraint_range_enforced() {
        let cfg = test_config();

        // `useragent.tab.max_opened` is constrained to `-1,0-9999`.
        assert!(cfg.set("useragent.tab.max_opened", Setting::SInt(100)).is_ok());
        assert!(cfg.set("useragent.tab.max_opened", Setting::SInt(-1)).is_ok());
        assert!(cfg.set("useragent.tab.max_opened", Setting::SInt(10_000)).is_err());
        assert!(cfg.set("useragent.tab.max_opened", Setting::SInt(-5)).is_err());
    }

    #[test]
    fn a_color_setting_takes_only_hex_colors() {
        let cfg = Config::new([SettingInfo {
            kind: Some(SettingKind::Color),
            ..SettingInfo::new("renderer.clear_color", "", Setting::String("#ffffffff".into()))
        }]);
        assert!(cfg
            .set("renderer.clear_color", Setting::String("#00ff00".into()))
            .is_ok());
        assert!(cfg
            .set("renderer.clear_color", Setting::String("#00ff0080".into()))
            .is_ok());
        assert!(cfg
            .set("renderer.clear_color", Setting::String("00ff00".into()))
            .is_err());
        assert!(cfg.set("renderer.clear_color", Setting::String("red".into())).is_err());
        assert_eq!(cfg.get_string("renderer.clear_color"), "#00ff0080");
    }

    #[test]
    fn a_size_setting_takes_bytes_within_its_range() {
        let cfg = Config::new([SettingInfo {
            kind: Some(SettingKind::Size),
            constraint: Constraint::parse("1024-4294967295"),
            ..SettingInfo::new("net.cache.memory_bytes", "", Setting::UInt(134_217_728))
        }]);
        assert!(cfg.set("net.cache.memory_bytes", Setting::UInt(4_294_967_295)).is_ok());
        assert!(cfg.set("net.cache.memory_bytes", Setting::UInt(1023)).is_err());
    }

    /// A schema with `new_bytes` replacing `old_mb` (MiB), over `storage`.
    fn renamed(storage: Arc<MemoryStorageAdapter>) -> Config {
        Config::with_storage(
            [SettingInfo {
                constraint: Constraint::parse("0-4294967295"),
                replaces: Some(Replaces {
                    key: "tile.old_mb".into(),
                    scale: 1024 * 1024,
                }),
                ..SettingInfo::new("tile.new_bytes", "", Setting::UInt(128 * 1024 * 1024))
            }],
            Box::new(SharedStorage(storage)),
        )
    }

    #[test]
    fn a_stored_old_key_moves_to_its_replacement() {
        let storage = Arc::new(MemoryStorageAdapter::new());
        storage.set("tile.old_mb", Setting::UInt(64)).unwrap();

        let cfg = renamed(storage.clone());
        assert_eq!(cfg.get_uint("tile.new_bytes"), 64 * 1024 * 1024);
        assert!(
            cfg.is_overridden("tile.new_bytes"),
            "the user's value is persisted under the new key"
        );
        assert!(
            storage.get("tile.old_mb").unwrap().is_none(),
            "the old key is gone from storage"
        );
        assert!(!cfg.has("tile.old_mb"));
    }

    #[test]
    fn a_value_under_the_new_key_wins_over_the_old_one() {
        let storage = Arc::new(MemoryStorageAdapter::new());
        storage.set("tile.old_mb", Setting::UInt(64)).unwrap();
        storage.set("tile.new_bytes", Setting::UInt(1000)).unwrap();

        let cfg = renamed(storage.clone());
        assert_eq!(cfg.get_uint("tile.new_bytes"), 1000);
        assert!(storage.get("tile.old_mb").unwrap().is_none());
    }

    #[test]
    fn an_old_value_the_new_key_refuses_stays_stored() {
        let storage = Arc::new(MemoryStorageAdapter::new());
        // 8192 MiB is past the new key's range: keep it rather than drop the user's choice.
        storage.set("tile.old_mb", Setting::UInt(8192)).unwrap();

        let cfg = renamed(storage.clone());
        assert_eq!(cfg.get_uint("tile.new_bytes"), 128 * 1024 * 1024);
        assert_eq!(storage.get("tile.old_mb").unwrap(), Some(Setting::UInt(8192)));
    }

    /// Like `SharedStorage`, but refuses every remove while `refuse` is set.
    struct NoRemove(Arc<MemoryStorageAdapter>, Arc<std::sync::atomic::AtomicBool>);
    impl StorageAdapter for NoRemove {
        fn get(&self, key: &str) -> Result<Option<Setting>> {
            self.0.get(key)
        }
        fn set(&self, key: &str, value: Setting) -> Result<()> {
            self.0.set(key, value)
        }
        fn remove(&self, key: &str) -> Result<()> {
            if self.1.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(Error::Config("remove refused".into()));
            }
            self.0.remove(key)
        }
        fn all(&self) -> Result<HashMap<String, Setting>> {
            self.0.all()
        }
    }

    #[test]
    fn a_reset_also_drops_the_replaced_key() {
        // The old key outlives the move when its removal fails; a reset must not let the
        // next load move it back.
        let storage = Arc::new(MemoryStorageAdapter::new());
        storage.set("tile.old_mb", Setting::UInt(64)).unwrap();
        let refuse = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let info = || {
            [SettingInfo {
                replaces: Some(Replaces {
                    key: "tile.old_mb".into(),
                    scale: 1024 * 1024,
                }),
                ..SettingInfo::new("tile.new_bytes", "", Setting::UInt(128))
            }]
        };

        let cfg = Config::with_storage(info(), Box::new(NoRemove(storage.clone(), refuse.clone())));
        assert_eq!(cfg.get_uint("tile.new_bytes"), 64 * 1024 * 1024);
        assert!(cfg.remove("tile.new_bytes").is_err(), "a failed cleanup is reported");
        assert_eq!(
            storage.get("tile.new_bytes").unwrap(),
            Some(Setting::UInt(64 * 1024 * 1024))
        );

        refuse.store(false, std::sync::atomic::Ordering::Relaxed);
        cfg.remove("tile.new_bytes").unwrap();
        assert!(storage.get("tile.old_mb").unwrap().is_none());

        let cfg = Config::with_storage(info(), Box::new(SharedStorage(storage)));
        assert_eq!(cfg.get_uint("tile.new_bytes"), 128);
    }

    #[test]
    fn an_old_value_that_overflows_stays_stored() {
        // Saturating would store the largest value, which a setting without a range accepts.
        let storage = Arc::new(MemoryStorageAdapter::new());
        storage.set("tile.old_mb", Setting::UInt(usize::MAX / 2)).unwrap();

        let cfg = Config::with_storage(
            [SettingInfo {
                replaces: Some(Replaces {
                    key: "tile.old_mb".into(),
                    scale: 1024 * 1024,
                }),
                ..SettingInfo::new("tile.new_bytes", "", Setting::UInt(128))
            }],
            Box::new(SharedStorage(storage.clone())),
        );
        assert_eq!(cfg.get_uint("tile.new_bytes"), 128);
        assert_eq!(storage.get("tile.old_mb").unwrap(), Some(Setting::UInt(usize::MAX / 2)));
    }

    #[test]
    fn merge_namespaces_the_replaced_key() {
        let engine = test_config();
        let ua = Config::new([SettingInfo {
            replaces: Some(Replaces {
                key: "old.flag".into(),
                scale: 1,
            }),
            ..SettingInfo::new("new.flag", "", Setting::Bool(true))
        }]);
        engine.merge(&ua, "useragent");

        let replaces = engine.get_info("useragent.new.flag").unwrap().replaces.unwrap();
        assert_eq!(replaces.key, "useragent.old.flag");
    }

    #[test]
    fn defaults_satisfy_their_constraints() {
        let cfg = test_config();
        let store = cfg.0.read();
        for (key, info) in &store.settings_info {
            if let Some(constraint) = &info.constraint {
                assert!(
                    constraint.allows(&info.default),
                    "default for {key} violates its own constraint: {:?} not in {:?}",
                    info.default,
                    constraint
                );
            }
        }
    }
}
