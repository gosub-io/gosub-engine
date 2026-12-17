//! `History` as described by <https://html.spec.whatwg.org/#the-history-interface>
//! (HTML 7.4.3): the entries of the page's own document in the tab's session history.
//!
//! The realm does not keep the session history: it asks the host for each new entry and each
//! traversal, as `location` does ([`Navigation`]). What it keeps is each entry's state, under a
//! key the host stores on the entry and gives back when the page returns to it ([`restore`]),
//! and the keys of the document's entries in order, so that `length` follows the pushes and
//! traversals. Past [`MAX_ENTRIES`] the oldest entry goes, as the host's does.
//!
//! A state is a structured clone of what the script gave (HTML 2.7.5), made by a script of the
//! realm's: no platform object, function or symbol, which throw a `DataCloneError`.

use std::cell::{Cell, RefCell};
use std::pin::Pin;
use std::rc::Rc;

use gosub_js::{DomString, ErrorKind, JsResult, PropertyFlags, Runtime, Scope, ScriptOrigin, Traced, TracedMap};
use gosub_js_macros::{interface, Trace};

use crate::dom_exception::{throw, ErrorName};
use crate::location::{self, Navigation};
use crate::url::Url;

/// The most entries one document has in the tab's history, as the host keeps them: a push
/// past it drops the oldest (`gosub_engine`'s `MAX_DOCUMENT_ENTRIES`).
pub const MAX_ENTRIES: usize = 50;

/// The state key the host gives [`restore`] for an entry another document made: the realm
/// keeps no state for it. No key the realm makes reaches it.
pub const NOT_THIS_DOCUMENTS: u64 = u64::MAX;

/// What the realm's one `History` carries.
#[derive(Trace)]
pub struct HistoryData<R: Runtime> {
    /// Each state a script gave, cloned, by its key.
    states: TracedMap<u64, R>,
    /// The state key of each of the document's entries, oldest first; `None` for one without
    /// (the document's own, until a `replaceState`).
    #[trace(skip)]
    entries: RefCell<Vec<Option<u64>>>,
    /// Where the page is in `entries`.
    #[trace(skip)]
    index: Cell<usize>,
    /// The page is at an entry another document made, which has no state here.
    #[trace(skip)]
    elsewhere: Cell<bool>,
    #[trace(skip)]
    next: Cell<u64>,
    /// The realm's structured clone: a function of one argument.
    clone: Pin<Box<Traced<R>>>,
    #[trace(skip)]
    navigate: Rc<dyn Fn(Navigation)>,
    /// `scrollRestoration` is "manual".
    #[trace(skip)]
    manual_scroll: Cell<bool>,
}

pub struct History;

// [Exposed=Window] interface History
#[interface(data = HistoryData<R>)]
impl History {
    /// "auto" or "manual" (HTML 7.4.3): what a page asks of the scroll position when it goes
    /// back to an entry. Kept and read back; the browser does not restore one either way.
    #[attribute]
    fn scroll_restoration<R: Runtime>(this: &HistoryData<R>) -> String {
        if this.manual_scroll.get() { "manual" } else { "auto" }.to_owned()
    }

    /// A value that is no `ScrollRestoration` is ignored, as WebIDL has an enumeration
    /// attribute do.
    fn set_scroll_restoration<R: Runtime>(this: &HistoryData<R>, value: DomString) {
        match value.as_str() {
            Some("auto") => this.manual_scroll.set(false),
            Some("manual") => this.manual_scroll.set(true),
            _ => {}
        }
    }

    #[attribute(readonly)]
    fn length<R: Runtime>(this: &HistoryData<R>) -> u32 {
        u32::try_from(this.entries.borrow().len()).unwrap_or(u32::MAX)
    }

    /// The current entry's state, `null` for one without.
    #[attribute(readonly)]
    fn state<'s, R: Runtime>(this: &HistoryData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        this.current()
            .and_then(|key| this.states.load(s, &key))
            .unwrap_or_else(|| s.null())
    }

    /// Asks the host to traverse by `delta`; it does so after this task, and the page hears of
    /// it as a `popstate`.
    #[operation]
    fn go<R: Runtime>(this: &HistoryData<R>, #[optional(default = 0)] delta: i32) {
        (this.navigate)(Navigation::Traverse(delta));
    }

    #[operation]
    fn back<R: Runtime>(this: &HistoryData<R>) {
        (this.navigate)(Navigation::Traverse(-1));
    }

    #[operation]
    fn forward<R: Runtime>(this: &HistoryData<R>) {
        (this.navigate)(Navigation::Traverse(1));
    }

    #[operation]
    fn push_state<'s, R: Runtime>(
        this: &HistoryData<R>,
        s: &mut R::Scope<'s>,
        data: R::Value<'s>,
        _unused: String,
        #[optional] url: Option<Option<String>>,
    ) -> JsResult<()> {
        let data = this.cloned(s, data)?;
        let url = new_url::<R>(s, url.flatten())?;
        let key = this.push(s, Some(data));
        location::navigated::<R>(s, url.href())?;
        (this.navigate)(Navigation::Push { url, state: key });
        Ok(())
    }

    #[operation]
    fn replace_state<'s, R: Runtime>(
        this: &HistoryData<R>,
        s: &mut R::Scope<'s>,
        data: R::Value<'s>,
        _unused: String,
        #[optional] url: Option<Option<String>>,
    ) -> JsResult<()> {
        let data = this.cloned(s, data)?;
        let url = new_url::<R>(s, url.flatten())?;
        let key = this.keep(s, Some(data));
        this.elsewhere.set(false);
        if let Some(old) = this
            .entries
            .borrow_mut()
            .get_mut(this.index.get())
            .and_then(|entry| entry.replace(key))
        {
            this.states.remove(&old);
        }
        location::navigated::<R>(s, url.href())?;
        (this.navigate)(Navigation::Replace { url, state: key });
        Ok(())
    }
}

impl<R: Runtime> HistoryData<R> {
    /// The key of the current entry's state.
    fn current(&self) -> Option<u64> {
        if self.elsewhere.get() {
            return None;
        }
        self.entries.borrow().get(self.index.get()).copied().flatten()
    }

    /// Keeps `data` under a new key; `None` keeps no state, which reads as `null`.
    fn keep<'s>(&self, s: &mut R::Scope<'s>, data: Option<R::Value<'s>>) -> u64 {
        let key = self.next.get();
        self.next.set(key + 1);
        if let Some(data) = data {
            self.states.insert(s, key, data);
        }
        key
    }

    /// A new entry after the current one, with `data` as its state: the entries after the
    /// current one go, and past [`MAX_ENTRIES`] the oldest. Gives its key.
    fn push<'s>(&self, s: &mut R::Scope<'s>, data: Option<R::Value<'s>>) -> u64 {
        let key = self.keep(s, data);
        self.push_key(key);
        key
    }

    /// A new entry after the current one, under `key`: the entries after the current one go,
    /// and past [`MAX_ENTRIES`] the oldest.
    fn push_key(&self, key: u64) {
        self.elsewhere.set(false);
        let mut entries = self.entries.borrow_mut();
        let mut gone: Vec<Option<u64>> = entries.drain(self.index.get() + 1..).collect();
        entries.push(Some(key));
        if entries.len() > MAX_ENTRIES {
            gone.push(entries.remove(0));
        }
        self.index.set(entries.len() - 1);
        for old in gone.into_iter().flatten() {
            self.states.remove(&old);
        }
    }

    /// `data` as the realm's structured clone gives it.
    fn cloned<'s>(&self, s: &mut R::Scope<'s>, data: R::Value<'s>) -> JsResult<R::Value<'s>> {
        let Some(clone) = s.load(self.clone.as_ref()).and_then(|f| s.as_function(f)) else {
            return Err(s.throw_error(ErrorKind::TypeError, "history has no structured clone"));
        };
        let undefined = s.undefined();
        s.call(clone, undefined, &[data])
    }
}

/// A new entry for a fragment navigation of the document (`location.hash`): after the current
/// one, without a state. Gives the key the host keeps on the entry, for [`restore`]. `None` in
/// a realm without `history`.
pub fn push_fragment<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<Option<u64>> {
    let global = s.global();
    let value = s.get(global, "history")?;
    let Some(history) = s.as_object(value).and_then(|object| s.unwrap::<History>(object)) else {
        return Ok(None);
    };
    Ok(Some(history.push(s, None)))
}

/// The shared history push/replace state steps 3 and 4 (HTML 7.4.3): the document's URL, or
/// `url` resolved against it. A `SecurityError` for one that does not parse or that the
/// document's URL cannot be rewritten to.
fn new_url<'s, R: Runtime>(s: &mut R::Scope<'s>, url: Option<String>) -> JsResult<Url> {
    let Some(document_url) = location::current::<R>(s)? else {
        return Err(throw::<R>(s, ErrorName::SecurityError, "the document has no URL"));
    };
    let Some(url) = url else {
        return Ok(document_url);
    };
    match Url::parse(&url, Some(document_url.href())) {
        Ok(target) if can_rewrite(&document_url, &target) => Ok(target),
        Ok(_) => {
            let message = format!("a history entry at {url} cannot be made from {}", document_url.href());
            Err(throw::<R>(s, ErrorName::SecurityError, &message))
        }
        Err(_) => {
            let message = format!("{url} is not a valid URL");
            Err(throw::<R>(s, ErrorName::SecurityError, &message))
        }
    }
}

/// HTML 7.4.1.1, "can have its URL rewritten".
fn can_rewrite(document: &Url, target: &Url) -> bool {
    if document.protocol() != target.protocol()
        || document.username() != target.username()
        || document.password() != target.password()
        || document.host() != target.host()
    {
        return false;
    }
    match target.protocol() {
        "http:" | "https:" => true,
        "file:" => document.pathname() == target.pathname(),
        _ => {
            let mut a = document.clone();
            let mut b = target.clone();
            a.set_fragment(None);
            b.set_fragment(None);
            a == b
        }
    }
}

/// The page is at an entry whose state the realm keeps under `state` (`None`: one without),
/// as the host says before a `popstate`: `history.state` gives it from here on, and so does
/// the return value. A key the realm does not know is of an entry the host made after the
/// current one (a fragment the user followed): it counts as pushed, without a state.
/// [`NOT_THIS_DOCUMENTS`] is an entry another document made: no state, and the realm's own
/// entries stay as they are. Nothing happens in a realm without `history`.
pub fn restore<'s, R: Runtime>(s: &mut R::Scope<'s>, state: Option<u64>) -> JsResult<R::Value<'s>> {
    let global = s.global();
    let value = s.get(global, "history")?;
    let Some(history) = s.as_object(value).and_then(|object| s.unwrap::<History>(object)) else {
        return Ok(s.null());
    };
    history.elsewhere.set(state == Some(NOT_THIS_DOCUMENTS));
    if history.elsewhere.get() {
        return Ok(s.null());
    }
    let found = history.entries.borrow().iter().position(|entry| *entry == state);
    match (found, state) {
        (Some(index), _) => history.index.set(index),
        (None, Some(key)) => history.push_key(key),
        (None, None) => {}
    }
    Ok(state
        .and_then(|key| history.states.load(s, &key))
        .unwrap_or_else(|| s.null()))
}

/// The realm's structured clone (HTML 2.7.5), for the states it keeps: primitives, the
/// wrappers of primitives, dates, regular expressions, errors, array buffers and their views,
/// maps, sets, arrays and other objects, with cycles. A symbol, a function or a platform
/// object throws a `DataCloneError`, as does anything inside one. Evaluated, it gives the
/// function; the platform interfaces it refuses are the ones on the global when it is called.
pub const STRUCTURED_CLONE: &str = "(function () {
    const names = ['EventTarget', 'Event', 'Location', 'History', 'Storage', 'NodeList',
        'HTMLCollection', 'DOMTokenList', 'CSSStyleDeclaration', 'DOMStringMap', 'Selection'];
    // read at each call: an interface put on the global after this was made counts too
    let platform = [];
    const errors = { Error: Error, EvalError: EvalError, RangeError: RangeError,
        ReferenceError: ReferenceError, SyntaxError: SyntaxError, TypeError: TypeError, URIError: URIError };
    const toString = Object.prototype.toString;
    function refuse(what) { throw new DOMException(what + ' could not be cloned', 'DataCloneError'); }
    function clone(value, memory) {
        const type = typeof value;
        if (type === 'symbol') { refuse('a symbol'); }
        if (type === 'function') { refuse('a function'); }
        if (value === null || type !== 'object') { return value; }
        if (memory.has(value)) { return memory.get(value); }
        if (value === globalThis || platform.some(function (f) { return value instanceof f; })) {
            refuse('a platform object');
        }
        const tag = toString.call(value);
        let copy;
        switch (tag) {
            case '[object Boolean]': case '[object Number]': case '[object String]': case '[object BigInt]':
                copy = Object(value.valueOf()); memory.set(value, copy); return copy;
            case '[object Date]': copy = new Date(value.getTime()); memory.set(value, copy); return copy;
            case '[object RegExp]': copy = new RegExp(value.source, value.flags); memory.set(value, copy); return copy;
            case '[object ArrayBuffer]': copy = value.slice(0); memory.set(value, copy); return copy;
            case '[object Map]':
                copy = new Map(); memory.set(value, copy);
                value.forEach(function (v, k) { copy.set(clone(k, memory), clone(v, memory)); });
                return copy;
            case '[object Set]':
                copy = new Set(); memory.set(value, copy);
                value.forEach(function (v) { copy.add(clone(v, memory)); });
                return copy;
            case '[object Error]': {
                const make = errors[value.name] || Error;
                copy = new make(String(value.message)); memory.set(value, copy); return copy;
            }
        }
        if (ArrayBuffer.isView(value)) {
            const buffer = clone(value.buffer, memory);
            const length = value instanceof DataView ? value.byteLength : value.length;
            copy = new value.constructor(buffer, value.byteOffset, length);
            memory.set(value, copy);
            return copy;
        }
        if (tag === '[object Promise]' || tag === '[object WeakMap]' || tag === '[object WeakSet]') {
            refuse(tag.slice(8, -1));
        }
        copy = Array.isArray(value) ? new Array(value.length) : {};
        memory.set(value, copy);
        Object.keys(value).forEach(function (key) { copy[key] = clone(value[key], memory); });
        return copy;
    }
    return function structuredClone(value) {
        platform = names
            .map(function (name) { return globalThis[name]; })
            .filter(function (f) { return typeof f === 'function'; });
        return clone(value, new Map());
    };
})()";

/// Gives the realm a `History`, as `history` on the global, and the `History` interface.
/// `navigate` gets each entry and traversal a script asks for; it runs inside the script's
/// call and must not call back into the realm. Once per realm, with `location`
/// ([`location::install`]), which it reads the document's URL from.
pub fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, navigate: Rc<dyn Fn(Navigation)>) -> JsResult<()> {
    let global = s.global();
    let constructor = s.constructor::<History>()?;
    // as WebIDL defines an interface object on the global: not enumerable
    s.define(
        global,
        "History",
        constructor.into(),
        PropertyFlags {
            writable: true,
            enumerable: false,
            configurable: true,
        },
    )?;
    let origin = ScriptOrigin {
        url: "gosub:history".to_owned(),
        ..Default::default()
    };
    let clone = s.evaluate(STRUCTURED_CLONE, &origin)?;
    let history = s.new_instance::<History>(HistoryData {
        states: TracedMap::new(),
        entries: RefCell::new(vec![None]),
        index: Cell::new(0),
        elsewhere: Cell::new(false),
        next: Cell::new(0),
        clone: Traced::boxed(),
        navigate,
        manual_scroll: Cell::new(false),
    })?;
    if let Some(data) = s.unwrap::<History>(history) {
        s.store(data.clone.as_ref(), Some(clone));
    }
    // `readonly attribute History history` on Window; a data property stands in for the
    // accessor, as for `location`
    s.define(
        global,
        "history",
        history.into(),
        PropertyFlags {
            writable: false,
            enumerable: true,
            configurable: true,
        },
    )
}
