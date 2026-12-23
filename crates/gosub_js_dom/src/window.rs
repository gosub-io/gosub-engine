//! The members of `Window` (HTML 7.2.2) that say where the page is: `parent`, `top`,
//! `opener`, `frameElement`, `isSecureContext`, and `postMessage` and `open`.
//!
//! The page is the only document of its tab: no iframe shows a document, and no script
//! opens another window. So the window is its own parent and top, nothing opened it, and a
//! message a page posts can only be for itself.

use gosub_js::{ErrorKind, JsResult, PropertyFlags, Runtime, Scope, ScriptOrigin};
use gosub_js_api::url::Url;

use crate::realm;

/// A readonly attribute of the window, as a data property: not writable, configurable.
const READONLY: PropertyFlags = PropertyFlags {
    writable: false,
    enumerable: true,
    configurable: true,
};

/// Puts `parent`, `top`, `opener`, `frameElement`, `isSecureContext`, `crypto` and
/// `postMessage` on `global`, for the realm's document.
pub(crate) fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    // `top` is `[LegacyUnforgeable]`, `parent` and `opener` are `[Replaceable]`
    s.define(global, "top", global.into(), crate::UNFORGEABLE)?;
    s.define(global, "parent", global.into(), PropertyFlags::DEFAULT)?;
    let null = s.null();
    s.define(global, "opener", null, PropertyFlags::DEFAULT)?;
    s.define(global, "frameElement", null, READONLY)?;

    let url = document_url::<R>(s)?;
    let secure = is_secure(&url);
    let is_secure_context = s.boolean(secure);
    s.define(global, "isSecureContext", is_secure_context, READONLY)?;
    // here for the secure context: `crypto.subtle` and `randomUUID` are `[SecureContext]`
    gosub_js_api::crypto::install::<R>(s, secure)?;

    let origin = Url::parse(&url, None).map_or_else(|_| "null".to_owned(), |url| url.origin());
    let origin = s.string(&origin)?;
    let clone = s.evaluate(
        gosub_js_api::history::STRUCTURED_CLONE,
        &ScriptOrigin {
            url: "gosub:window".to_owned(),
            ..Default::default()
        },
    )?;
    let post_message = shim::<R>(s, POST_MESSAGE, &[global.into(), origin.into(), clone])?;
    s.define(global, "postMessage", post_message, PropertyFlags::DEFAULT)
}

/// Puts `open` on `global`; `location` is the window's, which it navigates.
pub(crate) fn install_open<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    let location = s.get(global, "location")?;
    let open = shim::<R>(s, OPEN, &[global.into(), location])?;
    s.define(global, "open", open, PropertyFlags::DEFAULT)
}

/// The URL of the realm's document, "about:blank" for one without.
fn document_url<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<String> {
    let url = realm::read::<R, _>(s, |doc| doc.url())?;
    Ok(url.unwrap_or_else(|| "about:blank".to_owned()))
}

/// Whether a document at `url` is a secure context (Secure Contexts 3.1): its URL is
/// potentially trustworthy (3.2): `about:blank` and `about:srcdoc`, `https`, `wss` and
/// `file`, and a loopback host, `localhost` included.
fn is_secure(url: &str) -> bool {
    if url == "about:blank" || url == "about:srcdoc" {
        return true;
    }
    let Ok(url) = Url::parse(url, None) else {
        return false;
    };
    if matches!(url.protocol(), "https:" | "wss:" | "file:") {
        return true;
    }
    // the URL parser gives a domain in lower case
    let host = url.hostname();
    host == "localhost"
        || host.ends_with(".localhost")
        || host == "[::1]"
        || host
            .strip_prefix("127.")
            .is_some_and(|rest| rest.split('.').count() == 3 && rest.split('.').all(|part| part.parse::<u8>().is_ok()))
}

/// `postMessage(message, targetOrigin)` and `postMessage(message, options)` (HTML 9.3.3):
/// fires a `message` event at the window in a task of its own, when the target origin is
/// `*`, `/` or the page's; a page with an opaque origin matches only `*` and `/`. One that is no
/// URL is a `SyntaxError`. The message is a structured clone made when it is posted, so what
/// cannot be cloned throws a `DataCloneError` then. The event is an `Event` with `data`,
/// `origin`, `source`, `lastEventId` and `ports`, not a `MessageEvent`.
const POST_MESSAGE: &str = "(function (window, origin, structuredClone) {
    const dispatch = window.dispatchEvent;
    const Event_ = Event;
    const DOMException_ = DOMException;
    const URL_ = typeof URL === 'function' ? URL : null;
    const later = typeof setTimeout === 'function'
        ? setTimeout
        : function (callback) { Promise.resolve().then(callback); };
    // the origin of `target`, null for one that is no URL
    function originOf(target) {
        if (URL_ === null) { return target === origin ? origin : null; }
        try {
            return new URL_(target).origin;
        } catch (e) {
            return null;
        }
    }
    return function postMessage(message, options) {
        if (arguments.length < 1) {
            throw new TypeError('postMessage: 1 argument required, but only 0 present');
        }
        let target = '/';
        if (options === undefined || options === null || typeof options === 'object'
            || typeof options === 'function') {
            if (options && options.targetOrigin !== undefined) { target = String(options.targetOrigin); }
        } else {
            target = String(options);
        }
        const to = target === '*' || target === '/' ? origin : originOf(target);
        if (to === null) {
            throw new DOMException_(\"postMessage: '\" + target + \"' is not a valid URL\", 'SyntaxError');
        }
        // cloned before the origin is compared, so what cannot be cloned throws for any target
        const data = structuredClone(message);
        // an opaque origin is the same as no other, though each serializes as 'null'
        if (target !== '*' && target !== '/' && (to !== origin || origin === 'null')) { return; }
        later(function () {
            const event = new Event_('message');
            Object.defineProperties(event, {
                data: { value: data, enumerable: true },
                origin: { value: origin, enumerable: true },
                lastEventId: { value: '', enumerable: true },
                source: { value: window, enumerable: true },
                ports: { value: Object.freeze([]), enumerable: true }
            });
            dispatch.call(window, event);
        }, 0);
    };
})";

/// `open(url, target)` (HTML 7.2.2.1): a target of `_self`, `_parent` or `_top` is this
/// window, which goes to `url` (nowhere for an empty one) and is returned. Any other target
/// asks for a new window, which a page does not get: null, as for a blocked popup.
const OPEN: &str = "(function (window, location) {
    return function open(url, target, features) {
        url = url === undefined ? '' : String(url);
        target = target === undefined || target === '' ? '_blank' : String(target).toLowerCase();
        if (target !== '_self' && target !== '_parent' && target !== '_top') { return null; }
        if (url !== '') { location.assign(url); }
        return window;
    };
})";

/// Evaluates `source`, a function, and calls it with `args`: what it gives.
pub(crate) fn shim<'s, R: Runtime>(
    s: &mut R::Scope<'s>,
    source: &str,
    args: &[R::Value<'s>],
) -> JsResult<R::Value<'s>> {
    let origin = ScriptOrigin {
        url: "gosub:window".to_owned(),
        ..Default::default()
    };
    let make = s.evaluate(source, &origin)?;
    let Some(make) = s.as_function(make) else {
        return Err(s.throw_error(ErrorKind::TypeError, "a window member could not be made"));
    };
    let undefined = s.undefined();
    s.call(make, undefined, args)
}

#[cfg(test)]
mod tests {
    use super::is_secure;

    #[test]
    fn secure_contexts_are_the_potentially_trustworthy_urls() {
        for url in [
            "https://example.org/",
            "wss://example.org/",
            "file:///tmp/a.html",
            "about:blank",
            "http://localhost:8080/",
            "http://app.localhost/",
            "http://127.0.0.1/",
            "http://127.1.2.3:3000/",
            "http://[::1]/",
        ] {
            assert!(is_secure(url), "{url}");
        }
        for url in [
            "http://example.org/",
            "http://localhost.example/",
            "http://127.0.0.1.example/",
            "http://128.0.0.1/",
            "data:text/html,a",
            "about:other",
        ] {
            assert!(!is_secure(url), "{url}");
        }
    }
}
