//! `innerText` and `outerText` (HTML 3.2.7): an element's text as it is rendered, and setting
//! its text with a line break for each newline.
//!
//! The scripts get no layout, so "rendered" is read from the markup: an element the user agent
//! style sheet does not display (`head`, `script`, `template`, ...), one with `hidden` or with
//! `display: none` in its `style` attribute shows nothing; the block elements break lines, `p`
//! with a blank line, cells are separated by tabs and rows by newlines. White space collapses
//! as in `white-space: normal`, except in `pre`, `textarea`, `listing` and `plaintext`. A style
//! sheet that changes `display` or `white-space` is not seen.

use gosub_js::{JsResult, Runtime};

use crate::window::shim;

/// Puts `innerText` and `outerText` on `HTMLElement`. After the interfaces and `document`.
pub(crate) fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    shim::<R>(s, INNER_TEXT, &[global.into()]).map(drop)
}

const INNER_TEXT: &str = r#"(function (window) {
    'use strict';
    const document = window.document;
    const HTMLElementProto = window.HTMLElement.prototype;
    const DOMException_ = window.DOMException;
    const call = Function.prototype.call.bind(Function.prototype.call);
    function getter(proto, name) {
        while (proto !== null) {
            const found = Object.getOwnPropertyDescriptor(proto, name);
            if (found !== undefined) { return found.get; }
            proto = Object.getPrototypeOf(proto);
        }
        throw new TypeError('no ' + name);
    }
    const nodeType = getter(HTMLElementProto, 'nodeType');
    const childNodes = getter(HTMLElementProto, 'childNodes');
    const parentNode = getter(HTMLElementProto, 'parentNode');
    const isConnected = getter(HTMLElementProto, 'isConnected');
    const localName = getter(HTMLElementProto, 'localName');
    const namespaceURI = getter(HTMLElementProto, 'namespaceURI');
    const textContent = getter(HTMLElementProto, 'textContent');
    const dataOf = getter(window.CharacterData.prototype, 'data');
    const setData = Object.getOwnPropertyDescriptor(window.CharacterData.prototype, 'data').set;
    const previousSibling = getter(HTMLElementProto, 'previousSibling');
    const nextSibling = getter(HTMLElementProto, 'nextSibling');
    const removeChild = window.Node.prototype.removeChild;
    const getAttribute = HTMLElementProto.getAttribute;
    const hasAttribute = HTMLElementProto.hasAttribute;
    const replaceChildren = HTMLElementProto.replaceChildren;
    const replaceWith = HTMLElementProto.replaceWith;
    const createTextNode = window.Document.prototype.createTextNode;
    const createElement = window.Document.prototype.createElement;
    const HTML = 'http://www.w3.org/1999/xhtml';

    // not displayed by the user agent style sheet (HTML 15.3.1), and `noscript`, as scripts run
    const NONE = new Set(['area', 'base', 'basefont', 'datalist', 'head', 'link', 'map', 'meta', 'noembed',
        'noframes', 'noscript', 'param', 'rp', 'script', 'style', 'template', 'title']);
    // `display: block` and its kin in the user agent style sheet (HTML 15.3)
    const BLOCK = new Set(['address', 'article', 'aside', 'blockquote', 'body', 'caption', 'center', 'dd',
        'details', 'dialog', 'dir', 'div', 'dl', 'dt', 'fieldset', 'figcaption', 'figure', 'footer', 'form',
        'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'header', 'hgroup', 'hr', 'html', 'legend', 'li', 'listing',
        'main', 'menu', 'nav', 'ol', 'optgroup', 'option', 'plaintext', 'pre', 'search', 'section',
        'summary', 'table', 'ul', 'xmp']);
    const PRE = new Set(['pre', 'textarea', 'listing', 'plaintext', 'xmp']);
    // replaced elements: what is in them is not rendered as text
    const REPLACED = new Set(['audio', 'canvas', 'embed', 'iframe', 'img', 'input', 'object', 'select',
        'textarea', 'video']);

    function html(node) { return call(namespaceURI, node) === HTML; }
    function hidden(element) {
        const name = call(localName, element);
        if (html(element) && NONE.has(name)) { return true; }
        if (call(hasAttribute, element, 'hidden')) { return true; }
        const style = call(getAttribute, element, 'style');
        return style !== null && /(^|;)\s*display\s*:\s*none\s*(!\s*important\s*)?(;|$)/i.test(style);
    }
    // whether `element` is rendered at all: it and its ancestors are shown, in the document
    function rendered(element) {
        if (!call(isConnected, element)) { return false; }
        for (let node = element; node !== null && call(nodeType, node) === 1; node = call(parentNode, node)) {
            if (hidden(node)) { return false; }
        }
        return true;
    }
    function elementChildren(node) {
        return Array.prototype.filter.call(call(childNodes, node), function (child) { return call(nodeType, child) === 1; });
    }

    // "rendered text collection steps": strings, {pre: string}, and numbers (required line
    // break counts)
    function collect(node, pre, items) {
        const type = call(nodeType, node);
        if (type === 3) {
            const data = call(dataOf, node);
            items.push(pre ? { pre: data } : data.replace(/[ \t\n\f\r]+/g, ' '));
            return;
        }
        if (type !== 1 || hidden(node)) { return; }
        const name = html(node) ? call(localName, node) : '';
        if (name === 'br') { items.push({ pre: '\n' }); return; }
        const inPre = pre || PRE.has(name);
        const block = BLOCK.has(name);
        if (name === 'p') { items.push(2); } else if (block) { items.push(1); }
        if (!REPLACED.has(name)) {
            Array.prototype.forEach.call(call(childNodes, node), function (child) { collect(child, inPre, items); });
        }
        if (name === 'p') { items.push(2); } else if (block) { items.push(1); }
        if (name === 'td' || name === 'th') {
            const cells = elementChildren(call(parentNode, node));
            if (cells[cells.length - 1] !== node) { items.push({ pre: '\t' }); }
        } else if (name === 'tr') {
            const table = tableOf(node);
            if (table !== null && lastRow(table) !== node) { items.push({ pre: '\n' }); }
        }
    }
    // the nearest table a row is in
    function tableOf(row) {
        for (let node = call(parentNode, row); node !== null; node = call(parentNode, node)) {
            if (call(nodeType, node) === 1 && html(node) && call(localName, node) === 'table') { return node; }
        }
        return null;
    }
    // the last row of `table`, not counting those of a table inside it
    function lastRow(table) {
        let last = null;
        const stack = elementChildren(table).reverse();
        while (stack.length > 0) {
            const node = stack.pop();
            const name = html(node) ? call(localName, node) : '';
            if (name === 'tr') { last = node; }
            if (name !== 'table') {
                const children = elementChildren(node);
                for (let i = children.length - 1; i >= 0; i--) { stack.push(children[i]); }
            }
        }
        return last;
    }
    function innerText(element) {
        if (!rendered(element)) { return call(textContent, element); }
        const items = [];
        Array.prototype.forEach.call(call(childNodes, element), function (child) {
            collect(child, PRE.has(call(localName, element)), items);
        });
        // white space: one space between words, none at the start or end of a line
        let out = '';
        let lineStart = true;
        let breaks = 0;
        let started = false;
        for (const item of items) {
            if (typeof item === 'number') {
                breaks = Math.max(breaks, item);
                out = out.replace(/ $/, '');
                lineStart = true;
                continue;
            }
            let text = typeof item === 'string' ? item : item.pre;
            if (typeof item === 'string') {
                if (lineStart || out.endsWith(' ')) { text = text.replace(/^ /, ''); }
                if (text === '') { continue; }
            } else if (text === '') {
                continue;
            }
            if (breaks > 0 && started) { out = out.replace(/ $/, '') + '\n'.repeat(breaks); }
            breaks = 0;
            if (typeof item !== 'string' && text === '\n') { out = out.replace(/ $/, ''); }
            out += text;
            started = true;
            lineStart = text.endsWith('\n');
        }
        return out.replace(/ $/, '');
    }

    // "rendered text fragment": a text node per line, with a `br` between
    function fragment(element, value) {
        value = value === null ? '' : String(value);
        const owner = element.ownerDocument || document;
        const nodes = [];
        const lines = value.split(/\r\n|\r|\n/);
        lines.forEach(function (line, i) {
            if (i > 0) { nodes.push(call(createElement, owner, 'br')); }
            if (line !== '') { nodes.push(call(createTextNode, owner, line)); }
        });
        return nodes;
    }

    function define(name, get, set) {
        Object.defineProperty(HTMLElementProto, name, { get: get, set: set, enumerable: true, configurable: true });
    }
    define('innerText', function () { return innerText(this); }, function (value) {
        call(replaceChildren, this, ...fragment(this, value));
    });
    define('outerText', function () { return innerText(this); }, function (value) {
        if (call(parentNode, this) === null) {
            throw new DOMException_('the element has no parent', 'NoModificationAllowedError');
        }
        const nodes = fragment(this, value);
        if (nodes.length === 0) { nodes.push(call(createTextNode, this.ownerDocument || document, '')); }
        call(replaceWith, this, ...nodes);
        // the text at either end joins the text next to it
        const first = nodes[0];
        const before = call(previousSibling, first);
        let last = nodes[nodes.length - 1];
        if (before !== null && call(nodeType, before) === 3 && call(nodeType, first) === 3) {
            call(setData, before, call(dataOf, before) + call(dataOf, first));
            call(removeChild, call(parentNode, first), first);
            if (last === first) { last = before; }
        }
        const after = call(nextSibling, last);
        if (after !== null && call(nodeType, after) === 3 && call(nodeType, last) === 3) {
            call(setData, last, call(dataOf, last) + call(dataOf, after));
            call(removeChild, call(parentNode, after), after);
        }
    });
})"#;
