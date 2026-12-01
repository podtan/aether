use aether_auth::oidc::UserClaims;
use aether_config::{McpAuthConfig, OidcConfig};
use aether_mcp::middleware::{mcp_auth_middleware, AuthMiddlewareState, ForwardedAuth};
use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    middleware::from_fn_with_state,
    response::Response,
    routing::get,
    Router,
};
use serde_json::json;
use tower::ServiceExt;
use wiremock::{
    matchers::{header as wiremock_header, method, path},
    Mock, MockServer, ResponseTemplate,
};

// Simple handler that returns user info if authenticated
async fn protected_handler(req: Request<Body>) -> Response {
    if let Some(claims) = req.extensions().get::<UserClaims>() {
        Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(format!("Hello, {}!", claims.sub)))
            .unwrap()
    } else {
        Response::builder()
            .status(StatusCode::OK)
            .body(Body::from("Hello, anonymous!"))
            .unwrap()
    }
}

async fn setup_mock_oidc_server() -> MockServer {
    let mock_server = MockServer::start().await;

    // Mock OIDC discovery endpoint
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": mock_server.uri(),
            "userinfo_endpoint": format!("{}/userinfo", mock_server.uri()),
            "jwks_uri": format!("{}/jwks", mock_server.uri()),
            "authorization_endpoint": format!("{}/authorize", mock_server.uri()),
            "token_endpoint": format!("{}/token", mock_server.uri()),
        })))
        .mount(&mock_server)
        .await;

    mock_server
}

#[tokio::test]
async fn test_auth_disabled_allows_all_requests() {
    let config = McpAuthConfig {
        enabled: false,
        require_auth: false,
        public_health: true,
        issuer_url: None,
        audience: None,
    };

    let auth_state = AuthMiddlewareState::new(config)
        .await
        .expect("Should create auth state with disabled config");

    let app = Router::new()
        .route("/test", get(protected_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware));

    // Request without token should succeed
    let request = Request::builder().uri("/test").body(Body::empty()).unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// Mount a real JWKS endpoint on the mock IdP and mint a REAL RS256 token
/// for it — the middleware validates signatures via discovery since the
/// PEP port; a static "valid_token" string cannot survive real validation.
async fn serve_jwks_and_mint(mock_server: &MockServer, sub: &str, email: &str) -> String {
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    serve_jwks_and_mint_at(mock_server, sub, email, exp).await
}

async fn mount_jwks(mock_server: &MockServer) -> impl Fn(&str, &str, u64) -> String {
    use rsa::pkcs8::EncodePrivateKey;
    use rsa::traits::PublicKeyParts;

    fn b64url(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    let mut rng = rand::rngs::OsRng;
    let key = rsa::RsaPrivateKey::new(&mut rng, 2048).expect("rsa keygen");
    let pem = key.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF).expect("pem");
    let enc = jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).expect("encoding key");
    let pub_key = rsa::RsaPublicKey::from(&key);
    let n = b64url(&pub_key.n().to_bytes_be());
    let e = b64url(&pub_key.e().to_bytes_be());

    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "keys": [json!({
                "kty": "RSA", "use": "sig", "alg": "RS256", "kid": "test-key", "n": n, "e": e,
            })]
        })))
        .mount(mock_server)
        .await;

    let issuer = mock_server.uri();
    move |sub: &str, email: &str, exp: u64| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let claims = json!({
            "iss": issuer,
            "sub": sub,
            "aud": "unknown",
            "email": email,
            "groups": ["test"],
            "role": "user",
            "iat": now,
            "exp": exp,
        });
        jsonwebtoken::encode(
            &jsonwebtoken::Header {
                alg: jsonwebtoken::Algorithm::RS256,
                kid: Some("test-key".to_string()),
                ..Default::default()
            },
            &claims,
            &enc,
        )
        .expect("mint test token")
    }
}

/// As [`serve_jwks_and_mint`], with an explicit `exp` (a past value mints an
/// expired-but-otherwise-genuine token for the dead-bearer probe).
async fn serve_jwks_and_mint_at(
    mock_server: &MockServer,
    sub: &str,
    email: &str,
    exp: u64,
) -> String {
    mount_jwks(mock_server).await(sub, email, exp)
}

#[tokio::test]
async fn test_auth_enabled_valid_token() {
    let mock_server = setup_mock_oidc_server().await;

    // Mock successful userinfo response
    Mock::given(method("GET"))
        .and(path("/userinfo"))
        .and(wiremock_header("authorization", "Bearer valid_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sub": "user123",
            "email": "user@example.com",
            "name": "Test User",
        })))
        .mount(&mock_server)
        .await;

    let config = McpAuthConfig {
        enabled: true,
        require_auth: true,
        public_health: true,
        issuer_url: Some(mock_server.uri()),
        audience: None,
    };

    let _oidc_config = OidcConfig {
        provider: "test".to_string(),
        issuer_url: mock_server.uri(),
        client_id: "test_client".to_string(),
        client_secret: "test_secret".to_string(),
        redirect_url: "http://localhost/callback".to_string(),
        code_challenge_method: "S256".to_string(),
        scope: "openid email profile".to_string(),
    };

    let auth_state = AuthMiddlewareState::new(config)
        .await
        .expect("Should create auth state");

    let app = Router::new()
        .route("/test", get(protected_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware));

    // Request with a REAL minted token should succeed
    let token = serve_jwks_and_mint(&mock_server, "user123", "user@example.com").await;
    let request = Request::builder()
        .uri("/test")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_auth_enabled_invalid_token() {
    let mock_server = setup_mock_oidc_server().await;

    // Mock 401 response for invalid token
    Mock::given(method("GET"))
        .and(path("/userinfo"))
        .and(wiremock_header("authorization", "Bearer invalid_token"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "invalid_token",
        })))
        .mount(&mock_server)
        .await;

    let config = McpAuthConfig {
        enabled: true,
        require_auth: true,
        public_health: true,
        issuer_url: Some(mock_server.uri()),
        audience: None,
    };

    let _oidc_config = OidcConfig {
        provider: "test".to_string(),
        issuer_url: mock_server.uri(),
        client_id: "test_client".to_string(),
        client_secret: "test_secret".to_string(),
        redirect_url: "http://localhost/callback".to_string(),
        code_challenge_method: "S256".to_string(),
        scope: "openid email profile".to_string(),
    };

    let auth_state = AuthMiddlewareState::new(config)
        .await
        .expect("Should create auth state");

    let app = Router::new()
        .route("/test", get(protected_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware));

    // Request with invalid token should fail
    let request = Request::builder()
        .uri("/test")
        .header(header::AUTHORIZATION, "Bearer invalid_token")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_auth_required_missing_token() {
    let mock_server = setup_mock_oidc_server().await;

    let config = McpAuthConfig {
        enabled: true,
        require_auth: true,
        public_health: true,
        issuer_url: Some(mock_server.uri()),
        audience: None,
    };

    let _oidc_config = OidcConfig {
        provider: "test".to_string(),
        issuer_url: mock_server.uri(),
        client_id: "test_client".to_string(),
        client_secret: "test_secret".to_string(),
        redirect_url: "http://localhost/callback".to_string(),
        code_challenge_method: "S256".to_string(),
        scope: "openid email profile".to_string(),
    };

    let auth_state = AuthMiddlewareState::new(config)
        .await
        .expect("Should create auth state");

    let app = Router::new()
        .route("/test", get(protected_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware));

    // Request without token should fail when auth is required
    let request = Request::builder().uri("/test").body(Body::empty()).unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_auth_optional_missing_token() {
    let mock_server = setup_mock_oidc_server().await;

    let config = McpAuthConfig {
        enabled: true,
        require_auth: false, // Auth is optional
        public_health: true,
        issuer_url: Some(mock_server.uri()),
        audience: None,
    };

    let _oidc_config = OidcConfig {
        provider: "test".to_string(),
        issuer_url: mock_server.uri(),
        client_id: "test_client".to_string(),
        client_secret: "test_secret".to_string(),
        redirect_url: "http://localhost/callback".to_string(),
        code_challenge_method: "S256".to_string(),
        scope: "openid email profile".to_string(),
    };

    let auth_state = AuthMiddlewareState::new(config)
        .await
        .expect("Should create auth state");

    let app = Router::new()
        .route("/test", get(protected_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware));

    // Request without token should succeed when auth is optional
    let request = Request::builder().uri("/test").body(Body::empty()).unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_invalid_bearer_format() {
    let mock_server = setup_mock_oidc_server().await;

    let config = McpAuthConfig {
        enabled: true,
        require_auth: true,
        public_health: true,
        issuer_url: Some(mock_server.uri()),
        audience: None,
    };

    let _oidc_config = OidcConfig {
        provider: "test".to_string(),
        issuer_url: mock_server.uri(),
        client_id: "test_client".to_string(),
        client_secret: "test_secret".to_string(),
        redirect_url: "http://localhost/callback".to_string(),
        code_challenge_method: "S256".to_string(),
        scope: "openid email profile".to_string(),
    };

    let auth_state = AuthMiddlewareState::new(config)
        .await
        .expect("Should create auth state");

    let app = Router::new()
        .route("/test", get(protected_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware));

    // Request with malformed Authorization header (missing "Bearer ")
    let request = Request::builder()
        .uri("/test")
        .header(header::AUTHORIZATION, "just_a_token")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_user_claims_attached_to_request() {
    let mock_server = setup_mock_oidc_server().await;

    // Mock successful userinfo response
    Mock::given(method("GET"))
        .and(path("/userinfo"))
        .and(wiremock_header("authorization", "Bearer valid_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sub": "user456",
            "email": "testuser@example.com",
            "name": "Integration Test User",
            "preferred_username": "testuser",
        })))
        .mount(&mock_server)
        .await;

    let config = McpAuthConfig {
        enabled: true,
        require_auth: true,
        public_health: true,
        issuer_url: Some(mock_server.uri()),
        audience: None,
    };

    let _oidc_config = OidcConfig {
        provider: "test".to_string(),
        issuer_url: mock_server.uri(),
        client_id: "test_client".to_string(),
        client_secret: "test_secret".to_string(),
        redirect_url: "http://localhost/callback".to_string(),
        code_challenge_method: "S256".to_string(),
        scope: "openid email profile".to_string(),
    };

    let auth_state = AuthMiddlewareState::new(config)
        .await
        .expect("Should create auth state");

    let app = Router::new()
        .route("/test", get(protected_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware));

    // Request with a REAL minted token — claims must reach the handler
    let token = serve_jwks_and_mint(&mock_server, "user456", "testuser@example.com").await;
    let request = Request::builder()
        .uri("/test")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Read body to verify user info was passed through
    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body_str = String::from_utf8(body_bytes.to_vec()).unwrap();
    assert!(
        body_str.contains("user456"),
        "Response should contain user sub"
    );
}

/// A JWT-shaped but unverifiable token: header parses (so PEP proceeds past
/// `decode_header`), signature is garbage. Enough to drive the middleware
/// into the IdP lookup path, which is what these tests are about.
fn jwt_shaped_token() -> String {
    jwt_shaped_token_with_kid("test-key")
}

/// A JWT-shaped string that is NOT a real token: the given `kid`, claims for
/// the mock issuer's audience, and a bogus signature — fails signature
/// validation when the kid resolves, and the kid lookup itself when it does not.
fn jwt_shaped_token_with_kid(kid: &str) -> String {
    fn b64url(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }
    let header = serde_json::to_vec(&json!({"alg": "RS256", "typ": "JWT", "kid": kid})).unwrap();
    format!(
        "{}.{}.{}",
        b64url(&header),
        b64url(br#"{"iss":"x","sub":"u","aud":"unknown"}"#),
        b64url(b"not-a-real-signature")
    )
}

#[tokio::test]
async fn test_warmup_populates_idp_caches_before_any_request() {
    use wiremock::matchers::path;

    let mock_server = setup_mock_oidc_server().await;
    // JWKS must exist BEFORE the auth state is built for the warm-up to fetch it.
    let token = serve_jwks_and_mint(&mock_server, "warm", "warm@example.com").await;

    let config = McpAuthConfig {
        enabled: true,
        require_auth: true,
        public_health: true,
        issuer_url: Some(mock_server.uri()),
        audience: None,
    };
    let auth_state = AuthMiddlewareState::new(config).await.expect("auth state");

    // Warm-up = exactly one discovery + one JWKS fetch, with ZERO requests served.
    let requests = mock_server.received_requests().await.unwrap();
    let paths: Vec<String> = requests.iter().map(|r| r.url.path().to_string()).collect();
    assert_eq!(
        paths,
        vec![
            "/.well-known/openid-configuration".to_string(),
            "/jwks".to_string()
        ],
        "warm-up must fetch discovery then JWKS, and nothing else"
    );

    let app = Router::new()
        .route("/test", get(protected_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware));
    let request = Request::builder()
        .uri("/test")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // The validated request must NOT have paid an IdP round-trip.
    assert_eq!(
        mock_server.received_requests().await.unwrap().len(),
        2,
        "first request must hit warm caches, not the IdP"
    );
    let _ = path("/unused"); // keep the matcher import exercised in this scope
}

#[tokio::test]
async fn test_idp_outage_is_503_auth_degraded_not_401() {
    let mock_server = MockServer::start().await;
    // IdP is "down": discovery answers 500.
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&mock_server)
        .await;

    let config = McpAuthConfig {
        enabled: true,
        require_auth: true,
        public_health: true,
        issuer_url: Some(mock_server.uri()),
        audience: None,
    };
    // Warm-up failure must NOT block construction — boot proceeds, loud.
    let auth_state = AuthMiddlewareState::new(config)
        .await
        .expect("IdP outage at boot must not prevent auth state creation");

    let app = Router::new()
        .route("/test", get(protected_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware));
    let request = Request::builder()
        .uri("/test")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", jwt_shaped_token()),
        )
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();

    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "IdP outage is a retryable upstream failure, not an invalid token"
    );
    assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "5");
    // 503 is "retry later", NEVER "re-mint": the discovery hint rides, the
    // re-mint signal must not (the re-mint-on-401 contract).
    let www = response
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .expect("discovery hint present on 503")
        .to_str()
        .unwrap();
    assert!(www.contains(r#"realm="aether-mcp""#), "{www}");
    assert!(
        !www.contains("invalid_token"),
        "503 must not signal re-mint: {www}"
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], "auth_degraded");
}

#[tokio::test]
async fn test_bad_signature_stays_401_when_idp_is_healthy() {
    let mock_server = setup_mock_oidc_server().await;
    serve_jwks_and_mint(&mock_server, "someone", "someone@example.com").await;

    let config = McpAuthConfig {
        enabled: true,
        require_auth: true,
        public_health: true,
        issuer_url: Some(mock_server.uri()),
        audience: None,
    };
    let auth_state = AuthMiddlewareState::new(config).await.expect("auth state");
    let app = Router::new()
        .route("/test", get(protected_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware));
    let request = Request::builder()
        .uri("/test")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", jwt_shaped_token()),
        )
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// ─── re-mint-on-401 contract: the KEYED `error="invalid_token"` signal ───
//
// The client leg (the MCP client transport) invalidates, re-mints and retries
// ONCE on `401 + WWW-Authenticate: Bearer …, error="invalid_token"` — and on
// nothing else. aether never re-mints the caller's bearer (passthrough law);
// this is the SERVER half of the contract: the
// signal is keyed to the token-invalidity subset of the 401 arm and is never
// emitted on a deny, a format fault, or a 503. Through aether's request path
// (discovery → JWKS → signature/iss/aud/exp — no userinfo enrichment) the
// reachable dead-bearer class is pep's JwtValidation: expired, malformed,
// bad signature, and the kid-split (dual-provider JWKS divergence) shape.

fn www_authenticate(response: &Response) -> String {
    response
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .expect("WWW-Authenticate present")
        .to_str()
        .unwrap()
        .to_string()
}

fn assert_keyed_401(response: &Response, what: &str) {
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
    let www = www_authenticate(response);
    assert!(www.contains(r#"realm="aether-mcp""#), "{what}: {www}");
    assert!(
        www.contains(r#"error="invalid_token""#),
        "{what} is a dead bearer and MUST carry the re-mint signal: {www}"
    );
    assert_eq!(www.matches("error=").count(), 1, "{what}: {www}");
}

fn assert_unsignalled_401(response: &Response, what: &str) {
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{what}");
    let www = www_authenticate(response);
    assert!(www.contains(r#"realm="aether-mcp""#), "{what}: {www}");
    assert!(
        !www.contains("error="),
        "{what} must NOT carry a re-mint signal (a client minting on it is the client-side twin of PERMISSION-DENIAL-IS-TERMINAL): {www}"
    );
}

async fn keyed_auth_app(mock_server: &MockServer) -> Router {
    let config = McpAuthConfig {
        enabled: true,
        require_auth: true,
        public_health: true,
        issuer_url: Some(mock_server.uri()),
        audience: None,
    };
    let auth_state = AuthMiddlewareState::new(config).await.expect("auth state");
    Router::new()
        .route("/test", get(protected_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware))
}

fn bearer_request(bearer: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().uri("/test");
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::empty()).unwrap()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Dead bearers at aether's edge — expired, bad signature, and the kid-split
/// shape — all answer 401 WITH the keyed signal; the same key's live token
/// still passes (the control: the IdP is healthy, the 401s are the tokens').
#[tokio::test]
async fn test_dead_bearer_401_carries_the_keyed_invalid_token_signal() {
    let mock_server = setup_mock_oidc_server().await;
    let mint = mount_jwks(&mock_server).await;
    let live = mint("u", "u@example.com", now_secs() + 3600);
    let expired = mint("u", "u@example.com", now_secs() - 3600);
    let app = keyed_auth_app(&mock_server).await;

    let control = app
        .clone()
        .oneshot(bearer_request(Some(&live)))
        .await
        .unwrap();
    assert_eq!(control.status(), StatusCode::OK, "live token passes");

    let r = app
        .clone()
        .oneshot(bearer_request(Some(&expired)))
        .await
        .unwrap();
    assert_keyed_401(&r, "expired bearer");

    let r = app
        .clone()
        .oneshot(bearer_request(Some(&jwt_shaped_token())))
        .await
        .unwrap();
    assert_keyed_401(&r, "bad-signature bearer");

    // The dual-provider specimen: the bearer's kid is not in the
    // configured IdP's JWKS (dual-provider divergence). pep's own message for
    // this path says the token is "likely VALID: do not re-mint, check IdP
    // replica convergence" — the signal here follows the ruled contract at the
    // PepError-class level (JwtValidation is keyed; no string-coupling to pep's
    // text), and the root cure is the IdP leg (one exchanger per account). A
    // refinement of this sub-case is a ruling, not a patch default; the test
    // pins the current contract so any change is deliberate.
    let r = app
        .oneshot(bearer_request(Some(&jwt_shaped_token_with_kid(
            "other-provider-key",
        ))))
        .await
        .unwrap();
    assert_keyed_401(&r, "kid-split bearer");
}

/// 401s that are NOT a dead bearer never carry the signal: a malformed
/// Authorization header is a client format fault (a fresh token sent the same
/// way fails the same way); the missing-header case IS the AuthenticationRequired
/// class (nothing valid to present — obtaining a credential is the cure) and
/// is keyed.
#[tokio::test]
async fn test_401_without_the_signal_never_mints_on_a_format_fault() {
    let mock_server = setup_mock_oidc_server().await;
    let app = keyed_auth_app(&mock_server).await;

    let malformed = Request::builder()
        .uri("/test")
        .header(header::AUTHORIZATION, "just_a_token")
        .body(Body::empty())
        .unwrap();
    let r = app.clone().oneshot(malformed).await.unwrap();
    assert_unsignalled_401(&r, "malformed Authorization header");

    let r = app.oneshot(bearer_request(None)).await.unwrap();
    assert_keyed_401(&r, "missing Authorization header");
}

async fn forwarded_bearer_handler(req: Request<Body>) -> Response {
    match req.extensions().get::<ForwardedAuth>() {
        Some(ForwardedAuth(bearer)) => Response::builder()
            .status(StatusCode::OK)
            .body(Body::from(bearer.clone()))
            .unwrap(),
        None => Response::builder()
            .status(StatusCode::OK)
            .body(Body::from("no-forwarded-auth"))
            .unwrap(),
    }
}

/// Structural no-mint assertion: what the request path forwards downstream is
/// the CALLER's credential byte-for-byte — aether substitutes nothing of its
/// own (passthrough law). The re-mint contract's minting leg lives in the
/// client; this pins that the server leg has none.
#[tokio::test]
async fn test_forwarded_auth_is_the_callers_bearer_verbatim() {
    let mock_server = setup_mock_oidc_server().await;
    let mint = mount_jwks(&mock_server).await;
    let token = mint("caller", "caller@example.com", now_secs() + 3600);
    let config = McpAuthConfig {
        enabled: true,
        require_auth: true,
        public_health: true,
        issuer_url: Some(mock_server.uri()),
        audience: None,
    };
    let auth_state = AuthMiddlewareState::new(config).await.expect("auth state");
    let app = Router::new()
        .route("/test", get(forwarded_bearer_handler))
        .layer(from_fn_with_state(auth_state, mcp_auth_middleware));
    let r = app.oneshot(bearer_request(Some(&token))).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body = axum::body::to_bytes(r.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        body.as_ref(),
        token.as_bytes(),
        "forwarded bearer must be the caller's, verbatim"
    );
}
