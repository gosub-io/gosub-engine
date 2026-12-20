//! `crypto` on V8, driven from scripts.

// panics are how a test helper fails
#![allow(clippy::panic)]

use gosub_js::{Caught, ProcessOptions, Realm, RealmOptions, Runtime, Scope, ScriptOrigin};
use gosub_js_api::{crypto, dom_exception};
use gosub_js_v8::V8;

fn realm() -> <V8 as Runtime>::Realm {
    V8::init(&ProcessOptions {
        jitless: true,
        single_threaded: true,
        flags: Vec::new(),
    });
    match <V8 as Runtime>::Realm::new(&RealmOptions::default()) {
        Ok(realm) => realm,
        Err(err) => panic!("no realm: {err}"),
    }
}

fn origin() -> ScriptOrigin {
    ScriptOrigin {
        url: "test.js".to_owned(),
        ..Default::default()
    }
}

/// Each script is true on a realm with `crypto` for a secure context or not; the promise
/// jobs run after each.
fn check(secure: bool, scripts: &[&str]) {
    realm().enter(|s| {
        let installed = s.try_catch(|s| {
            dom_exception::install::<V8>(s)?;
            crypto::install::<V8>(s, secure)
        });
        if installed.is_err() {
            panic!("install failed");
        }
        for script in scripts {
            match s.try_catch(|s| s.evaluate(script, &origin())) {
                Ok(value) => assert!(s.to_boolean(value), "{script}"),
                Err(Caught::Exception { message, .. }) => panic!("{script}: {message}"),
                Err(Caught::Terminated(ended)) => panic!("{script}: {ended}"),
            }
            if let Err(ended) = s.run_jobs() {
                panic!("{script}: {ended}");
            }
        }
    });
}

/// `name` of what `call` throws, as a script expression: `'none'` when it does not.
fn thrown(call: &str) -> String {
    format!("(() => {{ try {{ {call}; return 'none'; }} catch (e) {{ return e.name; }} }})()")
}

#[test]
fn get_random_values_fills_an_integer_array_and_returns_it() {
    check(
        false,
        &[
            "const a = new Uint8Array(64); crypto.getRandomValues(a) === a",
            "a.some(b => b !== 0)",
            "const b = new Uint32Array(new ArrayBuffer(24), 8, 2); crypto.getRandomValues(b) === b",
            "new Uint32Array(b.buffer, 0, 2).every(v => v === 0)",
            "class Ids extends BigUint64Array {}; crypto.getRandomValues(new Ids(4)).length === 4",
            "crypto.getRandomValues(new Int16Array(0)).length === 0",
            "crypto.getRandomValues(new Uint8Array(65536)).length === 65536",
        ],
    );
}

#[test]
fn get_random_values_refuses_other_views_and_more_than_64_kib() {
    let cases = [
        ("crypto.getRandomValues(new Float32Array(4))", "TypeMismatchError"),
        ("crypto.getRandomValues(new Float64Array(16385))", "TypeMismatchError"),
        (
            "crypto.getRandomValues(new DataView(new ArrayBuffer(4)))",
            "TypeMismatchError",
        ),
        ("crypto.getRandomValues(new Uint8Array(65537))", "QuotaExceededError"),
        ("crypto.getRandomValues(new Int32Array(16385))", "QuotaExceededError"),
        ("crypto.getRandomValues()", "TypeError"),
        ("crypto.getRandomValues(new ArrayBuffer(4))", "TypeError"),
        ("crypto.getRandomValues.call({}, new Uint8Array(4))", "TypeError"),
        ("new Crypto()", "TypeError"),
    ];
    let scripts: Vec<String> = cases
        .iter()
        .map(|(call, name)| format!("{} === '{name}'", thrown(call)))
        .collect();
    let scripts: Vec<&str> = scripts.iter().map(String::as_str).collect();
    check(false, &scripts);
    check(
        false,
        &["try { crypto.getRandomValues(new Uint8Array(65537)) } catch (e) { e instanceof DOMException && e.code === 22 }"],
    );
}

#[test]
fn random_uuid_is_a_version_4_uuid() {
    check(
        true,
        &[
            "const re = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/; \
             re.test(crypto.randomUUID())",
            "crypto.randomUUID() !== crypto.randomUUID()",
        ],
    );
}

#[test]
fn subtle_and_random_uuid_are_only_in_a_secure_context() {
    check(
        true,
        &[
            "crypto.subtle instanceof SubtleCrypto && crypto.subtle === crypto.subtle",
            "typeof crypto.randomUUID === 'function' && 'subtle' in Crypto.prototype",
            "crypto instanceof Crypto && String(crypto) === '[object Crypto]'",
        ],
    );
    check(
        false,
        &[
            "crypto.subtle === undefined && crypto.randomUUID === undefined",
            "typeof SubtleCrypto === 'undefined' && !('subtle' in crypto)",
            "typeof crypto.getRandomValues === 'function'",
        ],
    );
}

/// Script that sets `seen` to the hex of the digest of `data` with `algorithm`, or to the name
/// of the error it rejected with.
fn digest(algorithm: &str, data: &str) -> String {
    format!(
        "globalThis.seen = 'pending'; crypto.subtle.digest({algorithm}, {data}).then(\
            d => {{ seen = d instanceof ArrayBuffer && [...new Uint8Array(d)].map(b => b.toString(16).padStart(2, '0')).join(''); }},\
            e => {{ seen = e.name; }}) instanceof Promise"
    )
}

#[test]
fn digest_gives_the_hash_of_a_buffer_or_view() {
    let abc = "new TextEncoder_().encode('abc')";
    let sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let cases = [
        (digest("'SHA-256'", abc), sha256.to_owned()),
        (digest("{ name: 'sha-256' }", abc), sha256.to_owned()),
        (digest("'SHA-256'", &format!("{abc}.buffer")), sha256.to_owned()),
        (
            digest(
                "'SHA-256'",
                "new DataView(new Uint8Array([0, 97, 98, 99, 0]).buffer, 1, 3)",
            ),
            sha256.to_owned(),
        ),
        (
            digest("'Sha-1'", abc),
            "a9993e364706816aba3e25717850c26c9cd0d89d".to_owned(),
        ),
        (
            digest("'SHA-384'", "new Uint8Array(0)"),
            "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da\
             274edebfe76f65fbd51ad2f14898b95b"
                .to_owned(),
        ),
        (
            digest("'SHA-512'", abc),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
             2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
                .to_owned(),
        ),
    ];
    // TextEncoder is installed by another module; the test makes its own bytes
    let encoder = "globalThis.TextEncoder_ = class { encode(t) { return new Uint8Array([...t].map(c => c.charCodeAt(0))); } }; true";
    for (script, expected) in &cases {
        check(true, &[encoder, script, &format!("seen === '{expected}'")]);
    }
}

#[test]
fn digest_rejects_bad_arguments() {
    let cases = [
        (digest("'AES-GCM'", "new Uint8Array(1)"), "NotSupportedError"),
        (digest("'SHA-224'", "new Uint8Array(1)"), "NotSupportedError"),
        (digest("{}", "new Uint8Array(1)"), "TypeError"),
        (digest("'SHA-256'", "'abc'"), "TypeError"),
        (digest("'SHA-256'", "undefined"), "TypeError"),
    ];
    for (script, name) in &cases {
        check(true, &[script, &format!("seen === '{name}'")]);
    }
    check(
        true,
        &[
            "globalThis.seen = ''; crypto.subtle.digest('SHA-256').catch(e => { seen = e.name; }); true",
            "seen === 'TypeError'",
        ],
    );
}

#[test]
fn digest_reads_the_bytes_after_the_algorithm() {
    let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    // the name getter puts the data right, and then takes it away
    check(
        true,
        &[
            "globalThis.data = new Uint8Array([0, 98, 99]); true",
            &digest("{ get name() { data[0] = 97; return 'SHA-256'; } }", "data"),
            &format!("seen === '{abc}'"),
            "globalThis.data = new Uint8Array([97, 98, 99]); true",
            &digest("{ get name() { data.buffer.transfer(); return 'SHA-256'; } }", "data"),
            &format!("seen === '{empty}'"),
            "const d = new Uint8Array([97, 98, 99]); \
             const p = crypto.subtle.digest('SHA-256', d); d[0] = 0; \
             p.then(r => { seen = new Uint8Array(r)[0]; }); true",
            "seen === 0xba",
        ],
    );
}
