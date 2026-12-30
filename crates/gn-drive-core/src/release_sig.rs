//! ed25519 signatures of release files. The private key is not in this
//! repository or on GitHub; see `docs/packaging-rust.md` "Signing".
//!
//! `<file>.sig` holds the base64 signature of [`message`], which names the
//! version and the file: an older signed file cannot pass as another one.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use sha2::{Digest, Sha256};

/// The keys an update may be signed with (base64, 32 bytes each).
pub const PUBLIC_KEYS: &[&str] = &["1xHaXJJfvzubrg/IRAVcZS/hZJxRWi6N3r/qUGlyPs0="];

fn message(version: &str, file: &str, data: &[u8]) -> Vec<u8> {
    format!(
        "gn-drive release v1\nversion: {version}\nfile: {file}\nsha256: {}\n",
        hex::encode(Sha256::digest(data))
    )
    .into_bytes()
}

fn key_pair(seed_hex: &str) -> Option<Ed25519KeyPair> {
    let seed = hex::decode(seed_hex.trim()).ok()?;
    Ed25519KeyPair::from_seed_unchecked(&seed).ok()
}

/// The public key of a private seed (64 hex digits), as [`PUBLIC_KEYS`] writes it.
pub fn public_key(seed_hex: &str) -> Option<String> {
    Some(STANDARD.encode(key_pair(seed_hex)?.public_key().as_ref()))
}

/// The contents of `<file>.sig`.
pub fn sign(seed_hex: &str, version: &str, file: &str, data: &[u8]) -> Option<String> {
    let signature = key_pair(seed_hex)?.sign(&message(version, file, data));
    Some(STANDARD.encode(signature.as_ref()))
}

/// Whether `signature` was made over exactly this file by one of `keys`.
pub fn verify<K: AsRef<str>>(
    keys: &[K],
    version: &str,
    file: &str,
    data: &[u8],
    signature: &str,
) -> bool {
    let Ok(signature) = STANDARD.decode(signature.trim()) else {
        return false;
    };
    let message = message(version, file, data);
    keys.iter().any(|key| {
        STANDARD.decode(key.as_ref()).is_ok_and(|key| {
            UnparsedPublicKey::new(&ED25519, key)
                .verify(&message, &signature)
                .is_ok()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: &str = "0707070707070707070707070707070707070707070707070707070707070707";

    #[test]
    fn a_signature_covers_the_key_version_name_and_bytes() {
        let key = public_key(SEED).unwrap();
        let sig = sign(SEED, "1.2.3", "a.zip", b"data").unwrap();
        assert!(verify(
            &[&key],
            "1.2.3",
            "a.zip",
            b"data",
            &format!("{sig}\n")
        ));
        assert!(!verify(&[&key], "1.2.4", "a.zip", b"data", &sig));
        assert!(!verify(&[&key], "1.2.3", "b.zip", b"data", &sig));
        assert!(!verify(&[&key], "1.2.3", "a.zip", b"datA", &sig));
        assert!(!verify(&[&key], "1.2.3", "a.zip", b"data", ""));
        assert!(!verify(PUBLIC_KEYS, "1.2.3", "a.zip", b"data", &sig));
    }

    #[test]
    fn the_pinned_keys_are_keys() {
        assert!(!PUBLIC_KEYS.is_empty());
        for key in PUBLIC_KEYS {
            assert_eq!(STANDARD.decode(key).unwrap().len(), 32);
        }
    }
}
