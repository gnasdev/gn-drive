//! Argon2id password hashing and key derivation.
//!
//! Current format: `$argon2id-hkdf-v2$v=19$m=65536,t=3,p=4$<salt>$<verifier>`
//! (base64 without padding). Argon2id runs once; HKDF-SHA256 splits its output
//! into the stored verifier and the AES-256 key, so `auth.json` does not hold
//! the key.
//!
//! Format 1 (`$argon2id$…`, Go, Swift and Rust up to 0.7.4) stored the Argon2id
//! output itself, which is also the AES key. It is only read, to migrate.

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use hkdf::Hkdf;
use sha2::Sha256;

pub const MEMORY: u32 = 64 * 1024; // KiB
pub const ITERATIONS: u32 = 3;
pub const PARALLELISM: u32 = 4;
pub const KEY_LENGTH: usize = 32;
pub const SALT_LENGTH: usize = 32;

/// Marks format 2. A build that does not know it finds no usable password in
/// `auth.json` and changes nothing.
const V2_ID: &str = "argon2id-hkdf-v2";
const VERIFIER_INFO: &[u8] = b"gn-drive/v2/verifier";
const KEY_INFO: &[u8] = b"gn-drive/v2/config-key";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Argon2Error {
    #[error("argon2: hash failed ({0})")]
    HashFailed(String),
    #[error("argon2: invalid encoded hash format")]
    InvalidFormat,
}

fn hash_raw(password: &[u8], salt: &[u8], out: &mut [u8]) -> Result<(), Argon2Error> {
    let params = Params::new(MEMORY, ITERATIONS, PARALLELISM, Some(out.len()))
        .map_err(|e| Argon2Error::HashFailed(e.to_string()))?;
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password, salt, out)
        .map_err(|e| Argon2Error::HashFailed(e.to_string()))
}

/// The raw Argon2id output for `password` and `salt`. Under format 1 this is
/// both the stored hash and the AES key.
pub fn derive_key(password: &str, salt: &[u8]) -> Result<Vec<u8>, Argon2Error> {
    let mut out = vec![0u8; KEY_LENGTH];
    hash_raw(password.as_bytes(), salt, &mut out)?;
    Ok(out)
}

fn expand(ikm: &[u8], info: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; KEY_LENGTH];
    Hkdf::<Sha256>::new(None, ikm)
        .expand(info, &mut out)
        .expect("32 bytes is a valid HKDF-SHA256 length");
    out
}

/// The format 2 string to store, and the AES key that goes with it, from the
/// Argon2id output `ikm` for `salt`.
pub fn encode(salt: &[u8], ikm: &[u8]) -> (String, Vec<u8>) {
    let encoded = format!(
        "${V2_ID}$v=19$m={MEMORY},t={ITERATIONS},p={PARALLELISM}${}${}",
        STANDARD_NO_PAD.encode(salt),
        STANDARD_NO_PAD.encode(expand(ikm, VERIFIER_INFO))
    );
    (encoded, expand(ikm, KEY_INFO))
}

/// A new format 2 string with a fresh random salt, and its AES key.
pub fn create(password: &str) -> Result<(String, Vec<u8>), Argon2Error> {
    let mut salt = [0u8; SALT_LENGTH];
    rand::fill(&mut salt[..]);
    Ok(encode(&salt, &derive_key(password, &salt)?))
}

/// Whether `encoded` is format 1, whose stored hash is the AES key.
pub fn is_v1(encoded: &str) -> bool {
    !encoded.starts_with(&format!("${V2_ID}$"))
}

/// For a format 1 string: the stored hash, which is the Argon2id output.
pub fn v1_stored_key(encoded: &str) -> Option<Vec<u8>> {
    if !is_v1(encoded) {
        return None;
    }
    b64_raw(encoded.rsplit('$').next()?)
}

fn b64_raw(s: &str) -> Option<Vec<u8>> {
    // Swift pads then decodes with Foundation (padding is tolerated); accept
    // either padded or unpadded input.
    STANDARD_NO_PAD.decode(s.trim_end_matches('=')).ok()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// Parse `m=..,t=..,p=..`.
fn parse_params(s: &str) -> Option<(u32, u32, u32)> {
    let (mut m, mut t, mut p) = (None, None, None);
    for kv in s.split(',') {
        let (k, v) = kv.split_once('=')?;
        let v: u32 = v.parse().ok()?;
        match k {
            "m" => m = Some(v),
            "t" => t = Some(v),
            "p" => p = Some(v),
            _ => return None,
        }
    }
    Some((m?, t?, p?))
}

/// The AES key of the config files when `password` matches `encoded`, `None`
/// when it does not. Reads format 2 and both format 1 spellings.
pub fn open(password: &str, encoded: &str) -> Option<Vec<u8>> {
    let parts: Vec<&str> = encoded.split('$').collect();
    // ["", id, "v=19", "m=..,t=..,p=..", salt, hash]
    if encoded.starts_with("$argon2id$") || !is_v1(encoded) {
        if parts.len() != 6 || parts[2] != "v=19" {
            return None;
        }
        let (m, t, p) = parse_params(parts[3])?;
        let (salt, stored) = (b64_raw(parts[4])?, b64_raw(parts[5])?);
        let params = Params::new(m, t, p, Some(stored.len())).ok()?;
        let mut out = vec![0u8; stored.len()];
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(password.as_bytes(), &salt, &mut out)
            .ok()?;
        return if is_v1(encoded) {
            // The key was always derived with the fixed parameters.
            constant_time_eq(&stored, &out)
                .then(|| derive_key(password, &salt).ok())
                .flatten()
        } else {
            constant_time_eq(&stored, &expand(&out, VERIFIER_INFO)).then(|| expand(&out, KEY_INFO))
        };
    }
    // Legacy 5-part format: argon2id$v=19$m=...,t=..,p=..$salt$hash (fixed params).
    if parts.len() != 5 {
        return None;
    }
    let (salt, stored) = (b64_raw(parts[3])?, b64_raw(parts[4])?);
    let mut out = vec![0u8; stored.len()];
    hash_raw(password.as_bytes(), &salt, &mut out).ok()?;
    constant_time_eq(&stored, &out)
        .then(|| derive_key(password, &salt).ok())
        .flatten()
}

/// Whether `password` matches `encoded`.
pub fn verify(password: &str, encoded: &str) -> bool {
    open(password, encoded).is_some()
}

/// Extract the salt from an encoded hash (either format).
pub fn extract_salt(encoded: &str) -> Result<Vec<u8>, Argon2Error> {
    let parts: Vec<&str> = encoded.split('$').collect();
    let idx = if encoded.starts_with("$argon2id$") || !is_v1(encoded) {
        if parts.len() != 6 {
            return Err(Argon2Error::InvalidFormat);
        }
        4
    } else {
        if parts.len() != 5 {
            return Err(Argon2Error::InvalidFormat);
        }
        3
    };
    b64_raw(parts[idx]).ok_or(Argon2Error::InvalidFormat)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Generated with the reference C implementation (`argon2` CLI 20190702):
    //   echo -n "correct horse battery" | argon2 0123456789abcdef0123456789abcdef -id -t 3 -k 65536 -p 4 -l 32 -e
    const VECTOR_ENCODED: &str = "$argon2id$v=19$m=65536,t=3,p=4$MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY$8NzLqIEkiqq9xKPWRlUxhDrI+gvfaXSzhbPDZPwSu70";
    const VECTOR_RAW_HEX: &str = "f0dccba881248aaabdc4a3d6465531843ac8fa0bdf6974b385b3c364fc12bbbd";
    const VECTOR_PASSWORD: &str = "correct horse battery";
    const VECTOR_SALT: &[u8] = b"0123456789abcdef0123456789abcdef";

    #[test]
    fn known_vector_raw_derivation() {
        let key = derive_key(VECTOR_PASSWORD, VECTOR_SALT).unwrap();
        assert_eq!(hex::encode(key), VECTOR_RAW_HEX);
    }

    #[test]
    fn known_vector_verify_six_part() {
        assert!(verify(VECTOR_PASSWORD, VECTOR_ENCODED));
        assert!(!verify("wrong", VECTOR_ENCODED));
        assert_eq!(extract_salt(VECTOR_ENCODED).unwrap(), VECTOR_SALT);
    }

    #[test]
    fn legacy_five_part_format() {
        let legacy = VECTOR_ENCODED.strip_prefix('$').unwrap();
        assert!(verify(VECTOR_PASSWORD, legacy));
        assert!(!verify("wrong", legacy));
        assert_eq!(extract_salt(legacy).unwrap(), VECTOR_SALT);
    }

    #[test]
    fn format_2_round_trip_and_key_is_not_stored() {
        let (hash, key) = create("hunter2").unwrap();
        assert!(hash.starts_with("$argon2id-hkdf-v2$v=19$m=65536,t=3,p=4$"));
        let parts: Vec<&str> = hash.split('$').collect();
        assert_eq!(parts.len(), 6);
        // Only the `=` in `v=`, `m=`, `t=`, `p=`: no base64 padding.
        assert_eq!(hash.matches('=').count(), 4);
        assert_eq!(open("hunter2", &hash), Some(key.clone()));
        assert!(!verify("wrong", &hash));
        assert!(!is_v1(&hash));
        assert_eq!(v1_stored_key(&hash), None);
        let salt = extract_salt(&hash).unwrap();
        assert_eq!(salt.len(), SALT_LENGTH);
        // Neither the Argon2id output nor the key is in the string.
        let ikm = derive_key("hunter2", &salt).unwrap();
        assert_ne!(key, ikm);
        assert_ne!(parts[5], STANDARD_NO_PAD.encode(&ikm));
        assert_ne!(parts[5], STANDARD_NO_PAD.encode(&key));
    }

    #[test]
    fn format_1_key_is_the_stored_hash() {
        assert!(is_v1(VECTOR_ENCODED));
        let key = open(VECTOR_PASSWORD, VECTOR_ENCODED).unwrap();
        assert_eq!(hex::encode(&key), VECTOR_RAW_HEX);
        assert_eq!(v1_stored_key(VECTOR_ENCODED), Some(key));
    }

    #[test]
    fn malformed_inputs() {
        assert!(!verify("x", ""));
        assert!(!verify("x", "$argon2id$v=19$m=65536,t=3,p=4$onlyfive"));
        assert!(!verify("x", "argon2id$a$b$c"));
        assert!(!verify("x", "$argon2id$v=19$m=65536,t=3,p=4$!!!$!!!"));
        assert_eq!(extract_salt("garbage"), Err(Argon2Error::InvalidFormat));
        assert_eq!(
            extract_salt("$argon2id$a$b"),
            Err(Argon2Error::InvalidFormat)
        );
        assert_eq!(
            extract_salt("$argon2id$v=19$m=1,t=1,p=1$***$x"),
            Err(Argon2Error::InvalidFormat)
        );
    }
}
