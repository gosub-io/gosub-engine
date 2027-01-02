//! `crypto` and the `Crypto` and `SubtleCrypto` interfaces for scripts (WebCrypto 10, 14),
//! over [`super::random_bytes`], [`super::random_uuid`] and [`super::digest`].
//!
//! `gosub_js` passes no byte arrays, so bytes cross as binary strings, one code unit per byte,
//! as for `TextEncoder`. A script makes the interfaces and turns the typed arrays and buffers a
//! page passes into such strings and back.

use gosub_js::{Args, DomString, ErrorKind, FromJs, JsResult, Runtime, Scope, ScriptOrigin};

use crate::dom_exception::{self, DomException, ErrorName};

/// Puts `crypto` and `Crypto` on the global; in a secure context also `crypto.subtle`,
/// `crypto.randomUUID` and `SubtleCrypto`, which are `[SecureContext]`.
pub fn install<'s, R: Runtime>(s: &mut R::Scope<'s>, secure: bool) -> JsResult<()> {
    let random = s.new_function("random", 1, random::<R>)?;
    let uuid = s.new_function("randomUUID", 0, random_uuid::<R>)?;
    let digest = s.new_function("digest", 2, digest::<R>)?;
    let global = s.global();
    let secure = s.boolean(secure);

    let origin = ScriptOrigin {
        url: "gosub:crypto".to_owned(),
        ..Default::default()
    };
    let define = s.evaluate(CRYPTO, &origin)?;
    let Some(define) = s.as_function(define) else {
        return Err(s.throw_error(ErrorKind::TypeError, "crypto could not be set up"));
    };
    let undefined = s.undefined();
    s.call(
        define,
        undefined,
        &[global.into(), secure, random.into(), uuid.into(), digest.into()],
    )?;
    Ok(())
}

/// `random(length)`: `length` random bytes as a binary string.
fn random<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let length = <u32 as FromJs<R>>::from_js(s, args.get(0))?;
    match super::random_bytes(length as usize) {
        Ok(bytes) => Ok(s.string(&binary(&bytes))?.into()),
        Err(e) => Err(throw::<R>(s, &e)),
    }
}

fn random_uuid<'s, R: Runtime>(s: &mut R::Scope<'s>, _args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    match super::random_uuid() {
        Ok(uuid) => Ok(s.string(&uuid)?.into()),
        Err(e) => Err(throw::<R>(s, &e)),
    }
}

/// `digest(name, data)`: the hash `name` names of `data`, a binary string, as one.
fn digest<'s, R: Runtime>(s: &mut R::Scope<'s>, args: &Args<'s, R>) -> JsResult<R::Value<'s>> {
    let name = <DomString as FromJs<R>>::from_js(s, args.get(0))?;
    let data = <DomString as FromJs<R>>::from_js(s, args.get(1))?;
    // each unit is a byte: the script made the string so
    let bytes: Vec<u8> = data.to_utf16().into_iter().map(|unit| unit as u8).collect();
    match super::digest(&name.to_string_lossy(), &bytes) {
        Ok(hash) => Ok(s.string(&binary(&hash))?.into()),
        Err(e) => Err(throw::<R>(s, &e)),
    }
}

/// `bytes` as a binary string: one code point per byte.
fn binary(bytes: &[u8]) -> String {
    bytes.iter().copied().map(char::from).collect()
}

fn throw<'s, R: Runtime>(s: &mut R::Scope<'s>, e: &DomException) -> gosub_js::Thrown {
    let name = ErrorName::from_name(e.name()).unwrap_or(ErrorName::OperationError);
    dom_exception::throw::<R>(s, name, e.message())
}

/// Makes `Crypto`, `SubtleCrypto` and the realm's one `crypto`, over the native `random`,
/// `uuid` and `digest`. The constructors and getters it uses are taken before any page script
/// runs; the methods it calls on them are not.
const CRYPTO: &str = "(function (global, secure, random, uuid, hash) {
    const DOMException_ = DOMException;
    const TypeError_ = TypeError;
    const Promise_ = Promise;
    const Uint8Array_ = Uint8Array;
    const fromCharCode = String.fromCharCode;
    const min = Math.min;
    const isView = ArrayBuffer.isView;
    const getter = (prototype, name) => Object.getOwnPropertyDescriptor(prototype, name).get;
    const typedArray = Object.getPrototypeOf(Uint8Array.prototype);
    // undefined for anything but a typed array, a subclass's instance included
    const typedName = getter(typedArray, Symbol.toStringTag);
    const typedBuffer = getter(typedArray, 'buffer');
    const typedOffset = getter(typedArray, 'byteOffset');
    const typedLength = getter(typedArray, 'byteLength');
    const viewBuffer = getter(DataView.prototype, 'buffer');
    const viewOffset = getter(DataView.prototype, 'byteOffset');
    const viewLength = getter(DataView.prototype, 'byteLength');
    const bufferLength = getter(ArrayBuffer.prototype, 'byteLength');
    const bufferDetached = getter(ArrayBuffer.prototype, 'detached');
    const MAX_BYTES = 65536;
    // the arrays getRandomValues fills (WebCrypto 10.1.1)
    const INTEGER = { __proto__: null, Int8Array: true, Uint8Array: true, Uint8ClampedArray: true,
        Int16Array: true, Uint16Array: true, Int32Array: true, Uint32Array: true,
        BigInt64Array: true, BigUint64Array: true };

    function isArrayBuffer(value) {
        try {
            bufferLength.call(value);
            return true;
        } catch (e) {
            return false;
        }
    }
    function isDetached(buffer) {
        try {
            return bufferDetached !== undefined && bufferDetached.call(buffer);
        } catch (e) {
            return false;
        }
    }
    // a copy of the bytes `data`, a buffer or a view, holds, as a binary string; none when
    // its buffer is detached
    function bytesOf(data) {
        let buffer = data;
        let offset = 0;
        let length = 0;
        if (typedName.call(data) !== undefined) {
            buffer = typedBuffer.call(data);
            offset = typedOffset.call(data);
            length = typedLength.call(data);
        } else if (isView(data)) {
            buffer = viewBuffer.call(data);
            if (isDetached(buffer)) { return ''; }
            offset = viewOffset.call(data);
            length = viewLength.call(data);
        } else {
            length = bufferLength.call(data);
        }
        if (length === 0 || isDetached(buffer)) { return ''; }
        let text = '';
        for (let i = 0; i < length; i += 8192) {
            text += fromCharCode.apply(null, new Uint8Array_(buffer, offset + i, min(8192, length - i)));
        }
        return text;
    }
    function bufferOf(text) {
        const bytes = new Uint8Array_(text.length);
        for (let i = 0; i < text.length; i++) { bytes[i] = text.charCodeAt(i); }
        return typedBuffer.call(bytes);
    }
    // the name of `algorithm`, a string or an object with a name (WebCrypto 18.4.4)
    function algorithmName(algorithm) {
        if ((typeof algorithm === 'object' && algorithm !== null) || typeof algorithm === 'function') {
            const name = algorithm.name;
            if (name === undefined) {
                throw new TypeError_('SubtleCrypto.digest: the algorithm has no name');
            }
            return `${name}`;
        }
        return `${algorithm}`;
    }

    function Crypto() { throw new TypeError_('Illegal constructor'); }
    function SubtleCrypto() { throw new TypeError_('Illegal constructor'); }
    const crypto = Object.create(Crypto.prototype);
    const subtle = Object.create(SubtleCrypto.prototype);
    const method = (value) => ({ value: value, writable: true, enumerable: true, configurable: true });

    function getRandomValues(array) {
        if (this !== crypto) { throw new TypeError_('Illegal invocation'); }
        if (arguments.length < 1) {
            throw new TypeError_('Crypto.getRandomValues: 1 argument required, but only 0 present');
        }
        if (!isView(array)) {
            throw new TypeError_('Crypto.getRandomValues: the argument is not an ArrayBufferView');
        }
        if (INTEGER[typedName.call(array)] !== true) {
            throw new DOMException_('Crypto.getRandomValues: the array is not an integer array',
                'TypeMismatchError');
        }
        const length = typedLength.call(array);
        if (length > MAX_BYTES) {
            throw new DOMException_('Crypto.getRandomValues: ' + length + ' bytes asked for, at most '
                + MAX_BYTES + ' allowed', 'QuotaExceededError');
        }
        const bytes = random(length);
        const target = new Uint8Array_(typedBuffer.call(array), typedOffset.call(array), length);
        for (let i = 0; i < length; i++) { target[i] = bytes.charCodeAt(i); }
        return array;
    }
    Object.defineProperty(Crypto.prototype, 'getRandomValues', method(getRandomValues));

    if (secure) {
        const randomUUID = function randomUUID() {
            if (this !== crypto) { throw new TypeError_('Illegal invocation'); }
            return uuid();
        };
        Object.defineProperty(Crypto.prototype, 'randomUUID', method(randomUUID));
        Object.defineProperty(Crypto.prototype, 'subtle', {
            get: function subtle_() {
                if (this !== crypto) { throw new TypeError_('Illegal invocation'); }
                return subtle;
            },
            enumerable: true, configurable: true });

        // every error, an argument's included, rejects the promise
        const digest = function digest(algorithm, data) {
            try {
                if (this !== subtle) { throw new TypeError_('Illegal invocation'); }
                if (arguments.length < 2) {
                    throw new TypeError_('SubtleCrypto.digest: 2 arguments required, but only '
                        + arguments.length + ' present');
                }
                if (!isView(data) && !isArrayBuffer(data)) {
                    throw new TypeError_('SubtleCrypto.digest: the data is not an ArrayBuffer or a view of one');
                }
                const name = algorithmName(algorithm);
                // the bytes are copied after the algorithm is read, which may change them
                return Promise_.resolve(bufferOf(hash(name, bytesOf(data))));
            } catch (e) {
                return Promise_.reject(e);
            }
        };
        Object.defineProperty(SubtleCrypto.prototype, 'digest', method(digest));
        Object.defineProperty(SubtleCrypto.prototype, Symbol.toStringTag,
            { value: 'SubtleCrypto', configurable: true });
        Object.defineProperty(global, 'SubtleCrypto', { value: SubtleCrypto, writable: true,
            enumerable: false, configurable: true });
    }

    Object.defineProperty(Crypto.prototype, Symbol.toStringTag, { value: 'Crypto', configurable: true });
    Object.defineProperty(global, 'Crypto', { value: Crypto, writable: true, enumerable: false,
        configurable: true });
    Object.defineProperty(global, 'crypto', { value: crypto, writable: true, enumerable: true,
        configurable: true });
})";
