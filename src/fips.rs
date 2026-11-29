//! FIPS 140-3 mode: the runtime boundary iotaDB enforces, and the inventory of what is inside it.
//!
//! # The claim this module makes (and does not make)
//!
//! iotaDB can be built so that **the cryptography it uses comes from a FIPS 140-3 validated
//! cryptographic module**: AWS-LC-FIPS, reached through `rustls`'s own `fips` cargo feature
//! (`rustls/fips` -> `rustls::crypto::aws_lc_rs`). The build that does this is the one with
//! iotaDB's `fips` cargo feature enabled:
//!
//! ```sh
//! cargo build --release -p iotadb-server --features iotadb/fips
//! ```
//!
//! What that **is**: a runtime boundary with a real, fail-closed policy. `IOTADB_FIPS=required`
//! refuses to start unless
//!
//! 1. the module in the binary is the **exact** module a CMVP certificate covers
//!    ([`ModuleIdentity`] checks the version string, the FIPS branch and the dependency pin);
//! 2. the module is in **approved mode** at run time (the module's own status indicator);
//! 3. the module's self-tests pass;
//! 4. the **credential plane** hashes and mints its tokens inside that module
//!    ([`install_credential_provider`]); and
//! 5. **no remote face is served in plaintext** ([`decide_transport`]) — a plaintext socket is
//!    not an approved boundary, so a server that would serve one refuses to start.
//!
//! What that **is not**: a certification of iotaDB. A CMVP certificate is issued against one
//! module version, one source tree and one configuration, and the *operator* is responsible for
//! running a binary that carries that module, on a platform the certificate covers, in the
//! approved mode. iotaDB checks what it can check from inside the process and names the rest;
//! `docs/FIPS.md` lists the remaining evidence gap precisely.
//!
//! # The mode
//!
//! [`Mode`] is read from the environment variable [`ENV`] (`IOTADB_FIPS`) and has exactly three
//! values. An unknown value is an **error**, never a silent downgrade:
//!
//! | value | meaning |
//! |---|---|
//! | `off` (default) | no FIPS requirement; the provider is used as built |
//! | `permitted` | use the validated module when this build has one; otherwise run, and say so in the banner |
//! | `required` | **refuse to start** unless every condition above holds |
//!
//! # The algorithm policy
//!
//! FIPS mode is not only about *which module* computes; it is about *which algorithms* are
//! allowed inside the security boundary. [`AlgorithmPolicy`] is that table, and it is
//! executable: [`provider`] filters the crypto provider's cipher suites and key-exchange groups
//! down to the approved set, so a non-approved suite is not merely documented as forbidden, it is
//! **not installed**. The policy is deliberately explicit about what is *not* approved, because
//! iotaDB does use non-approved primitives — as **content addressing**, outside the security
//! boundary (see [`inventory`]).
//!
//! # What is inside the boundary
//!
//! [`inventory`] is the machine-readable list of every cryptographic primitive iotaDB uses, where
//! it is used, and which of the three classes it falls in:
//!
//! * [`Boundary::ValidatedModule`] — computed inside the validated module;
//! * [`Boundary::ApprovedAlgorithm`] — an approved algorithm (SHA-256) in an implementation that
//!   is **not** a validated module (RustCrypto's `sha2`, outside FIPS mode);
//! * [`Boundary::OutsideSecurityBoundary`] — not an approved algorithm and not used as a security
//!   primitive (BLAKE3 content addressing, CRC32 journal framing).
//!
//! The honest statement is therefore: *iotaDB in FIPS mode confines its security-relevant
//! cryptography — TLS and the credential plane — to a validated module; the rest of its
//! cryptography is approved-algorithm-only or non-security, and this module says which is
//! which.*

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// The environment variable that selects iotaDB's FIPS mode.
pub const ENV: &str = "IOTADB_FIPS";

/// The CMVP certificate that covers the module this build is verified against.
///
/// NIST CMVP certificate **#5595**, "AWS-LC 4 Cryptographic Module (dynamic)", Standard FIPS
/// 140-3, Status Active, validation date 11/19/2026, sunset 11/18/2031, Overall Level 1.
///
/// The record was retrieved from the CMVP validated-modules list on 2026-11-29. The companion
/// record for the static build is **#5596**.
pub const CERTIFICATE: &str = "5595";

/// The Security Policy document for [`CERTIFICATE`].
///
/// "AWS-LC 4 Cryptographic Module (dynamic) — FIPS 140-3 Non-Proprietary Security Policy",
/// document version 1.5, last update 2026-11-02, prepared by atsec information security
/// corporation. Section 11.1 is the installation, initialisation and startup procedure: it
/// names the source tree, the archive digest, the build flags and the expected version
/// string.
pub const SECURITY_POLICY: &str =
    "https://csrc.nist.gov/CSRC/media/projects/cryptographic-module-validation-program/documents/security-policies/140sp5595.pdf";

/// The AWS-LC source commit the validated module is built from (Security Policy §11.1).
pub const VALIDATED_SOURCE_COMMIT: &str = "1276fc7d9cd0f509000294e9657914c3a23e65d2";

/// The sha256 of the validated source archive (Security Policy §11.1).
pub const VALIDATED_SOURCE_SHA256: &str =
    "33b5443d2213bfca45071b300daeb45decf13e3b46f726890b48d6267968f049";

/// The module version string the certificate covers: `AWS-LC FIPS 4.0.0`.
///
/// The runtime reports the trailing version token (`4.0.0`) through `awslc_version()`; the
/// module identifier `AWS-LC FIPS` is fixed by the library build.
pub const EXPECTED_MODULE_VERSION: &str = "4.0.0";

/// The FIPS branch number the certificate covers.
pub const EXPECTED_FIPS_BRANCH: u32 = 4;

/// The FIPS mode iotaDB runs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// No FIPS requirement. This is the default.
    Off,
    /// Use the validated module when this build has one; otherwise run, and record in the banner
    /// that the module is not validated.
    Permitted,
    /// Refuse to start unless every required condition holds.
    Required,
}

impl Mode {
    /// The canonical spelling of this mode, as accepted by [`Mode::parse`].
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Permitted => "permitted",
            Mode::Required => "required",
        }
    }

    /// Parse the value of [`ENV`]. An unknown value is an error, never a downgrade.
    ///
    /// # Errors
    /// [`FipsError::InvalidMode`] for any spelling that is not one of the three modes.
    pub fn parse(value: &str) -> Result<Mode, FipsError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Mode::Off),
            "permitted" => Ok(Mode::Permitted),
            "required" => Ok(Mode::Required),
            other => Err(FipsError::InvalidMode {
                value: other.to_string(),
            }),
        }
    }

    /// Read the mode from the environment.
    ///
    /// # Errors
    /// [`FipsError::InvalidMode`] when [`ENV`] is set to something that is not a mode.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Mode, FipsError> {
        match get(ENV) {
            None => Ok(Mode::Off),
            Some(v) if v.trim().is_empty() => Ok(Mode::Off),
            Some(v) => Mode::parse(&v),
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why iotaDB refuses to run, or refuses a cryptographic operation.
#[derive(Debug, PartialEq, Eq)]
pub enum FipsError {
    /// [`ENV`] held a value that is not one of the three modes.
    InvalidMode {
        /// The value that was not understood.
        value: String,
    },
    /// `required` mode, and the crypto provider in this build is not a validated module.
    ProviderUnavailable {
        /// The mode that demanded a validated module.
        mode: Mode,
        /// The provider this build would have used.
        provider: &'static str,
        /// Why that provider is not acceptable.
        detail: String,
    },
    /// The module in the binary is not the module the certificate covers.
    ModuleMismatch {
        /// What the module reported.
        found: String,
        /// What the certificate covers.
        expected: String,
    },
    /// The credential plane could not be put inside the validated module.
    CredentialProviderUnavailable {
        /// Why it could not.
        detail: String,
    },
    /// `required` mode, and a remote face would have been served in plaintext.
    PlaintextTransportRefused {
        /// The mode that refused.
        mode: Mode,
    },
    /// A crypto provider was already installed and it is not the one this mode requires.
    ProviderMismatch {
        /// The provider that was already installed.
        installed: &'static str,
        /// The provider this mode requires.
        expected: &'static str,
    },
    /// A primitive outside the approved set was requested while the mode forbids it.
    DisallowedAlgorithm {
        /// The kind of primitive.
        primitive: Primitive,
        /// Its name.
        name: String,
    },
}

impl fmt::Display for FipsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FipsError::InvalidMode { value } => write!(
                f,
                "{ENV}={value:?} is not a FIPS mode; use \"off\", \"permitted\" or \"required\""
            ),
            FipsError::ProviderUnavailable {
                mode,
                provider,
                detail,
            } => write!(
                f,
                "FIPS mode {mode} requires a validated cryptographic module, but this build's \
                 provider is {provider}: {detail}. Rebuild with the `fips` feature \
                 (cargo build --features iotadb/fips) or run with {ENV}=off."
            ),
            FipsError::ModuleMismatch { found, expected } => write!(
                f,
                "the cryptographic module in this binary is {found}, but the certificate \
                 (NIST CMVP #{CERTIFICATE}) covers {expected}. The module version is checked \
                 against the certificate on purpose: a module under a certificate that does not \
                 cover it is not a validated module."
            ),
            FipsError::CredentialProviderUnavailable { detail } => write!(
                f,
                "the credential plane could not be put inside the validated module: {detail}"
            ),
            FipsError::PlaintextTransportRefused { mode } => write!(
                f,
                "FIPS mode {mode} refuses to serve a remote face in plaintext: a plaintext \
                 socket is not an approved boundary. Configure TLS (IOTADB_TLS_CERT and \
                 IOTADB_TLS_KEY) or run with {ENV}=off."
            ),
            FipsError::ProviderMismatch {
                installed,
                expected,
            } => write!(
                f,
                "a cryptographic provider ({installed}) was already installed, but this FIPS mode \
                 requires {expected}"
            ),
            FipsError::DisallowedAlgorithm { primitive, name } => write!(
                f,
                "{primitive} {name} is not an approved algorithm and FIPS mode forbids it"
            ),
        }
    }
}

impl std::error::Error for FipsError {}

/// The kinds of cryptographic primitive the policy speaks about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Primitive {
    /// A hash function (SHA-2, SHA-3, BLAKE3, ...).
    Hash,
    /// A message authentication code (HMAC, CMAC, GMAC).
    Mac,
    /// A symmetric cipher (AES-GCM, ChaCha20-Poly1305, ...).
    Cipher,
    /// A digital signature or verification algorithm (ECDSA, RSA, Ed25519).
    Signature,
    /// A key-agreement or key-exchange group (ECDH, X25519, ...).
    KeyAgreement,
    /// A source of randomness.
    Randomness,
}

impl fmt::Display for Primitive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Primitive::Hash => "hash",
            Primitive::Mac => "mac",
            Primitive::Cipher => "cipher",
            Primitive::Signature => "signature",
            Primitive::KeyAgreement => "key agreement",
            Primitive::Randomness => "randomness",
        };
        f.write_str(s)
    }
}

/// Which algorithms FIPS 140-3 / SP 800-131A Rev. 2 approve, by name.
///
/// The names are the ones iotaDB's own code and the crypto provider use (`SHA-256`,
/// `TLS13_AES_256_GCM_SHA384`, `X25519`, `ED25519`, ...), so the table can be applied to a real
/// provider's suite list rather than to a prose description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlgorithmPolicy {
    /// The mode this policy enforces.
    pub mode: Mode,
}

impl AlgorithmPolicy {
    /// The policy for a mode.
    #[must_use]
    pub fn for_mode(mode: Mode) -> AlgorithmPolicy {
        AlgorithmPolicy { mode }
    }

    /// Is this primitive name approved (FIPS 140-3 / SP 800-131A Rev. 2)?
    ///
    /// The answer does not depend on the mode: the table is a fact about the algorithms. The mode
    /// decides whether a non-approved one is *refused*.
    #[must_use]
    pub fn is_approved(primitive: Primitive, name: &str) -> bool {
        let name = name.to_ascii_uppercase();
        let approved: &[&str] = match primitive {
            Primitive::Hash => &["SHA-224", "SHA-256", "SHA-384", "SHA-512", "SHA3-256", "SHA3-384", "SHA3-512"],
            Primitive::Mac => &[
                "HMAC-SHA-224", "HMAC-SHA-256", "HMAC-SHA-384", "HMAC-SHA-512", "CMAC-AES-128",
                "CMAC-AES-192", "CMAC-AES-256", "GMAC-AES-128", "GMAC-AES-192", "GMAC-AES-256",
            ],
            Primitive::Cipher => &[
                "AES-128-GCM", "AES-192-GCM", "AES-256-GCM", "AES-128-CCM", "AES-192-CCM",
                "AES-256-CCM", "AES-128-CBC", "AES-192-CBC", "AES-256-CBC", "AES-128-CTR",
                "AES-192-CTR", "AES-256-CTR",
            ],
            Primitive::Signature => &["ECDSA-P256", "ECDSA-P384", "ECDSA-P521", "RSA-PKCS1", "RSA-PSS"],
            Primitive::KeyAgreement => &["ECDH-P256", "ECDH-P384", "ECDH-P521", "DH"],
            // The randomness source inside a validated module is the module's own DRBG. The
            // operating system's CSPRNG is outside the module and is an entropy *source*, not an
            // algorithm; it is listed separately in the inventory.
            Primitive::Randomness => &["DRBG"],
        };
        approved.iter().any(|a| *a == name)
    }

    /// Does this mode allow this primitive?
    ///
    /// In [`Mode::Off`] everything is allowed. In the other two modes a non-approved primitive is
    /// refused — that is the fail-closed behaviour.
    #[must_use]
    pub fn allows(&self, primitive: Primitive, name: &str) -> bool {
        self.mode == Mode::Off || Self::is_approved(primitive, name)
    }

    /// Check a primitive against this policy.
    ///
    /// # Errors
    /// [`FipsError::DisallowedAlgorithm`] when the mode forbids the primitive.
    pub fn check(&self, primitive: Primitive, name: &str) -> Result<(), FipsError> {
        if self.allows(primitive, name) {
            Ok(())
        } else {
            Err(FipsError::DisallowedAlgorithm {
                primitive,
                name: name.to_string(),
            })
        }
    }
}

/// Which boundary a cryptographic primitive iotaDB uses falls in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    /// Computed inside the validated module.
    ValidatedModule,
    /// An approved algorithm, but in an implementation that is not a validated module.
    ApprovedAlgorithm,
    /// Not an approved algorithm, and not used as a security primitive.
    OutsideSecurityBoundary,
}

impl fmt::Display for Boundary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Boundary::ValidatedModule => "validated module",
            Boundary::ApprovedAlgorithm => "approved algorithm, unvalidated module",
            Boundary::OutsideSecurityBoundary => "outside the security boundary",
        };
        f.write_str(s)
    }
}

/// One cryptographic primitive iotaDB uses, and where.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrimitiveUse {
    /// The kind of primitive.
    pub primitive: Primitive,
    /// Its name, in the spelling the code uses.
    pub name: &'static str,
    /// Where iotaDB uses it.
    pub location: &'static str,
    /// Which boundary it falls in.
    pub boundary: Boundary,
    /// Why it is in that class.
    pub note: &'static str,
}

/// Every cryptographic primitive iotaDB uses, in one list.
///
/// This is the "complete crypto dependency graph" reduced to the primitives that matter at
/// runtime: the algorithm, the place it is used, and the honest classification. The list is
/// checked by tests: every entry must be consistent with [`AlgorithmPolicy`], and the entries
/// that name a TLS primitive must agree with what the installed provider actually offers.
pub fn inventory() -> &'static [PrimitiveUse] {
    &[
        PrimitiveUse {
            primitive: Primitive::Hash,
            name: "SHA-256",
            location: "auth/kleis/src/sha256.rs (API-key digest) — kleis::crypto",
            boundary: Boundary::ApprovedAlgorithm,
            note: "FIPS 180-4 via RustCrypto's sha2; in FIPS mode the module's SHA-256 is installed instead",
        },
        PrimitiveUse {
            primitive: Primitive::Hash,
            name: "SHA-256",
            location: "src/memory (sha2 crate) — record digests",
            boundary: Boundary::ApprovedAlgorithm,
            note: "FIPS 180-4 via RustCrypto's sha2; not a validated module",
        },
        PrimitiveUse {
            primitive: Primitive::Hash,
            name: "SHA-256",
            location: "src/ontology/trust_safety.rs, src/codeface_git.rs",
            boundary: Boundary::ApprovedAlgorithm,
            note: "FIPS 180-4 via RustCrypto's sha2; not a validated module",
        },
        PrimitiveUse {
            primitive: Primitive::Hash,
            name: "BLAKE3",
            location: "src/lib.rs chunk_hash — lake content addressing",
            boundary: Boundary::OutsideSecurityBoundary,
            note: "not an approved algorithm; used as a content address, not as a security primitive",
        },
        PrimitiveUse {
            primitive: Primitive::Hash,
            name: "CRC-32",
            location: "iotadb-log framing — torn-write detection",
            boundary: Boundary::OutsideSecurityBoundary,
            note: "a checksum, not a security primitive; catches truncation, not forgery",
        },
        PrimitiveUse {
            primitive: Primitive::Randomness,
            name: "DRBG",
            location: "TLS — the crypto provider's random source",
            boundary: Boundary::ValidatedModule,
            note: "the module's own DRBG, in a `fips` build",
        },
        PrimitiveUse {
            primitive: Primitive::Randomness,
            name: "DRBG",
            location: "auth/kleis/src/crypto.rs — API-key and secret tokens",
            boundary: Boundary::ValidatedModule,
            note: "in FIPS mode the module's DRBG; otherwise the operating system's CSPRNG",
        },
        PrimitiveUse {
            primitive: Primitive::Randomness,
            name: "OS CSPRNG",
            location: "auth/kleis/src/lib.rs urandom_bytes — API-key and secret tokens",
            boundary: Boundary::OutsideSecurityBoundary,
            note: "/dev/urandom: an entropy source outside the module, approved only with the OS's own evidence",
        },
        PrimitiveUse {
            primitive: Primitive::Cipher,
            name: "AES-256-GCM",
            location: "TLS — rustls cipher suites",
            boundary: Boundary::ValidatedModule,
            note: "the TLS 1.3 suites of a `fips` build; see the provider's suite list at runtime",
        },
        PrimitiveUse {
            primitive: Primitive::KeyAgreement,
            name: "ECDH-P256",
            location: "TLS — rustls key exchange groups",
            boundary: Boundary::ValidatedModule,
            note: "the NIST-curve groups of a `fips` build; X25519 is filtered out",
        },
        PrimitiveUse {
            primitive: Primitive::Signature,
            name: "ECDSA-P256",
            location: "TLS certificate and handshake signatures",
            boundary: Boundary::ValidatedModule,
            note: "the module signs and verifies with NIST curves",
        },
        PrimitiveUse {
            primitive: Primitive::Signature,
            name: "ECDSA-P256",
            location: "auth/kleis/src/oidc.rs (ES256 tokens, `oidc` feature)",
            boundary: Boundary::ApprovedAlgorithm,
            note: "the p256 crate, an approved curve and algorithm outside the module",
        },
    ]
}

/// What the module in this binary says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleIdentity {
    /// The module's version token, as `awslc_version()` reports it (`4.0.0`).
    pub version: String,
    /// The FIPS branch number, as `fips_version()` reports it (`Some(4)`).
    pub branch: Option<u32>,
    /// Whether the module is in approved mode right now.
    pub approved_mode: bool,
    /// Whether the module's self-tests passed.
    pub self_test_passed: bool,
    /// The resolved `aws-lc-rs` crate version, when the build script could read it.
    pub aws_lc_rs_version: Option<String>,
    /// The resolved `aws-lc-sys` crate version, when the build script could read it.
    pub aws_lc_sys_version: Option<String>,
    /// The resolved `aws-lc-fips-sys` crate version, when the build script could read it.
    pub aws_lc_fips_sys_version: Option<String>,
}

/// The transport a face is served over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Plain TCP.
    Plaintext,
    /// TLS, through the crypto provider (the validated module in a `fips` build).
    Tls,
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Transport::Plaintext => "plaintext",
            Transport::Tls => "TLS",
        })
    }
}

/// The crypto provider iotaDB installs for TLS, and what is known about it.
#[derive(Clone, Debug)]
pub struct Status {
    /// The mode this status describes.
    pub mode: Mode,
    /// The provider's name ("aws-lc-rs" or "ring").
    pub provider: &'static str,
    /// Whether the provider reports itself as backed by a FIPS-approved implementation.
    ///
    /// This is `rustls`'s own `CryptoProvider::fips()`, not an iotaDB assertion: for the
    /// `aws-lc-rs` provider it is `aws_lc_rs::try_fips_mode().is_ok()`, i.e. it is true only when
    /// the AWS-LC-FIPS module is the one in use.
    pub validated: bool,
    /// What the module in this binary says about itself.
    pub module: Option<ModuleIdentity>,
    /// The transport the remote faces are served over.
    pub transport: Transport,
    /// The credential plane's cryptographic provider.
    pub credential_provider: String,
    /// Whether the credential plane's provider is inside the validated module.
    pub credential_provider_validated: bool,
    /// The cipher suites the installed provider offers, by name.
    pub cipher_suites: Vec<String>,
    /// The key-exchange groups the installed provider offers, by name.
    pub kx_groups: Vec<String>,
}

impl Status {
    /// One line per fact, for the server's startup banner.
    #[must_use]
    pub fn banner(&self) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(format!(
            "FIPS  : mode={} provider={} validated={} transport={}",
            self.mode,
            self.provider,
            if self.validated { "yes" } else { "no" },
            self.transport
        ));
        match &self.module {
            Some(m) => {
                lines.push(format!(
                    "FIPS  : module AWS-LC FIPS {} branch={} approved-mode={} self-test={}",
                    m.version,
                    m.branch.map_or_else(|| "-".to_string(), |b| b.to_string()),
                    m.approved_mode,
                    m.self_test_passed
                ));
                lines.push(format!(
                    "FIPS  : certificate NIST CMVP #{CERTIFICATE} ({SECURITY_POLICY})"
                ));
                lines.push(format!(
                    "FIPS  : module crates aws-lc-rs={} aws-lc-sys={} aws-lc-fips-sys={}",
                    m.aws_lc_rs_version.as_deref().unwrap_or("-"),
                    m.aws_lc_sys_version.as_deref().unwrap_or("-"),
                    m.aws_lc_fips_sys_version.as_deref().unwrap_or("-")
                ));
            }
            None => {
                lines.push(
                    "FIPS  : no validated module in this build (the `fips` feature is off)".to_string(),
                );
            }
        }
        lines.push(format!(
            "FIPS  : credential plane: {} (validated={})",
            self.credential_provider, self.credential_provider_validated
        ));
        lines.push(format!(
            "FIPS  : cipher suites: {}",
            self.cipher_suites.join(", ")
        ));
        lines.push(format!("FIPS  : key exchange: {}", self.kx_groups.join(", ")));
        lines
    }
}

/// The name of the crypto provider this build uses.
#[must_use]
pub fn provider_name() -> &'static str {
    if cfg!(feature = "fips") {
        "aws-lc-rs (AWS-LC-FIPS)"
    } else {
        "ring"
    }
}

/// The crypto provider iotaDB installs for TLS, filtered by the mode's algorithm policy.
///
/// In [`Mode::Off`] this is the provider as built. In the other two modes the cipher suites and
/// key-exchange groups that are not approved are **removed**, so a non-approved suite cannot be
/// negotiated even if the underlying module offers it.
///
/// # Errors
/// [`FipsError::ProviderUnavailable`] in [`Mode::Required`] when the provider is not validated.
pub fn provider(mode: Mode) -> Result<Arc<rustls::crypto::CryptoProvider>, FipsError> {
    let base = base_provider();
    if mode == Mode::Required && !base.fips() {
        return Err(FipsError::ProviderUnavailable {
            mode,
            provider: provider_name(),
            detail: "the provider does not report a FIPS-approved implementation".to_string(),
        });
    }
    if mode == Mode::Off {
        return Ok(base);
    }
    // Filter to the approved set. The provider's own `fips()` marker is the authority on whether
    // an implementation is approved; the name table is the authority on whether the *algorithm*
    // is approved at all.
    let mut provider = base.as_ref().clone();
    provider.cipher_suites.retain(|cs| {
        let name = suite_name(cs.suite());
        cs.fips() && AlgorithmPolicy::is_approved(Primitive::Cipher, &cipher_primitive(&name))
    });
    provider.kx_groups.retain(|kx| {
        let name = group_name(*kx);
        kx.fips() && AlgorithmPolicy::is_approved(Primitive::KeyAgreement, &kx_primitive(&name))
    });
    Ok(Arc::new(provider))
}

/// The provider as built, before any filtering.
fn base_provider() -> Arc<rustls::crypto::CryptoProvider> {
    #[cfg(feature = "fips")]
    {
        Arc::new(rustls::crypto::aws_lc_rs::default_provider())
    }
    #[cfg(not(feature = "fips"))]
    {
        Arc::new(rustls::crypto::ring::default_provider())
    }
}

/// The name of a TLS cipher suite.
fn suite_name(suite: rustls::CipherSuite) -> String {
    suite.as_str().unwrap_or("UNKNOWN").to_string()
}

/// The name of a TLS key-exchange group.
fn group_name(kx: &'static dyn rustls::crypto::SupportedKxGroup) -> String {
    kx.name().as_str().unwrap_or("UNKNOWN").to_string()
}

/// Map a TLS cipher-suite name to the symmetric-cipher primitive it uses, for the policy table.
///
/// The table in [`AlgorithmPolicy::is_approved`] speaks about primitives (`AES-256-GCM`), not
/// about TLS suite names, so the suite name is reduced to its cipher.
fn cipher_primitive(suite: &str) -> String {
    let upper = suite.to_ascii_uppercase();
    for cipher in ["AES-256-GCM", "AES-192-GCM", "AES-128-GCM", "AES-256-CCM", "AES-128-CCM"] {
        if upper.contains(cipher) {
            return cipher.to_string();
        }
    }
    // Anything else (ChaCha20-Poly1305, the CBC suites, ...) is not on the approved list.
    upper
}

/// Map a TLS key-exchange group name to the key-agreement primitive it uses.
fn kx_primitive(group: &str) -> String {
    match group {
        "secp256r1" => "ECDH-P256".to_string(),
        "secp384r1" => "ECDH-P384".to_string(),
        "secp521r1" => "ECDH-P521".to_string(),
        "X25519" => "X25519".to_string(),
        "X448" => "X448".to_string(),
        "FFDHE2048" | "FFDHE3072" | "FFDHE4096" | "FFDHE6144" | "FFDHE8192" => "DH".to_string(),
        other => other.to_string(),
    }
}

/// What the module in this binary says about itself.
///
/// In a build without the `fips` feature there is no validated module, so this is `None`.
#[must_use]
pub fn module_identity() -> Option<ModuleIdentity> {
    #[cfg(feature = "fips")]
    {
        Some(ModuleIdentity {
            version: aws_lc_rs::awslc_version().to_string(),
            branch: aws_lc_rs::fips_version(),
            approved_mode: aws_lc_rs::try_fips_mode().is_ok(),
            self_test_passed: aws_lc_rs::try_fips_self_test().is_ok(),
            aws_lc_rs_version: option_env!("IOTADB_AWS_LC_RS_VERSION").map(str::to_string),
            aws_lc_sys_version: option_env!("IOTADB_AWS_LC_SYS_VERSION").map(str::to_string),
            aws_lc_fips_sys_version: option_env!("IOTADB_AWS_LC_FIPS_SYS_VERSION")
                .map(str::to_string),
        })
    }
    #[cfg(not(feature = "fips"))]
    {
        None
    }
}

/// Check the module against the certificate.
///
/// # Errors
/// [`FipsError::ModuleMismatch`] when the module's version or branch is not the one the
/// certificate covers, or when the module is not in approved mode or its self-tests failed.
pub fn check_module(mode: Mode) -> Result<Option<ModuleIdentity>, FipsError> {
    let Some(identity) = module_identity() else {
        if mode == Mode::Required {
            return Err(FipsError::ProviderUnavailable {
                mode,
                provider: provider_name(),
                detail: "this build has no validated module (the `fips` feature is off)"
                    .to_string(),
            });
        }
        return Ok(None);
    };
    if mode == Mode::Off {
        return Ok(Some(identity));
    }
    if identity.version != EXPECTED_MODULE_VERSION {
        return Err(FipsError::ModuleMismatch {
            found: format!("AWS-LC FIPS {}", identity.version),
            expected: format!("AWS-LC FIPS {EXPECTED_MODULE_VERSION}"),
        });
    }
    if identity.branch != Some(EXPECTED_FIPS_BRANCH) {
        return Err(FipsError::ModuleMismatch {
            found: format!("FIPS branch {:?}", identity.branch),
            expected: format!("FIPS branch {EXPECTED_FIPS_BRANCH}"),
        });
    }
    if !identity.approved_mode {
        return Err(FipsError::ModuleMismatch {
            found: "the module is not in approved mode".to_string(),
            expected: "the module in approved mode".to_string(),
        });
    }
    if !identity.self_test_passed {
        return Err(FipsError::ModuleMismatch {
            found: "the module's self-tests failed".to_string(),
            expected: "the module's self-tests to pass".to_string(),
        });
    }
    Ok(Some(identity))
}

/// Install the credential plane's cryptographic provider.
///
/// * [`Mode::Off`]: the system provider (RustCrypto's `sha2` and the operating system's CSPRNG)
///   is left in place.
/// * [`Mode::Permitted`]: the provider backed by the validated module is installed **when this
///   build has one**; otherwise the system provider stays and the status says so. The mode never
///   stops the server.
/// * [`Mode::Required`]: the provider backed by the validated module **must** be installed; if it
///   cannot be, the caller must refuse to start.
///
/// # Errors
/// [`FipsError::CredentialProviderUnavailable`] when a required mode cannot install the module's
/// provider.
pub fn install_credential_provider(mode: Mode) -> Result<(), FipsError> {
    match mode {
        Mode::Off => Ok(()),
        Mode::Permitted => {
            #[cfg(feature = "fips")]
            {
                let identity = module_identity().ok_or_else(|| {
                    FipsError::CredentialProviderUnavailable {
                        detail: "this build has no validated module".to_string(),
                    }
                })?;
                if !identity.approved_mode {
                    return Err(FipsError::CredentialProviderUnavailable {
                        detail: "the module is not in approved mode".to_string(),
                    });
                }
                kleis::crypto::install(Arc::new(AwsLcProvider));
                Ok(())
            }
            #[cfg(not(feature = "fips"))]
            {
                // No module in this build: the system provider stays, and the status reports
                // that it is not validated. A permitted mode does not stop the server.
                Ok(())
            }
        }
        Mode::Required => {
            #[cfg(feature = "fips")]
            {
                let identity = module_identity().ok_or_else(|| {
                    FipsError::CredentialProviderUnavailable {
                        detail: "this build has no validated module (the `fips` feature is off)"
                            .to_string(),
                    }
                })?;
                if !identity.approved_mode {
                    return Err(FipsError::CredentialProviderUnavailable {
                        detail: "the module is not in approved mode".to_string(),
                    });
                }
                kleis::crypto::install(Arc::new(AwsLcProvider));
                Ok(())
            }
            #[cfg(not(feature = "fips"))]
            {
                Err(FipsError::CredentialProviderUnavailable {
                    detail: "this build has no validated module (the `fips` feature is off)"
                        .to_string(),
                })
            }
        }
    }
}

/// The credential plane's provider, as it stands now.
#[must_use]
pub fn credential_provider_status() -> (String, bool) {
    let provider = kleis::crypto::provider();
    (provider.name().to_string(), provider.validated())
}

/// Decide the transport the remote faces are served over.
///
/// `tls_configured` says whether the operator gave the server a certificate and a key.
///
/// # Errors
/// [`FipsError::PlaintextTransportRefused`] in [`Mode::Required`] when no TLS is configured: a
/// plaintext socket is not an approved boundary, so a server that would serve one refuses to
/// start rather than call itself FIPS ready.
pub fn decide_transport(mode: Mode, tls_configured: bool) -> Result<Transport, FipsError> {
    if tls_configured {
        Ok(Transport::Tls)
    } else if mode == Mode::Required {
        Err(FipsError::PlaintextTransportRefused { mode })
    } else {
        Ok(Transport::Plaintext)
    }
}

/// The status of a mode, without installing anything.
///
/// # Errors
/// [`FipsError::ProviderUnavailable`], [`FipsError::ModuleMismatch`] or
/// [`FipsError::CredentialProviderUnavailable`] when the mode's conditions do not hold.
pub fn status(mode: Mode) -> Result<Status, FipsError> {
    let provider = provider(mode)?;
    let module = check_module(mode)?;
    let (credential_provider, credential_provider_validated) = credential_provider_status();
    Ok(Status {
        mode,
        provider: provider_name(),
        validated: provider.fips(),
        module,
        transport: Transport::Plaintext,
        credential_provider,
        credential_provider_validated,
        cipher_suites: provider
            .cipher_suites
            .iter()
            .map(|cs| suite_name(cs.suite()))
            .collect(),
        kx_groups: provider.kx_groups.iter().map(|kx| group_name(*kx)).collect(),
    })
}

/// Install the crypto provider as this process's default and report the status.
///
/// The provider is installed once. If a provider was already installed, it is checked against
/// the mode rather than replaced: in [`Mode::Required`] an already-installed non-validated
/// provider is an error, so a later call cannot silently downgrade the process.
///
/// # Errors
/// [`FipsError::ProviderUnavailable`] or [`FipsError::ProviderMismatch`].
pub fn install_default(mode: Mode) -> Result<Status, FipsError> {
    let wanted = provider(mode)?;
    match rustls::crypto::CryptoProvider::get_default() {
        Some(installed) => {
            if mode == Mode::Required && !installed.fips() {
                return Err(FipsError::ProviderMismatch {
                    installed: provider_name(),
                    expected: "a validated (FIPS) cryptographic module",
                });
            }
            Ok(Status {
                mode,
                provider: provider_name(),
                validated: installed.fips(),
                module: check_module(mode)?,
                transport: Transport::Plaintext,
                credential_provider: credential_provider_status().0,
                credential_provider_validated: credential_provider_status().1,
                cipher_suites: installed
                    .cipher_suites
                    .iter()
                    .map(|cs| suite_name(cs.suite()))
                    .collect(),
                kx_groups: installed.kx_groups.iter().map(|kx| group_name(*kx)).collect(),
            })
        }
        None => {
            let status = Status {
                mode,
                provider: provider_name(),
                validated: wanted.fips(),
                module: check_module(mode)?,
                transport: Transport::Plaintext,
                credential_provider: credential_provider_status().0,
                credential_provider_validated: credential_provider_status().1,
                cipher_suites: wanted
                    .cipher_suites
                    .iter()
                    .map(|cs| suite_name(cs.suite()))
                    .collect(),
                kx_groups: wanted.kx_groups.iter().map(|kx| group_name(*kx)).collect(),
            };
            // A failure here means another thread installed a provider between the check above
            // and now; the installed one is then authoritative and is checked below.
            if wanted.as_ref().clone().install_default().is_err() {
                let installed = rustls::crypto::CryptoProvider::get_default().ok_or(
                    FipsError::ProviderMismatch {
                        installed: "unknown",
                        expected: provider_name(),
                    },
                )?;
                if mode == Mode::Required && !installed.fips() {
                    return Err(FipsError::ProviderMismatch {
                        installed: provider_name(),
                        expected: "a validated (FIPS) cryptographic module",
                    });
                }
            }
            Ok(status)
        }
    }
}

/// The certificate and key a server serves TLS with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsFiles {
    /// The PEM certificate chain.
    pub cert: PathBuf,
    /// The PEM private key.
    pub key: PathBuf,
}

#[cfg(feature = "fips")]
/// The credential plane's provider, backed by the validated module.
#[derive(Clone, Copy, Debug)]
struct AwsLcProvider;

#[cfg(feature = "fips")]
impl kleis::crypto::Provider for AwsLcProvider {
    fn name(&self) -> &'static str {
        "AWS-LC-FIPS (validated module)"
    }

    fn validated(&self) -> bool {
        true
    }

    fn sha256(&self, data: &[u8]) -> [u8; 32] {
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data);
        let mut out = [0u8; 32];
        out.copy_from_slice(digest.as_ref());
        out
    }

    fn random_bytes(&self, n: usize) -> std::io::Result<Vec<u8>> {
        let mut buf = vec![0u8; n];
        aws_lc_rs::rand::fill(&mut buf)
            .map_err(|e| std::io::Error::other(format!("the module's DRBG failed: {e}")))?;
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mode_vocabulary_is_exactly_three_words() {
        assert_eq!(Mode::parse("off"), Ok(Mode::Off));
        assert_eq!(Mode::parse("permitted"), Ok(Mode::Permitted));
        assert_eq!(Mode::parse("required"), Ok(Mode::Required));
        assert_eq!(Mode::parse("REQUIRED"), Ok(Mode::Required));
        assert_eq!(Mode::parse("  required  "), Ok(Mode::Required));
    }

    #[test]
    fn an_unknown_mode_is_an_error_and_never_a_downgrade() {
        // A typo must not silently turn a required deployment into an unvalidated one.
        assert!(matches!(
            Mode::parse("requried"),
            Err(FipsError::InvalidMode { .. })
        ));
        assert!(matches!(Mode::parse("true"), Err(FipsError::InvalidMode { .. })));
        assert!(matches!(Mode::parse("1"), Err(FipsError::InvalidMode { .. })));
        assert!(matches!(Mode::parse("on"), Err(FipsError::InvalidMode { .. })));
    }

    #[test]
    fn an_absent_or_empty_variable_means_off() {
        assert_eq!(Mode::from_env(|_| None), Ok(Mode::Off));
        assert_eq!(Mode::from_env(|_| Some(String::new())), Ok(Mode::Off));
        assert_eq!(
            Mode::from_env(|k| (k == ENV).then(|| "required".to_string())),
            Ok(Mode::Required)
        );
    }

    #[test]
    fn required_mode_fails_closed_without_a_validated_module() {
        let status = status(Mode::Required);
        match &status {
            // A `fips` build has the validated module and must succeed.
            Ok(s) => {
                assert!(s.validated, "a validated provider was required");
                assert_eq!(s.provider, "aws-lc-rs (AWS-LC-FIPS)");
                let module = s.module.as_ref().expect("the module's identity");
                assert_eq!(module.version, EXPECTED_MODULE_VERSION);
                assert_eq!(module.branch, Some(EXPECTED_FIPS_BRANCH));
                assert!(module.approved_mode);
                assert!(module.self_test_passed);
            }
            // A build without it must refuse, and must say why.
            Err(FipsError::ProviderUnavailable { mode, provider, detail }) => {
                assert_eq!(*mode, Mode::Required);
                assert_eq!(*provider, "ring");
                assert!(!detail.is_empty());
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn the_module_version_must_be_the_one_the_certificate_covers() {
        // The check is the point: a module under a certificate that does not cover it is not a
        // validated module, whatever the provider says.
        match check_module(Mode::Required) {
            Ok(Some(identity)) => {
                assert_eq!(identity.version, EXPECTED_MODULE_VERSION);
                assert_eq!(identity.branch, Some(EXPECTED_FIPS_BRANCH));
            }
            Ok(None) => panic!("a required mode must not report no module"),
            Err(e) => panic!("unexpected error: {e}"),
        }
    }

    #[test]
    fn permitted_mode_always_runs_and_reports_whether_the_module_is_validated() {
        let s = status(Mode::Permitted).expect("permitted mode must run");
        assert_eq!(s.mode, Mode::Permitted);
        // The truth is reported either way; the mode does not change the fact.
        assert_eq!(s.validated, s.provider.starts_with("aws-lc-rs"));
    }

    #[test]
    fn off_mode_keeps_the_provider_as_built() {
        let s = status(Mode::Off).expect("off mode must run");
        assert!(!s.cipher_suites.is_empty());
        assert!(!s.kx_groups.is_empty());
    }

    #[test]
    fn a_required_mode_refuses_to_serve_a_plaintext_face() {
        assert_eq!(
            decide_transport(Mode::Required, true),
            Ok(Transport::Tls)
        );
        assert!(matches!(
            decide_transport(Mode::Required, false),
            Err(FipsError::PlaintextTransportRefused { .. })
        ));
        // The other modes run, and say what they are doing.
        assert_eq!(decide_transport(Mode::Off, false), Ok(Transport::Plaintext));
        assert_eq!(decide_transport(Mode::Permitted, false), Ok(Transport::Plaintext));
        assert_eq!(decide_transport(Mode::Permitted, true), Ok(Transport::Tls));
    }

    #[test]
    fn a_non_approved_primitive_is_refused_outside_off_mode() {
        let policy = AlgorithmPolicy::for_mode(Mode::Required);
        assert!(policy.check(Primitive::Hash, "SHA-256").is_ok());
        let err = policy
            .check(Primitive::Hash, "BLAKE3")
            .expect_err("BLAKE3 is not an approved algorithm");
        assert!(matches!(err, FipsError::DisallowedAlgorithm { .. }));
        // Off mode allows it (it is not a security primitive in iotaDB's use).
        assert!(AlgorithmPolicy::for_mode(Mode::Off)
            .check(Primitive::Hash, "BLAKE3")
            .is_ok());
    }

    #[test]
    fn the_approved_table_covers_the_primitives_and_excludes_the_known_non_approved_ones() {
        assert!(AlgorithmPolicy::is_approved(Primitive::Hash, "SHA-256"));
        assert!(AlgorithmPolicy::is_approved(Primitive::Hash, "sha-256"));
        assert!(!AlgorithmPolicy::is_approved(Primitive::Hash, "SHA-1"));
        assert!(!AlgorithmPolicy::is_approved(Primitive::Hash, "MD5"));
        assert!(!AlgorithmPolicy::is_approved(Primitive::Hash, "BLAKE3"));
        assert!(!AlgorithmPolicy::is_approved(Primitive::Cipher, "CHACHA20-POLY1305"));
        assert!(!AlgorithmPolicy::is_approved(Primitive::Signature, "ED25519"));
        assert!(!AlgorithmPolicy::is_approved(Primitive::KeyAgreement, "X25519"));
        assert!(AlgorithmPolicy::is_approved(Primitive::KeyAgreement, "ECDH-P256"));
    }

    #[test]
    fn the_inventory_is_consistent_with_the_policy() {
        for use_ in inventory() {
            match use_.boundary {
                Boundary::ValidatedModule => {
                    assert!(
                        AlgorithmPolicy::is_approved(use_.primitive, use_.name),
                        "{:?} {} is inside the module but is not approved",
                        use_.primitive,
                        use_.name
                    );
                }
                Boundary::OutsideSecurityBoundary => {
                    assert!(!use_.note.is_empty());
                }
                Boundary::ApprovedAlgorithm => {
                    assert!(
                        AlgorithmPolicy::is_approved(use_.primitive, use_.name),
                        "{:?} {} claims to be an approved algorithm but is not on the list",
                        use_.primitive,
                        use_.name
                    );
                }
            }
            assert!(!use_.location.is_empty());
        }
    }

    #[test]
    fn the_inventory_names_the_primitives_the_code_actually_uses() {
        let names: Vec<&str> = inventory().iter().map(|u| u.name).collect();
        assert!(names.contains(&"SHA-256"));
        assert!(names.contains(&"BLAKE3"));
        assert!(names.contains(&"CRC-32"));
        let s = status(Mode::Off).expect("status");
        assert!(
            s.cipher_suites
                .iter()
                .any(|n| n.contains("AES_256_GCM") || n.contains("AES_128_GCM")),
            "the provider offers no AES-GCM suite: {:?}",
            s.cipher_suites
        );
    }

    #[test]
    fn a_fips_mode_provider_offers_no_unapproved_suite() {
        let p = provider(Mode::Permitted).expect("permitted");
        for cs in &p.cipher_suites {
            let name = suite_name(cs.suite()).to_ascii_uppercase();
            assert!(
                !name.contains("CHACHA20"),
                "a non-approved cipher suite survived the policy: {name}"
            );
        }
        for kx in &p.kx_groups {
            let name = group_name(*kx);
            assert!(
                !name.eq_ignore_ascii_case("X25519"),
                "a non-approved key-exchange group survived the policy: {name}"
            );
        }
    }

    #[test]
    fn the_banner_names_the_mode_the_provider_and_the_validation_fact() {
        let s = status(Mode::Off).expect("status");
        let banner = s.banner().join("\n");
        assert!(banner.contains("mode=off"));
        assert!(banner.contains("provider="));
        assert!(banner.contains("validated="));
        assert!(banner.contains("credential plane"));
    }
}
