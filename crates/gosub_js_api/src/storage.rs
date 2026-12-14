//! The Web Storage `Storage` interface as described by
//! <https://html.spec.whatwg.org/multipage/webstorage.html>, backing
//! `localStorage`/`sessionStorage`.
//!
//! The realm reads and writes a [`StorageArea`] its host hands it; [`Storage`] is one kept in
//! memory. Named properties (`localStorage.key = value`) are not supported: a page uses
//! `getItem` and `setItem`.

use std::cell::RefCell;
use std::error::Error;
use std::fmt;

use gosub_js::{JsResult, PropertyFlags, Runtime, Scope, ScriptOrigin};
use gosub_js_macros::{interface, Trace};

use crate::dom_exception::{self, ErrorName};

/// The conventional per-origin quota: 5 MiB, counted in UTF-16 code units
pub const DEFAULT_QUOTA: usize = 5 * 1024 * 1024;

/// `Display` carries the error name prefix, like `DomException`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageError {
    QuotaExceeded,
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QuotaExceeded => f.write_str("QuotaExceededError: the storage quota has been exceeded"),
        }
    }
}

impl Error for StorageError {}

fn utf16_units(s: &str) -> usize {
    s.encode_utf16().count()
}

#[derive(Debug, Clone)]
pub struct Storage {
    entries: Vec<(String, String)>,
    quota: usize,
    used: usize,
}

impl Default for Storage {
    fn default() -> Self {
        Self::new()
    }
}

impl Storage {
    #[must_use]
    pub fn new() -> Self {
        Self::with_quota(DEFAULT_QUOTA)
    }

    #[must_use]
    pub fn with_quota(quota: usize) -> Self {
        Self {
            entries: Vec::new(),
            quota,
            used: 0,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The name of the nth key, or `None` when out of range
    #[must_use]
    pub fn key(&self, index: usize) -> Option<&str> {
        self.entries.get(index).map(|(k, _)| k.as_str())
    }

    #[must_use]
    pub fn get_item(&self, key: &str) -> Option<&str> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// Insert or overwrite; an overwritten key keeps its position (`key(n)`
    /// exposes the order)
    pub fn set_item(&mut self, key: &str, value: &str) -> Result<(), StorageError> {
        let added = utf16_units(key) + utf16_units(value);

        if let Some(pos) = self.entries.iter().position(|(k, _)| k == key) {
            let removed = utf16_units(key) + utf16_units(&self.entries[pos].1);
            let used = self.used - removed + added;
            if used > self.quota {
                return Err(StorageError::QuotaExceeded);
            }
            self.used = used;
            value.clone_into(&mut self.entries[pos].1);
        } else {
            let used = self.used + added;
            if used > self.quota {
                return Err(StorageError::QuotaExceeded);
            }
            self.used = used;
            self.entries.push((key.to_owned(), value.to_owned()));
        }
        Ok(())
    }

    pub fn remove_item(&mut self, key: &str) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == key) {
            let (k, v) = self.entries.remove(pos);
            self.used -= utf16_units(&k) + utf16_units(&v);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.used = 0;
    }

    #[must_use]
    pub fn keys(&self) -> Vec<&str> {
        self.entries.iter().map(|(k, _)| k.as_str()).collect()
    }
}

/// One storage area as the realm sees it: the host's, behind whatever keeps it.
pub trait StorageArea {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// The name of the nth key, or `None` when out of range
    fn key(&self, index: usize) -> Option<String>;
    fn get_item(&self, key: &str) -> Option<String>;
    fn set_item(&self, key: &str, value: &str) -> Result<(), StorageError>;
    fn remove_item(&self, key: &str);
    fn clear(&self);
}

impl StorageArea for RefCell<Storage> {
    fn len(&self) -> usize {
        self.borrow().len()
    }

    fn key(&self, index: usize) -> Option<String> {
        self.borrow().key(index).map(str::to_owned)
    }

    fn get_item(&self, key: &str) -> Option<String> {
        self.borrow().get_item(key).map(str::to_owned)
    }

    fn set_item(&self, key: &str, value: &str) -> Result<(), StorageError> {
        self.borrow_mut().set_item(key, value)
    }

    fn remove_item(&self, key: &str) {
        self.borrow_mut().remove_item(key);
    }

    fn clear(&self) {
        self.borrow_mut().clear();
    }
}

/// What a `Storage` object carries: the area it reads and writes.
#[derive(Trace)]
pub struct StorageData {
    #[trace(skip)]
    area: Box<dyn StorageArea>,
}

pub struct WebStorage;

// [Exposed=Window] interface Storage, without the named property getter, setter and deleter
#[interface(name = "Storage", data = StorageData)]
impl WebStorage {
    #[attribute(readonly)]
    fn length(this: &StorageData) -> u32 {
        u32::try_from(this.area.len()).unwrap_or(u32::MAX)
    }

    #[operation]
    fn key(this: &StorageData, index: u32) -> Option<String> {
        this.area.key(index as usize)
    }

    #[operation]
    fn get_item(this: &StorageData, key: String) -> Option<String> {
        this.area.get_item(&key)
    }

    #[operation]
    fn set_item<'s, R: Runtime>(this: &StorageData, s: &mut R::Scope<'s>, key: String, value: String) -> JsResult<()> {
        match this.area.set_item(&key, &value) {
            Ok(()) => Ok(()),
            Err(StorageError::QuotaExceeded) => Err(dom_exception::throw::<R>(
                s,
                ErrorName::QuotaExceededError,
                "Storage.setItem: the storage quota has been exceeded",
            )),
        }
    }

    #[operation]
    fn remove_item(this: &StorageData, key: String) {
        this.area.remove_item(&key);
    }

    #[operation]
    fn clear(this: &StorageData) {
        this.area.clear();
    }
}

/// The page's `localStorage` and `sessionStorage` areas.
pub struct Areas {
    pub local: Box<dyn StorageArea>,
    pub session: Box<dyn StorageArea>,
}

/// Gives the areas for the document at a URL, or `None` when that document gets none: its
/// origin is opaque, or the host keeps no storage. Called on the realm's thread.
pub type Opener = Box<dyn Fn(&str) -> Option<Areas> + Send>;

/// Puts the `Storage` interface on the global, and `localStorage` and `sessionStorage` over
/// `areas`. Without areas (a document with an opaque origin, or a host that keeps none) both
/// throw a `SecurityError` when read, as HTML 12.2.2 and 12.2.3 say. Once per realm.
pub fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, areas: Option<Areas>) -> JsResult<()> {
    let global = s.global();
    let constructor = s.constructor::<WebStorage>()?;
    // as WebIDL defines an interface object on the global: not enumerable
    s.define(
        global,
        "Storage",
        constructor.into(),
        PropertyFlags {
            writable: true,
            enumerable: false,
            configurable: true,
        },
    )?;

    let Some(Areas { local, session }) = areas else {
        const REFUSED: &str = "(function () {
            ['localStorage', 'sessionStorage'].forEach(function (name) {
                Object.defineProperty(globalThis, name, {
                    get: function () {
                        throw new DOMException('Storage is not available for this document', 'SecurityError');
                    },
                    enumerable: true,
                    configurable: true
                });
            });
        })()";
        let origin = ScriptOrigin {
            url: "gosub:storage".to_owned(),
            ..Default::default()
        };
        s.evaluate(REFUSED, &origin)?;
        return Ok(());
    };
    for (name, area) in [("localStorage", local), ("sessionStorage", session)] {
        let storage = s.new_instance::<WebStorage>(StorageData { area })?;
        s.define(
            global,
            name,
            storage.into(),
            PropertyFlags {
                writable: false,
                enumerable: true,
                configurable: true,
            },
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_remove_roundtrip() {
        let mut s = Storage::new();
        assert_eq!(s.get_item("a"), None);
        s.set_item("a", "1").unwrap();
        assert_eq!(s.get_item("a"), Some("1"));
        assert_eq!(s.len(), 1);
        s.remove_item("a");
        s.remove_item("missing");
        assert_eq!(s.get_item("a"), None);
        assert!(s.is_empty());
    }

    #[test]
    fn empty_key_and_value_are_legal() {
        let mut s = Storage::new();
        s.set_item("", "empty key").unwrap();
        s.set_item("empty value", "").unwrap();
        assert_eq!(s.get_item(""), Some("empty key"));
        assert_eq!(s.get_item("empty value"), Some(""));
    }

    #[test]
    fn overwrite_keeps_position() {
        let mut s = Storage::new();
        s.set_item("a", "1").unwrap();
        s.set_item("b", "2").unwrap();
        s.set_item("a", "9").unwrap();
        assert_eq!(s.key(0), Some("a"));
        assert_eq!(s.key(1), Some("b"));
        assert_eq!(s.key(2), None);
        assert_eq!(s.get_item("a"), Some("9"));
        assert_eq!(s.len(), 2);
    }

    #[test]
    fn keys_in_insertion_order() {
        let mut s = Storage::new();
        s.set_item("z", "1").unwrap();
        s.set_item("a", "2").unwrap();
        assert_eq!(s.keys(), vec!["z", "a"]);
    }

    #[test]
    fn quota_is_enforced_in_utf16_units() {
        // "ab" + "cd" = 4 units fits a quota of 4; one unit more does not
        let mut s = Storage::with_quota(4);
        s.set_item("ab", "cd").unwrap();
        assert_eq!(s.set_item("e", "").unwrap_err(), StorageError::QuotaExceeded);

        // Overwriting with something smaller succeeds and frees room
        s.set_item("ab", "c").unwrap();
        s.set_item("e", "").unwrap();

        // Non-BMP chars count as two units: one astral char = 2 units
        let mut s = Storage::with_quota(2);
        assert!(s.set_item("💥", "x").is_err());
        s.set_item("💥", "").unwrap();
    }

    #[test]
    fn failed_set_leaves_state_untouched() {
        let mut s = Storage::with_quota(4);
        s.set_item("ab", "cd").unwrap();
        assert!(s.set_item("ab", "cde").is_err());
        assert_eq!(s.get_item("ab"), Some("cd"));
        s.clear();
        assert_eq!(s.len(), 0);
        s.set_item("ab", "cd").unwrap();
    }
}
