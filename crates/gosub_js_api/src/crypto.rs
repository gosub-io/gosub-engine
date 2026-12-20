//! The parts of the Web Cryptography API that sites use for ids and checksums:
//! `crypto.getRandomValues`, `crypto.randomUUID` and `crypto.subtle.digest` (WebCrypto 10,
//! 14.3.5). No keys, signing or encryption.

mod binding;

pub use binding::install;

use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384, Sha512};

use crate::dom_exception::{DomException, ErrorName};

/// The most bytes one `getRandomValues` call fills (WebCrypto 10.1.1).
pub const MAX_RANDOM_BYTES: usize = 65536;

/// `len` bytes from the OS's secure random source. More than [`MAX_RANDOM_BYTES`] is a
/// `QuotaExceededError`; a source that fails is an `OperationError`.
pub fn random_bytes(len: usize) -> Result<Vec<u8>, DomException> {
    if len > MAX_RANDOM_BYTES {
        return Err(DomException::with_name(
            ErrorName::QuotaExceededError,
            &format!("getRandomValues: {len} bytes asked for, at most {MAX_RANDOM_BYTES} allowed"),
        ));
    }
    let mut bytes = vec![0; len];
    getrandom::fill(&mut bytes).map_err(|e| {
        DomException::with_name(
            ErrorName::OperationError,
            &format!("getRandomValues: no random bytes: {e}"),
        )
    })?;
    Ok(bytes)
}

/// A version 4 UUID from the OS's secure random source, in lower case with dashes
/// (WebCrypto 10.1.2). A source that fails is an `OperationError`: `Uuid::new_v4` would panic.
pub fn random_uuid() -> Result<String, DomException> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| {
        DomException::with_name(ErrorName::OperationError, &format!("randomUUID: no random bytes: {e}"))
    })?;
    Ok(uuid::Builder::from_random_bytes(bytes).into_uuid().to_string())
}

/// The digest of `data` with the hash `algorithm` names: SHA-1, SHA-256, SHA-384 or SHA-512,
/// in any case (WebCrypto 18.4.4). Another name is a `NotSupportedError`.
pub fn digest(algorithm: &str, data: &[u8]) -> Result<Vec<u8>, DomException> {
    let is = |name: &str| algorithm.eq_ignore_ascii_case(name);
    let hash = if is("SHA-1") {
        Sha1::digest(data).to_vec()
    } else if is("SHA-256") {
        Sha256::digest(data).to_vec()
    } else if is("SHA-384") {
        Sha384::digest(data).to_vec()
    } else if is("SHA-512") {
        Sha512::digest(data).to_vec()
    } else {
        return Err(DomException::with_name(
            ErrorName::NotSupportedError,
            &format!("digest: '{algorithm}' is not a supported hash"),
        ));
    };
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn digests_of_abc_are_the_fips_180_examples() {
        let cases = [
            ("SHA-1", "a9993e364706816aba3e25717850c26c9cd0d89d"),
            (
                "sha-256",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "Sha-384",
                "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed\
                 8086072ba1e7cc2358baeca134c825a7",
            ),
            (
                "SHA-512",
                "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
                 2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
            ),
        ];
        for (name, expected) in cases {
            assert_eq!(digest(name, b"abc").map(|d| hex(&d)).as_deref(), Ok(expected), "{name}");
        }
    }

    #[test]
    fn a_digest_of_another_algorithm_is_not_supported() {
        for name in ["AES-GCM", "SHA-224", "SHA256", ""] {
            let err = digest(name, b"").unwrap_err();
            assert_eq!(err.name(), "NotSupportedError", "{name}");
        }
    }

    #[test]
    fn random_bytes_stop_at_the_quota() {
        assert_eq!(random_bytes(MAX_RANDOM_BYTES).map(|b| b.len()), Ok(MAX_RANDOM_BYTES));
        assert_eq!(random_bytes(0), Ok(Vec::new()));
        let err = random_bytes(MAX_RANDOM_BYTES + 1).unwrap_err();
        assert_eq!(err.name(), "QuotaExceededError");
    }

    #[test]
    fn a_random_uuid_is_version_4_in_lower_case() {
        let Ok(uuid) = random_uuid() else {
            panic!("no random source");
        };
        assert_eq!(uuid.len(), 36);
        assert_eq!(&uuid[14..15], "4");
        assert!(matches!(&uuid[19..20], "8" | "9" | "a" | "b"), "{uuid}");
        assert!(!uuid.bytes().any(|b| b.is_ascii_uppercase()), "{uuid}");
        assert_ne!(Ok(uuid), random_uuid());
    }
}
