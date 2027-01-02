//! The requests a page's scripts make: `fetch` with `Headers`, `Request` and `Response` (Fetch
//! Standard 5) and `XMLHttpRequest` (XHR Standard), the parts pages use.
//!
//! The realm does not fetch. Each request goes to the host through [`Sender`], which answers
//! with an id; the host makes the request off the script thread and hands the reply to
//! [`deliver`] later, from a task of its own. A reply of `None` is a network error. A request
//! the host refuses at once gets id 0; the realm keeps it, and fails it when [`deliver`] is
//! called with id 0.
//!
//! Not done: `AbortController` (a `Request`'s `signal` is what it was given), a body other than
//! a string or `URLSearchParams`, a body as bytes (`arrayBuffer()`/`blob()`: the realm gets the
//! decoded text only), a synchronous `XMLHttpRequest`, the response's charset (bodies are read
//! as UTF-8), upload and progress events past the last one.

use gosub_js::{ErrorKind, JsResult, Root, Runtime, Scope, ScriptOrigin};
use gosub_js_macros::{namespace, Trace};

/// A request of the page's, its URL absolute.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// The response to a [`Request`], with any status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reply {
    /// After redirects.
    pub url: String,
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// Hands a request to the host and answers with the id its reply comes back under, or 0 when
/// the host refuses it at once. Called on the realm's thread, inside the script's call: it
/// must not block.
pub type Sender = Box<dyn Fn(Request) -> u64>;

/// What the realm hands requests to; not on the global.
#[derive(Trace)]
pub struct Net {
    #[trace(skip)]
    send: Sender,
}

#[namespace(name = "Net")]
impl Net {
    /// `headers` is flat: name, value, name, value.
    #[operation]
    fn send(&self, method: String, url: String, headers: Vec<String>, body: Option<String>) -> f64 {
        let headers = headers
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[name, value]| (name.clone(), value.clone()))
            .collect();
        // an id stays below 2^53, so it is exact as a number
        (self.send)(Request {
            method,
            url,
            headers,
            body,
        }) as f64
    }
}

/// `Headers`, `Request`, `Response`, `fetch` and `XMLHttpRequest`, over `net.send`. Evaluates
/// to the function the host calls with each reply.
const NET: &str = r#"(function (net) {
    'use strict';
    const waiting = new Map();
    // what the host refused at once, by ids of the realm's own (below 0), until it says so
    let refused = [];
    let lastRefused = 0;
    const STATE = Symbol('state');

    // the id `done` waits under
    function sent(id, done) {
        if (id === 0) {
            id = --lastRefused;
            refused.push(id);
        }
        waiting.set(id, done);
        return id;
    }

    function base() {
        try { return location.href; } catch (e) { return undefined; }
    }
    function headerName(name) {
        name = String(name);
        if (!/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(name)) {
            throw new TypeError("'" + name + "' is not a valid HTTP header name");
        }
        return name.toLowerCase();
    }
    function headerValue(value) {
        value = String(value).replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, '');
        if (/[\0\r\n]/.test(value)) {
            throw new TypeError("'" + value + "' is not a valid HTTP header value");
        }
        return value;
    }
    // Fetch 2.2.1, "normalize a method"
    function method(name) {
        name = String(name);
        if (!/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(name)) {
            throw new TypeError("'" + name + "' is not a valid HTTP method");
        }
        const upper = name.toUpperCase();
        if (upper === 'CONNECT' || upper === 'TRACE' || upper === 'TRACK') {
            throw new TypeError("'" + name + "' HTTP method is unsupported");
        }
        return ['DELETE', 'GET', 'HEAD', 'OPTIONS', 'POST', 'PUT'].indexOf(upper) >= 0 ? upper : name;
    }
    // the body as text, and the Content-Type it brings when the page set none
    function body(value) {
        if (value === undefined || value === null) { return [null, null]; }
        if (typeof URLSearchParams === 'function' && value instanceof URLSearchParams) {
            return [value.toString(), 'application/x-www-form-urlencoded;charset=UTF-8'];
        }
        if (typeof value === 'object' || typeof value === 'function') {
            throw new TypeError('a request body other than a string or URLSearchParams is not supported');
        }
        return [String(value), 'text/plain;charset=UTF-8'];
    }
    function rethrow(error) {
        setTimeout(function () { throw error; }, 0);
    }
    // the body of a Request or Response as text, once (Fetch 5.3, "consume body")
    function consume(state, kind, what) {
        if (state.used) {
            return Promise.reject(new TypeError("Failed to execute '" + what + "' on '" + kind + "': body stream already read"));
        }
        state.used = true;
        return Promise.resolve(state.body === null ? '' : state.body);
    }

    class Headers {
        constructor(init) {
            this[STATE] = [];
            if (init === undefined || init === null) { return; }
            if (typeof init !== 'object') {
                throw new TypeError("Failed to construct 'Headers': The provided value is not of type 'HeadersInit'");
            }
            if (typeof init[Symbol.iterator] === 'function') {
                for (const pair of init) {
                    const entry = Array.from(pair);
                    if (entry.length !== 2) {
                        throw new TypeError("Failed to construct 'Headers': Invalid value");
                    }
                    this.append(entry[0], entry[1]);
                }
            } else {
                for (const name of Object.keys(init)) { this.append(name, init[name]); }
            }
        }
        append(name, value) {
            this[STATE].push([headerName(name), headerValue(value)]);
        }
        delete(name) {
            name = headerName(name);
            this[STATE] = this[STATE].filter(function (entry) { return entry[0] !== name; });
        }
        get(name) {
            name = headerName(name);
            const values = this[STATE].filter(function (entry) { return entry[0] === name; })
                .map(function (entry) { return entry[1]; });
            return values.length === 0 ? null : values.join(', ');
        }
        has(name) {
            name = headerName(name);
            return this[STATE].some(function (entry) { return entry[0] === name; });
        }
        set(name, value) {
            name = headerName(name);
            value = headerValue(value);
            const at = this[STATE].findIndex(function (entry) { return entry[0] === name; });
            if (at < 0) {
                this[STATE].push([name, value]);
                return;
            }
            this[STATE][at] = [name, value];
            this[STATE] = this[STATE].filter(function (entry, index) { return index <= at || entry[0] !== name; });
        }
        // sorted by name, the values of one name combined (Fetch 5.1, iteration)
        entries() {
            const names = [];
            for (const entry of this[STATE]) {
                if (names.indexOf(entry[0]) < 0) { names.push(entry[0]); }
            }
            names.sort();
            const headers = this;
            return names.map(function (name) { return [name, headers.get(name)]; })[Symbol.iterator]();
        }
        keys() {
            return Array.from(this.entries(), function (entry) { return entry[0]; })[Symbol.iterator]();
        }
        values() {
            return Array.from(this.entries(), function (entry) { return entry[1]; })[Symbol.iterator]();
        }
        forEach(callback, thisArg) {
            for (const entry of Array.from(this.entries())) { callback.call(thisArg, entry[1], entry[0], this); }
        }
        [Symbol.iterator]() { return this.entries(); }
    }

    class Response {
        constructor(content, init) {
            init = init || {};
            const status = init.status === undefined ? 200 : Number(init.status);
            if (!(status >= 200 && status <= 599)) {
                throw new RangeError("Failed to construct 'Response': The status provided is outside the range [200, 599].");
            }
            this[STATE] = {
                status: status,
                statusText: init.statusText === undefined ? '' : String(init.statusText),
                headers: new Headers(init.headers),
                url: '',
                body: body(content)[0],
                used: false
            };
        }
        get status() { return this[STATE].status; }
        get ok() { return this[STATE].status >= 200 && this[STATE].status <= 299; }
        get statusText() { return this[STATE].statusText; }
        get headers() { return this[STATE].headers; }
        get url() { return this[STATE].url; }
        get redirected() { return false; }
        get type() { return this[STATE].url === '' ? 'default' : 'basic'; }
        get bodyUsed() { return this[STATE].used; }
        text() {
            return consume(this[STATE], 'Response', 'text');
        }
        json() {
            return consume(this[STATE], 'Response', 'json').then(JSON.parse);
        }
        clone() {
            if (this[STATE].used) {
                throw new TypeError("Failed to execute 'clone' on 'Response': Response body is already used");
            }
            const copy = Object.create(Response.prototype);
            copy[STATE] = Object.assign({}, this[STATE], { headers: new Headers(this[STATE].headers) });
            return copy;
        }
    }

    // Fetch 5.4: what `fetch` reads of it is the URL, method, headers and body; the rest is
    // kept as given
    class Request {
        constructor(input, init) {
            init = init || {};
            const from = input instanceof Request ? input[STATE] : null;
            // a null body in init keeps the input's (Fetch 5.4, the constructor)
            const replaced = init.body !== undefined && init.body !== null;
            const inherited = from !== null && from.body !== null && !replaced;
            if (inherited && from.used) {
                throw new TypeError("Failed to construct 'Request': Cannot construct a Request with a Request object that has already been used.");
            }
            const url = from === null ? new URL(String(input), base()).href : from.url;
            const verb = init.method !== undefined ? method(init.method) : (from === null ? 'GET' : from.method);
            if ((verb === 'GET' || verb === 'HEAD') && (replaced || inherited)) {
                throw new TypeError("Failed to construct 'Request': Request with GET/HEAD method cannot have body.");
            }
            const headers = new Headers(init.headers !== undefined ? init.headers : (from === null ? undefined : from.headers));
            let content = from === null ? null : from.body;
            if (replaced) {
                const sent = body(init.body);
                content = sent[0];
                if (sent[1] !== null && !headers.has('content-type')) { headers.set('content-type', sent[1]); }
            }
            // the body moves to the new request
            if (inherited) { from.used = true; }
            const given = function (name, otherwise) {
                if (init[name] !== undefined) { return init[name]; }
                return from === null ? otherwise : from[name];
            };
            this[STATE] = {
                url: url,
                method: verb,
                headers: headers,
                body: content,
                used: false,
                mode: String(given('mode', 'cors')),
                credentials: String(given('credentials', 'same-origin')),
                cache: String(given('cache', 'default')),
                redirect: String(given('redirect', 'follow')),
                referrer: String(given('referrer', 'about:client')),
                referrerPolicy: String(given('referrerPolicy', '')),
                integrity: String(given('integrity', '')),
                keepalive: Boolean(given('keepalive', false)),
                signal: given('signal', null)
            };
        }
        get url() { return this[STATE].url; }
        get method() { return this[STATE].method; }
        get headers() { return this[STATE].headers; }
        get mode() { return this[STATE].mode; }
        get credentials() { return this[STATE].credentials; }
        get cache() { return this[STATE].cache; }
        get redirect() { return this[STATE].redirect; }
        get referrer() { return this[STATE].referrer; }
        get referrerPolicy() { return this[STATE].referrerPolicy; }
        get integrity() { return this[STATE].integrity; }
        get keepalive() { return this[STATE].keepalive; }
        get signal() { return this[STATE].signal; }
        get destination() { return ''; }
        get bodyUsed() { return this[STATE].used; }
        text() {
            return consume(this[STATE], 'Request', 'text');
        }
        json() {
            return consume(this[STATE], 'Request', 'json').then(JSON.parse);
        }
        clone() {
            if (this[STATE].used) {
                throw new TypeError("Failed to execute 'clone' on 'Request': Request body is already used");
            }
            const copy = Object.create(Request.prototype);
            copy[STATE] = Object.assign({}, this[STATE], { headers: new Headers(this[STATE].headers) });
            return copy;
        }
    }

    function response(reply) {
        const made = Object.create(Response.prototype);
        made[STATE] = {
            status: reply.status,
            statusText: reply.statusText,
            headers: new Headers(reply.headers),
            url: reply.url,
            body: reply.body,
            used: false
        };
        return made;
    }

    // what goes to the host: [method, url, flat headers, body]
    function request(name, input, headers, content) {
        const url = new URL(input, base()).href;
        const verb = method(name);
        if ((verb === 'GET' || verb === 'HEAD') && content !== null && content !== undefined) {
            throw new TypeError('Request with GET/HEAD method cannot have body.');
        }
        const sent = body(content);
        if (sent[1] !== null && !headers.has('content-type')) { headers.set('content-type', sent[1]); }
        const flat = [];
        for (const entry of headers[STATE]) { flat.push(entry[0], entry[1]); }
        return [verb, url, flat, sent[0]];
    }

    function fetch(input, init) {
        return new Promise(function (resolve, reject) {
            init = init || {};
            let url = input;
            let name = 'GET';
            let headers = init.headers;
            let content = init.body;
            let source = null;
            if (input instanceof Request) {
                const state = input[STATE];
                url = state.url;
                name = state.method;
                if (headers === undefined) { headers = state.headers; }
                if ((content === undefined || content === null) && state.body !== null) {
                    if (state.used) {
                        throw new TypeError("Failed to execute 'fetch': Cannot construct a Request with a Request object that has already been used.");
                    }
                    content = state.body;
                    source = state;
                }
            } else if (input !== null && typeof input === 'object' && !(input instanceof URL) && 'url' in input) {
                url = input.url;
                name = input.method || name;
                if (headers === undefined) { headers = input.headers; }
            }
            if (init.method !== undefined) { name = init.method; }
            const made = request(name, String(url), new Headers(headers), content);
            if (source !== null) { source.used = true; }
            sent(net.send(made[0], made[1], made[2], made[3]), function (reply) {
                if (reply === null) {
                    reject(new TypeError('Failed to fetch'));
                } else {
                    resolve(response(reply));
                }
            });
        });
    }

    const UNSENT = 0, OPENED = 1, HEADERS_RECEIVED = 2, LOADING = 3, DONE = 4;

    function fire(xhr, type) {
        const event = {
            type: type, target: xhr, currentTarget: xhr, srcElement: xhr,
            lengthComputable: false, loaded: 0, total: 0,
            bubbles: false, cancelable: false, defaultPrevented: false, timeStamp: performance.now(),
            preventDefault: function () {}, stopPropagation: function () {}, stopImmediatePropagation: function () {}
        };
        const handler = xhr['on' + type];
        const listeners = (xhr[STATE].listeners[type] || []).slice();
        if (typeof handler === 'function') { listeners.unshift(handler); }
        for (const listener of listeners) {
            try {
                if (typeof listener === 'function') {
                    listener.call(xhr, event);
                } else if (listener && typeof listener.handleEvent === 'function') {
                    listener.handleEvent(event);
                }
            } catch (e) {
                rethrow(e);
            }
        }
    }

    function headerList(state) {
        return state.reply === null || state.readyState < HEADERS_RECEIVED ? null : new Headers(state.reply.headers);
    }

    class XMLHttpRequest {
        constructor() {
            this[STATE] = {
                readyState: UNSENT, method: 'GET', url: '', headers: new Headers(), sent: false,
                id: null, reply: null, error: false, responseType: '', listeners: {}
            };
            this.onreadystatechange = null;
            this.onloadstart = null;
            this.onprogress = null;
            this.onload = null;
            this.onerror = null;
            this.onabort = null;
            this.ontimeout = null;
            this.onloadend = null;
            this.timeout = 0;
            this.withCredentials = false;
            this.upload = { addEventListener: function () {}, removeEventListener: function () {} };
        }
        get readyState() { return this[STATE].readyState; }
        get status() {
            const state = this[STATE];
            return state.reply === null || state.readyState < HEADERS_RECEIVED ? 0 : state.reply.status;
        }
        get statusText() {
            const state = this[STATE];
            return state.reply === null || state.readyState < HEADERS_RECEIVED ? '' : state.reply.statusText;
        }
        get responseURL() { return this[STATE].reply === null ? '' : this[STATE].reply.url; }
        get responseType() { return this[STATE].responseType; }
        set responseType(type) {
            if (['', 'text', 'json', 'arraybuffer', 'blob', 'document'].indexOf(type) >= 0) {
                this[STATE].responseType = type;
            }
        }
        get responseText() {
            const state = this[STATE];
            if (state.responseType !== '' && state.responseType !== 'text') {
                throw new DOMException("Failed to read the 'responseText' property from 'XMLHttpRequest': The value is only accessible if the object's 'responseType' is '' or 'text'", 'InvalidStateError');
            }
            return state.reply === null || state.readyState < LOADING ? '' : state.reply.body;
        }
        get response() {
            const state = this[STATE];
            if (state.responseType === '' || state.responseType === 'text') { return this.responseText; }
            if (state.reply === null || state.readyState !== DONE || state.responseType !== 'json') { return null; }
            try { return JSON.parse(state.reply.body); } catch (e) { return null; }
        }
        open(name, url, async) {
            if (arguments.length > 2 && !async) {
                throw new DOMException('synchronous XMLHttpRequest is not supported', 'InvalidAccessError');
            }
            const verb = method(name);
            let href;
            try {
                href = new URL(String(url), base()).href;
            } catch (e) {
                throw new DOMException("Failed to execute 'open' on 'XMLHttpRequest': Invalid URL", 'SyntaxError');
            }
            const state = this[STATE];
            if (state.id !== null) { waiting.delete(state.id); }
            Object.assign(state, {
                method: verb, url: href, headers: new Headers(), sent: false, id: null, reply: null, error: false
            });
            if (state.readyState !== OPENED) {
                state.readyState = OPENED;
                fire(this, 'readystatechange');
            }
        }
        setRequestHeader(name, value) {
            const state = this[STATE];
            if (state.readyState !== OPENED || state.sent) {
                throw new DOMException("Failed to execute 'setRequestHeader' on 'XMLHttpRequest': The object's state must be OPENED.", 'InvalidStateError');
            }
            state.headers.append(name, value);
        }
        send(content) {
            const state = this[STATE];
            if (state.readyState !== OPENED || state.sent) {
                throw new DOMException("Failed to execute 'send' on 'XMLHttpRequest': The object's state must be OPENED.", 'InvalidStateError');
            }
            if (state.method === 'GET' || state.method === 'HEAD') { content = null; }
            const made = request(state.method, state.url, state.headers, content);
            state.sent = true;
            fire(this, 'loadstart');
            const xhr = this;
            state.id = sent(net.send(made[0], made[1], made[2], made[3]), function (reply) {
                state.id = null;
                state.sent = false;
                if (reply === null) {
                    state.error = true;
                    state.readyState = DONE;
                    fire(xhr, 'readystatechange');
                    fire(xhr, 'error');
                    fire(xhr, 'loadend');
                    return;
                }
                state.reply = reply;
                state.readyState = HEADERS_RECEIVED;
                fire(xhr, 'readystatechange');
                // a later open() starts over: what is left of this one's events is not fired
                if (state.reply !== reply) { return; }
                state.readyState = LOADING;
                fire(xhr, 'readystatechange');
                if (state.reply !== reply) { return; }
                fire(xhr, 'progress');
                if (state.reply !== reply) { return; }
                state.readyState = DONE;
                fire(xhr, 'readystatechange');
                if (state.reply !== reply) { return; }
                fire(xhr, 'load');
                fire(xhr, 'loadend');
            });
        }
        abort() {
            const state = this[STATE];
            if (state.id !== null) { waiting.delete(state.id); }
            const busy = state.sent;
            Object.assign(state, { sent: false, id: null, reply: null });
            if (busy) {
                state.readyState = DONE;
                fire(this, 'readystatechange');
                fire(this, 'abort');
                fire(this, 'loadend');
            }
            state.readyState = UNSENT;
        }
        getResponseHeader(name) {
            const headers = headerList(this[STATE]);
            return headers === null ? null : headers.get(name);
        }
        getAllResponseHeaders() {
            const headers = headerList(this[STATE]);
            if (headers === null) { return ''; }
            let all = '';
            for (const entry of headers) { all += entry[0] + ': ' + entry[1] + '\r\n'; }
            return all;
        }
        overrideMimeType() {}
        addEventListener(type, listener) {
            if (typeof listener !== 'function' && !(listener && typeof listener === 'object')) { return; }
            const listeners = this[STATE].listeners[type] || (this[STATE].listeners[type] = []);
            if (listeners.indexOf(listener) < 0) { listeners.push(listener); }
        }
        removeEventListener(type, listener) {
            const listeners = this[STATE].listeners[type] || [];
            const at = listeners.indexOf(listener);
            if (at >= 0) { listeners.splice(at, 1); }
        }
    }
    [['UNSENT', UNSENT], ['OPENED', OPENED], ['HEADERS_RECEIVED', HEADERS_RECEIVED], ['LOADING', LOADING], ['DONE', DONE]]
        .forEach(function (constant) {
            Object.defineProperty(XMLHttpRequest, constant[0], { value: constant[1], enumerable: true });
            Object.defineProperty(XMLHttpRequest.prototype, constant[0], { value: constant[1], enumerable: true });
        });

    [['Headers', Headers], ['Request', Request], ['Response', Response], ['fetch', fetch], ['XMLHttpRequest', XMLHttpRequest]]
        .forEach(function (made) {
            Object.defineProperty(globalThis, made[0], { value: made[1], writable: true, configurable: true });
        });

    return function deliver(id, reply) {
        if (id === 0) {
            const failed = refused;
            refused = [];
            for (const each of failed) { deliver(each, null); }
            return;
        }
        const done = waiting.get(id);
        if (done === undefined) { return; }
        waiting.delete(id);
        done(reply);
    };
})"#;

/// Puts `Headers`, `Request`, `Response`, `fetch` and `XMLHttpRequest` on the global, their
/// requests going to `send`. Gives the function [`deliver`] calls. Once per realm; relative URLs
/// resolve against `location`, so after it is installed.
pub fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, send: Sender) -> JsResult<Root<R>> {
    let origin = ScriptOrigin {
        url: "gosub:fetch".to_owned(),
        ..Default::default()
    };
    let define = s.evaluate(NET, &origin)?;
    let Some(define) = s.as_function(define) else {
        return Err(s.throw_error(ErrorKind::TypeError, "fetch could not be defined"));
    };
    let net = s.new_namespace::<Net>(Net { send })?;
    let undefined = s.undefined();
    let deliver = s.call(define, undefined, &[net.into()])?;
    if s.as_function(deliver).is_none() {
        return Err(s.throw_error(ErrorKind::TypeError, "fetch could not be defined"));
    }
    Ok(s.root(deliver))
}

/// Hands the reply to the request `id` to the realm, which settles its promise or fires its
/// events: `None` is a network error. An id the realm no longer waits for (an aborted
/// `XMLHttpRequest`) is let go. Id 0 fails every request refused at once until now. What a
/// listener throws is reported, not returned.
pub fn deliver<'s, R: Runtime>(s: &mut R::Scope<'s>, to: &Root<R>, id: u64, reply: Option<&Reply>) -> JsResult<()> {
    let Some(function) = s.rooted(to).and_then(|value| s.as_function(value)) else {
        return Ok(());
    };
    let reply = match reply {
        None => s.null(),
        Some(reply) => {
            let object = s.new_object()?;
            let url = s.string(&reply.url)?;
            s.set(object, "url", url.into())?;
            let status = s.number(f64::from(reply.status));
            s.set(object, "status", status)?;
            let status_text = s.string(&reply.status_text)?;
            s.set(object, "statusText", status_text.into())?;
            let mut pairs = Vec::with_capacity(reply.headers.len());
            for (name, value) in &reply.headers {
                let name = s.string(name)?;
                let value = s.string(value)?;
                let pair = s.new_array(&[name.into(), value.into()])?;
                pairs.push(pair.into());
            }
            let headers = s.new_array(&pairs)?;
            s.set(object, "headers", headers.into())?;
            let body = s.string(&reply.body)?;
            s.set(object, "body", body.into())?;
            object.into()
        }
    };
    // ids stay below 2^53
    let id = s.number(id as f64);
    let undefined = s.undefined();
    s.call(function, undefined, &[id, reply])?;
    Ok(())
}
