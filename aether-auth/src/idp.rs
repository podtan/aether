//! Bounded HTTP client for every IdP round-trip aether makes itself.
//!
//! The defect class pep cured in 0.5.22 (`ResourceServerClient`) and 0.5.23
//! (`OidcClient`): a bare `reqwest::Client::new()` has no connect or total
//! timeout, so a slow or black-holed identity provider hangs the caller
//! indefinitely. aether validates bearer tokens through pep, but its OWN IdP
//! legs — the web login's discovery, PKCE code exchange and userinfo fetch,
//! the OAuth facade's token proxy, the legacy userinfo validator — do not ride
//! pep's `OidcClient`, so a pep bump cannot bound them. Each of them builds its
//! client here instead: one set of budgets (the ratified platform defaults,
//! mirroring pep's `DEFAULT_IDP_CONNECT_TIMEOUT` / `DEFAULT_IDP_TIMEOUT`),
//! nothing to drift. A timeout is a transport error on the call that made it,
//! surfaced loud by that call's existing error path.

use std::time::Duration;

/// Connect budget for an IdP round-trip (pep `DEFAULT_IDP_CONNECT_TIMEOUT`).
pub const IDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Total budget for an IdP round-trip (pep `DEFAULT_IDP_TIMEOUT`).
pub const IDP_TIMEOUT: Duration = Duration::from_secs(15);

/// Outer backstop for an IdP leg aether cannot bound per-request because the
/// HTTP client belongs to a dependency (`openid`'s discovery builds its own,
/// on a different reqwest major): two sequential fetches each allowed the full
/// [`IDP_TIMEOUT`], plus skew. Mirrors aether-mcp's warm-up backstop so the two
/// never disagree; it is a boot-time fence, never a request-path budget.
pub const IDP_BACKSTOP_TIMEOUT: Duration = Duration::from_secs(IDP_TIMEOUT.as_secs() * 2 + 5);

/// IdP client with the platform-default budgets. Hosts build it once and share
/// it (one connection pool); a failed build is an infra fault, never swallowed.
pub fn idp_http_client() -> Result<reqwest::Client, reqwest::Error> {
    idp_http_client_with(IDP_CONNECT_TIMEOUT, IDP_TIMEOUT)
}

/// IdP client with explicit budgets — for hosts that carry their own and for
/// the proof tests. Production paths use [`idp_http_client`].
pub fn idp_http_client_with(
    connect_timeout: Duration,
    timeout: Duration,
) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(timeout)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_ratified_platform_budgets() {
        assert_eq!(IDP_CONNECT_TIMEOUT, Duration::from_secs(5));
        assert_eq!(IDP_TIMEOUT, Duration::from_secs(15));
        assert_eq!(IDP_BACKSTOP_TIMEOUT, Duration::from_secs(35));
    }

    #[test]
    fn default_client_builds() {
        let client = idp_http_client().expect("static budgets build a client");
        // reqwest exposes no getter for the configured budgets; the behavioural
        // pins live in tests/idp_timeouts.rs.
        drop(client);
    }
}
