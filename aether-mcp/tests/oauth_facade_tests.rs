//! Regression tests for `OAuthFacade::from_oidc_config` (issue 2bf2be1a).
//!
//! The production panic: a 200 JSON body that is NOT a valid OIDC discovery
//! document made `discovery["authorization_endpoint"].as_str().unwrap()`
//! panic on the startup thread and took the whole aether process down.
//! Every failure mode here must be an `Err` — never a panic.

use aether_config::OidcConfig;
use aether_mcp::transport::{
    facade_missing_response, spawn_facade_retry_with, FacadeMap, OAuthFacade,
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::RwLock;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn test_oidc_config(issuer_url: &str) -> OidcConfig {
    OidcConfig {
        provider: "test".to_string(),
        issuer_url: issuer_url.to_string(),
        client_id: "test-client".to_string(),
        client_secret: "test-secret".to_string(),
        redirect_url: "http://localhost:9001/callback".to_string(),
        code_challenge_method: "S256".to_string(),
        scope: "openid".to_string(),
    }
}

/// (a) A valid discovery document parses and both endpoints land on the facade.
#[tokio::test]
async fn facade_parses_valid_discovery_document() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": "https://idp.example.com",
            "authorization_endpoint": "https://idp.example.com/oauth2/authorize",
            "token_endpoint": "https://idp.example.com/oauth2/token"
        })))
        .mount(&server)
        .await;

    let facade = OAuthFacade::from_oidc_config(&test_oidc_config(&server.uri()))
        .await
        .expect("a valid discovery document must parse");
    assert_eq!(
        facade.authorization_endpoint,
        "https://idp.example.com/oauth2/authorize"
    );
    assert_eq!(
        facade.token_endpoint,
        "https://idp.example.com/oauth2/token"
    );
}

/// (b) THE production panic case: HTTP 200 with JSON that is not an OIDC
/// document (wrong well-known path, non-OIDC service, proxy error body).
/// Must be an `Err` naming the missing field — never a panic.
#[tokio::test]
async fn facade_errors_on_json_without_oidc_fields() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "error": "not found",
            "message": "no such route"
        })))
        .mount(&server)
        .await;

    let err = OAuthFacade::from_oidc_config(&test_oidc_config(&server.uri()))
        .await
        .expect_err("JSON without OIDC fields must be an Err, never a panic");
    let msg = err.to_string();
    assert!(
        msg.contains("authorization_endpoint"),
        "error must name the missing field, got: {msg}"
    );
    assert!(
        msg.contains("issuer_url"),
        "error must point at the configured issuer, got: {msg}"
    );
}

/// (c) Unreachable issuer: connection refused fails fast as an `Err`
/// (the request timeout bounds the slow-blackhole case the same way).
#[tokio::test]
async fn facade_errors_on_unreachable_issuer() {
    // Bind then drop a listener to get a port that is guaranteed closed.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let err = OAuthFacade::from_oidc_config(&test_oidc_config(&format!("http://127.0.0.1:{port}")))
        .await
        .expect_err("unreachable issuer must be an Err, not a panic");
    assert!(
        err.to_string().contains("discovery"),
        "error should point at the discovery failure, got: {err}"
    );
}

// ---------------------------------------------------------------------------
// Boot-discovery failure must not be permanent (the live v0.3.9 restart
// specimen: IdP path errors for ~2 min right at the boot instant left
// one API without its OAuth facade until the next restart).
// ---------------------------------------------------------------------------

fn valid_discovery_mock() -> Mock {
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": "https://idp.example.com",
            "authorization_endpoint": "https://idp.example.com/oauth2/authorize",
            "token_endpoint": "https://idp.example.com/oauth2/token"
        })))
}

/// (d) IdP down at boot (500 ×2), then healthy → the background retry builds
/// the facade and it lands in the shared map WITHOUT a restart. On the old
/// code nothing ever wrote to the map after boot — this test cannot pass there.
#[tokio::test]
async fn facade_retry_builds_after_transient_idp_failure() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    valid_discovery_mock().mount(&server).await;

    let facades: FacadeMap = Arc::new(RwLock::new(HashMap::new()));
    spawn_facade_retry_with(
        "example-api".to_string(),
        test_oidc_config(&server.uri()),
        facades.clone(),
        Duration::from_millis(20),
        Duration::from_millis(100),
    );

    let built = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(f) = facades.read().await.get("example-api") {
                return f.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("facade must build once the IdP answers");
    assert_eq!(built.token_endpoint, "https://idp.example.com/oauth2/token");
    // The boot attempt (not modelled here) + 2 failed retries + 1 success = 3 here.
    assert!(
        server.received_requests().await.unwrap().len() >= 3,
        "retry must have re-attempted after the failures"
    );
}

/// (e) IdP stays down → the map stays empty (never a panic, never a half-built
/// facade) and the retry keeps re-attempting with growing delay.
#[tokio::test]
async fn facade_retry_keeps_trying_while_idp_down() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let facades: FacadeMap = Arc::new(RwLock::new(HashMap::new()));
    let handle = spawn_facade_retry_with(
        "example-api".to_string(),
        test_oidc_config(&server.uri()),
        facades.clone(),
        Duration::from_millis(20),
        Duration::from_millis(80),
    );
    tokio::time::sleep(Duration::from_millis(350)).await;

    assert!(
        facades.read().await.get("example-api").is_none(),
        "a down IdP must never produce a facade"
    );
    assert!(
        !handle.is_finished(),
        "the retry task must still be running"
    );
    let hits = server.received_requests().await.unwrap().len();
    assert!(hits >= 3, "expected several re-attempts, saw {hits}");
    assert!(
        hits <= 7,
        "backoff must grow (capped), saw {hits} attempts in 350 ms"
    );
}

/// (f) OIDC configured but the facade has not built → 503 + Retry-After,
/// retryable — never a lying 404 for an API that IS configured.
#[tokio::test]
async fn facade_missing_is_503_retryable_when_oidc_configured() {
    let response = facade_missing_response("example-api", true);
    assert_eq!(response.status(), 503);
    assert_eq!(
        response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("5")
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "oauth_facade_unavailable");
    assert_eq!(json["retryable"], true);
}

/// (g) No OIDC config → 404, honestly: there is no facade for this API.
#[tokio::test]
async fn facade_missing_is_404_when_not_configured() {
    let response = facade_missing_response("plain", false);
    assert_eq!(response.status(), 404);
}
