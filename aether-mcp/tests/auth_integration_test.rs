use aether_auth::oidc::UserClaims;
use aether_config::{McpAuthConfig, OidcConfig};
use aether_mcp::middleware::{mcp_auth_middleware, AuthMiddlewareState};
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

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let claims = json!({
        "iss": mock_server.uri(),
        "sub": sub,
        "aud": "unknown",
        "email": email,
        "groups": ["test"],
        "role": "user",
        "iat": now,
        "exp": now + 3600,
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
    fn b64url(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }
    format!(
        "{}.{}.{}",
        b64url(br#"{"alg":"RS256","typ":"JWT","kid":"test-key"}"#),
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
