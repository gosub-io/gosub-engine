//! `Location` as described by <https://html.spec.whatwg.org/#the-location-interface>
//! (HTML 7.2.4): the page's URL, as the host gave it, and the navigations a script asks for
//! through it: `href`, `assign`, `replace`, `reload` and `hash`.
//!
//! The realm does not navigate: it hands the request to the host, which owns the page. A
//! navigation to a fragment of the document is the realm's to start: `location` says the new
//! URL at once, and `history` counts the new entry (HTML 7.4.2.3.3).

use std::cell::RefCell;

use gosub_js::{JsResult, PropertyFlags, Runtime, Scope};
use gosub_js_macros::{interface, Trace};

use gosub_shared::node::NodeId;

use crate::dom_exception::{throw, ErrorName};
use crate::url::Url;

/// A navigation a script asked for, for the host to carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Navigation {
    /// The same document at `url`, which differs from the page's URL in its fragment only
    /// (HTML 7.4.2.3.3, "navigate to a fragment"). `push` is the key of the new entry's state
    /// (it has none, see [`crate::history`]); `None` keeps the current entry.
    Fragment { url: Url, push: Option<u64> },
    /// Another document at `url` (or the same one again), as a link or the address bar would
    /// load it; `replace` takes the current entry's place instead of making a new one.
    /// `referrer_policy` is the one the link a script clicked asks for, as written in markup
    /// (`no-referrer` for `rel="noreferrer"`); `None` leaves the document's.
    Navigate {
        url: Url,
        replace: bool,
        referrer_policy: Option<String>,
    },
    /// `form` submitted, by `submitter` (a submit button) or by none: the host makes the
    /// request from its controls, as for the user's click (HTML 4.10.21.3, from step 7 on).
    Submit { form: NodeId, submitter: Option<NodeId> },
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

// [Exposed=Window] interface Location; the setters of href and hash, not of the other parts
#[interface(data = LocationData)]
impl Location {
    #[attribute]
    #[legacy_unforgeable]
    fn href(this: &LocationData) -> String {
        this.url.borrow().href().to_owned()
    }

    fn set_href<'s, R: Runtime>(this: &LocationData, s: &mut R::Scope<'s>, value: String) -> JsResult<()> {
        let url = this.parse::<R>(s, &value)?;
        this.navigate::<R>(s, url, false, None)
    }

    #[operation]
    #[legacy_unforgeable]
    fn assign<'s, R: Runtime>(this: &LocationData, s: &mut R::Scope<'s>, url: String) -> JsResult<()> {
        let url = this.parse::<R>(s, &url)?;
        this.navigate::<R>(s, url, false, None)
    }

    #[operation]
    #[legacy_unforgeable]
    fn replace<'s, R: Runtime>(this: &LocationData, s: &mut R::Scope<'s>, url: String) -> JsResult<()> {
        let url = this.parse::<R>(s, &url)?;
        this.navigate::<R>(s, url, true, None)
    }

    /// The document again, as the reload button loads it.
    #[operation]
    #[legacy_unforgeable]
    fn reload(this: &LocationData) {
        (this.navigate)(Navigation::Traverse(0));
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
    /// same fragment asks for nothing; another one navigates to it, with a new entry. No
    /// fragment counts as an empty one, so an empty value on a URL without a fragment asks
    /// for nothing; on a URL with one it keeps an empty fragment, and the URL ends in `#`.
    fn set_hash<'s, R: Runtime>(this: &LocationData, s: &mut R::Scope<'s>, value: String) -> JsResult<()> {
        let input = value.strip_prefix('#').unwrap_or(&value);
        let mut url = this.url.borrow().clone();
        url.set_fragment(Some(input));
        if url.fragment().unwrap_or("") == this.url.borrow().fragment().unwrap_or("") {
            return Ok(());
        }
        this.navigate::<R>(s, url, false, None)
    }

    /// The stringifier, which is `href`.
    #[operation(name = "toString")]
    #[legacy_unforgeable]
    fn stringify(this: &LocationData) -> String {
        this.url.borrow().href().to_owned()
    }
}

impl LocationData {
    /// `url` resolved against the page's URL, or a `SyntaxError`.
    fn parse<'s, R: Runtime>(&self, s: &mut R::Scope<'s>, url: &str) -> JsResult<Url> {
        let parsed = Url::parse(url, Some(self.url.borrow().href()));
        parsed.map_err(|_| throw::<R>(s, ErrorName::SyntaxError, &format!("{url} is not a valid URL")))
    }

    /// "Location-object navigate" (HTML 7.2.4) and the start of "navigate" (7.4.2.2): to the
    /// page's own URL it replaces; to a fragment of the document it stays in it, with a new
    /// entry unless `replace`; anything else goes to the host, with `referrer_policy` (see
    /// [`Navigation::Navigate`]). A `javascript:` URL is not run.
    fn navigate<'s, R: Runtime>(
        &self,
        s: &mut R::Scope<'s>,
        url: Url,
        replace: bool,
        referrer_policy: Option<String>,
    ) -> JsResult<()> {
        if url.protocol() == "javascript:" {
            return Ok(());
        }
        let current = self.url.borrow().clone();
        let replace = replace || url == current;
        let same_document = url.fragment().is_some() && {
            let (mut a, mut b) = (url.clone(), current);
            a.set_fragment(None);
            b.set_fragment(None);
            a == b
        };
        if !same_document {
            (self.navigate)(Navigation::Navigate {
                url,
                replace,
                referrer_policy,
            });
            return Ok(());
        }
        *self.url.borrow_mut() = url.clone();
        let push = if replace {
            None
        } else {
            crate::history::push_fragment::<R>(s)?
        };
        (self.navigate)(Navigation::Fragment { url, push });
        Ok(())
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

/// Follows a hyperlink to `href`, resolved against the page's URL, as `location.assign`
/// does but without an exception: a `href` that does not parse goes nowhere (HTML 4.6.4).
/// `referrer_policy` is the link's (see [`Navigation::Navigate`]).
pub fn follow<'s, R: Runtime>(s: &mut R::Scope<'s>, href: &str, referrer_policy: Option<String>) -> JsResult<()> {
    let global = s.global();
    let value = s.get(global, "location")?;
    let Some(location) = s.as_object(value).and_then(|object| s.unwrap::<Location>(object)) else {
        return Ok(());
    };
    let parsed = Url::parse(href, Some(location.url.borrow().href()));
    match parsed {
        Ok(url) => location.navigate::<R>(s, url, false, referrer_policy),
        Err(_) => Ok(()),
    }
}

/// Hands `navigation` to the host, as `location` does its own. Nothing happens in a realm
/// without `location`.
pub fn ask<'s, R: Runtime>(s: &mut R::Scope<'s>, navigation: Navigation) -> JsResult<()> {
    let global = s.global();
    let value = s.get(global, "location")?;
    if let Some(location) = s.as_object(value).and_then(|object| s.unwrap::<Location>(object)) {
        (location.navigate)(navigation);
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
