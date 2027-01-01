#![forbid(unsafe_code)]

use std::sync::Arc;
use ureq::tls::{Certificate, RootCerts, TlsConfig, TlsProvider};

pub(crate) fn system_roots() -> Vec<Certificate<'static>> {
    rustls_native_certs::load_native_certs()
        .certs
        .into_iter()
        .map(|cert| Certificate::from_der(cert.as_ref()).to_owned())
        .collect()
}

pub(crate) fn rustls_config(roots: Vec<Certificate<'static>>) -> TlsConfig {
    // Используем ring вместо aws-lc-rs, чтобы не требовать cmake и nasm при сборке образов.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(provider)
        .root_certs(RootCerts::new_with_certs(&roots))
        .build()
}

pub(crate) fn system_tls_config() -> TlsConfig {
    rustls_config(system_roots())
}
