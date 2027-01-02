//! The properties that reflect an attribute and do nothing else (HTML 2.6.1), from one table,
//! and the interfaces of the elements that have only such properties here.
//!
//! What a property does besides, or needs the engine for, is written with its interface
//! instead: `input.value`, `img.src`, `a.href` and the like.

use gosub_js::{Args, JsResult, Runtime, Scope};
use gosub_js_macros::interface;

use crate::element::HTMLElement;
use crate::realm::read;
use crate::window::shim;

pub struct HTMLAreaElement;

// interface HTMLAreaElement : HTMLElement, with only href of HTMLHyperlinkElementUtils
#[interface(name = "HTMLAreaElement", extends = HTMLElement)]
impl HTMLAreaElement {}

pub struct HTMLBaseElement;

#[interface(name = "HTMLBaseElement", extends = HTMLElement)]
impl HTMLBaseElement {}

pub struct HTMLButtonElement;

// interface HTMLButtonElement : HTMLElement, without form, labels, the form* members and
// constraint validation
#[interface(name = "HTMLButtonElement", extends = HTMLElement)]
impl HTMLButtonElement {}

pub struct HTMLDetailsElement;

#[interface(name = "HTMLDetailsElement", extends = HTMLElement)]
impl HTMLDetailsElement {}

pub struct HTMLFieldSetElement;

// interface HTMLFieldSetElement : HTMLElement, without form, elements and constraint validation
#[interface(name = "HTMLFieldSetElement", extends = HTMLElement)]
impl HTMLFieldSetElement {}

pub struct HTMLLabelElement;

// interface HTMLLabelElement : HTMLElement, without form and control
#[interface(name = "HTMLLabelElement", extends = HTMLElement)]
impl HTMLLabelElement {}

pub struct HTMLLinkElement;

// interface HTMLLinkElement : HTMLElement, without relList, sizes, blocking and sheet
#[interface(name = "HTMLLinkElement", extends = HTMLElement)]
impl HTMLLinkElement {}

pub struct HTMLMetaElement;

#[interface(name = "HTMLMetaElement", extends = HTMLElement)]
impl HTMLMetaElement {}

pub struct HTMLOptGroupElement;

#[interface(name = "HTMLOptGroupElement", extends = HTMLElement)]
impl HTMLOptGroupElement {}

pub struct HTMLStyleElement;

// interface HTMLStyleElement : HTMLElement, without disabled, blocking and sheet
#[interface(name = "HTMLStyleElement", extends = HTMLElement)]
impl HTMLStyleElement {}

/// Puts the properties of [`REFLECT`] on the interfaces. After the interfaces and `document`.
pub(crate) fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    let resolve = s.new_function("resolve", 1, resolve::<R>)?;
    shim::<R>(s, REFLECT, &[global.into(), resolve.into()]).map(drop)
}

/// A URL resolved against the document's, or as it is when it does not parse.
fn resolve<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let url = s.to_string(args.get(0))?;
    let resolved = read::<R, _>(s, |doc| doc.resolve_url(&url))?;
    Ok(s.string(&resolved.unwrap_or(url))?.into())
}

const REFLECT: &str = r#"(function (window, resolve) {
    'use strict';
    const call = Function.prototype.call.bind(Function.prototype.call);
    const isPrototypeOf = Object.prototype.isPrototypeOf;
    const getAttribute = window.Element.prototype.getAttribute;
    const hasAttribute = window.Element.prototype.hasAttribute;
    const setAttribute = window.Element.prototype.setAttribute;
    const removeAttribute = window.Element.prototype.removeAttribute;
    const ownerDocument = Object.getOwnPropertyDescriptor(window.Node.prototype, 'ownerDocument').get;
    const parentNode = Object.getOwnPropertyDescriptor(window.Node.prototype, 'parentNode').get;
    const documentUrl = Object.getOwnPropertyDescriptor(window.Document.prototype, 'URL').get;
    const Select = window.HTMLSelectElement.prototype;
    const DOMException_ = window.DOMException;
    const TypeError_ = TypeError;
    const lower = String.prototype.toLowerCase;
    const exec = RegExp.prototype.exec;
    const MOST = 2147483647;

    // the kinds of reflection (HTML 2.6.1): each gives the getter from the attribute's name,
    // and a setter where it is not the plain one
    function setText(attr) {
        return function (element, value) { call(setAttribute, element, attr, `${value}`); };
    }
    function text(attr) {
        return { get: function (element) {
            const value = call(getAttribute, element, attr);
            return value === null ? '' : value;
        }, set: setText(attr) };
    }
    function flag(attr) {
        return { get: function (element) { return call(hasAttribute, element, attr); }, set: function (element, value) {
            if (value) { call(setAttribute, element, attr, ''); } else { call(removeAttribute, element, attr); }
        } };
    }
    function url(attr) {
        return { get: function (element) {
            const value = call(getAttribute, element, attr);
            return value === null ? '' : resolve(value);
        }, set: setText(attr) };
    }
    // `base.href`: without the attribute, the URL of the document (HTML 4.2.3)
    function baseUrl(attr) {
        return { get: function (element) {
            const value = call(getAttribute, element, attr);
            return resolve(value === null ? '' : value);
        }, set: setText(attr) };
    }
    // `form.action`: without a value, the document's URL (HTML 4.10.19.6)
    function actionUrl(attr) {
        return { get: function (element) {
            const value = call(getAttribute, element, attr);
            return value === null || value === '' ? call(documentUrl, call(ownerDocument, element)) : resolve(value);
        }, set: setText(attr) };
    }
    // limited to the keywords `known`, whatever their ASCII case; `missing` and `invalid` are
    // the defaults
    function oneOf(known, missing, invalid) {
        return function (attr) {
            return { get: function (element) {
                const value = call(getAttribute, element, attr);
                if (value === null) { return missing; }
                // `toLowerCase` makes a `k` of the Kelvin sign
                if (call(exec, /[^\x00-\x7f]/, value) !== null) { return invalid; }
                const keyword = call(lower, value);
                for (let i = 0; i < known.length; i++) { if (known[i] === keyword) { return keyword; } }
                return invalid;
            }, set: setText(attr) };
        };
    }
    // `crossOrigin` is null without the attribute, and setting null takes it away
    function crossOrigin(attr) {
        const read = oneOf(['anonymous', 'use-credentials'], null, 'anonymous')(attr);
        return { get: read.get, set: function (element, value) {
            if (value === null || value === undefined) { call(removeAttribute, element, attr); } else { read.set(element, value); }
        } };
    }
    // the number the attribute starts with, `missing` when there is none from `least` up
    function parse(element, attr, least, missing) {
        const value = call(getAttribute, element, attr);
        const found = value === null ? null : call(exec, /^[\t\n\f\r ]*([-+]?[0-9]+)/, value);
        if (found === null) { return missing; }
        const number = +found[1];
        return number >= least && number <= MOST ? number + 0 : missing;
    }
    function tooSmall(name) { throw new DOMException_(`${name} cannot be that small`, 'IndexSizeError'); }
    // `maxLength` and `minLength`: a negative one cannot be set, and -1 stands for none
    function length(attr) {
        return { get: function (element) { return parse(element, attr, 0, -1); }, set: function (element, value) {
            value = value | 0;
            if (value < 0) { tooSmall(attr); }
            call(setAttribute, element, attr, `${value}`);
        } };
    }
    // an unsigned number from `least` up; setting a lower one throws when `strict`, and else
    // sets `missing`, as one that is too large does
    function unsigned(least, missing, strict) {
        return function (attr) {
            return { get: function (element) { return parse(element, attr, least, missing); }, set: function (element, value) {
                value = value >>> 0;
                if (strict && value < least) { tooSmall(attr); }
                call(setAttribute, element, attr, `${value < least || value > MOST ? missing : value}`);
            } };
        };
    }

    const referrerPolicy = oneOf(['no-referrer', 'no-referrer-when-downgrade', 'same-origin', 'origin', 'strict-origin',
        'origin-when-cross-origin', 'strict-origin-when-cross-origin', 'unsafe-url'], '', '');
    const loading = oneOf(['lazy', 'eager'], 'eager', 'eager');
    const fetchPriority = oneOf(['high', 'low', 'auto'], 'auto', 'auto');
    // without a known type a button submits, unless it is for a command or a select (HTML 4.10.6)
    function buttonType(attr) {
        const read = oneOf(['submit', 'reset', 'button'], null, null)(attr);
        return { get: function (element) {
            const type = read.get(element);
            if (type !== null) { return type; }
            return call(hasAttribute, element, 'command') || call(hasAttribute, element, 'commandfor')
                || call(isPrototypeOf, Select, call(parentNode, element)) ? 'button' : 'submit';
        }, set: read.set };
    }
    const method = oneOf(['get', 'post', 'dialog'], 'get', 'get');
    const URLENCODED = 'application/x-www-form-urlencoded';
    const enctype = oneOf([URLENCODED, 'multipart/form-data', 'text/plain'], URLENCODED, URLENCODED);
    const destination = oneOf(['audio', 'audioworklet', 'document', 'embed', 'fetch', 'font', 'frame', 'iframe', 'image',
        'json', 'manifest', 'object', 'paintworklet', 'report', 'script', 'serviceworker', 'sharedworker', 'style',
        'text', 'track', 'video', 'webidentity', 'worker', 'xslt'], '', '');

    // per interface its properties, each with its kind, and the attribute where that is not
    // the property's name in lower case
    const TABLE = {
        Anchor: { target: text, download: text, rel: text, hreflang: text, type: text, referrerPolicy },
        Area: { href: url, alt: text, coords: text, shape: text, target: text, download: text, rel: text, referrerPolicy },
        Base: { href: baseUrl, target: text },
        Button: { disabled: flag, name: text, type: buttonType, value: text },
        Details: { name: text, open: flag },
        FieldSet: { disabled: flag, name: text },
        Form: { acceptCharset: [text, 'accept-charset'], action: actionUrl, autocomplete: oneOf(['on', 'off'], 'on', 'on'),
            enctype, encoding: [enctype, 'enctype'], method, name: text, noValidate: flag, target: text, rel: text },
        IFrame: { src: url, srcdoc: text, name: text, allow: text, allowFullscreen: flag, width: text, height: text,
            referrerPolicy, loading },
        Image: { srcset: text, sizes: text, crossOrigin, useMap: text, isMap: flag, referrerPolicy,
            decoding: oneOf(['sync', 'async', 'auto'], 'auto', 'auto'), loading, fetchPriority, name: text },
        Input: { accept: text, alt: text, max: text, maxLength: length, min: text, minLength: length,
            multiple: flag, name: text, pattern: text, placeholder: text, readOnly: flag, required: flag,
            size: unsigned(1, 20, true), src: url, step: text },
        Label: { htmlFor: [text, 'for'] },
        Link: { href: url, crossOrigin, rel: text, as: destination, media: text, integrity: text, hreflang: text,
            type: text, referrerPolicy, disabled: flag, fetchPriority },
        Meta: { name: text, httpEquiv: [text, 'http-equiv'], content: text, media: text },
        OptGroup: { disabled: flag, label: text },
        Option: { disabled: flag },
        Script: { noModule: flag, defer: flag, crossOrigin, referrerPolicy, integrity: text, fetchPriority, charset: text },
        Select: { disabled: flag, multiple: flag, name: text, required: flag, size: unsigned(0, 0, false) },
        Style: { media: text, type: text },
        TextArea: { cols: unsigned(1, 20, false), disabled: flag, maxLength: length, minLength: length,
            name: text, placeholder: text, readOnly: flag, required: flag, rows: unsigned(1, 2, false), wrap: text },
    };
    // `type` of the controls that have no such attribute
    const TYPES = {
        FieldSet: function () { return 'fieldset'; },
        Select: function (element) { return call(hasAttribute, element, 'multiple') ? 'select-multiple' : 'select-one'; },
        TextArea: function () { return 'textarea'; },
    };

    function define(proto, name, get, set) {
        function check(element) {
            if (!call(isPrototypeOf, proto, element)) { throw new TypeError_('Illegal invocation'); }
            return element;
        }
        const accessors = {
            get [name]() { return get(check(this)); },
            set [name](value) { set(check(this), value); },
        };
        const made = Object.getOwnPropertyDescriptor(accessors, name);
        Object.defineProperty(proto, name, {
            get: made.get, set: set === undefined ? undefined : made.set, enumerable: true, configurable: true,
        });
    }
    for (const name in TABLE) {
        const proto = window[`HTML${name}Element`].prototype;
        for (const property in TABLE[name]) {
            const entry = TABLE[name][property];
            const [kind, attr] = Array.isArray(entry) ? entry : [entry, property.toLowerCase()];
            const reflected = kind(attr);
            define(proto, property, reflected.get, reflected.set);
        }
        if (TYPES[name] !== undefined) { define(proto, 'type', TYPES[name]); }
    }
})"#;
