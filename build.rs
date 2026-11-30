//! The build script records the resolved crypto crate versions and fails closed on unreviewed
//! FIPS dependency drift.
//!
//! **Important evidence correction:** NIST CMVP certificate #5595 covers AWS-LC FIPS **4.0.0**
//! at source commit `1276fc7d9cd0f509000294e9657914c3a23e65d2`, archive sha256
//! `33b5443d2213bfca45071b300daeb45decf13e3b46f726890b48d6267968f049`, and the build/platform
//! configuration in Security Policy §11.1. Inspecting the resolved `aws-lc-fips-sys 0.14.4`
//! crate source found a vendored AWS-LC tree that differs from that archive; its `CMakeLists.txt`
//! identifies the source as AWS-LC FIPS **4.2.0**, and several cryptographic source files differ.
//! Therefore `0.14.4` is an **inspected candidate**, NOT a claim that this dependency is covered
//! by certificate #5595. The runtime identity/source gate refuses `IOTADB_FIPS=required` for that
//! candidate. This crate pin below only prevents an unreviewed dependency change; it does not
//! establish FIPS validation.
//!
//! The exact current gap is documented in `docs/FIPS.md`: the iotaDB dependency graph does not
//! presently contain a module artifact whose source, version, build flags, linking and platform
//! have all been matched to an active CMVP record. No FIPS-ready claim is made.

use std::collections::BTreeMap;
use std::path::Path;

/// The exact `aws-lc-fips-sys` registry crate inspected from the current Cargo.lock.
///
/// This is **not** a certified-module mapping: crate 0.14.4's vendored source identifies as
/// AWS-LC FIPS 4.2.0 and differs from the 4.0.0 source named by certificate #5595. The runtime
/// gate rejects it in `required` mode. The crate archive checksum pins the inspected candidate
/// so dependency drift forces a fresh source comparison.
pub const INSPECTED_AWS_LC_FIPS_SYS: &str = "0.14.4";
/// Cargo registry checksum of the exact inspected crate archive (Cargo.lock checksum field).
pub const INSPECTED_AWS_LC_FIPS_SYS_SHA256: &str =
    "b744eed18cd75d814effdf2aba2880f912abe0fe1c327b361341d31aba9a7005";

/// The crates whose resolved versions are reported to the code.
const REPORTED: &[&str] = &["aws-lc-rs", "aws-lc-sys", "aws-lc-fips-sys"];

fn main() {
    println!("cargo:rerun-if-changed=Cargo.lock");
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let lock_path = Path::new(&manifest).join("Cargo.lock");
    let text = match std::fs::read_to_string(&lock_path) {
        Ok(text) => text,
        Err(error) if std::env::var_os("CARGO_FEATURE_FIPS").is_some() => {
            panic!(
                "cannot inspect the FIPS candidate without {}: {error}; \
                 the candidate version/checksum gate must not be skipped",
                lock_path.display()
            );
        }
        // A non-FIPS packaged library does not require this repository's lockfile.
        Err(_) => return,
    };
    let versions = parse_versions(&text);
    for name in REPORTED {
        if let Some(version) = versions.get(*name) {
            println!(
                "cargo:rustc-env=IOTADB_{}_VERSION={version}",
                name.to_ascii_uppercase().replace('-', "_")
            );
        }
    }
    if std::env::var("CARGO_FEATURE_FIPS").is_ok() {
        match versions.get("aws-lc-fips-sys") {
            Some(v) if v == INSPECTED_AWS_LC_FIPS_SYS => {}
            Some(v) => panic!(
                "the `fips` feature resolves aws-lc-fips-sys {v}, but only {INSPECTED_AWS_LC_FIPS_SYS} \
                 with Cargo checksum {INSPECTED_AWS_LC_FIPS_SYS_SHA256} was inspected. Re-inspect \
                 the exact vendored source before changing this dependency; this check is not \
                 certification."
            ),
            None => panic!(
                "the `fips` feature is on but aws-lc-fips-sys is not in Cargo.lock; no candidate \
                 module is available."
            ),
        }
        let checksum = parse_checksums(&text)
            .remove("aws-lc-fips-sys")
            .unwrap_or_default();
        if checksum != INSPECTED_AWS_LC_FIPS_SYS_SHA256 {
            panic!(
                "aws-lc-fips-sys {} Cargo checksum is {checksum}, but the inspected archive is {}; \
                 re-inspect the exact vendored source. This pin does not assert CMVP validation.",
                INSPECTED_AWS_LC_FIPS_SYS,
                INSPECTED_AWS_LC_FIPS_SYS_SHA256
            );
        }
        println!("cargo:rustc-env=IOTADB_AWS_LC_FIPS_SYS_CHECKSUM={checksum}");
        // This exact inspected crate does NOT match the 4.0.0 source tree named by #5595.
        // Keep that negative identity fact compiled in; it is not a FIPS attestation.
        println!("cargo:rustc-env=IOTADB_AWS_LC_FIPS_SOURCE_MATCH=false");
    }
}

/// Read the `name`/`version` pairs out of a `Cargo.lock`.
fn parse_versions(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut name: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("name = ") {
            name = Some(rest.trim_matches('"').to_string());
        } else if let Some(rest) = line.strip_prefix("version = ") {
            if let Some(n) = name.take() {
                out.insert(n, rest.trim_matches('"').to_string());
            }
        }
    }
    out
}

/// Read the registry checksums out of a `Cargo.lock`.
fn parse_checksums(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut name: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            name = None;
        } else if let Some(rest) = line.strip_prefix("name = ") {
            name = Some(rest.trim_matches('"').to_string());
        } else if let Some(rest) = line.strip_prefix("checksum = ") {
            if let Some(n) = name.take() {
                out.insert(n, rest.trim_matches('"').to_string());
            }
        }
    }
    out
}
