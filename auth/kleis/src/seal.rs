//! **The seal — secrets at rest.** The framework's stance (`WebCipher`): block ciphers collapse,
//! only the OTP/keystream is secure. So this is a **keystream cipher from the master Seed**, built
//! entirely from standard constructions on the already-verified SHA-256 — *not* novel crypto:
//!
//!   * **key derivation** — per-secret key `k = HMAC-SHA256(master, path)` (HKDF-Extract shape), so
//!     each path gets an independent keystream;
//!   * **keystream** — `block_i = SHA-256(k ‖ nonce ‖ i)` (hash-CTR / MGF1 shape), XORed with the
//!     plaintext (the keystream face the framework calls for);
//!   * **authentication** — `tag = HMAC-SHA256(k, nonce ‖ ciphertext)` (encrypt-then-MAC), checked in
//!     constant time, so a **wrong seed or any tamper fails `open`**.
//!
//! The master key is the **Seed**; `unseal` = providing it. Without the seed the stored blobs are
//! opaque. (`from_seed` derives the 32-byte master as `SHA-256(seed)`, so the seed can be any length.)

use crate::sha256::{hex, sha256};

const BLOCK: usize = 64; // SHA-256 block size

/// HMAC-SHA256 (RFC 2104) on the verified SHA-256.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&sha256(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Vec::with_capacity(BLOCK + msg.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(msg);
    let ih = sha256(&inner);
    let mut outer = Vec::with_capacity(BLOCK + 32);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&ih);
    sha256(&outer)
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    let mut i = 0;
    while i < b.len() {
        let hi = (b[i] as char).to_digit(16)?;
        let lo = (b[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
        i += 2;
    }
    Some(out)
}

/// Constant-time equality — no early-out (auth tags + credential hashes).
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for i in 0..a.len() {
        d |= a[i] ^ b[i];
    }
    d == 0
}

/// The unsealed master key (the Seed). Holding one means the store is unsealed.
pub struct Seal {
    master: [u8; 32],
}

impl Seal {
    /// Derive the master from any-length seed material.
    pub fn from_seed(seed: &[u8]) -> Self {
        Self {
            master: sha256(seed),
        }
    }

    /// Derive the path-bound subkey. Public so platform consumers (e.g. ai-gateway
    /// auth) can use the same key-derivation formula as [`Seal::seal`] when they
    /// want to compute MACs without going through the sealed-blob path.
    pub fn key_for(&self, path: &str) -> [u8; 32] {
        hmac_sha256(&self.master, path.as_bytes())
    }

    fn keystream(k: &[u8; 32], nonce: &[u8], len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len + 32);
        let mut counter: u64 = 0;
        while out.len() < len {
            let mut blk = Vec::with_capacity(32 + nonce.len() + 8);
            blk.extend_from_slice(k);
            blk.extend_from_slice(nonce);
            blk.extend_from_slice(&counter.to_be_bytes());
            out.extend_from_slice(&sha256(&blk));
            counter += 1;
        }
        out.truncate(len);
        out
    }

    /// Seal `plaintext` for `path` under a fresh `nonce` → hex(`nonce ‖ ciphertext ‖ tag`).
    pub fn seal(&self, path: &str, plaintext: &[u8], nonce: &[u8; 16]) -> String {
        let k = self.key_for(path);
        let ks = Self::keystream(&k, nonce, plaintext.len());
        let ct: Vec<u8> = plaintext.iter().zip(&ks).map(|(p, s)| p ^ s).collect();
        let mut mac_in = Vec::with_capacity(16 + ct.len());
        mac_in.extend_from_slice(nonce);
        mac_in.extend_from_slice(&ct);
        let tag = hmac_sha256(&k, &mac_in);
        let mut blob = Vec::with_capacity(16 + ct.len() + 32);
        blob.extend_from_slice(nonce);
        blob.extend_from_slice(&ct);
        blob.extend_from_slice(&tag);
        hex(&blob)
    }

    /// Open a sealed blob for `path` — verifies the tag (wrong seed / tamper → `None`), then decrypts.
    pub fn open(&self, path: &str, sealed_hex: &str) -> Option<Vec<u8>> {
        let blob = from_hex(sealed_hex)?;
        if blob.len() < 16 + 32 {
            return None;
        }
        let nonce = &blob[..16];
        let tag = &blob[blob.len() - 32..];
        let ct = &blob[16..blob.len() - 32];
        let k = self.key_for(path);
        let mut mac_in = Vec::with_capacity(16 + ct.len());
        mac_in.extend_from_slice(nonce);
        mac_in.extend_from_slice(ct);
        if !ct_eq(&hmac_sha256(&k, &mac_in), tag) {
            return None; // wrong seed or tampered
        }
        let ks = Self::keystream(&k, nonce, ct.len());
        Some(ct.iter().zip(&ks).map(|(c, s)| c ^ s).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_vector() {
        // RFC 4231 test case 1: key=0x0b*20, data="Hi There"
        let key = [0x0bu8; 20];
        assert_eq!(
            hex(&hmac_sha256(&key, b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn seal_open_roundtrip() {
        let s = Seal::from_seed(b"master-seed");
        let nonce = [7u8; 16];
        let sealed = s.seal("db/password", b"hunter2", &nonce);
        assert_eq!(s.open("db/password", &sealed).unwrap(), b"hunter2");
        // the sealed blob is not the plaintext
        assert!(!sealed.contains(&hex(b"hunter2")));
    }

    #[test]
    fn wrong_seed_fails() {
        let nonce = [1u8; 16];
        let sealed = Seal::from_seed(b"right").seal("p", b"secret", &nonce);
        assert!(Seal::from_seed(b"wrong").open("p", &sealed).is_none());
    }

    #[test]
    fn wrong_path_fails() {
        // key derivation binds the path — opening under a different path fails the MAC
        let s = Seal::from_seed(b"m");
        let sealed = s.seal("a", b"x", &[2u8; 16]);
        assert!(s.open("b", &sealed).is_none());
    }

    #[test]
    fn tamper_fails() {
        let s = Seal::from_seed(b"m");
        let mut sealed = s.seal("p", b"value", &[3u8; 16]);
        // flip a ciphertext nibble
        let mid = sealed.len() / 2;
        let c = sealed.as_bytes()[mid];
        let flipped = if c == b'0' { '1' } else { '0' };
        sealed.replace_range(mid..mid + 1, &flipped.to_string());
        assert!(s.open("p", &sealed).is_none(), "tamper must fail the MAC");
    }
}
