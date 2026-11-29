//! The cryptographic provider the credential plane uses.
//!
//! # Why this exists
//!
//! The credential plane hashes API keys and mints tokens. Two things about that are security
//! decisions, not implementation details:
//!
//! * **the algorithm** — SHA-256 (FIPS 180-4) and a cryptographically secure random source;
//! * **the implementation** — a hand-written hash is not a validated module, whatever its
//!   algorithm. So the SHA-256 here is [RustCrypto's `sha2`](https://crates.io/crates/sha2),
//!   which is audited and reviewed, and the provider can be replaced at run time by one that
//!   *is* a validated module (see `iotadb::fips`).
//!
//! # The seam
//!
//! [`Provider`] is the whole surface: a SHA-256 and a random source. The process installs one
//! provider at start-up ([`install`]); everything else calls [`sha256`] and [`random_bytes`].
//! When iotaDB runs in FIPS mode it installs a provider backed by the validated module, and
//! the credential plane's hashing and token generation then happen *inside* that module's
//! approved boundary — not merely next to it.
//!
//! The default provider is [`SystemProvider`]: `sha2` for the hash and the operating system's
//! CSPRNG for randomness. The operating system's random source is outside the module; a
//! deployment that claims a validated boundary replaces it.

use std::io;
use std::sync::{Arc, OnceLock, RwLock};

/// The cryptographic operations the credential plane needs.
///
/// Implementations must be safe to share between threads: one provider serves the whole
/// process.
pub trait Provider: Send + Sync + std::fmt::Debug {
    /// The provider's name, for the status line and the banner.
    fn name(&self) -> &'static str;

    /// Is this provider backed by a FIPS-validated cryptographic module?
    ///
    /// The default is `false`: a provider is not validated because it says so, it is validated
    /// because the module behind it is on the CMVP list and the runtime configuration says so.
    fn validated(&self) -> bool {
        false
    }

    /// SHA-256 of `data`.
    fn sha256(&self, data: &[u8]) -> [u8; 32];

    /// `n` bytes from a cryptographically secure random source.
    fn random_bytes(&self, n: usize) -> io::Result<Vec<u8>>;
}

/// The default provider: RustCrypto's `sha2` and the operating system's CSPRNG.
///
/// The hash is an audited implementation of FIPS 180-4 SHA-256. The random source is
/// `/dev/urandom`, which is the operating system's entropy pool — it is **not** inside a
/// validated module, and a deployment that claims a validated boundary installs a different
/// provider.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemProvider;

impl Provider for SystemProvider {
    fn name(&self) -> &'static str {
        "system (sha2 + /dev/urandom)"
    }

    fn sha256(&self, data: &[u8]) -> [u8; 32] {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        hasher.update(data);
        hasher.finalize().into()
    }

    fn random_bytes(&self, n: usize) -> io::Result<Vec<u8>> {
        use std::io::Read;
        let mut buf = vec![0u8; n];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
        Ok(buf)
    }
}

static PROVIDER: OnceLock<RwLock<Arc<dyn Provider>>> = OnceLock::new();

fn slot() -> &'static RwLock<Arc<dyn Provider>> {
    PROVIDER.get_or_init(|| RwLock::new(Arc::new(SystemProvider)))
}

/// Install a provider for the whole process and return the one it replaced.
///
/// This is called once, at start-up, before any credential is read or minted.
pub fn install(provider: Arc<dyn Provider>) -> Arc<dyn Provider> {
    let mut guard = slot().write().expect("the provider lock is poisoned");
    std::mem::replace(&mut *guard, provider)
}

/// The installed provider.
#[must_use]
pub fn provider() -> Arc<dyn Provider> {
    slot().read().expect("the provider lock is poisoned").clone()
}

/// SHA-256 through the installed provider.
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    provider().sha256(data)
}

/// Random bytes through the installed provider.
pub fn random_bytes(n: usize) -> io::Result<Vec<u8>> {
    provider().random_bytes(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_provider_is_the_system_one() {
        // The default is installed lazily; a test that installed something else must not be
        // affected, so this only asserts the shape.
        assert!(SystemProvider.name().contains("sha2"));
        assert!(!SystemProvider.validated());
    }

    #[test]
    fn sha256_matches_the_published_vector() {
        // FIPS 180-4 / NIST: SHA-256("abc").
        let digest = SystemProvider.sha256(b"abc");
        let expected = [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22,
            0x3b, 0x00, 0x34, 0xac, 0x9b, 0x4e, 0x41, 0x99, 0x4d, 0x2f, 0x2f, 0x06, 0xd6, 0x28, 0xd3,
            0x52, 0xbb, 0x91, 0x21, 0x8d, 0x99, 0x6f,
        ];
        assert_eq!(digest, expected);
    }

    #[test]
    fn the_random_source_returns_the_requested_length() {
        let a = SystemProvider.random_bytes(16).expect("random");
        let b = SystemProvider.random_bytes(16).expect("random");
        assert_eq!(a.len(), 16);
        assert_ne!(a, b, "two draws must not be the same bytes");
    }

    #[test]
    fn an_installed_provider_replaces_the_default() {
        #[derive(Debug)]
        struct Fixed;
        impl Provider for Fixed {
            fn name(&self) -> &'static str {
                "fixed"
            }
            fn sha256(&self, _data: &[u8]) -> [u8; 32] {
                [7u8; 32]
            }
            fn random_bytes(&self, n: usize) -> io::Result<Vec<u8>> {
                Ok(vec![0u8; n])
            }
        }
        let previous = install(Arc::new(Fixed));
        assert_eq!(sha256(b"anything"), [7u8; 32]);
        // Put the default back so the other tests in this binary see it.
        install(previous);
        assert_ne!(sha256(b"anything"), [7u8; 32]);
    }
}
