//! Shared outbound HTTP client builder with safe defaults.
//!
//! Raw `reqwest::Client::new()`, `reqwest::get()`, and `reqwest::Client::builder()`
//! are banned in production code by `clippy.toml` because `reqwest`'s defaults
//! follow up to 10 redirects and set no timeouts. Use [`client_builder`] so every
//! outbound client starts with bounded connect/request timeouts and
//! [`reqwest::redirect::Policy::none()`].

use std::time::Duration;

/// Default total request timeout applied by [`client_builder`].
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default TCP/TLS connect timeout applied by [`client_builder`].
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Returns a [`reqwest::ClientBuilder`] preconfigured with safe outbound defaults:
///
/// - [`DEFAULT_CONNECT_TIMEOUT`] (10s) connect timeout
/// - [`DEFAULT_TIMEOUT`] (30s) total request timeout
/// - [`reqwest::redirect::Policy::none()`] so auth headers and signed proofs
///   are never replayed to a redirect target
///
/// Callers may override `.timeout()`, `.connect_timeout()`, or `.redirect()`
/// when a specific endpoint requires different bounds.
#[expect(
    clippy::disallowed_methods,
    reason = "centralized HTTP client builder that sets safe timeouts and redirect policy"
)]
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .timeout(DEFAULT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_builder_builds_with_defaults() {
        client_builder()
            .build()
            .expect("default HTTP client builder must build");
    }
}
