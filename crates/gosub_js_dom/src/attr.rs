//! `Attr` and `NamedNodeMap` (DOM 4.9.1, 4.9.2): `element.attributes`, the attribute node
//! members of `Element` and `document.createAttribute`, with the namespaced attribute methods.
//!
//! Written in script over `getAttribute` and its siblings: an attribute is no node of the
//! document, so there is nothing for a native wrapper to hold. That costs two things, both
//! known: an `Attr` is not a `Node` (it has the node members a script reads, `nodeType` and
//! the like, but `attr instanceof Node` is false), and the store has no attribute namespaces,
//! so a namespaced attribute is kept under its qualified name and its namespace on the side.

use gosub_js::{JsResult, Runtime};

use crate::window::shim;

/// Puts the attribute members on the realm's interfaces. After the interfaces and `document`.
pub(crate) fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, global: R::Object<'s>) -> JsResult<()> {
    shim::<R>(s, ATTRIBUTES, &[global.into()]).map(drop)
}

const ATTRIBUTES: &str = r#"(function (window) {
    'use strict';
    const document = window.document;
    const ElementProto = window.Element.prototype;
    const DocumentProto = window.Document.prototype;
    const DOMException_ = window.DOMException;
    const call = Function.prototype.call.bind(Function.prototype.call);
    const getAttribute = ElementProto.getAttribute;
    const setAttribute = ElementProto.setAttribute;
    const removeAttribute = ElementProto.removeAttribute;
    const getAttributeNames = ElementProto.getAttributeNames;
    const namespaceOf = Object.getOwnPropertyDescriptor(ElementProto, 'namespaceURI').get;
    const values = Array.prototype.values;
    const HTML = 'http://www.w3.org/1999/xhtml';
    const XML = 'http://www.w3.org/XML/1998/namespace';
    const XMLNS = 'http://www.w3.org/2000/xmlns/';

    function define(proto, name, get, set) {
        Object.defineProperty(proto, name, { get: get, set: set, enumerable: true, configurable: true });
    }
    function method(proto, name, fn) {
        Object.defineProperty(proto, name, { value: fn, writable: true, enumerable: true, configurable: true });
    }
    function throwDom(name, message) { throw new DOMException_(message, name); }
    function illegal() { throw new TypeError('Illegal constructor'); }

    // the namespaces of the attributes a script gave one, by qualified name
    const namespaces = new WeakMap();
    // the namespaced attributes of foreign elements the parser makes are stored as "xlink href"
    const PARSED = { xlink: 'http://www.w3.org/1999/xlink', xml: XML, xmlns: XMLNS };
    function parsedPrefix(name) {
        const match = /^(xlink|xml|xmlns) [^ ]+$/.exec(name);
        return match === null ? null : match[1];
    }
    function namespaceFor(element, name) {
        const held = namespaces.get(element);
        if (held !== undefined && held.has(name)) { return held.get(name); }
        const prefix = parsedPrefix(name);
        return prefix === null ? null : PARSED[prefix];
    }
    // where the prefix of a stored name ends: a colon, or the parser's space
    function separator(name) { return name.search(/[: ]/); }
    // the qualified name of a stored name
    function qualified(name) { return parsedPrefix(name) === null ? name : name.replace(' ', ':'); }
    function setNamespace(element, name, namespace) {
        let held = namespaces.get(element);
        if (namespace === null) {
            if (held !== undefined) { held.delete(name); }
            return;
        }
        if (held === undefined) { held = new Map(); namespaces.set(element, held); }
        held.set(name, namespace);
    }

    function names(element) { return call(getAttributeNames, element); }
    function isHtml(element) { return call(namespaceOf, element) === HTML; }
    // the name `name` finds on `element` ("get an attribute by name"): lower case on an HTML
    // element
    function stored(element, name) {
        name = String(name);
        if (isHtml(element)) { name = name.toLowerCase(); }
        return names(element).indexOf(name) >= 0 ? name : null;
    }
    // the qualified name of the attribute in `namespace` with local name `local`
    function storedNS(element, namespace, local) {
        namespace = namespace === null || namespace === undefined || namespace === '' ? null : String(namespace);
        local = String(local);
        const all = names(element);
        for (let i = 0; i < all.length; i++) {
            const name = all[i];
            if (namespaceFor(element, name) !== namespace) { continue; }
            const colon = namespace === null ? -1 : separator(name);
            if ((colon < 0 ? name : name.slice(colon + 1)) === local) { return name; }
        }
        return null;
    }
    // "validate and extract" (DOM 1.5): [namespace, prefix, local name]
    function extract(namespace, qualifiedName) {
        namespace = namespace === null || namespace === undefined || namespace === '' ? null : String(namespace);
        qualifiedName = String(qualifiedName);
        if (!/^[^\s\0\/=>]+$/.test(qualifiedName) || qualifiedName.indexOf(':') !== qualifiedName.lastIndexOf(':')
            || qualifiedName[0] === ':' || qualifiedName[qualifiedName.length - 1] === ':') {
            throwDom('InvalidCharacterError', 'not a valid qualified name');
        }
        const colon = qualifiedName.indexOf(':');
        const prefix = colon < 0 ? null : qualifiedName.slice(0, colon);
        const local = colon < 0 ? qualifiedName : qualifiedName.slice(colon + 1);
        if ((prefix !== null && namespace === null)
            || (prefix === 'xml' && namespace !== XML)
            || ((qualifiedName === 'xmlns' || prefix === 'xmlns') !== (namespace === XMLNS))) {
            throwDom('NamespaceError', 'the prefix and the namespace do not agree');
        }
        return [namespace, prefix, local];
    }

    // Attr: an element's attribute of a name, or one with no element and a value of its own
    const attrs = new WeakMap();
    // the Attr of each attribute a script asked for, per element and name
    const nodes = new WeakMap();
    function Attr() { illegal(); }
    // an Attr whose attribute `removeAttribute` and the like took away has no element any
    // more; the value it had is not known then, so it is ""
    function attrData(attr) {
        const data = attrs.get(attr);
        if (data === undefined) { throw new TypeError('Illegal invocation'); }
        if (data.element !== null && names(data.element).indexOf(data.name) < 0) {
            data.namespace = namespaceFor(data.element, data.name);
            data.element = null;
        }
        return data;
    }
    // sets attribute `name` of `element` and gives the name it is stored under now: the
    // parser's "xlink href" is no name a script may set, so it moves to its qualified name,
    // which serializes the same, keeping its namespace and its Attr
    function write(element, name, value) {
        // converted first, as setAttribute would: one that throws leaves the attribute in place
        value = `${value}`;
        if (parsedPrefix(name) === null) {
            call(setAttribute, element, name, value);
            return name;
        }
        const moved = qualified(name);
        const namespace = namespaceFor(element, name);
        const held = nodes.get(element);
        const attr = held === undefined ? undefined : held.get(name);
        call(removeAttribute, element, name);
        call(setAttribute, element, moved, value);
        setNamespace(element, moved, namespace);
        if (attr !== undefined) {
            held.delete(name);
            held.set(moved, attr);
            attrs.get(attr).name = moved;
        }
        return moved;
    }
    function newAttr(element, name, namespace, value) {
        const attr = Object.create(Attr.prototype);
        attrs.set(attr, { element: element, name: name, namespace: namespace, value: value });
        return attr;
    }
    function attrFor(element, name) {
        let held = nodes.get(element);
        if (held === undefined) { held = new Map(); nodes.set(element, held); }
        let attr = held.get(name);
        if (attr === undefined || attrData(attr).element !== element) {
            attr = newAttr(element, name, null, '');
            held.set(name, attr);
        }
        return attr;
    }
    // `attr` leaves its element, keeping the value it had
    function detach(attr) {
        const data = attrData(attr);
        if (data.element === null) { return; }
        const value = call(getAttribute, data.element, data.name);
        data.namespace = namespaceFor(data.element, data.name);
        data.value = value === null ? data.value : value;
        const held = nodes.get(data.element);
        if (held !== undefined && held.get(data.name) === attr) { held.delete(data.name); }
        data.element = null;
    }
    function attrValue(attr) {
        const data = attrData(attr);
        if (data.element === null) { return data.value; }
        const value = call(getAttribute, data.element, data.name);
        return value === null ? '' : value;
    }
    function setAttrValue(attr, value) {
        const data = attrData(attr);
        value = String(value);
        if (data.element === null) { data.value = value; } else { write(data.element, data.name, value); }
    }
    function attrNamespace(data) {
        return data.element === null ? data.namespace : namespaceFor(data.element, data.name);
    }
    function split(data) {
        const colon = attrNamespace(data) === null ? -1 : separator(data.name);
        return colon < 0 ? [null, data.name] : [data.name.slice(0, colon), data.name.slice(colon + 1)];
    }
    const AttrProto = Attr.prototype;
    define(AttrProto, 'name', function () { return qualified(attrData(this).name); });
    define(AttrProto, 'nodeName', function () { return qualified(attrData(this).name); });
    define(AttrProto, 'localName', function () { return split(attrData(this))[1]; });
    define(AttrProto, 'prefix', function () { return split(attrData(this))[0]; });
    define(AttrProto, 'namespaceURI', function () { return attrNamespace(attrData(this)); });
    define(AttrProto, 'value', function () { return attrValue(this); }, function (v) { setAttrValue(this, v); });
    define(AttrProto, 'nodeValue', function () { return attrValue(this); },
        function (v) { setAttrValue(this, v === null ? '' : v); });
    define(AttrProto, 'textContent', function () { return attrValue(this); },
        function (v) { setAttrValue(this, v === null ? '' : v); });
    define(AttrProto, 'ownerElement', function () { return attrData(this).element; });
    define(AttrProto, 'ownerDocument', function () { attrData(this); return document; });
    define(AttrProto, 'specified', function () { attrData(this); return true; });
    define(AttrProto, 'nodeType', function () { attrData(this); return 2; });
    define(AttrProto, 'parentNode', function () { attrData(this); return null; });
    define(AttrProto, 'childNodes', function () { attrData(this); return []; });
    define(AttrProto, 'firstChild', function () { attrData(this); return null; });
    method(AttrProto, 'hasChildNodes', function hasChildNodes() { attrData(this); return false; });
    method(AttrProto, 'cloneNode', function cloneNode() {
        const data = attrData(this);
        return newAttr(null, data.name, attrNamespace(data), attrValue(this));
    });
    Object.defineProperty(AttrProto, Symbol.toStringTag, { value: 'Attr', configurable: true });

    // NamedNodeMap: live, indexed by position and by name
    const owners = new WeakMap();
    const maps = new WeakMap();
    function NamedNodeMap() { illegal(); }
    function owner(map) {
        const element = owners.get(map);
        if (element === undefined) { throw new TypeError('Illegal invocation'); }
        return element;
    }
    function isIndex(key) { return typeof key === 'string' && /^(0|[1-9][0-9]*)$/.test(key) && Number(key) < 4294967295; }
    function at(element, index) {
        const name = names(element)[index];
        return name === undefined ? null : attrFor(element, name);
    }
    // the names a map has as properties: not those with an upper-case letter on an HTML
    // element, which `getNamedItem` lower-cases and so never finds
    function propertyNames(element) {
        const all = names(element);
        if (!isHtml(element)) { return all; }
        return all.filter(function (name) { return name === name.toLowerCase(); });
    }
    function setNamed(element, attr) {
        const data = attrData(attr);
        if (data.element !== null && data.element !== element) {
            throwDom('InUseAttributeError', 'the attribute belongs to another element');
        }
        if (data.element === element) { return attr; }
        const namespace = data.namespace;
        const name = namespace === null ? stored(element, data.name) : storedNS(element, namespace, split(data)[1]);
        const old = name === null ? null : attrFor(element, name);
        if (old !== null) { detach(old); call(removeAttribute, element, name); }
        call(setAttribute, element, data.name, data.value);
        setNamespace(element, data.name, namespace);
        data.element = element;
        let held = nodes.get(element);
        if (held === undefined) { held = new Map(); nodes.set(element, held); }
        held.set(data.name, attr);
        return old;
    }
    function removeNamed(element, name) {
        if (name === null) { throwDom('NotFoundError', 'no such attribute'); }
        const attr = attrFor(element, name);
        detach(attr);
        call(removeAttribute, element, name);
        setNamespace(element, name, null);
        return attr;
    }
    const MapProto = NamedNodeMap.prototype;
    define(MapProto, 'length', function () { return names(owner(this)).length; });
    method(MapProto, 'item', function item(index) { return at(owner(this), Number(index) >>> 0); });
    method(MapProto, 'getNamedItem', function getNamedItem(name) {
        const element = owner(this);
        const found = stored(element, name);
        return found === null ? null : attrFor(element, found);
    });
    method(MapProto, 'getNamedItemNS', function getNamedItemNS(namespace, local) {
        const element = owner(this);
        const found = storedNS(element, namespace, local);
        return found === null ? null : attrFor(element, found);
    });
    method(MapProto, 'setNamedItem', function setNamedItem(attr) { return setNamed(owner(this), attr); });
    method(MapProto, 'setNamedItemNS', function setNamedItemNS(attr) { return setNamed(owner(this), attr); });
    method(MapProto, 'removeNamedItem', function removeNamedItem(name) {
        const element = owner(this);
        return removeNamed(element, stored(element, name));
    });
    method(MapProto, 'removeNamedItemNS', function removeNamedItemNS(namespace, local) {
        const element = owner(this);
        return removeNamed(element, storedNS(element, namespace, local));
    });
    Object.defineProperty(MapProto, Symbol.iterator, { value: values, writable: true, configurable: true });
    Object.defineProperty(MapProto, Symbol.toStringTag, { value: 'NamedNodeMap', configurable: true });

    const handler = {
        get: function (target, key, receiver) {
            const element = owners.get(receiver);
            if (element !== undefined && isIndex(key)) {
                const attr = at(element, Number(key));
                return attr === null ? undefined : attr;
            }
            if (element !== undefined && typeof key === 'string' && !(key in target)
                && propertyNames(element).indexOf(key) >= 0) {
                return attrFor(element, key);
            }
            return Reflect.get(target, key, receiver);
        },
        has: function (target, key) {
            const element = owners.get(maps.get(target));
            if (isIndex(key)) { return Number(key) < names(element).length; }
            if (typeof key === 'string' && propertyNames(element).indexOf(key) >= 0) { return true; }
            return Reflect.has(target, key);
        },
        ownKeys: function (target) {
            const element = owners.get(maps.get(target));
            const keys = [];
            const count = names(element).length;
            for (let i = 0; i < count; i++) { keys.push(String(i)); }
            propertyNames(element).forEach(function (name) {
                if (keys.indexOf(name) < 0) { keys.push(name); }
            });
            return keys.concat(Reflect.ownKeys(target).filter(function (key) { return keys.indexOf(key) < 0; }));
        },
        getOwnPropertyDescriptor: function (target, key) {
            const element = owners.get(maps.get(target));
            if (isIndex(key)) {
                const attr = at(element, Number(key));
                return attr === null ? undefined : { value: attr, writable: false, enumerable: true, configurable: true };
            }
            if (typeof key === 'string' && !(key in target) && propertyNames(element).indexOf(key) >= 0) {
                return { value: attrFor(element, key), writable: false, enumerable: false, configurable: true };
            }
            return Reflect.getOwnPropertyDescriptor(target, key);
        },
        set: function (target, key, value, receiver) {
            if (isIndex(key)) { return false; }
            return Reflect.set(target, key, value, receiver === maps.get(target) ? target : receiver);
        },
        defineProperty: function (target, key, descriptor) {
            if (isIndex(key)) { return false; }
            return Reflect.defineProperty(target, key, descriptor);
        },
        deleteProperty: function (target, key) {
            const element = owners.get(maps.get(target));
            if (isIndex(key)) { return Number(key) >= names(element).length; }
            return Reflect.deleteProperty(target, key);
        },
    };

    // the Element members
    define(ElementProto, 'attributes', function () {
        names(this);
        let map = maps.get(this);
        if (map === undefined) {
            const target = Object.create(MapProto);
            map = new Proxy(target, handler);
            owners.set(map, this);
            maps.set(this, map);
            maps.set(target, map);
        }
        return map;
    });
    method(ElementProto, 'getAttributeNode', function getAttributeNode(name) {
        const found = stored(this, name);
        return found === null ? null : attrFor(this, found);
    });
    method(ElementProto, 'getAttributeNodeNS', function getAttributeNodeNS(namespace, local) {
        const found = storedNS(this, namespace, local);
        return found === null ? null : attrFor(this, found);
    });
    method(ElementProto, 'setAttributeNode', function setAttributeNode(attr) { names(this); return setNamed(this, attr); });
    method(ElementProto, 'setAttributeNodeNS', function setAttributeNodeNS(attr) { names(this); return setNamed(this, attr); });
    method(ElementProto, 'removeAttributeNode', function removeAttributeNode(attr) {
        const data = attrData(attr);
        if (data.element !== this) { throwDom('NotFoundError', 'the attribute is not one of this element'); }
        return removeNamed(this, data.name);
    });
    method(ElementProto, 'getAttributeNS', function getAttributeNS(namespace, local) {
        const found = storedNS(this, namespace, local);
        return found === null ? null : call(getAttribute, this, found);
    });
    method(ElementProto, 'hasAttributeNS', function hasAttributeNS(namespace, local) {
        return storedNS(this, namespace, local) !== null;
    });
    method(ElementProto, 'setAttributeNS', function setAttributeNS(namespace, qualifiedName, value) {
        names(this);
        const parts = extract(namespace, qualifiedName);
        const found = storedNS(this, parts[0], parts[2]);
        const name = found === null ? String(qualifiedName) : found;
        setNamespace(this, write(this, name, value), parts[0]);
    });
    method(ElementProto, 'removeAttributeNS', function removeAttributeNS(namespace, local) {
        const found = storedNS(this, namespace, local);
        if (found === null) { return; }
        const held = nodes.get(this);
        if (held !== undefined && held.has(found)) { detach(held.get(found)); }
        call(removeAttribute, this, found);
        setNamespace(this, found, null);
    });

    // the Document members
    method(DocumentProto, 'createAttribute', function createAttribute(localName) {
        localName = String(localName);
        if (!/^[^\s\0\/=>]+$/.test(localName)) { throwDom('InvalidCharacterError', 'not a valid attribute name'); }
        return newAttr(null, localName.toLowerCase(), null, '');
    });
    method(DocumentProto, 'createAttributeNS', function createAttributeNS(namespace, qualifiedName) {
        const parts = extract(namespace, qualifiedName);
        return newAttr(null, String(qualifiedName), parts[0], '');
    });

    for (const [name, value] of [['Attr', Attr], ['NamedNodeMap', NamedNodeMap]]) {
        Object.defineProperty(value.prototype, 'constructor', { value: value, writable: true, configurable: true });
        Object.defineProperty(window, name, { value: value, writable: true, configurable: true });
    }
})"#;
