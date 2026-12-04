//! Construction of the shared `reqwest` client.

use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, ACCEPT_ENCODING};
use zs_core::{Config, Error, Result};

#[derive(Clone, Copy, Debug, Default)]
pub struct ClientOptions {
    pub force_http1: bool,
    /// Ignore proxy environment variables (used by tests talking to localhost).
    pub no_proxy: bool,
}

/// Client with automatic decompression off (the reqwest features are not enabled),
/// `Accept-Encoding: identity`, bounded redirects and a pool sized to `cfg.connections`.
pub fn build_client(cfg: &Config, force_http1: bool) -> Result<reqwest::Client> {
    build_client_with(
        cfg,
        ClientOptions {
            force_http1,
            no_proxy: false,
        },
    )
}

pub fn build_client_with(cfg: &Config, opts: ClientOptions) -> Result<reqwest::Client> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    let mut b = reqwest::Client::builder()
        .default_headers(headers)
        .user_agent(concat!("zipstream/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(cfg.connections)
        .redirect(reqwest::redirect::Policy::limited(10));
    if opts.force_http1 {
        b = b.http1_only();
    }
    if opts.no_proxy {
        b = b.no_proxy();
    }
    // Corporate or sandbox proxies re-sign TLS: trust the extra roots in `SSL_CERT_FILE`.
    if let Some(path) = std::env::var_os("SSL_CERT_FILE") {
        if let Ok(pem) = std::fs::read(path) {
            if let Ok(certs) = reqwest::Certificate::from_pem_bundle(&pem) {
                for c in certs {
                    b = b.add_root_certificate(c);
                }
            }
        }
    }
    b.build()
        .map_err(|e| Error::Network(format!("client build: {}", e.without_url())))
}
