//! `History` as described by <https://html.spec.whatwg.org/#the-history-interface>
//! (HTML 7.4.3): the entries of the page's own document in the tab's session history.
//!
//! The realm does not keep the session history: it asks the host for each new entry and each
//! traversal, as `location` does ([`Navigation`]). What it keeps is each entry's state, under a
//! key the host stores on the entry and gives back when the page returns to it ([`restore`]).
//!
//! A state is kept as the script gave it, not as a structured clone of it.

use std::cell::Cell;
use std::rc::Rc;

use gosub_js::{JsResult, PropertyFlags, Runtime, Scope, TracedMap};
use gosub_js_macros::{interface, Trace};

use crate::dom_exception::{throw, ErrorName};
use crate::location::{self, Navigation};
use crate::url::Url;

/// What the realm's one `History` carries.
#[derive(Trace)]
pub struct HistoryData<R: Runtime> {
    /// Each state a script gave, by its key.
    states: TracedMap<u64, R>,
    /// The key of the current entry's state; `None` for an entry without one.
    #[trace(skip)]
    current: Cell<Option<u64>>,
    #[trace(skip)]
    next: Cell<u64>,
    /// The entries this realm knows of: 1 for its own, and one for each `pushState`.
    #[trace(skip)]
    length: Cell<u32>,
    #[trace(skip)]
    navigate: Rc<dyn Fn(Navigation)>,
}

pub struct History;

// [Exposed=Window] interface History, without scrollRestoration
#[interface(data = HistoryData<R>)]
impl History {
    #[attribute(readonly)]
    fn length<R: Runtime>(this: &HistoryData<R>) -> u32 {
        this.length.get()
    }

    /// The current entry's state, `null` for one without.
    #[attribute(readonly)]
    fn state<'s, R: Runtime>(this: &HistoryData<R>, s: &mut R::Scope<'s>) -> R::Value<'s> {
        this.current
            .get()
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
        let url = new_url::<R>(s, url.flatten())?;
        let key = this.keep(s, data);
        this.length.set(this.length.get().saturating_add(1));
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
        let url = new_url::<R>(s, url.flatten())?;
        let key = this.keep(s, data);
        location::navigated::<R>(s, url.href())?;
        (this.navigate)(Navigation::Replace { url, state: key });
        Ok(())
    }
}

impl<R: Runtime> HistoryData<R> {
    /// Keeps `data` as the current entry's state, under a new key.
    fn keep<'s>(&self, s: &mut R::Scope<'s>, data: R::Value<'s>) -> u64 {
        let key = self.next.get();
        self.next.set(key + 1);
        self.states.insert(s, key, data);
        self.current.set(Some(key));
        key
    }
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
/// the return value. Nothing happens in a realm without `history`.
pub fn restore<'s, R: Runtime>(s: &mut R::Scope<'s>, state: Option<u64>) -> JsResult<R::Value<'s>> {
    let global = s.global();
    let value = s.get(global, "history")?;
    let Some(history) = s.as_object(value).and_then(|object| s.unwrap::<History>(object)) else {
        return Ok(s.null());
    };
    history.current.set(state);
    Ok(state
        .and_then(|key| history.states.load(s, &key))
        .unwrap_or_else(|| s.null()))
}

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
    let history = s.new_instance::<History>(HistoryData {
        states: TracedMap::new(),
        current: Cell::new(None),
        next: Cell::new(0),
        length: Cell::new(1),
        navigate,
    })?;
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
