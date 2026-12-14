//! `Location` as described by <https://html.spec.whatwg.org/#the-location-interface>
//! (HTML 7.2.4): the page's URL, as the host gave it, and the one navigation a script can ask
//! for so far, a new fragment through `location.hash`.
//!
//! The realm does not navigate: it hands the request to the host, which owns the page.

use std::cell::RefCell;

use gosub_js::{JsResult, PropertyFlags, Runtime, Scope};
use gosub_js_macros::{interface, Trace};

use crate::url::Url;

/// A navigation a script asked for, for the host to carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Navigation {
    /// The same document at `url`, which differs from the page's URL in its fragment only
    /// (HTML 7.4.2.3.3, "navigate to a fragment").
    Fragment(Url),
    /// `history.pushState`: a new entry of the same document at `url`, with the state the
    /// realm keeps under `state` (see [`crate::history`]).
    Push { url: Url, state: u64 },
    /// `history.replaceState`: the current entry is at `url` now, with this state.
    Replace { url: Url, state: u64 },
    /// `history.go(delta)`: that many entries back (negative) or forward; 0 reloads.
    Traverse(i32),
}

/// What the realm's one `Location` carries.
#[derive(Trace)]
pub struct LocationData {
    #[trace(skip)]
    url: RefCell<Url>,
    #[trace(skip)]
    navigate: Box<dyn Fn(Navigation)>,
}

pub struct Location;

// [Exposed=Window] interface Location; only the members a page reads, and the hash setter
#[interface(data = LocationData)]
impl Location {
    #[attribute(readonly)]
    #[legacy_unforgeable]
    fn href(this: &LocationData) -> String {
        this.url.borrow().href().to_owned()
    }

    #[attribute(readonly)]
    #[legacy_unforgeable]
    fn origin(this: &LocationData) -> String {
        this.url.borrow().origin()
    }

    #[attribute(readonly)]
    #[legacy_unforgeable]
    fn protocol(this: &LocationData) -> String {
        this.url.borrow().protocol().to_owned()
    }

    #[attribute(readonly)]
    #[legacy_unforgeable]
    fn host(this: &LocationData) -> String {
        this.url.borrow().host().to_owned()
    }

    #[attribute(readonly)]
    #[legacy_unforgeable]
    fn hostname(this: &LocationData) -> String {
        this.url.borrow().hostname().to_owned()
    }

    #[attribute(readonly)]
    #[legacy_unforgeable]
    fn port(this: &LocationData) -> String {
        this.url.borrow().port().to_owned()
    }

    #[attribute(readonly)]
    #[legacy_unforgeable]
    fn pathname(this: &LocationData) -> String {
        this.url.borrow().pathname().to_owned()
    }

    #[attribute(readonly)]
    #[legacy_unforgeable]
    fn search(this: &LocationData) -> String {
        this.url.borrow().search().to_owned()
    }

    /// `#` and the fragment, or the empty string for no fragment or an empty one.
    #[attribute]
    #[legacy_unforgeable]
    fn hash(this: &LocationData) -> String {
        this.url.borrow().hash().to_owned()
    }

    /// The hash setter steps: one leading `#` dropped, the rest parsed as a fragment. The
    /// same fragment asks for nothing; another one moves this location to the new URL and
    /// asks the host to navigate to it. No fragment counts as an empty one, so an empty
    /// value on a URL without a fragment asks for nothing; on a URL with one it keeps an
    /// empty fragment, and the URL ends in `#`.
    fn set_hash(this: &LocationData, value: String) {
        let input = value.strip_prefix('#').unwrap_or(&value);
        let mut url = this.url.borrow().clone();
        url.set_fragment(Some(input));
        if url.fragment().unwrap_or("") == this.url.borrow().fragment().unwrap_or("") {
            return;
        }
        *this.url.borrow_mut() = url.clone();
        (this.navigate)(Navigation::Fragment(url));
    }

    /// The stringifier, which is `href`.
    #[operation(name = "toString")]
    #[legacy_unforgeable]
    fn stringify(this: &LocationData) -> String {
        this.url.borrow().href().to_owned()
    }
}

/// The page is at `href` now, after a navigation that kept the document (a fragment): the
/// realm's `location` says it. Nothing happens in a realm without one, or for a `href` that
/// does not parse.
pub fn navigated<'s, R: Runtime>(s: &mut R::Scope<'s>, href: &str) -> JsResult<()> {
    let global = s.global();
    let value = s.get(global, "location")?;
    let Some(location) = s.as_object(value).and_then(|object| s.unwrap::<Location>(object)) else {
        return Ok(());
    };
    if let Ok(url) = Url::parse(href, None) {
        *location.url.borrow_mut() = url;
    }
    Ok(())
}

/// The URL the realm's `location` says, if it has one.
pub(crate) fn current<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<Option<Url>> {
    let global = s.global();
    let value = s.get(global, "location")?;
    Ok(s.as_object(value)
        .and_then(|object| s.unwrap::<Location>(object))
        .map(|location| location.url.borrow().clone()))
}

/// Gives the realm a `Location` for `url`, as `location` on the global, and the `Location`
/// interface. `navigate` gets each navigation a script asks for; it runs inside the
/// script's call and must not call back into the realm.
/// Once per realm, before any page script.
pub fn install<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    url: Url,
    navigate: impl Fn(Navigation) + 'static,
) -> JsResult<()> {
    let global = s.global();
    let constructor = s.constructor::<Location>()?;
    // as WebIDL defines an interface object on the global: not enumerable
    s.define(
        global,
        "Location",
        constructor.into(),
        PropertyFlags {
            writable: true,
            enumerable: false,
            configurable: true,
        },
    )?;
    let location = s.new_instance::<Location>(LocationData {
        url: RefCell::new(url),
        navigate: Box::new(navigate),
    })?;
    // `[LegacyUnforgeable]` on `Window`'s `location`; a data property stands in for the
    // spec's accessor, as for `document` and `window`
    s.define(
        global,
        "location",
        location.into(),
        PropertyFlags {
            writable: false,
            enumerable: true,
            configurable: false,
        },
    )
}
