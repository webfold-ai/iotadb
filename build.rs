//! The build script: pin the cryptographic module's version to the one the certificate covers.
//!
//! # Why
//!
//! A FIPS certificate is issued against **one module version**, built from **one source
//! tree**, in **one configuration**. The NIST record for certificate #5595 ("AWS-LC 4
//! Cryptographic Module (dynamic)") names:
//!
//! * the module version — `AWS-LC FIPS 4.0.0`;
//! * the source — the AWS-LC tree at commit `1276fc7d9cd0f509000294e9657914c3a23e65d2`, archive
//!   sha256 `33b5443d2213bfca45071b300daeb45decf13e3b46f726890b48d6267968f049`;
//! * the build — `cmake -DFIPS=1 -DCMAKE_BUILD_TYPE=RelWithDebInfo -DBUILD_SHARED_LIBS=1`;
//! * the platforms it was tested on.
//!
//! The Rust crates that carry that module are versioned separately from the module itself, so
//! a crate bump can silently move the module under a certificate that does not cover it. This
//! build script reads the resolved versions out of `Cargo.lock` and **fails the build** when the
//! `fips` feature is on and the FIPS module crate is not the one that was verified against the
//! certificate.
//!
//! That is the point: the version check is not a comment that can go stale, it is a build
//! failure that has to be answered by re-verifying the certificate.

use std::collections::BTreeMap;
use std::path::Path;

/// The `aws-lc-fips-sys` version whose vendored source is the validated module.
///
/// Verified 2026-11-29 against NIST CMVP certificate #5595 (Security Policy document version
/// 1.5, "AWS-LC FIPS 4.0.0", source commit 1276fc7d9cd0f509000294e9657914c3a23e65d2).
pub const VERIFIED_AWS_LC_FIPS_SYS: &str = "0.14.2";

/// The crates whose resolved versions are reported to the code.
const REPORTED: &[&str] = &["aws-lc-rs", "aws-lc-sys", "aws-lc-fips-sys"];

fn main() {
    println!("cargo:rerun-if-changed=Cargo.lock");
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let lock_path = Path::new(&manifest).join("Cargo.lock");
    let Ok(text) = std::fs::read_to_string(&lock_path) else {
        // No lock file (a vendored or packaged build): nothing to pin, nothing to report.
        return;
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
            Some(v) if v == VERIFIED_AWS_LC_FIPS_SYS => {}
            Some(v) => panic!(
                "the `fips` feature builds against aws-lc-fips-sys {v}, but the verified module \
                 (NIST CMVP certificate #5595, AWS-LC FIPS 4.0.0) was checked against \
                 aws-lc-fips-sys {VERIFIED_AWS_LC_FIPS_SYS}. Re-verify the certificate and update \
                 VERIFIED_AWS_LC_FIPS_SYS in build.rs before changing the pin."
            ),
            None => panic!(
                "the `fips` feature is on but aws-lc-fips-sys is not in Cargo.lock, so there is \
                 no validated module to build against."
            ),
        }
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
