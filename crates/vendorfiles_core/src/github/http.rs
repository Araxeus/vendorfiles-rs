//! The HTTP clients: one for GitHub's JSON API, one for downloading bytes.
//!
//! `reqwest` is built with `rustls-no-provider`, so the process has to name a crypto provider
//! before a client can be created. Doing that here - rather than pulling in reqwest's `rustls`
//! feature - keeps `ring` as the only crypto backend in the tree; that feature would add
//! aws-lc-rs alongside the `ring` build octocrab already uses.

use std::sync::Once;
use std::time::Duration;

use crate::error::{Result, VendorError};

/// Sent on every request; the GitHub API rejects requests without one.
pub const USER_AGENT: &str = concat!("vendorfiles/", env!("CARGO_PKG_VERSION"));

/// Installs `ring` as the process-wide rustls provider, once.
fn install_tls_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // An error here only means a provider was already installed, which is just as good.
        #[expect(
            deprecated,
            reason = "ring lacks post-quantum key exchange; its replacement is aws-lc-rs"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// How long a connection may take to open.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a single read may stall. Per read, so a large download still finishes.
pub const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// How many redirects one request may follow.
const MAX_REDIRECTS: usize = 10;

/// Builds a client with the tool's user agent and a working TLS stack.
///
/// # Errors
///
/// Returns [`VendorError::Http`] if the client cannot be constructed.
pub fn client() -> Result<reqwest::Client> {
    builder()
        .build()
        .map_err(|e| VendorError::Http(e.to_string()))
}

/// Builds a client for downloading bytes.
///
/// It never decodes a body. A server that labels a `.tar.gz` as `Content-Encoding: gzip` would
/// otherwise hand over a `.tar` under the `.gz` name, and its published checksum would not
/// match.
///
/// # Errors
///
/// Returns [`VendorError::Http`] if the client cannot be constructed.
pub fn download_client() -> Result<reqwest::Client> {
    builder()
        .no_gzip()
        .build()
        .map_err(|e| VendorError::Http(e.to_string()))
}

/// The settings both clients share: user agent, timeouts and the redirect policy.
fn builder() -> reqwest::ClientBuilder {
    install_tls_provider();
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let from = attempt.previous().last().map(reqwest::Url::scheme);
            if is_downgrade(from, attempt.url().scheme()) {
                let error = format!("refused a redirect from https to {}", attempt.url());
                return attempt.error(error);
            }
            reqwest::redirect::Policy::limited(MAX_REDIRECTS).redirect(attempt)
        }))
}

/// Whether a redirect leaves `https` for plain `http`, where anyone on the path can swap the
/// bytes.
fn is_downgrade(from: Option<&str>, to: &str) -> bool {
    from == Some("https") && to == "http"
}

#[cfg(test)]
mod tests {
    use super::{client, download_client, is_downgrade};

    #[test]
    fn a_client_can_be_built_which_proves_the_tls_provider_is_installed() {
        // With `rustls-no-provider` and no provider installed, this fails.
        assert!(client().is_ok());
        // The provider install must be idempotent.
        assert!(client().is_ok());
        assert!(download_client().is_ok());
    }

    #[test]
    fn only_a_redirect_from_https_to_http_is_a_downgrade() {
        assert!(is_downgrade(Some("https"), "http"));
        assert!(!is_downgrade(Some("https"), "https"));
        assert!(!is_downgrade(Some("http"), "http"));
        assert!(!is_downgrade(Some("http"), "https"));
        assert!(!is_downgrade(None, "http"));
    }
}
