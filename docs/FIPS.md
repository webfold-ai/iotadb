# FIPS cryptography status in iotaDB

**Current result: iotaDB has no demonstrated mapping to a cryptographic module covered by the
CMVP certificate referenced below.** Enabling the `fips` Cargo feature selects an AWS-LC FIPS
candidate, but the exact source tree in the resolved crate does not match the source named by
certificate #5595. `IOTADB_FIPS=required` therefore fails closed for the current dependency pin;
`permitted` uses an explicit non-FIPS fallback. Do not describe the current build or deployment as
FIPS-validated or FIPS-ready.

This page records the evidence, runtime behavior, limitations and next gates. A crate version,
provider marker, approved-mode indicator, self-test, KAT, successful TLS handshake, or green test
is not a CMVP certification.

## 1. The CMVP reference artifact

The official record is [NIST CMVP certificate #5595](https://csrc.nist.gov/projects/cryptographic-module-validation-program/certificate/5595),
“AWS-LC 4 Cryptographic Module (dynamic),” FIPS 140-3, Overall Level 1. Its companion static
record is [certificate #5596](https://csrc.nist.gov/projects/cryptographic-module-validation-program/certificate/5596).
The relevant document is the [#5595 Security Policy, version 1.5](https://csrc.nist.gov/CSRC/media/projects/cryptographic-module-validation-program/documents/security-policies/140sp5595.pdf),
particularly §11.1 (installation, initialization and startup) and §2.2 (tested environment).
The record was checked on 2026-11-29; use the live NIST record for current status.

The #5595 Security Policy identifies **AWS-LC FIPS 4.0.0**, source commit
`1276fc7d9cd0f509000294e9657914c3a23e65d2`, and source-archive SHA-256
`33b5443d2213bfca45071b300daeb45decf13e3b46f726890b48d6267968f049`. That archive identity is
a property of the NIST-referenced source; it is not the checksum of the Rust crate below.

## 2. Exact resolved candidate and comparison

`Cargo.lock` resolves `aws-lc-fips-sys` **0.14.4** (with `aws-lc-rs` 1.19.0 and `aws-lc-sys`
0.47.0). The downloaded crates.io archive
[`aws-lc-fips-sys-0.14.4.crate`](https://static.crates.io/crates/aws-lc-fips-sys/aws-lc-fips-sys-0.14.4.crate)
has SHA-256
`b744eed18cd75d814effdf2aba2880f912abe0fe1c327b361341d31aba9a7005`, matching the checksum
recorded for this package in `Cargo.lock`.

The relevant vendored source is the `aws-lc/` directory inside that crate, especially
`aws-lc/CMakeLists.txt`. It declares `SOFTWARE_VERSION "4.2.0"`, not 4.0.0. A source-tree
comparison against the official AWS-LC archive for commit
[`1276fc7d9cd0f509000294e9657914c3a23e65d2`](https://github.com/aws/aws-lc/tree/1276fc7d9cd0f509000294e9657914c3a23e65d2)
found **83 differing file pairs**, **7 vendor-only entries** and **306 official-only entries**;
the `diff -qr` report contains 396 lines. This is not just a version-string discrepancy. For
example, in `crypto/fipsmodule/cipher/cipher.c`, a bounded unified-diff hunk changes how the
final block is withheld and processed:

```diff
- if (!EVP_EncryptUpdate(ctx, out, out_len, in, in_len)) {
+ int hold = 0;
+ if (b > 1 && block_remainder(ctx, ctx->buf_len + in_len) == 0) {
+   hold = in_len < (int)b ? in_len : (int)b;
+ }
+ if (!EVP_EncryptUpdate(ctx, out, out_len, in, in_len - hold)) {
```

The vendor tree used for that comparison was recorded as 1,970 files with an auxiliary tree
identity value `c7a4e2dcfce9d9b49d342fef4f5d3b4cf5f5c76f329eadb3b7ec796a6e1e7e0b`. The hash recipe
for that auxiliary value was not preserved, so it is **not** used as a reproducible build gate.
The reproducible package identity for this patch is the crates.io archive SHA-256 above, checked
against `Cargo.lock`; the per-file comparison and the NIST source-archive digest are separate
evidence. Neither proves the candidate is covered by #5595.

**Conclusion:** package `aws-lc-fips-sys 0.14.4` is an inspected candidate, not the module
covered by #5595 on the evidence available here. Its package version, `CMakeLists.txt` version,
`CryptoProvider::fips()` result, runtime FIPS marker and self-test result must not be promoted to
certificate equivalence.

## 3. Runtime modes and status fields

`IOTADB_FIPS` accepts exactly `off`, `permitted` and `required`; an unknown value is an error.

| mode | behavior |
|---|---|
| `off` (default) | use the provider compiled into the binary. This makes no FIPS claim. |
| `permitted` | use the AWS-LC candidate only if the exact module/source and runtime checks pass. Otherwise explicitly use ring for TLS and the system credential provider, and report the fallback. The current 0.14.4 candidate takes this fallback. |
| `required` | refuse startup unless exact module identity/source, runtime, credential-provider, TLS-provider, transport and complete crypto-path inventory checks pass. The current 0.14.4 candidate is rejected, even if TLS files are supplied. |

`build.rs` pins the inspected `aws-lc-fips-sys 0.14.4` **archive checksum** and emits
`IOTADB_AWS_LC_FIPS_SOURCE_MATCH=false` for the current inspected candidate. That pin detects
unreviewed dependency drift. It does not map a crate to a CMVP certificate or validate its build.
A FIPS-feature build without the repository lockfile is refused, rather than skipping this check.
A future dependency/source change requires a fresh comparison; it must not simply change the
source-match flag to `true`.

`src/fips.rs` keeps distinct facts in the status and startup banner:

- module-reported version/branch versus certificate identity;
- whether the source tree matches the Security Policy artifact;
- the provider's `fips()` marker, approved-mode indicator and self-test indicator;
- whether iotaDB installed the selected TLS provider before TLS configuration;
- the credential provider and whether it is backed by the exact candidate;
- whether the full security-relevant crypto-path inventory is reviewed;
- actual transport (`plaintext` or `TLS`); and
- `in-process-boundary-satisfied`.

The in-process result is true only when those independent module, source, runtime, provider,
credential, TLS and complete crypto-path inventory conditions hold. A preinstalled rustls provider is reported as identity
not verified; `required` refuses it rather than trusting `CryptoProvider::fips()` alone. The server
installs its provider before constructing HTTP, RESP2 or Postgres-wire TLS configs. The
`crypto-paths-reviewed` field is also hard-false: `src/s3_loop.rs` constructs a ring TLS client
directly, and the full security-relevant crypto path inventory has not been reconciled. Therefore
`required` would still refuse after a future source-match fix until that path is handled and the
inventory is complete. None of these fields establishes that the binary, build flags, platform or
deployment is covered by a CMVP certificate. For the current candidate, the source-match field is
false, so the in-process result cannot be true.

## 4. What this boundary does not establish

- The feature-gated AWS-LC candidate is **not** proven to be the #5595 module.
- The complete crypto call-path inventory is not reviewed; `src/s3_loop.rs` directly configures a
  ring TLS client. A future source-matched provider will not be sufficient until this and every
  other security-relevant call path is either routed through the exact module or explicitly
  scoped outside the boundary with evidence.
- A passing self-test or an approved-mode indicator describes runtime behavior of the loaded
  candidate; neither identifies its source tree or certificate.
- TLS on every server face, when configured, proves transport encryption only. A TLS handshake
  does not prove the cryptographic module identity.
- `inventory()` is an algorithm/location inventory, not proof that every use is inside a
  validated module. RustCrypto SHA-256 for record/ontology/codeface digests and the `p256` OIDC
  path are outside the AWS-LC candidate; BLAKE3 content addressing and CRC-32 framing are
  non-security uses and are listed separately. Their deployment scope still needs an explicit
  boundary assessment.
- A future source-matched in-process result would still not certify iotaDB or its deployment.
  The CMVP Security Policy's tested platform, build procedure, linked code, operational mode,
  entropy source, key management and organisation-level policies need separate evidence.

## 5. Required work before making a FIPS claim

1. Resolve and review a dependency/build artifact whose exact source, patch set, build flags,
   linking and module version are demonstrably the artifact covered by an active CMVP record.
   Do not infer that from a crate version or from an AWS-LC FIPS version string.
2. Preserve an immutable source/archive identity and a reproducible comparison to the certificate's
   Security Policy. Update the build-time identity gate only from that evidence.
3. On the approved build lane, build the exact feature configuration and record the source
   revision, dependency/archive hashes, binary hash, target platform and build configuration.
4. Audit and reconcile all crypto consumers first (including `src/s3_loop.rs`); only then run
   feature-enabled tests for refusal on mismatches/incomplete paths, refusal on plaintext,
   credential-provider routing, TLS provider initialization order, approved suites/groups and a
   real TLS handshake.
   A test against the current unmatched candidate must continue to prove refusal, not success.
5. Complete the separate platform, entropy, operations, key-management and product-boundary
   assessment. Do not equate the in-process status with CMVP certification.

This source-only correction has **not** been built or tested. Previously recorded default-build
and non-FIPS tests predate this correction and do not validate the changed FIPS code. The feature-
enabled build, feature-enabled server tests, real approved-module handshake and external
CMVP/platform evidence remain open.

## 6. Source map

| concern | source |
|---|---|
| CMVP reference, expected identity, runtime status and algorithm inventory | `src/fips.rs` |
| candidate crate version/checksum pin and negative source-match marker | `build.rs` |
| credential provider seam | `auth/kleis/src/crypto.rs` |
| credential provider selection | `src/fips.rs` (`install_credential_provider`) |
| server startup, provider-before-TLS ordering and banner | `iotadb-server/src/main.rs` |
| TLS files and server TLS config | `iotadb-server/src/tls.rs` |
| TLS faces | `iotadb::http_stack::serve_tls`, `iotadb::resp::serve_tls`, `iotadb::resp::pg_serve_tls` |
| known unreviewed outbound TLS path | `src/s3_loop.rs::tls_client_config` (direct ring provider) |
| refusal/fallback regression gates | `iotadb-server/tests/fips_gate.rs`, `src/fips.rs` unit tests |
