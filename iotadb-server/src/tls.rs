//! The server's TLS configuration.
//!
//! # What it is for
//!
//! The server has three remote faces (HTTP, RESP2, Postgres wire). Without TLS they are
//! plaintext sockets, and a plaintext socket is **not** an approved boundary: an operator who
//! runs `IOTADB_FIPS=required` and talks to the server in the clear has not got a FIPS
//! deployment, whatever the banner says. So the FIPS mode decides the transport (see
//! `iotadb::fips::decide_transport`), and this module is how the operator supplies the
//! certificate and the key.
//!
//! # The configuration
//!
//! | variable | meaning |
//! |---|---|
//! | `IOTADB_TLS_CERT` | the PEM certificate chain (a file path) |
//! | `IOTADB_TLS_KEY` | the PEM private key (a file path) |
//! | `IOTADB_PG_REQUIRE_TLS` | `1` refuses a plaintext Postgres session (needs both above) |
//!
//! Both or neither: half a configuration is an error, not a fallback to plaintext.
//!
//! The HTTP and RESP2 faces are TLS from the first byte when a certificate is configured. The
//! Postgres face negotiates: a client's `SSLRequest` is answered `S` and the handshake follows,
//! `N` when no certificate is configured (see `iotadb::resp::PgTransport`).
//!
//! # The provider
//!
//! The server configuration is built **with the provider iotaDB installed before TLS setup**.
//! Enabling the `fips` feature selects an AWS-LC candidate, not proof of a CMVP-matched module;
//! the currently resolved source is rejected in `required` mode and explicitly falls back to
//! ring in `permitted` mode. This module does not make a validation claim.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The environment variable naming the certificate chain.
pub const CERT_ENV: &str = "IOTADB_TLS_CERT";
/// The environment variable naming the private key.
pub const KEY_ENV: &str = "IOTADB_TLS_KEY";

/// The certificate and key the server serves TLS with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsFiles {
    /// The PEM certificate chain.
    pub cert: PathBuf,
    /// The PEM private key.
    pub key: PathBuf,
}

impl TlsFiles {
    /// Read the configuration from the environment.
    ///
    /// `None` when neither variable is set. An error when only one is: half a TLS configuration
    /// is a mistake, and the server must not quietly fall back to plaintext because of it.
    ///
    /// # Errors
    /// A message naming the missing half.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Option<TlsFiles>, String> {
        let cert = get(CERT_ENV)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let key = get(KEY_ENV)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        match (cert, key) {
            (None, None) => Ok(None),
            (Some(cert), Some(key)) => Ok(Some(TlsFiles {
                cert: PathBuf::from(cert),
                key: PathBuf::from(key),
            })),
            (Some(_), None) => Err(format!("{CERT_ENV} is set but {KEY_ENV} is not")),
            (None, Some(_)) => Err(format!("{KEY_ENV} is set but {CERT_ENV} is not")),
        }
    }
}

/// Build the server's TLS configuration with the crypto provider the process installed.
///
/// # Errors
/// A message naming what could not be read or parsed.
pub fn server_config(files: &TlsFiles) -> Result<Arc<rustls::ServerConfig>, String> {
    let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
        rustls_pemfile::certs(&mut std::io::BufReader::new(open(&files.cert)?))
            .collect::<Result<_, _>>()
            .map_err(|e| format!("{}: {e}", files.cert.display()))?;
    if certs.is_empty() {
        return Err(format!("{} holds no certificate", files.cert.display()));
    }
    let key = rustls_pemfile::private_key(&mut std::io::BufReader::new(open(&files.key)?))
        .map_err(|e| format!("{}: {e}", files.key.display()))?
        .ok_or_else(|| format!("{} holds no private key", files.key.display()))?;
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .ok_or("no cryptographic provider is installed")?;
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("the TLS protocol versions were refused: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("the certificate and key do not make a usable pair: {e}"))?;
    Ok(Arc::new(config))
}

fn open(path: &Path) -> Result<std::fs::File, String> {
    std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_configuration_is_no_tls() {
        assert_eq!(TlsFiles::from_env(|_| None), Ok(None));
        assert_eq!(TlsFiles::from_env(|_| Some(String::new())), Ok(None));
    }

    #[test]
    fn half_a_configuration_is_an_error() {
        let err = TlsFiles::from_env(|k| (k == CERT_ENV).then(|| "/tmp/c.pem".to_string()))
            .expect_err("half a configuration must be refused");
        assert!(err.contains(KEY_ENV));
        let err = TlsFiles::from_env(|k| (k == KEY_ENV).then(|| "/tmp/k.pem".to_string()))
            .expect_err("half a configuration must be refused");
        assert!(err.contains(CERT_ENV));
    }

    #[test]
    fn both_halves_make_a_configuration() {
        let files = TlsFiles::from_env(|k| match k {
            CERT_ENV => Some("/tmp/c.pem".to_string()),
            KEY_ENV => Some("/tmp/k.pem".to_string()),
            _ => None,
        })
        .expect("both halves")
        .expect("a configuration");
        assert_eq!(files.cert, PathBuf::from("/tmp/c.pem"));
        assert_eq!(files.key, PathBuf::from("/tmp/k.pem"));
    }
}
