//! The cryptographic provider the credential plane uses.
//!
//! # Why this exists
//!
//! The credential plane hashes API keys and mints tokens. Two things about that are security
//! decisions, not implementation details:
//!
//! * **the algorithm** — SHA-256 (FIPS 180-4) and a cryptographically secure random source;
//! * **the implementation** — a hand-written hash is not a validated module, whatever its
//!   algorithm. So the default SHA-256 here is [RustCrypto's `sha2`](https://crates.io/crates/sha2),
//!   which is audited and reviewed. `iotadb::fips` can select an AWS-LC candidate only when its
//!   exact module/source identity and runtime checks pass; the current resolved candidate does
//!   not match CMVP #5595.
//!
//! # The seam
//!
//! [`Provider`] is the whole surface: a SHA-256 and a random source. The process installs one
//! provider at start-up ([`install`]); everything else calls [`sha256`] and [`random_bytes`].
//! A source-matched provider could put the credential plane's hashing and token generation inside
//! the exact module boundary. With the current crate pin, `required` refuses and `permitted`
//! explicitly uses [`SystemProvider`]; neither mode claims that this candidate is validated.
//!
//! The default provider is [`SystemProvider`]: `sha2` for the hash and the operating system's
//! CSPRNG for randomness. The operating system's random source is outside a crypto module. A
//! future deployment must establish exact module/build identity before claiming otherwise.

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
/// crypto module. A deployment claiming a validated boundary must install and verify an exact
/// source-matched provider; the current iotaDB candidate is not sufficient.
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
    slot()
        .read()
        .expect("the provider lock is poisoned")
        .clone()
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
        assert_eq!(
            crate::sha256::hex(&digest),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(digest.len(), 32);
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
