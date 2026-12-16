use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result};

/// Returns the rustls `aws-lc-rs` crypto provider restricted to TLS 1.3 cipher
/// suites while preserving the PQ-first key exchange order (`X25519MLKEM768`
/// first).
#[must_use]
pub fn tls13_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider
        .cipher_suites
        .retain(|suite| suite.version() == &rustls::version::TLS13);
    Arc::new(provider)
}

/// Builds a `ureq` TLS configuration that enforces TLS 1.3 minimum (with
/// `X25519MLKEM768` preferred) and optionally pins PEM root certificates.
pub fn tls_config(ca_file: Option<&Path>) -> Result<ureq::tls::TlsConfig> {
    let mut builder = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(tls13_crypto_provider());
    if let Some(path) = ca_file {
        let pem = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        let certs = ureq::tls::parse_pem(&pem)
            .filter_map(|item| match item {
                Ok(ureq::tls::PemItem::Certificate(cert)) => Some(Ok(cert.to_owned())),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .collect::<Result<Vec<_>, _>>()
            .with_context(|| format!("{} is not PEM certificates", path.display()))?;
        anyhow::ensure!(
            !certs.is_empty(),
            "{} holds no certificates",
            path.display()
        );
        builder = builder.root_certs(ureq::tls::RootCerts::new_with_certs(&certs));
    }
    Ok(builder.build())
}
