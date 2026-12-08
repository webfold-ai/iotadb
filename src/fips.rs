//! FIPS 140-3 evidence, runtime indicators and fail-closed policy for iotaDB.
//!
//! This module does **not** establish that the current iotaDB build uses a CMVP-validated
//! cryptographic module. NIST CMVP certificate #5595 names AWS-LC FIPS 4.0.0 and a specific
//! source archive. The resolved `aws-lc-fips-sys 0.14.4` crate vendors AWS-LC FIPS 4.2.0; its
//! source tree differs from the certificate's archive. A crate version, `CryptoProvider::fips()`
//! marker, approved-mode indicator, self-test or KAT is not evidence that the binary contains the
//! certified module.
//!
//! The `fips` cargo feature selects an AWS-LC FIPS **candidate** provider. In the currently
//! resolved graph, `IOTADB_FIPS=required` refuses to start because exact source identity is not
//! established. `permitted` explicitly falls back to ring for TLS and the system provider for
//! credentials, and reports that it is not an in-process FIPS boundary. This is intentionally
//! distinct from a future build whose module source, build configuration and runtime can all be
//! matched to the CMVP record.
//!
//! ```sh
//! cargo build --release -p iotadb-server --features iotadb/fips
//! ```
//!
//! That command enables the candidate dependency; it is **not** a validated-module build claim.
//! Even a fully satisfied in-process status would not certify iotaDB or a deployment: platform,
//! linking, build procedure and operational evidence remain external. See `docs/FIPS.md` for the
//! source identities, hashes and evidence gap.
//!
//! # The mode
//!
//! [`Mode`] is read from [`ENV`] (`IOTADB_FIPS`). Unknown values are errors, never silent
//! downgrades:
//!
//! | value | meaning |
//! |---|---|
//! | `off` (default) | no FIPS requirement; use the provider compiled into the binary |
//! | `permitted` | use the candidate only when exact identity/runtime checks pass; otherwise run with an explicit non-FIPS fallback |
//! | `required` | refuse unless module/source/runtime, credential, TLS provider/transport and complete crypto-path inventory checks pass |
//!
//! # The algorithm policy
//!
//! When exact module identity is established, [`provider`] filters TLS cipher suites and
//! key-exchange groups to the approved set. In current `permitted` mode the candidate does not
//! match, so ring is used without being misrepresented as FIPS-approved. The policy also names
//! non-security primitives (BLAKE3 content addressing and CRC-32 framing) in [`inventory`].
//!
//! # The inventory
//!
//! [`inventory`] lists primitives and implementation locations. Its `ModuleImplementation`
//! class means a primitive is provided by the AWS-LC implementation candidate; it does **not**
//! imply that the exact implementation is covered by certificate #5595. `ApprovedAlgorithm`
//! means an approved algorithm in a separate implementation; `OutsideSecurityBoundary` means a
//! non-approved primitive used only for a non-security purpose. The runtime status reports the
//! source/identity match, approved-mode indicator, self-test indicator, TLS provider, credential
//! provider, transport and in-process result separately.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// The environment variable that selects iotaDB's FIPS mode.
pub const ENV: &str = "IOTADB_FIPS";

/// The CMVP reference used for identity checks; the current build is not verified against it.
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

/// The AWS-LC source commit named by the #5595 Security Policy (reference artifact, §11.1).
pub const VALIDATED_SOURCE_COMMIT: &str = "1276fc7d9cd0f509000294e9657914c3a23e65d2";

/// The SHA-256 of the source archive named by the #5595 Security Policy (§11.1).
pub const VALIDATED_SOURCE_SHA256: &str =
    "33b5443d2213bfca45071b300daeb45decf13e3b46f726890b48d6267968f049";

/// The module version string the certificate covers: `AWS-LC FIPS 4.0.0`.
///
/// The runtime reports the trailing version token (`4.0.0`) through `awslc_version()`; the
/// module identifier `AWS-LC FIPS` is fixed by the library build.
pub const EXPECTED_MODULE_VERSION: &str = "4.0.0";

/// The FIPS branch number the certificate covers.
pub const EXPECTED_FIPS_BRANCH: u32 = 4;

/// Whether every security-relevant crypto call path has been audited against the intended FIPS
/// boundary. This remains false: `src/s3_loop.rs` constructs a ring TLS client directly, and
/// other outbound/security-sensitive call paths have not been reconciled to the candidate.
/// Required mode must not start until this inventory is complete.
pub const CRYPTO_PATHS_REVIEWED: bool = false;

/// The FIPS mode iotaDB runs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// No FIPS requirement. This is the default.
    Off,
    /// Use the AWS-LC candidate only when exact identity/source/runtime checks pass; otherwise
    /// run with the explicit ring and system-crypto fallback, reported in the banner.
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
    /// The candidate module identity/source does not match the certificate artifact.
    ModuleMismatch {
        /// What the module reported.
        found: String,
        /// What the certificate covers.
        expected: String,
    },
    /// The in-process security-relevant crypto path inventory is incomplete.
    BoundaryIncomplete {
        /// The known path or evidence that remains open.
        detail: &'static str,
    },
    /// The credential plane could not be put inside the exact source-matched module.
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
                "FIPS mode {mode} requires an exact CMVP module/source/runtime match, but this \
                 build's provider is {provider}: {detail}. Enabling the `fips` feature selects a \
                 candidate; it does not establish certificate coverage."
            ),
            FipsError::ModuleMismatch { found, expected } => write!(
                f,
                "the cryptographic candidate in this binary reports {found}, but NIST CMVP \
                 #{CERTIFICATE} requires {expected}. A crate/version string, provider marker, \
                 approved-mode indicator or self-test does not establish source identity or \
                 certificate coverage."
            ),
            FipsError::BoundaryIncomplete { detail } => write!(
                f,
                "FIPS mode required cannot start with an incomplete in-process crypto boundary: {detail}"
            ),
            FipsError::CredentialProviderUnavailable { detail } => write!(
                f,
                "the credential plane could not be put inside the exact source-matched module: {detail}"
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
            Primitive::Hash => &[
                "SHA-224", "SHA-256", "SHA-384", "SHA-512", "SHA3-256", "SHA3-384", "SHA3-512",
            ],
            Primitive::Mac => &[
                "HMAC-SHA-224",
                "HMAC-SHA-256",
                "HMAC-SHA-384",
                "HMAC-SHA-512",
                "CMAC-AES-128",
                "CMAC-AES-192",
                "CMAC-AES-256",
                "GMAC-AES-128",
                "GMAC-AES-192",
                "GMAC-AES-256",
            ],
            Primitive::Cipher => &[
                "AES-128-GCM",
                "AES-192-GCM",
                "AES-256-GCM",
                "AES-128-CCM",
                "AES-192-CCM",
                "AES-256-CCM",
                "AES-128-CBC",
                "AES-192-CBC",
                "AES-256-CBC",
                "AES-128-CTR",
                "AES-192-CTR",
                "AES-256-CTR",
            ],
            Primitive::Signature => &[
                "ECDSA-P256",
                "ECDSA-P384",
                "ECDSA-P521",
                "RSA-PKCS1",
                "RSA-PSS",
            ],
            Primitive::KeyAgreement => &["ECDH-P256", "ECDH-P384", "ECDH-P521", "DH"],
            // The AWS-LC candidate's randomness source is its own DRBG. The operating system's
            // CSPRNG is outside the module and is an entropy *source*, not an algorithm; it is
            // listed separately. Candidate use is not a CMVP identity claim.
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
    /// Computed by the AWS-LC implementation candidate; CMVP source identity is separate.
    ModuleImplementation,
    /// An approved algorithm, but in an implementation that is not a validated module.
    ApprovedAlgorithm,
    /// Not an approved algorithm, and not used as a security primitive.
    OutsideSecurityBoundary,
}

impl fmt::Display for Boundary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Boundary::ModuleImplementation => {
                "crypto-module implementation candidate (CMVP match unproven)"
            }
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

/// The crypto primitive uses currently tracked by iotaDB's FIPS inventory.
///
/// This list is **not complete**: `src/s3_loop.rs` constructs a ring TLS client directly, and
/// other outbound/security-sensitive paths have not all been reconciled. The status therefore
/// keeps [`CRYPTO_PATHS_REVIEWED`] false and `required` refuses until that audit is complete.
/// Tests check the listed entries against [`AlgorithmPolicy`], but that does not prove the
/// inventory covers every call path.
pub fn inventory() -> &'static [PrimitiveUse] {
    &[
        PrimitiveUse {
            primitive: Primitive::Hash,
            name: "SHA-256",
            location: "auth/kleis/src/sha256.rs (API-key digest) — kleis::crypto",
            boundary: Boundary::ApprovedAlgorithm,
            note: "FIPS 180-4 via RustCrypto's sha2; current permitted mode keeps this because the AWS-LC candidate is unmatched",
        },
        PrimitiveUse {
            primitive: Primitive::Hash,
            name: "SHA-256",
            location: "src/memory (sha2 crate) — record digests",
            boundary: Boundary::ApprovedAlgorithm,
            note: "FIPS 180-4 via RustCrypto's sha2; outside the AWS-LC candidate implementation",
        },
        PrimitiveUse {
            primitive: Primitive::Hash,
            name: "SHA-256",
            location: "src/ontology/trust_safety.rs, src/codeface_git.rs",
            boundary: Boundary::ApprovedAlgorithm,
            note: "FIPS 180-4 via RustCrypto's sha2; outside the AWS-LC candidate implementation",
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
            boundary: Boundary::ModuleImplementation,
            note: "AWS-LC candidate DRBG in a `fips` build; current candidate is not source-matched to CMVP #5595",
        },
        PrimitiveUse {
            primitive: Primitive::Randomness,
            name: "DRBG",
            location: "auth/kleis/src/crypto.rs — API-key and secret tokens",
            boundary: Boundary::ModuleImplementation,
            note: "AWS-LC candidate DRBG only in an exact source-matched build; current permitted mode uses the system provider",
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
            boundary: Boundary::ModuleImplementation,
            note: "AWS-LC candidate TLS 1.3 suites only after source/runtime checks; current candidate is refused by required mode",
        },
        PrimitiveUse {
            primitive: Primitive::KeyAgreement,
            name: "ECDH-P256",
            location: "TLS — rustls key exchange groups",
            boundary: Boundary::ModuleImplementation,
            note: "AWS-LC candidate NIST-curve groups only after source/runtime checks; current permitted mode uses ring fallback",
        },
        PrimitiveUse {
            primitive: Primitive::Signature,
            name: "ECDSA-P256",
            location: "TLS certificate and handshake signatures",
            boundary: Boundary::ModuleImplementation,
            note: "AWS-LC candidate signature implementation; current source tree is not matched to CMVP #5595",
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

/// What the AWS-LC candidate in this binary says about itself, plus the resolved crate identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleIdentity {
    /// The module version token reported by `awslc_version()`; it must be `4.0.0` for #5595.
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
    /// The resolved crates.io archive checksum for `aws-lc-fips-sys`.
    pub aws_lc_fips_sys_checksum: Option<String>,
    /// Whether the exact vendored source was matched to the source archive named by the CMVP
    /// Security Policy. This is explicitly `false` for the currently resolved 0.14.4 crate.
    pub source_tree_matches_certificate: bool,
}

/// The transport the server configures for its remote faces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Plain TCP.
    Plaintext,
    /// TLS, through the provider selected and installed by iotaDB; this is not a validation claim.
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

/// The crypto provider iotaDB installs for TLS, and the facts it can prove in-process.
///
/// None of these fields is a CMVP certification of iotaDB or a deployment. In particular,
/// `module_version_matches_certificate` is a version/branch check only; the source-tree field
/// records whether the actual vendored source was matched to the Security Policy's artifact.
#[derive(Clone, Debug)]
pub struct Status {
    /// The mode this status describes.
    pub mode: Mode,
    /// The provider actually selected (including the explicit ring fallback in permitted mode).
    pub provider: &'static str,
    /// Whether rustls' provider marker says the selected provider uses FIPS cryptography.
    pub provider_fips_marker: bool,
    /// Whether this process installed the provider selected by iotaDB before TLS configuration.
    /// A preinstalled rustls provider cannot be identified from its `fips()` marker alone.
    pub tls_provider_identity_verified: bool,
    /// What the module in this binary says about itself.
    pub module: Option<ModuleIdentity>,
    /// Whether the module version and branch match the CMVP certificate's module identity.
    pub module_version_matches_certificate: bool,
    /// Whether the source tree and build identity have been matched to the certificate. False
    /// for the current crates.io candidate.
    pub source_tree_matches_certificate: bool,
    /// Whether the module reports approved runtime mode.
    pub approved_mode: bool,
    /// Whether the module self-tests passed.
    pub self_test_passed: bool,
    /// Whether all security-relevant crypto call paths have been audited against this boundary.
    pub crypto_paths_reviewed: bool,
    /// The transport the remote faces are served over.
    pub transport: Transport,
    /// Whether the in-process cryptographic boundary conditions all hold. This is not a
    /// deployment certification; platform/build/operations evidence remains external.
    pub in_process_boundary_satisfied: bool,
    /// The credential plane's cryptographic provider.
    pub credential_provider: String,
    /// Whether the credential plane's provider is inside the exact candidate module.
    pub credential_provider_module_backed: bool,
    /// The cipher suites the installed provider offers, by name.
    pub cipher_suites: Vec<String>,
    /// The key-exchange groups the installed provider offers, by name.
    pub kx_groups: Vec<String>,
}

impl Status {
    /// Set the actual transport after the TLS configuration is selected, then recompute the
    /// in-process boundary result. A plaintext/permitted server can never print a ready label.
    pub fn set_transport(&mut self, transport: Transport) {
        self.transport = transport;
        self.in_process_boundary_satisfied = self.mode != Mode::Off
            && self.tls_provider_identity_verified
            && self.module_version_matches_certificate
            && self.source_tree_matches_certificate
            && self.approved_mode
            && self.self_test_passed
            && self.crypto_paths_reviewed
            && self.provider_fips_marker
            && self.credential_provider_module_backed
            && self.transport == Transport::Tls;
    }

    /// One line per fact, for the server's startup banner.
    #[must_use]
    pub fn banner(&self) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(format!(
            "FIPS  : mode={} tls-provider={} provider-fips-marker={} provider-identity-verified={} crypto-paths-reviewed={} transport={} in-process-boundary-satisfied={}",
            self.mode,
            self.provider,
            self.provider_fips_marker,
            self.tls_provider_identity_verified,
            self.crypto_paths_reviewed,
            self.transport,
            self.in_process_boundary_satisfied
        ));
        match &self.module {
            Some(m) => {
                lines.push(format!(
                    "FIPS  : module AWS-LC FIPS {} branch={} module-version-matches-cmvp={} source-matches-cmvp={} approved-mode={} self-test={}",
                    m.version,
                    m.branch.map_or_else(|| "-".to_string(), |b| b.to_string()),
                    self.module_version_matches_certificate,
                    self.source_tree_matches_certificate,
                    m.approved_mode,
                    m.self_test_passed
                ));
                lines.push(format!(
                    "FIPS  : CMVP reference #{CERTIFICATE} ({SECURITY_POLICY}); a reference is not a certification claim for iotaDB"
                ));
                lines.push(format!(
                    "FIPS  : resolved crates aws-lc-rs={} aws-lc-sys={} aws-lc-fips-sys={} crate-sha256={}",
                    m.aws_lc_rs_version.as_deref().unwrap_or("-"),
                    m.aws_lc_sys_version.as_deref().unwrap_or("-"),
                    m.aws_lc_fips_sys_version.as_deref().unwrap_or("-"),
                    m.aws_lc_fips_sys_checksum.as_deref().unwrap_or("-")
                ));
            }
            None => {
                lines.push(
                    "FIPS  : no AWS-LC-FIPS module candidate is present (the `fips` feature is off)".to_string(),
                );
            }
        }
        lines.push(format!(
            "FIPS  : credential plane provider={} module-backed={}",
            self.credential_provider, self.credential_provider_module_backed
        ));
        lines.push(format!(
            "FIPS  : cipher suites: {}",
            self.cipher_suites.join(", ")
        ));
        lines.push(format!(
            "FIPS  : key exchange: {}",
            self.kx_groups.join(", ")
        ));
        lines.push("FIPS  : in-process checks are not CMVP certification; platform/build/operations evidence remains external".to_string());
        lines
    }
}

/// The provider compiled into the binary. The FIPS build uses the AWS-LC FIPS branch, but the
/// resolved Rust crate is currently an **unmatched candidate**, not a module proven to be the
/// one certificate #5595 covers.
#[must_use]
pub fn provider_name() -> &'static str {
    if cfg!(feature = "fips") {
        "aws-lc-rs (AWS-LC-FIPS candidate)"
    } else {
        "ring"
    }
}

fn selected_provider_name(mode: Mode) -> &'static str {
    #[cfg(feature = "fips")]
    if mode == Mode::Permitted
        && (!module_identity()
            .as_ref()
            .is_some_and(|m| module_matches_cmvp_identity(m) && module_runtime_is_approved(m))
            || !base_provider().fips())
    {
        return "ring (explicit permitted-mode fallback)";
    }
    let _ = mode;
    provider_name()
}

/// Whether this candidate's version, branch and build-script source-match marker agree with
/// the #5595 source identity.
///
/// This is intentionally narrower than a certification claim: build flags, linking, platform
/// and operations are separate evidence, and the current candidate's source-match marker is false.
fn module_matches_cmvp_identity(identity: &ModuleIdentity) -> bool {
    identity.version == EXPECTED_MODULE_VERSION
        && identity.branch == Some(EXPECTED_FIPS_BRANCH)
        && identity.source_tree_matches_certificate
}

fn module_runtime_is_approved(identity: &ModuleIdentity) -> bool {
    identity.approved_mode && identity.self_test_passed
}

fn check_crypto_paths_reviewed() -> Result<(), FipsError> {
    if CRYPTO_PATHS_REVIEWED {
        Ok(())
    } else {
        Err(FipsError::BoundaryIncomplete {
            detail: "src/s3_loop.rs constructs a ring TLS client directly and the full security-relevant crypto path inventory is not complete",
        })
    }
}

fn filter_approved_provider(
    mut provider: rustls::crypto::CryptoProvider,
) -> rustls::crypto::CryptoProvider {
    provider.cipher_suites.retain(|cs| {
        let name = suite_name(cs.suite());
        cs.fips() && AlgorithmPolicy::is_approved(Primitive::Cipher, &cipher_primitive(&name))
    });
    provider.kx_groups.retain(|kx| {
        let name = group_name(*kx);
        kx.fips() && AlgorithmPolicy::is_approved(Primitive::KeyAgreement, &kx_primitive(&name))
    });
    provider
}

/// The crypto provider iotaDB installs for TLS.
///
/// * `off` uses the provider compiled into the binary.
/// * `permitted` uses the candidate provider only when its identity and source are matched; in
///   this current dependency graph it explicitly falls back to ring instead of installing an
///   empty provider or calling the candidate certified.
/// * `required` refuses unless the exact source/identity/runtime checks pass, then filters to the
///   approved algorithms.
///
/// # Errors
/// [`FipsError::ProviderUnavailable`], [`FipsError::ModuleMismatch`] or
/// [`FipsError::BoundaryIncomplete`] in `required` mode.
pub fn provider(mode: Mode) -> Result<Arc<rustls::crypto::CryptoProvider>, FipsError> {
    let base = base_provider();
    match mode {
        Mode::Off => Ok(base),
        Mode::Permitted => {
            let candidate_matches = module_identity()
                .as_ref()
                .is_some_and(|m| module_matches_cmvp_identity(m) && module_runtime_is_approved(m));
            if candidate_matches && base.fips() {
                Ok(Arc::new(filter_approved_provider(base.as_ref().clone())))
            } else {
                // Explicit, observable non-FIPS fallback. A ring provider is not filtered by
                // FIPS-only markers (which would otherwise remove every suite and group).
                Ok(Arc::new(rustls::crypto::ring::default_provider()))
            }
        }
        Mode::Required => {
            check_module(Mode::Required)?;
            if !base.fips() {
                return Err(FipsError::ProviderUnavailable {
                    mode,
                    provider: provider_name(),
                    detail: "the provider does not report a FIPS-approved implementation"
                        .to_string(),
                });
            }
            Ok(Arc::new(filter_approved_provider(base.as_ref().clone())))
        }
    }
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
    for cipher in [
        "AES-256-GCM",
        "AES-192-GCM",
        "AES-128-GCM",
        "AES-256-CCM",
        "AES-128-CCM",
    ] {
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

/// What the AWS-LC candidate in this binary reports.
///
/// In a build without the `fips` feature there is no AWS-LC candidate, so this is `None`.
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
            aws_lc_fips_sys_checksum: option_env!("IOTADB_AWS_LC_FIPS_SYS_CHECKSUM")
                .map(str::to_string),
            source_tree_matches_certificate: option_env!("IOTADB_AWS_LC_FIPS_SOURCE_MATCH")
                == Some("true"),
        })
    }
    #[cfg(not(feature = "fips"))]
    {
        None
    }
}

/// Check what the module can establish in this process.
///
/// `permitted` reports the candidate identity even when it is not the certified source, so the
/// banner can show the exact mismatch while using the explicit ring/system fallback. `required`
/// refuses every mismatch and every incomplete runtime check.
///
/// # Errors
/// [`FipsError::ProviderUnavailable`], [`FipsError::ModuleMismatch`] or
/// [`FipsError::BoundaryIncomplete`] in `required` mode.
pub fn check_module(mode: Mode) -> Result<Option<ModuleIdentity>, FipsError> {
    let Some(identity) = module_identity() else {
        if mode == Mode::Required {
            return Err(FipsError::ProviderUnavailable {
                mode,
                provider: provider_name(),
                detail: "this build has no AWS-LC-FIPS candidate (the `fips` feature is off)"
                    .to_string(),
            });
        }
        return Ok(None);
    };
    if mode != Mode::Required {
        return Ok(Some(identity));
    }
    if !module_matches_cmvp_identity(&identity) {
        return Err(FipsError::ModuleMismatch {
            found: format!(
                "AWS-LC FIPS {} branch={:?}, source_matches_certificate={}, aws-lc-fips-sys={:?}, crate_sha256={:?}",
                identity.version,
                identity.branch,
                identity.source_tree_matches_certificate,
                identity.aws_lc_fips_sys_version,
                identity.aws_lc_fips_sys_checksum
            ),
            expected: format!(
                "the exact AWS-LC FIPS {} source archive {} (CMVP #{CERTIFICATE})",
                EXPECTED_MODULE_VERSION, VALIDATED_SOURCE_SHA256
            ),
        });
    }
    if !module_runtime_is_approved(&identity) {
        return Err(FipsError::ModuleMismatch {
            found: format!(
                "approved_mode={}, self_test_passed={}",
                identity.approved_mode, identity.self_test_passed
            ),
            expected: "approved mode with passing module self-tests".to_string(),
        });
    }
    check_crypto_paths_reviewed()?;
    Ok(Some(identity))
}

/// Install the credential plane's cryptographic provider.
///
/// * [`Mode::Off`]: the system provider (RustCrypto's `sha2` and the operating system's CSPRNG)
///   is left in place.
/// * [`Mode::Permitted`]: use the candidate only when its exact source identity and runtime
///   checks pass; otherwise install the system provider explicitly and report an unsatisfied
///   boundary. This mismatch does not stop the server.
/// * [`Mode::Required`]: require the exact source/runtime match before installing the candidate;
///   otherwise refuse to start.
///
/// # Errors
/// [`FipsError::ProviderUnavailable`], [`FipsError::ModuleMismatch`],
/// [`FipsError::BoundaryIncomplete`] or [`FipsError::CredentialProviderUnavailable`] in required
/// mode.
pub fn install_credential_provider(mode: Mode) -> Result<(), FipsError> {
    match mode {
        Mode::Off => {
            kleis::crypto::install(Arc::new(kleis::crypto::SystemProvider));
            Ok(())
        }
        Mode::Permitted => {
            #[cfg(feature = "fips")]
            {
                let use_candidate = module_identity().is_some_and(|identity| {
                    module_matches_cmvp_identity(&identity) && module_runtime_is_approved(&identity)
                });
                if use_candidate {
                    kleis::crypto::install(Arc::new(AwsLcProvider));
                } else {
                    // The resolved crate is an unmatched 4.2.0 candidate, not the 4.0.0 source
                    // named by CMVP #5595. Permitted mode runs explicitly with the system provider.
                    kleis::crypto::install(Arc::new(kleis::crypto::SystemProvider));
                }
                Ok(())
            }
            #[cfg(not(feature = "fips"))]
            {
                kleis::crypto::install(Arc::new(kleis::crypto::SystemProvider));
                Ok(())
            }
        }
        Mode::Required => {
            // This checks the version, branch, exact-source marker, approved-mode indicator and
            // module self-tests before any credential is read or minted.
            check_module(Mode::Required)?;
            #[cfg(feature = "fips")]
            {
                kleis::crypto::install(Arc::new(AwsLcProvider));
                Ok(())
            }
            #[cfg(not(feature = "fips"))]
            {
                Err(FipsError::CredentialProviderUnavailable {
                    detail:
                        "this build has no exact CMVP-matched module (the `fips` feature is off)"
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

/// Build a status from the selected provider and the candidate module identity.
fn status_for_provider(
    mode: Mode,
    provider_name: &'static str,
    provider: &rustls::crypto::CryptoProvider,
    tls_provider_identity_verified: bool,
) -> Result<Status, FipsError> {
    let module = check_module(mode)?;
    let module_version_matches_certificate = module.as_ref().is_some_and(|m| {
        m.version == EXPECTED_MODULE_VERSION && m.branch == Some(EXPECTED_FIPS_BRANCH)
    });
    let source_tree_matches_certificate = module
        .as_ref()
        .is_some_and(|m| m.source_tree_matches_certificate);
    let approved_mode = module.as_ref().is_some_and(|m| m.approved_mode);
    let self_test_passed = module.as_ref().is_some_and(|m| m.self_test_passed);
    let (credential_provider, credential_provider_module_backed) = credential_provider_status();
    Ok(Status {
        mode,
        provider: provider_name,
        provider_fips_marker: provider.fips(),
        tls_provider_identity_verified,
        module,
        module_version_matches_certificate,
        source_tree_matches_certificate,
        approved_mode,
        self_test_passed,
        crypto_paths_reviewed: CRYPTO_PATHS_REVIEWED,
        transport: Transport::Plaintext,
        in_process_boundary_satisfied: false,
        credential_provider,
        credential_provider_module_backed,
        cipher_suites: provider
            .cipher_suites
            .iter()
            .map(|cs| suite_name(cs.suite()))
            .collect(),
        kx_groups: provider
            .kx_groups
            .iter()
            .map(|kx| group_name(*kx))
            .collect(),
    })
}

/// The status of a mode, without installing anything.
///
/// `permitted` may return an unmatched module identity, but its status separates that candidate
/// from the provider actually selected and marks the in-process boundary unsatisfied.
///
/// # Errors
/// [`FipsError::ProviderUnavailable`], [`FipsError::ModuleMismatch`] or
/// [`FipsError::BoundaryIncomplete`] when `required` cannot be satisfied.
pub fn status(mode: Mode) -> Result<Status, FipsError> {
    let provider = provider(mode)?;
    status_for_provider(mode, selected_provider_name(mode), &provider, false)
}

/// Install the crypto provider as this process's default and report the status.
///
/// In `required` mode, refuse a provider that was installed before iotaDB could establish which
/// provider it is. A rustls `fips()` marker alone cannot identify its module, source or build.
///
/// # Errors
/// [`FipsError::ProviderUnavailable`], [`FipsError::ModuleMismatch`],
/// [`FipsError::BoundaryIncomplete`] or [`FipsError::ProviderMismatch`].
pub fn install_default(mode: Mode) -> Result<Status, FipsError> {
    let wanted = provider(mode)?;
    let selected_name = selected_provider_name(mode);
    if let Some(installed) = rustls::crypto::CryptoProvider::get_default() {
        if mode == Mode::Required {
            return Err(FipsError::ProviderMismatch {
                installed: "preinstalled rustls provider (identity not verified)",
                expected: "the provider selected and installed by iotaDB before TLS setup",
            });
        }
        return status_for_provider(
            mode,
            "preinstalled rustls provider (identity not verified)",
            installed,
            false,
        );
    }
    let mut status = status_for_provider(mode, selected_name, &wanted, true)?;
    if wanted.as_ref().clone().install_default().is_err() {
        let installed =
            rustls::crypto::CryptoProvider::get_default().ok_or(FipsError::ProviderMismatch {
                installed: "unknown",
                expected: selected_name,
            })?;
        if mode == Mode::Required {
            return Err(FipsError::ProviderMismatch {
                installed: "racing preinstalled rustls provider (identity not verified)",
                expected: "the provider selected and installed by iotaDB before TLS setup",
            });
        }
        return status_for_provider(
            mode,
            "preinstalled rustls provider (identity not verified)",
            installed,
            false,
        );
    }
    status.tls_provider_identity_verified = true;
    status.set_transport(status.transport);
    Ok(status)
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
/// The credential plane's AWS-LC candidate provider; installed only after identity/runtime checks.
#[derive(Clone, Copy, Debug)]
struct AwsLcProvider;

#[cfg(feature = "fips")]
impl kleis::crypto::Provider for AwsLcProvider {
    fn name(&self) -> &'static str {
        "AWS-LC-FIPS candidate provider"
    }

    fn validated(&self) -> bool {
        module_identity().as_ref().is_some_and(|identity| {
            module_matches_cmvp_identity(identity) && module_runtime_is_approved(identity)
        })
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
        assert!(matches!(
            Mode::parse("true"),
            Err(FipsError::InvalidMode { .. })
        ));
        assert!(matches!(
            Mode::parse("1"),
            Err(FipsError::InvalidMode { .. })
        ));
        assert!(matches!(
            Mode::parse("on"),
            Err(FipsError::InvalidMode { .. })
        ));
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
    fn required_mode_fails_closed_without_an_exact_source_matched_module() {
        match status(Mode::Required) {
            Ok(s) => {
                let module = s.module.expect("the module's identity");
                assert_eq!(module.version, EXPECTED_MODULE_VERSION);
                assert_eq!(module.branch, Some(EXPECTED_FIPS_BRANCH));
                assert!(module.source_tree_matches_certificate);
                assert!(module.approved_mode);
                assert!(module.self_test_passed);
                assert!(s.provider_fips_marker);
            }
            Err(FipsError::ProviderUnavailable { mode, detail, .. }) => {
                assert_eq!(mode, Mode::Required);
                assert!(!detail.is_empty());
            }
            Err(FipsError::ModuleMismatch { found, expected }) => {
                assert!(!found.is_empty());
                assert!(!expected.is_empty());
            }
            Err(FipsError::BoundaryIncomplete { detail }) => {
                assert!(detail.contains("s3_loop"));
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn the_module_identity_check_does_not_promote_a_crate_version_to_a_certificate() {
        match check_module(Mode::Required) {
            Ok(Some(identity)) => {
                assert_eq!(identity.version, EXPECTED_MODULE_VERSION);
                assert_eq!(identity.branch, Some(EXPECTED_FIPS_BRANCH));
                assert!(identity.source_tree_matches_certificate);
                assert!(module_runtime_is_approved(&identity));
            }
            Ok(None) => panic!("required mode must not treat an absent module as matched"),
            Err(FipsError::ProviderUnavailable { .. }) => {
                // No FIPS candidate in this build: fail closed.
            }
            Err(FipsError::ModuleMismatch { found, expected }) => {
                // The resolved 0.14.4 candidate reports 4.2.0 and its source tree differs from
                // the 4.0.0 archive named by CMVP #5595. This mismatch must remain a refusal.
                assert!(!found.is_empty());
                assert!(expected.contains(EXPECTED_MODULE_VERSION));
            }
            Err(FipsError::BoundaryIncomplete { detail }) => {
                assert!(detail.contains("s3_loop"));
            }
            Err(e) => panic!("unexpected error: {e}"),
        }
    }

    #[test]
    fn permitted_mode_runs_and_reports_module_identity_and_fallback_separately() {
        let s = status(Mode::Permitted).expect("permitted mode must run");
        assert_eq!(s.mode, Mode::Permitted);
        assert!(!s.crypto_paths_reviewed);
        assert!(!s.in_process_boundary_satisfied);
        if !s.module_version_matches_certificate || !s.source_tree_matches_certificate {
            assert!(
                s.provider.contains("ring"),
                "fallback must be explicit: {}",
                s.provider
            );
            assert!(!s.provider_fips_marker);
            assert!(!s.credential_provider_module_backed);
            assert!(!s.in_process_boundary_satisfied);
        }
    }

    #[test]
    fn required_mode_refuses_the_known_incomplete_crypto_path_inventory() {
        assert!(matches!(
            check_crypto_paths_reviewed(),
            Err(FipsError::BoundaryIncomplete { detail }) if detail.contains("s3_loop")
        ));
    }

    #[test]
    fn off_mode_keeps_the_provider_as_built() {
        let s = status(Mode::Off).expect("off mode must run");
        assert!(!s.cipher_suites.is_empty());
        assert!(!s.kx_groups.is_empty());
    }

    #[test]
    fn a_required_mode_refuses_to_serve_a_plaintext_face() {
        assert_eq!(decide_transport(Mode::Required, true), Ok(Transport::Tls));
        assert!(matches!(
            decide_transport(Mode::Required, false),
            Err(FipsError::PlaintextTransportRefused { .. })
        ));
        // The other modes run, and say what they are doing.
        assert_eq!(decide_transport(Mode::Off, false), Ok(Transport::Plaintext));
        assert_eq!(
            decide_transport(Mode::Permitted, false),
            Ok(Transport::Plaintext)
        );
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
        assert!(!AlgorithmPolicy::is_approved(
            Primitive::Cipher,
            "CHACHA20-POLY1305"
        ));
        assert!(!AlgorithmPolicy::is_approved(
            Primitive::Signature,
            "ED25519"
        ));
        assert!(!AlgorithmPolicy::is_approved(
            Primitive::KeyAgreement,
            "X25519"
        ));
        assert!(AlgorithmPolicy::is_approved(
            Primitive::KeyAgreement,
            "ECDH-P256"
        ));
    }

    #[test]
    fn the_inventory_is_consistent_with_the_policy() {
        for use_ in inventory() {
            match use_.boundary {
                Boundary::ModuleImplementation => {
                    assert!(
                        AlgorithmPolicy::is_approved(use_.primitive, use_.name),
                        "{:?} {} is used by the module candidate but is not approved",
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
    fn permitted_mode_never_calls_ring_an_approved_provider() {
        let p = provider(Mode::Permitted).expect("permitted");
        assert!(
            !p.cipher_suites.is_empty(),
            "fallback must not be an empty provider"
        );
        let s = status(Mode::Permitted).expect("status");
        if p.fips() {
            assert!(s.module_version_matches_certificate);
            assert!(s.source_tree_matches_certificate);
            for cs in &p.cipher_suites {
                let name = suite_name(cs.suite()).to_ascii_uppercase();
                assert!(
                    !name.contains("CHACHA20"),
                    "unapproved suite survived: {name}"
                );
            }
            for kx in &p.kx_groups {
                let name = group_name(*kx);
                assert!(
                    !name.eq_ignore_ascii_case("X25519"),
                    "unapproved group survived: {name}"
                );
            }
        } else {
            assert!(s.provider.contains("ring"));
            assert!(!s.in_process_boundary_satisfied);
        }
    }

    #[test]
    fn the_banner_separates_module_identity_runtime_and_process_boundary() {
        let mut s = status(Mode::Off).expect("status");
        s.set_transport(Transport::Plaintext);
        let banner = s.banner().join("\n");
        assert!(banner.contains("mode=off"));
        assert!(banner.contains("tls-provider="));
        // Without the `fips` feature there is no module candidate, and the banner says so in one
        // line instead of printing module facts as `key=value` — the same alternative the server's
        // `fips_gate` test accepts (`iotadb-server/tests/fips_gate.rs`).
        assert!(
            banner.contains("module-version-matches-cmvp=")
                || banner.contains("no AWS-LC-FIPS module candidate")
        );
        assert!(
            banner.contains("approved-mode=") || banner.contains("no AWS-LC-FIPS module candidate")
        );
        assert!(banner.contains("transport=plaintext"));
        assert!(banner.contains("in-process-boundary-satisfied=false"));
        assert!(banner.contains("crypto-paths-reviewed=false"));
        assert!(!banner.contains("validated=yes"));
    }
}
