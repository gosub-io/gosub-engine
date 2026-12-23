//! `Blob` (File API 3) and the blob URLs of `URL.createObjectURL` (File API 8).
//!
//! A blob's bytes live in the realm, in the script that defines `Blob`. A blob URL copies them
//! into [`BlobUrls`], the document's store, which the host reads when a script, a module or
//! a page request names a `blob:` URL; those are fetched off the script thread, so the store
//! is shared. Bytes cross into Rust as a binary string, one code unit per byte, as in
//! `text_encoding`.
//!
//! Those copies are out of the script heap, so the store holds at most [`BLOB_URL_BYTES`];
//! a blob URL that does not fit is a `QuotaExceededError`.
//!
//! Not done: `File`, `FileReader`, `stream()`, and the origin check of `revokeObjectURL`.

use std::collections::HashMap;
use std::sync::Arc;

use gosub_js::{DomString, ErrorKind, JsResult, Runtime, Scope, ScriptOrigin};
use gosub_js_macros::{namespace, Trace};
use parking_lot::Mutex;
use uuid::Uuid;

use crate::dom_exception::{throw, ErrorName};

/// The most bytes the blob URLs of one document hold together, as [`BlobUrls`] counts them.
pub const BLOB_URL_BYTES: usize = 64 * 1024 * 1024;

/// What each blob URL counts for on top of its bytes, its URL and its type, so URLs of empty
/// blobs fill the store too.
const ENTRY_BYTES: usize = 64;

/// What a blob URL names: the blob's bytes and its `type`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlobEntry {
    pub bytes: Vec<u8>,
    /// The blob's `type`: lower case, `""` for none.
    pub kind: String,
}

/// The blob URLs of one document, as `URL.createObjectURL` made them and until
/// `URL.revokeObjectURL` takes them back. Clones share the store.
#[derive(Clone, Debug, Default)]
pub struct BlobUrls(Arc<Mutex<Entries>>);

#[derive(Debug, Default)]
struct Entries {
    entries: HashMap<String, BlobEntry>,
    /// What the entries count for together ([`cost`]).
    bytes: usize,
}

/// What `url` naming `entry` counts for against [`BLOB_URL_BYTES`].
fn cost(url: &str, entry: &BlobEntry) -> usize {
    entry.bytes.len() + entry.kind.len() + url.len() + ENTRY_BYTES
}

impl BlobUrls {
    /// What `url` names, a fragment left out (File API 8.3.1); `None` for a URL that names no
    /// blob, or no longer does.
    #[must_use]
    pub fn get(&self, url: &str) -> Option<BlobEntry> {
        let url = url.split_once('#').map_or(url, |(url, _)| url);
        self.0.lock().entries.get(url).cloned()
    }

    /// Adds `url`, a new one; `false`, and nothing added, when it does not fit in
    /// [`BLOB_URL_BYTES`].
    fn insert(&self, url: String, entry: BlobEntry) -> bool {
        let cost = cost(&url, &entry);
        let mut store = self.0.lock();
        if store.bytes.saturating_add(cost) > BLOB_URL_BYTES {
            return false;
        }
        store.bytes += cost;
        store.entries.insert(url, entry);
        true
    }

    fn remove(&self, url: &str) {
        let mut store = self.0.lock();
        if let Some(entry) = store.entries.remove(url) {
            store.bytes -= cost(url, &entry);
        }
    }
}

/// What the realm hands blob URLs to; not on the global.
#[derive(Trace)]
pub struct BlobStore {
    #[trace(skip)]
    urls: BlobUrls,
}

#[namespace(name = "BlobStore")]
impl BlobStore {
    /// A new blob URL of `origin` for `bytes`, a binary string; a `QuotaExceededError` when
    /// the document's blob URLs have no room for it.
    #[operation]
    fn register<'s, R: Runtime>(
        &self,
        s: &mut R::Scope<'s>,
        origin: String,
        bytes: DomString,
        kind: String,
    ) -> JsResult<String> {
        // each unit is a byte: the script made the string so
        let bytes = bytes.to_utf16().into_iter().map(|unit| unit as u8).collect();
        let url = format!("blob:{origin}/{}", Uuid::new_v4());
        if !self.urls.insert(url.clone(), BlobEntry { bytes, kind }) {
            let message = "Failed to execute 'createObjectURL' on 'URL': the document's blob URLs are full.";
            return Err(throw::<R>(s, ErrorName::QuotaExceededError, message));
        }
        Ok(url)
    }

    #[operation]
    fn revoke(&self, url: String) {
        self.urls.remove(&url);
    }
}

/// `Blob`, `URL.createObjectURL` and `URL.revokeObjectURL`, over `store`.
const BLOB: &str = r#"(function (store, URL, TextEncoder, TextDecoder) {
    'use strict';
    // the bytes of each blob, a Uint8Array no script sees, and its type
    const bytesOf = new WeakMap();
    const typeOf = new WeakMap();

    function bytes(blob) {
        const found = bytesOf.get(blob);
        if (found === undefined) { throw new TypeError("Illegal invocation"); }
        return found;
    }
    // File API 3.1, the type: lower case, or '' when it has a character outside U+0020-U+007E
    function kind(value) {
        if (value === undefined) { return ''; }
        value = String(value);
        return /^[\x20-\x7e]*$/.test(value) ? value.toLowerCase() : '';
    }
    // WebIDL [Clamp] long long, as `slice` takes its numbers; an infinity stays one, which
    // clamps to the blob's size all the same
    function integer(value) {
        const number = Number(value);
        return Number.isNaN(number) ? 0 : Math.trunc(number);
    }
    // File API 3.1.1, "process blob parts"
    function join(parts, native) {
        const chunks = [];
        let size = 0;
        for (const part of parts) {
            let chunk;
            if (bytesOf.has(part)) {
                chunk = bytesOf.get(part);
            } else if (part instanceof ArrayBuffer) {
                chunk = new Uint8Array(part.slice(0));
            } else if (ArrayBuffer.isView(part)) {
                chunk = new Uint8Array(part.buffer.slice(part.byteOffset, part.byteOffset + part.byteLength));
            } else {
                let text = String(part);
                if (native) { text = text.replace(/\r\n|\r/g, '\n'); }
                chunk = new TextEncoder().encode(text);
            }
            chunks.push(chunk);
            size += chunk.length;
        }
        const joined = new Uint8Array(size);
        let at = 0;
        for (const chunk of chunks) {
            joined.set(chunk, at);
            at += chunk.length;
        }
        return joined;
    }
    function made(content, type) {
        const blob = Object.create(Blob.prototype);
        bytesOf.set(blob, content);
        typeOf.set(blob, type);
        return blob;
    }

    class Blob {
        constructor(parts, options) {
            if (parts !== undefined && (parts === null || (typeof parts !== 'object' && typeof parts !== 'function')
                || typeof parts[Symbol.iterator] !== 'function')) {
                throw new TypeError("Failed to construct 'Blob': The provided value cannot be converted to a sequence.");
            }
            if (options !== undefined && options !== null && typeof options !== 'object' && typeof options !== 'function') {
                throw new TypeError("Failed to construct 'Blob': The provided value is not of type 'BlobPropertyBag'.");
            }
            options = options || {};
            const endings = options.endings === undefined ? 'transparent' : String(options.endings);
            if (endings !== 'transparent' && endings !== 'native') {
                throw new TypeError("Failed to construct 'Blob': The provided value '" + endings
                    + "' is not a valid enum value of type EndingType.");
            }
            const type = kind(options.type);
            bytesOf.set(this, parts === undefined ? new Uint8Array(0) : join(parts, endings === 'native'));
            typeOf.set(this, type);
        }
        get size() { return bytes(this).length; }
        get type() { bytes(this); return typeOf.get(this); }
        // File API 3.3.1
        slice(start, end, contentType) {
            const content = bytes(this);
            const size = content.length;
            const relative = function (value, otherwise) {
                if (value === undefined) { return otherwise; }
                const at = integer(value);
                return at < 0 ? Math.max(size + at, 0) : Math.min(at, size);
            };
            const from = relative(start, 0);
            const to = relative(end, size);
            return made(content.slice(from, Math.max(to, from)), kind(contentType));
        }
        text() {
            try {
                return Promise.resolve(new TextDecoder().decode(bytes(this)));
            } catch (e) {
                return Promise.reject(e);
            }
        }
        arrayBuffer() {
            try {
                return Promise.resolve(bytes(this).slice().buffer);
            } catch (e) {
                return Promise.reject(e);
            }
        }
        bytes() {
            try {
                return Promise.resolve(bytes(this).slice());
            } catch (e) {
                return Promise.reject(e);
            }
        }
    }
    Object.defineProperty(Blob.prototype, Symbol.toStringTag, { value: 'Blob', configurable: true });

    // the bytes as a binary string: one code unit per byte
    function binary(content) {
        let text = '';
        for (let i = 0; i < content.length; i += 8192) {
            text += String.fromCharCode.apply(null, content.subarray(i, i + 8192));
        }
        return text;
    }
    // File API 8.3.1: the document's origin, 'null' for an opaque one
    function origin() {
        try { return location.origin || 'null'; } catch (e) { return 'null'; }
    }

    Object.defineProperty(URL, 'createObjectURL', {
        value: function createObjectURL(blob) {
            if (!bytesOf.has(blob)) {
                throw new TypeError("Failed to execute 'createObjectURL' on 'URL': Overload resolution failed.");
            }
            return store.register(origin(), binary(bytesOf.get(blob)), typeOf.get(blob));
        },
        writable: true, enumerable: true, configurable: true
    });
    Object.defineProperty(URL, 'revokeObjectURL', {
        value: function revokeObjectURL(url) {
            if (arguments.length === 0) {
                throw new TypeError("Failed to execute 'revokeObjectURL' on 'URL': 1 argument required, but only 0 present.");
            }
            store.revoke(String(url));
        },
        writable: true, enumerable: true, configurable: true
    });
    Object.defineProperty(globalThis, 'Blob', { value: Blob, writable: true, configurable: true });
})"#;

/// Puts `Blob` on the global and `createObjectURL` and `revokeObjectURL` on `URL`, the blob
/// URLs going to `urls`. Once per realm, after `URL`, `TextEncoder` and `TextDecoder`.
pub fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, urls: BlobUrls) -> JsResult<()> {
    let origin = ScriptOrigin {
        url: "gosub:blob".to_owned(),
        ..Default::default()
    };
    let define = s.evaluate(BLOB, &origin)?;
    let Some(define) = s.as_function(define) else {
        return Err(s.throw_error(ErrorKind::TypeError, "Blob could not be defined"));
    };
    let store = s.new_namespace::<BlobStore>(BlobStore { urls })?;
    let global = s.global();
    let mut wanted = Vec::with_capacity(3);
    for name in ["URL", "TextEncoder", "TextDecoder"] {
        let value = s.get(global, name)?;
        if s.as_function(value).is_none() {
            return Err(s.throw_error(ErrorKind::TypeError, &format!("Blob needs {name}")));
        }
        wanted.push(value);
    }
    let undefined = s.undefined();
    s.call(define, undefined, &[store.into(), wanted[0], wanted[1], wanted[2]])?;
    Ok(())
}
