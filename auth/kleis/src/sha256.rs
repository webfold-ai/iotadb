//! SHA-256 — the one-way hash for API-key storage. A standard, not invented crypto: FIPS 180-4
//! SHA-256, verified against the published test vectors below.
//!
//! API keys are high-entropy random tokens; the store holds only `sha256(key)`, so a leak of the
//! store never yields a usable key.
//!
//! # The implementation
//!
//! The hash itself is [RustCrypto's `sha2`](https://crates.io/crates/sha2) — an audited,
//! reviewed implementation — and it is reached through [`crate::crypto`], the seam for a future
//! exact source-matched provider (see `iotadb::fips`). The current AWS-LC candidate does not
//! match CMVP #5595; required mode refuses and permitted mode uses the system provider. An
//! earlier revision of this file carried a hand-written SHA-256; that was removed because a
//! home-grown hash is not a validated module, whatever its algorithm.

/// SHA-256 digest of `data` → 32 bytes.
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    crate::crypto::sha256(data)
}

/// Lowercase hex of a digest.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(char::from_digit((b >> 4) as u32, 16).unwrap());
        s.push(char::from_digit((b & 0xf) as u32, 16).unwrap());
    }
    s
}

/// `sha256(data)` as a hex string — the key-storage form.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    hex(&sha256(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_nist_vectors() {
        // FIPS 180-4 published vectors
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn the_hex_form_is_lowercase_and_fixed_width() {
        let h = sha256_hex(b"x");
        assert_eq!(h.len(), 64);
        assert!(h
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }
}
