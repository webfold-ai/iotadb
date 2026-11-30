# FIPS 140-3 in iotaDB

*What iotaDB does about FIPS, what it checks at run time, what it cannot check, and what the
operator still has to do.*

Verified against the source at **a5392c151af13e6dc3e8086d11ceab0440604987** (2026-11-29).

---

## 1. The claim

**iotaDB can confine the cryptography that matters — the TLS on its remote faces and the
hashing and token generation of its credential plane — inside a FIPS 140-3 validated
cryptographic module, and it refuses to start when it cannot.**

It does **not** claim that iotaDB is certified, and it does not claim that a deployment is
certified because the process started. Section 6 is the list of what is left to the operator.

---

## 2. The module

| fact | value | where it comes from |
|---|---|---|
| Module | AWS-LC 4 Cryptographic Module (dynamic) | NIST CMVP certificate **#5595** |
| Companion record | AWS-LC 4 Cryptographic Module (static), **#5596** | the same list |
| Standard | FIPS 140-3, Overall Level 1, Status Active | certificate #5595 |
| Validated | 2026-11-19, sunset 2031-11-18 | certificate #5595 |
| Module version | **`AWS-LC FIPS 4.0.0`** | Security Policy §11.1 and §2.2 |
| FIPS branch number | `4` | `awslc_rs::fips_version()` |
| Security Policy | document version 1.5, 2026-11-02 (atsec information security) | [140sp5595.pdf](https://csrc.nist.gov/CSRC/media/projects/cryptographic-module-validation-program/documents/security-policies/140sp5595.pdf) |
| Validated source | AWS-LC tree at commit `1276fc7d9cd0f509000294e9657914c3a23e65d2`, archive sha256 `33b5443d2213bfca45071b300daeb45decf13e3b46f726890b48d6267968f049` | Security Policy §11.1 |
| Build | `cmake -DFIPS=1 -DCMAKE_BUILD_TYPE=RelWithDebInfo -DBUILD_SHARED_LIBS=1` | Security Policy §11.1 |
| Rust crate | `aws-lc-fips-sys 0.14.2` (the crate that vendors the validated source) | `build.rs` pins it |

The CMVP list and the certificate page were retrieved on **2026-11-29**; the Security Policy PDF
was downloaded and read on the same day. The exact URLs are in the source of truth,
`src/fips.rs` (`CERTIFICATE`, `SECURITY_POLICY`, `VALIDATED_SOURCE_COMMIT`,
`EXPECTED_MODULE_VERSION`).

### The version is a build constraint, not a comment

`build.rs` reads the resolved versions out of `Cargo.lock` and **fails the build** when the
`fips` feature is on and `aws-lc-fips-sys` is not `0.14.2` — the version that was verified
against certificate #5595. A dependency bump therefore cannot silently move the module under a
certificate that does not cover it: the build stops and says why.

---

## 3. The mode

`IOTADB_FIPS` has exactly three values. An unknown value is an **error**, never a downgrade —
a typo in a deployment's configuration must not quietly turn a required deployment into an
unvalidated one.

| value | what the server does |
|---|---|
| `off` (default) | the provider is used as built; the banner says the mode is off |
| `permitted` | the validated module is used when this build has one; otherwise the server runs and the banner says the module is **not** validated |
| `required` | the server **refuses to start** unless every condition in §4 holds |

---

## 4. What `required` checks, and what it refuses

In `required` mode the server refuses to start unless **all** of these hold:

1. **The module is the one the certificate covers.** `awslc_version()` must report `4.0.0` and
   `fips_version()` must report `4`. A module under a certificate that does not cover it is not
   a validated module, whatever the provider says.
2. **The module is in approved mode.** The module's own status indicator
   (`FIPS_mode() == 1`, which is what `rustls`'s `CryptoProvider::fips()` asks) must be true.
3. **The module's self-tests pass** (`BORINGSSL_self_test()`).
4. **The crypto provider is the validated one.** `CryptoProvider::fips()` must be true for the
   installed provider — every cipher suite, key-exchange group, signature algorithm, random
   source and key provider in it must be FIPS-approved.
5. **The algorithm policy is enforced, not merely documented.** The provider that is installed
   has its cipher suites and key-exchange groups **filtered** to the approved set, so a
   non-approved suite (ChaCha20-Poly1305) or group (X25519) cannot be negotiated even though
   the underlying module offers it.
6. **The credential plane is inside the module.** The API-key digest and the token generator
   are replaced with the module's SHA-256 and the module's DRBG before a single credential is
   read or minted.
7. **No remote face is served in plaintext.** A clear socket is not an approved boundary. With
   no `IOTADB_TLS_CERT`/`IOTADB_TLS_KEY`, the server refuses to start in `required` mode.

Anything less is refused with a message that names what failed.

### The negative controls

| control | what it proves |
|---|---|
| `IOTADB_FIPS=requried` (a typo) | the server exits; it does not fall back to `off` |
| `IOTADB_FIPS=1` / `true` / `on` | the same — the vocabulary is three words, not a truthy flag |
| `required` in a build without the `fips` feature | the server exits: there is no validated module |
| `required` with no certificate and key | the server exits: it would have served plaintext |
| `required` with a module whose version is not `4.0.0` | the server exits: the certificate does not cover it |
| `permitted` in a build without the module | the server runs and the banner says `validated=no` |
| `off` | the server runs, the banner says `mode=off` |

---

## 5. The whole boundary, not just TLS

`iotadb::fips::inventory()` is the machine-readable list of every cryptographic primitive
iotaDB uses, where it is used, and which of three classes it falls in. It is checked by tests
against the policy table.

| primitive | where | class in `required` mode |
|---|---|---|
| SHA-256 | the credential plane's API-key digest (`auth/kleis`) | **inside the module** — the module's SHA-256 is installed |
| SHA-256 | record digests (`src/memory`), ontology and codeface digests | approved algorithm, `sha2` — **outside** the module |
| DRBG | TLS | **inside the module** |
| DRBG | API-key and secret tokens | **inside the module** |
| AES-GCM, ECDH-P256, ECDSA-P256 | TLS | **inside the module** |
| ECDSA-P256 | ES256 OIDC tokens (the `oidc` feature) | approved algorithm, the `p256` crate — **outside** the module |
| BLAKE3 | the lake's content addressing | **outside the security boundary** — a content address, not a security primitive |
| CRC-32 | the journal's framing | **outside the security boundary** — a checksum that catches truncation, not forgery |

Two things this table says plainly:

* the credential plane used to hash API keys with a **hand-written SHA-256**; that was replaced
  with RustCrypto's `sha2`, and in `required` mode with the module's own SHA-256. A home-grown
  hash is not a validated module whatever its algorithm;
* the OIDC signature path (the `oidc` feature) is **not** inside the module. A deployment that
  needs that inside the boundary must not enable the feature, or must extend the inventory.

---

## 6. What is left to the operator — the evidence gap

These are **not** things iotaDB can check from inside the process. A deployment that needs
them has to satisfy them itself; iotaDB names them so they are not assumed.

1. **The platform.** Certificate #5595 was tested on Amazon Linux 2023 on the EC2 platforms
   listed in Security Policy §2.2, with and without PAA/PAI. A deployment on a different
   operating system or a different processor is outside the tested configuration; the operator
   must justify it (or run on a listed platform).
2. **The build.** The module must be built from the validated source tree, with the flags in
   §11.1, and the executable code set must be the one the certificate names. The Rust crates
   `aws-lc-fips-sys`/`aws-lc-sys` do the build; the operator must satisfy the toolchain the
   Security Policy names (`cmake3`, `golang`, a C toolchain) and must keep the built artefact
   traceable to the pinned crate version.
3. **The operating mode.** The module enters approved mode by default and leaves it when a
   non-approved service is called. iotaDB checks the indicator at start-up; an operator that
   calls a non-approved service later (or links a library that does) breaks the mode. The
   Security Policy's non-approved services table (§2.5) is the list.
4. **The entropy source.** The module's own DRBG is inside the boundary; the operating
   system's CSPRNG is not. iotaDB's `required` mode replaces `/dev/urandom` with the module's
   DRBG, so the operator's remaining obligation is the platform's own entropy health, which the
   certificate's §2.8 addresses.
5. **Key management.** Keys, key storage and key ceremonies are the operator's. The
   certificate's caveat says it plainly: *"No assurance of minimum security of SSPs (e.g. keys,
   bit strings) that are externally loaded."*
6. **The policy documents.** A FIPS-140-3 deployment also needs an organisation's own security
   policy, key management policy and incident response plan. iotaDB is a component of such a
   system, not the system.

### The gap, stated in one sentence

**iotaDB can prove, from inside the process, that the module it is running is the module
certificate #5595 covers, that the module is in approved mode, that its self-tests pass, that
the provider's algorithms are approved, that the credential plane runs inside the module, and
that no remote face is served in plaintext; it cannot prove that the binary was built from the
validated source on a validated platform, that the platform's entropy is healthy, or that the
operator's key management satisfies the certificate's caveat.**

---

## 7. How to run it

```sh
# a FIPS build
cargo build --release -p iotadb-server --features iotadb/fips

# a FIPS deployment
export IOTADB_FIPS=required
export IOTADB_TLS_CERT=/etc/iotadb/tls/server.pem
export IOTADB_TLS_KEY=/etc/iotadb/tls/server.key
export IOTADB_DATA_DIR=/var/lib/iotadb
./iotadb-server 8080 6379 5432
```

The startup banner states the mode, the provider, whether the module is validated, the module's
version and branch, the approved-mode flag, the self-test flag, the certificate number, the
module crate versions, the credential plane's provider, the cipher suites and the key-exchange
groups, and the transport the remote faces use.

```
FIPS  : mode=required provider=aws-lc-rs (AWS-LC-FIPS) validated=yes transport=TLS
FIPS  : module AWS-LC FIPS 4.0.0 branch=4 approved-mode=true self-test=true
FIPS  : certificate NIST CMVP #5595 (https://csrc.nist.gov/.../140sp5595.pdf)
FIPS  : module crates aws-lc-rs=1.19.0 aws-lc-sys=0.47.0 aws-lc-fips-sys=0.14.2
FIPS  : credential plane: AWS-LC-FIPS (validated module) (validated=true)
FIPS  : cipher suites: TLS13_AES_256_GCM_SHA384, TLS13_AES_128_GCM_SHA256, ...
FIPS  : key exchange: secp256r1, secp384r1
FIPS  : remote faces are served over TLS
```

---

## 8. Where the code is

| what | where |
|---|---|
| the mode, the policy, the inventory, the module check | `src/fips.rs` |
| the dependency pin | `build.rs` |
| the credential plane's provider seam | `auth/kleis/src/crypto.rs` |
| the credential plane's hash (now `sha2`, or the module's) | `auth/kleis/src/sha256.rs` |
| the server's startup gate | `iotadb-server/src/main.rs` |
| the server's TLS configuration | `iotadb-server/src/tls.rs` |
| the TLS faces | `iotadb::resp::serve_tls`, `iotadb::resp::pg_serve_tls`, `iotadb::http_stack::serve_tls` |
