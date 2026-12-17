//! `TextEncoder` and `TextDecoder` for scripts (Encoding Standard 7), bound with
//! `gosub_js_macros`.
//!
//! `gosub_js` passes no byte arrays, so bytes cross as binary strings, one code unit per byte:
//! the native `encode` gives one and the native `decode` takes one. A script wraps both,
//! turning a `Uint8Array`, another view or an `ArrayBuffer` into such a string and back. No
//! `encodeInto`: a page that looks for it uses `encode`.

use std::cell::RefCell;

use gosub_js::{DomString, ErrorKind, FromJs, JsResult, PropertyFlags, Runtime, Scope, ScriptOrigin};
use gosub_js_macros::{interface, Trace};

use super::{EncodingError, TextDecoder as Decoder, TextEncoder as Encoder};

/// How WebIDL defines an interface object on the global.
const INTERFACE: PropertyFlags = PropertyFlags {
    writable: true,
    enumerable: false,
    configurable: true,
};

/// What a `TextEncoder` carries: nothing, it only encodes UTF-8.
#[derive(Trace)]
pub struct TextEncoderData;

pub struct TextEncoder;

// [Exposed=*] interface TextEncoder, without encodeInto
#[interface(name = "TextEncoder", data = TextEncoderData)]
impl TextEncoder {
    #[constructor]
    fn constructor() -> TextEncoderData {
        TextEncoderData
    }

    #[attribute(readonly)]
    fn encoding(_this: &TextEncoderData) -> String {
        Encoder::new().encoding().to_owned()
    }

    /// The UTF-8 of `input`, a lone surrogate as U+FFFD, as a binary string; the script's
    /// `encode` makes a `Uint8Array` of it.
    #[operation]
    fn encode(_this: &TextEncoderData, #[optional] input: Option<DomString>) -> String {
        let input = input.unwrap_or_default();
        binary(&Encoder::new().encode(&input.to_string_lossy()))
    }
}

/// What a `TextDecoder` carries: its decoder, which keeps what a streaming call left over.
#[derive(Trace)]
pub struct TextDecoderData {
    #[trace(skip)]
    decoder: RefCell<Decoder>,
}

pub struct TextDecoder;

// [Exposed=*] interface TextDecoder
#[interface(name = "TextDecoder", data = TextDecoderData)]
impl TextDecoder {
    /// A decoder for the encoding `label` names, UTF-8 without one. `options` says `fatal`
    /// and `ignoreBOM`. An unknown label is a `RangeError`.
    #[constructor]
    fn constructor<'s, R: Runtime>(
        s: &mut R::Scope<'s>,
        #[optional] label: Option<DomString>,
        #[optional] options: Option<R::Value<'s>>,
    ) -> JsResult<TextDecoderData> {
        let label = label.map_or_else(|| "utf-8".to_owned(), |label| label.to_string_lossy().into_owned());
        let (fatal, ignore_bom) = match options.and_then(|options| s.as_object(options)) {
            Some(options) => {
                let fatal = s.get(options, "fatal")?;
                let ignore_bom = s.get(options, "ignoreBOM")?;
                (
                    <bool as FromJs<R>>::from_js(s, fatal)?,
                    <bool as FromJs<R>>::from_js(s, ignore_bom)?,
                )
            }
            None => (false, false),
        };
        match Decoder::new(&label, fatal, ignore_bom) {
            Ok(decoder) => Ok(TextDecoderData {
                decoder: RefCell::new(decoder),
            }),
            Err(_) => Err(s.throw_error(
                ErrorKind::RangeError,
                &format!("TextDecoder: '{label}' is not a valid encoding label"),
            )),
        }
    }

    #[attribute(readonly)]
    fn encoding(this: &TextDecoderData) -> String {
        this.decoder.borrow().encoding()
    }

    #[attribute(readonly)]
    fn fatal(this: &TextDecoderData) -> bool {
        this.decoder.borrow().fatal()
    }

    #[attribute(readonly, name = "ignoreBOM")]
    fn ignore_bom(this: &TextDecoderData) -> bool {
        this.decoder.borrow().ignore_bom()
    }

    /// Decodes `input`, a binary string the script's `decode` made of the bytes; with
    /// `stream`, an unfinished sequence at its end waits for the next call. A fatal decoder
    /// throws a `TypeError` on a malformed sequence.
    #[operation]
    fn decode<'s, R: Runtime>(
        this: &TextDecoderData,
        s: &mut R::Scope<'s>,
        input: DomString,
        stream: bool,
    ) -> JsResult<String> {
        // each unit is a byte: the script made the string so
        let bytes: Vec<u8> = input.to_utf16().into_iter().map(|unit| unit as u8).collect();
        let decoded = this.decoder.borrow_mut().decode(&bytes, stream);
        match decoded {
            Ok(text) => Ok(text),
            Err(EncodingError::Malformed) => Err(s.throw_error(
                ErrorKind::TypeError,
                "TextDecoder.decode: the data is not valid in the encoding",
            )),
            Err(EncodingError::UnknownLabel(label)) => Err(s.throw_error(
                ErrorKind::RangeError,
                &format!("TextDecoder: '{label}' is not a valid encoding label"),
            )),
        }
    }
}

/// `bytes` as a binary string: one code point per byte.
fn binary(bytes: &[u8]) -> String {
    bytes.iter().copied().map(char::from).collect()
}

/// Puts `TextEncoder` and `TextDecoder` on the global.
pub fn install<'s, R: Runtime>(s: &mut R::Scope<'s>) -> JsResult<()> {
    let global = s.global();
    let encoder = s.constructor::<TextEncoder>()?;
    s.define(global, "TextEncoder", encoder.into(), INTERFACE)?;
    let decoder = s.constructor::<TextDecoder>()?;
    s.define(global, "TextDecoder", decoder.into(), INTERFACE)?;

    // the bytes go in and come out as binary strings; the members a page calls take and give
    // arrays
    const BYTES: &str = "(function (encoder, decoder) {
        const encode = encoder.prototype.encode;
        const decode = decoder.prototype.decode;
        Object.defineProperty(encoder.prototype, 'encode', {
            value: function encode_(input) {
                const text = encode.call(this, input === undefined ? '' : input);
                const bytes = new Uint8Array(text.length);
                for (let i = 0; i < text.length; i++) { bytes[i] = text.charCodeAt(i); }
                return bytes;
            },
            writable: true, enumerable: true, configurable: true });
        Object.defineProperty(encoder.prototype.encode, 'name', { value: 'encode' });
        Object.defineProperty(decoder.prototype, 'decode', {
            value: function decode_(input, options) {
                let bytes;
                if (input === undefined) {
                    bytes = new Uint8Array(0);
                } else if (ArrayBuffer.isView(input)) {
                    bytes = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
                } else if (input instanceof ArrayBuffer
                    || (typeof SharedArrayBuffer === 'function' && input instanceof SharedArrayBuffer)) {
                    bytes = new Uint8Array(input);
                } else {
                    throw new TypeError('TextDecoder.decode: the input is not an ArrayBuffer or a view of one');
                }
                let text = '';
                for (let i = 0; i < bytes.length; i += 8192) {
                    text += String.fromCharCode.apply(null, bytes.subarray(i, i + 8192));
                }
                const stream = options !== undefined && options !== null && Boolean(options.stream);
                return decode.call(this, text, stream);
            },
            writable: true, enumerable: true, configurable: true });
        Object.defineProperty(decoder.prototype.decode, 'name', { value: 'decode' });
    })";
    let origin = ScriptOrigin {
        url: "gosub:text-encoding".to_owned(),
        ..Default::default()
    };
    let define = s.evaluate(BYTES, &origin)?;
    let Some(define) = s.as_function(define) else {
        return Err(s.throw_error(ErrorKind::TypeError, "TextEncoder could not be set up"));
    };
    let undefined = s.undefined();
    s.call(define, undefined, &[encoder.into(), decoder.into()])?;
    Ok(())
}
