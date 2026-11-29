//! Proof that the bounded IdP client kills the hang class (pep 0.5.22/0.5.23
//! defect family): against an IdP that accepts the connection and never
//! answers, a request errors inside the budget instead of hanging the caller;
//! against a healthy IdP the default client round-trips cleanly.

use std::time::{Duration, Instant};

use aether_auth::{idp_http_client, idp_http_client_with, IDP_CONNECT_TIMEOUT, IDP_TIMEOUT};
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

/// An IdP that accepts the TCP connection and never answers — the black-holed
/// provider shape. Thirty seconds is far beyond any budget under test.
async fn black_holed_idp() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    server
}

#[test]
fn defaults_are_the_ratified_platform_budgets() {
    assert_eq!(IDP_CONNECT_TIMEOUT, Duration::from_secs(5));
    assert_eq!(IDP_TIMEOUT, Duration::from_secs(15));
}

#[tokio::test]
async fn fails_closed_inside_the_total_budget_against_a_black_holed_idp() {
    let idp = black_holed_idp().await;
    // The shipped budget (300 ms total via the same builder) — the SHAPE is what
    // is pinned: the request returns an error instead of hanging.
    let client = idp_http_client_with(Duration::from_secs(1), Duration::from_millis(300))
        .expect("client builds");

    let started = Instant::now();
    let result = client.get(idp.uri()).send().await;

    assert!(result.is_err(), "a black-holed IdP must not answer 200");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the call must fail inside the budget, took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn default_client_fails_closed_inside_the_shipped_budget() {
    let idp = black_holed_idp().await;
    let client = idp_http_client().expect("default client builds");

    let started = Instant::now();
    let result = client.get(idp.uri()).send().await;

    assert!(
        result.is_err(),
        "the default client must not hang on a black-holed IdP"
    );
    assert!(
        started.elapsed() < IDP_TIMEOUT + Duration::from_secs(5),
        "the default client must fail inside its {:?} total budget, took {:?}",
        IDP_TIMEOUT,
        started.elapsed()
    );
}

#[tokio::test]
async fn default_client_round_trips_against_a_healthy_idp() {
    let idp = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .expect(1)
        .mount(&idp)
        .await;

    let client = idp_http_client().expect("default client builds");
    let response = client
        .get(idp.uri())
        .send()
        .await
        .expect("healthy IdP answers");
    assert_eq!(response.status().as_u16(), 200);
    let body: serde_json::Value = response.json().await.expect("json body");
    assert_eq!(body["ok"], serde_json::json!(true));
}
