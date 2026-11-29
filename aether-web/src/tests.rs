use aether_config::AetherConfig;

#[tokio::test]
async fn test_router_creation_with_mcp_client() {
    // Create minimal config
    let config = AetherConfig {
        session: Some(aether_config::SessionConfig {
            secret_key: "test_secret".to_string(),
            cookie_name: "test_session".to_string(),
            max_age: 3600,
        }),
        ..AetherConfig::default()
    };

    // Should be able to create router without OIDC config (will use dev mode)
    let router = crate::create_router_with_mcp_client(&config, "http://localhost:9000").await;
    assert!(router.is_ok());
}

#[tokio::test]
async fn test_full_config_example_with_mcp_client() {
    // Test with full OIDC config (would fail network connection but shouldn't panic)
    let config = create_full_test_config();

    let result = crate::create_router_with_mcp_client(&config, "http://localhost:9000").await;
    // This might fail due to network connectivity to OIDC provider, which is expected in tests
    match result {
        Ok(_) => println!("✅ Router created successfully with OIDC config"),
        Err(e) => println!(
            "⚠️  Router creation failed (expected in test environment): {}",
            e
        ),
    }
}

#[tokio::test]
async fn test_dev_mode_config_with_mcp_client() {
    let config = create_dev_mode_config();

    let result = crate::create_router_with_mcp_client(&config, "http://localhost:9000").await;
    assert!(result.is_ok(), "Dev mode router should always work");

    println!("✅ Dev mode router created successfully!");
    println!("🔧 Dev mode: enabled");
    println!(
        "🍪 Session cookie: {}",
        config.session.as_ref().unwrap().cookie_name
    );
    println!(
        "👤 Dev user: {} ({})",
        config.dev.as_ref().unwrap().local_dev_name,
        config.dev.as_ref().unwrap().local_dev_role
    );
}

fn create_full_test_config() -> AetherConfig {
    AetherConfig {
        session: Some(aether_config::SessionConfig {
            secret_key: "test_secret_key_for_testing".to_string(),
            cookie_name: "aether_test_session".to_string(),
            max_age: 28800, // 8 hours
        }),
        oidc: Some(aether_config::OidcConfig {
            provider: "kanidm".to_string(),
            issuer_url: "https://auth.example.com".to_string(),
            client_id: "aether-web".to_string(),
            client_secret: "test-secret".to_string(),
            redirect_url: "http://localhost:8080/auth/callback".to_string(),
            code_challenge_method: "S256".to_string(),
            scope: "openid email profile".to_string(),
        }),
        dev: Some(aether_config::DevConfig {
            local_dev_mode: false, // OIDC mode
            local_dev_email: "dev@example.com".to_string(),
            local_dev_role: "user".to_string(),
            local_dev_name: "Dev User".to_string(),
        }),
        ..AetherConfig::default()
    }
}

fn create_dev_mode_config() -> AetherConfig {
    AetherConfig {
        session: Some(aether_config::SessionConfig {
            secret_key: "dev_secret_key".to_string(),
            cookie_name: "aether_dev_session".to_string(),
            max_age: 3600, // 1 hour for dev
        }),
        dev: Some(aether_config::DevConfig {
            local_dev_mode: true, // Dev mode enabled
            local_dev_email: "admin@localhost".to_string(),
            local_dev_role: "admin".to_string(),
            local_dev_name: "Local Admin".to_string(),
        }),
        ..AetherConfig::default()
    }
}

#[tokio::test]
async fn test_login_template_rendering() {
    use askama::Template;

    // Test dev mode template
    let dev_template = crate::LoginTemplate::new_standalone(true, None);
    let rendered = dev_template.render();
    assert!(rendered.is_ok(), "Dev mode login template should render");
    let html = rendered.unwrap();
    assert!(
        html.contains("Development Mode Active"),
        "Should show dev mode notice"
    );
    assert!(
        html.contains("Development Login"),
        "Should show dev login button"
    );

    // Test non-dev mode template
    let prod_template = crate::LoginTemplate::new_standalone(false, None);
    let rendered = prod_template.render();
    assert!(rendered.is_ok(), "Production login template should render");
    let html = rendered.unwrap();
    assert!(
        !html.contains("Development Mode Active"),
        "Should not show dev mode notice"
    );
    assert!(
        !html.contains("Development Login"),
        "Should not show dev login button"
    );
    assert!(
        html.contains("Sign in with Kanidm"),
        "Should show OIDC login button"
    );

    println!("✅ Login templates render correctly for both dev and production modes");
}

#[tokio::test]
async fn test_home_template_rendering() {
    use askama::Template;

    let template = crate::HomeTemplate::new_standalone(None);
    let rendered = template.render();
    assert!(rendered.is_ok(), "Home template should render");
    let html = rendered.unwrap();
    assert!(
        html.contains("Multi-Config Manager"),
        "Should contain page title"
    );
    assert!(
        html.contains("Upload OpenAPI Specification"),
        "Should contain upload form"
    );

    println!("✅ Home template renders correctly");
}

#[tokio::test]
async fn test_apis_template_with_runtime_apis() {
    use askama::Template;

    // Test ApiListTemplate with both uploaded and runtime APIs
    let configs = vec![
        // A simulated uploaded API
        crate::ConfigInfo {
            api_name: "uploaded-api".to_string(),
            openapi_content: "{}".to_string(),
            config_content: "{}".to_string(),
            base_url: "https://api.example.com".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        },
        // A simulated runtime API (these would normally be added by the
        // runtime callback)
        crate::ConfigInfo {
            api_name: "runtime-api".to_string(),
            openapi_content: "".to_string(), // Runtime APIs have minimal info
            config_content: "".to_string(),
            base_url: "".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        },
    ];

    let template = crate::ApiListTemplate::new_standalone(configs, None);

    let rendered = template.render();
    assert!(rendered.is_ok(), "API list template should render");
    let html = rendered.unwrap();

    // Verify both APIs are displayed
    assert!(html.contains("uploaded-api"), "Should contain uploaded API");
    assert!(html.contains("runtime-api"), "Should contain runtime API");
    assert!(
        html.contains("https://api.example.com"),
        "Should contain base URL for uploaded API"
    );

    println!("✅ API list template renders correctly with both uploaded and runtime APIs");
}

#[tokio::test]
async fn test_template_paths_are_standalone() {
    use askama::Template;

    // Test that all templates use standalone paths (no /web prefix)
    let home_template = crate::HomeTemplate::new_standalone(None);
    let home_html = home_template.render().unwrap();

    // Should contain action="/upload" not "/web/upload"
    assert!(
        home_html.contains(r#"action="/upload""#),
        "Home template should have action='/upload'"
    );
    assert!(
        !home_html.contains(r#"action="/web/upload""#),
        "Home template should not have /web/upload"
    );

    // Should contain href="/apis" not "/web/apis"
    assert!(
        home_html.contains(r#"href="/apis""#),
        "Home template should have href='/apis'"
    );
    assert!(
        !home_html.contains(r#"href="/web/apis""#),
        "Home template should not have /web/apis"
    );

    // Test upload result template
    let upload_template =
        crate::UploadResultTemplate::new_standalone(true, "Test message".to_string(), None);
    let upload_html = upload_template.render().unwrap();

    // Should contain href="/" not "/web/"
    assert!(
        upload_html.contains(r#"href="/""#),
        "Upload result should have href='/'"
    );
    assert!(
        !upload_html.contains(r#"href="/web/""#),
        "Upload result should not have /web/"
    );

    // Test API list template
    let api_template = crate::ApiListTemplate::new_standalone(vec![], None);
    let api_html = api_template.render().unwrap();

    // Should contain href="/" not "/web/"
    assert!(
        api_html.contains(r#"href="/""#),
        "API list should have href='/'"
    );
    assert!(
        !api_html.contains(r#"href="/web/""#),
        "API list should not have /web/"
    );

    println!("✅ All templates use standalone paths (no /web prefix)");
}

#[tokio::test]
async fn test_web_state_with_runtime_callback() {
    // Test WebState with runtime APIs callback
    let runtime_apis = vec!["test-api-1".to_string(), "test-api-2".to_string()];
    let runtime_apis_clone = runtime_apis.clone();

    let callback = move || {
        let apis = runtime_apis_clone.clone();
        async move { apis }
    };

    let web_state = crate::WebState::new_with_runtime_apis_callback(callback);

    // Verify callback is set
    assert!(
        web_state.runtime_apis_callback.is_some(),
        "Runtime APIs callback should be set"
    );

    // Test the callback
    if let Some(callback) = &web_state.runtime_apis_callback {
        let result = callback().await;
        assert_eq!(result.len(), 2, "Should return 2 runtime APIs");
        assert!(
            result.contains(&"test-api-1".to_string()),
            "Should contain test-api-1"
        );
        assert!(
            result.contains(&"test-api-2".to_string()),
            "Should contain test-api-2"
        );
    }

    println!("✅ WebState with runtime APIs callback works correctly");
}

#[tokio::test]
async fn test_login_redirect_no_loop() {
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt; // For oneshot

    // Create minimal config for testing
    let config = AetherConfig {
        session: Some(aether_config::SessionConfig {
            secret_key: "test_secret_for_redirect_test".to_string(),
            cookie_name: "test_session".to_string(),
            max_age: 3600,
        }),
        dev: Some(aether_config::DevConfig {
            local_dev_mode: true,
            local_dev_email: "test@example.com".to_string(),
            local_dev_role: "user".to_string(),
            local_dev_name: "Test User".to_string(),
        }),
        ..AetherConfig::default()
    };

    // Create router with MCP client
    let app = crate::create_router_with_mcp_client(&config, "http://localhost:9000")
        .await
        .expect("Router should be created successfully");

    // Test GET /login -> should redirect to /auth/login (not /web/auth/login)
    let response = app
        .oneshot(
            Request::builder()
                .uri("/login")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let location = response
        .headers()
        .get("location")
        .expect("Should have location header")
        .to_str()
        .expect("Location should be valid string");

    assert_eq!(
        location, "/auth/login",
        "Login redirect should go to /auth/login, not /web/auth/login"
    );

    println!("✅ Login redirect test passed: GET /login -> 302 to /auth/login");
}

#[tokio::test]
async fn test_auth_login_returns_page() {
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt; // For oneshot

    // Create minimal config for testing
    let config = AetherConfig {
        session: Some(aether_config::SessionConfig {
            secret_key: "test_secret_for_auth_test".to_string(),
            cookie_name: "test_session".to_string(),
            max_age: 3600,
        }),
        dev: Some(aether_config::DevConfig {
            local_dev_mode: true,
            local_dev_email: "test@example.com".to_string(),
            local_dev_role: "user".to_string(),
            local_dev_name: "Test User".to_string(),
        }),
        ..AetherConfig::default()
    };

    // Create router with MCP client
    let app = crate::create_router_with_mcp_client(&config, "http://localhost:9000")
        .await
        .expect("Router should be created successfully");

    // Test GET /auth/login -> should return 200 OK with login page
    let response = app
        .oneshot(
            Request::builder()
                .uri("/auth/login")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let content_type = response
        .headers()
        .get("content-type")
        .expect("Should have content-type header")
        .to_str()
        .expect("Content-type should be valid string");

    assert!(
        content_type.starts_with("text/html"),
        "Content-type should be text/html, got: {}",
        content_type
    );

    println!("✅ Auth login page test passed: GET /auth/login -> 200 OK (text/html)");
}

#[tokio::test]
async fn test_oidc_callback_error_scenarios() {
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt; // For oneshot

    // Create minimal config for testing with OIDC disabled (dev mode)
    let config = AetherConfig {
        session: Some(aether_config::SessionConfig {
            secret_key: "test_secret_for_callback_test".to_string(),
            cookie_name: "test_session".to_string(),
            max_age: 3600,
        }),
        dev: Some(aether_config::DevConfig {
            local_dev_mode: true, // This disables OIDC client creation
            local_dev_email: "test@example.com".to_string(),
            local_dev_role: "user".to_string(),
            local_dev_name: "Test User".to_string(),
        }),
        ..AetherConfig::default()
    };

    // Create router with MCP client
    let app = crate::create_router_with_mcp_client(&config, "http://localhost:9000")
        .await
        .expect("Router should be created successfully");

    // Test /auth/callback without OIDC client (dev mode) -> should redirect with error
    let response = app
        .oneshot(
            Request::builder()
                .uri("/auth/callback?code=test_code&state=test_state")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let location = response
        .headers()
        .get("location")
        .expect("Should have location header")
        .to_str()
        .expect("Location should be valid string");

    assert_eq!(
        location, "/login?error=oidc_not_configured",
        "OIDC callback without client should redirect with oidc_not_configured error"
    );

    println!(
        "✅ OIDC callback error test passed: no OIDC client -> /login?error=oidc_not_configured"
    );
}

#[tokio::test]
async fn test_oidc_callback_missing_parameters() {
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt; // For oneshot

    // Create minimal config for testing with OIDC disabled (dev mode)
    let config = AetherConfig {
        session: Some(aether_config::SessionConfig {
            secret_key: "test_secret_for_missing_params_test".to_string(),
            cookie_name: "test_session".to_string(),
            max_age: 3600,
        }),
        dev: Some(aether_config::DevConfig {
            local_dev_mode: true,
            local_dev_email: "test@example.com".to_string(),
            local_dev_role: "user".to_string(),
            local_dev_name: "Test User".to_string(),
        }),
        ..AetherConfig::default()
    };

    // Create router with MCP client
    let app = crate::create_router_with_mcp_client(&config, "http://localhost:9000")
        .await
        .expect("Router should be created successfully");

    // Test /auth/callback with missing code parameter -> should return 400 Bad Request
    // Note: This actually tests Axum's Query extraction which will fail with missing required fields
    let response = app
        .oneshot(
            Request::builder()
                .uri("/auth/callback?state=test_state") // Missing code parameter
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Axum will return 400 Bad Request when Query<AuthCallback> fails to extract required fields
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    println!("✅ OIDC callback missing parameters test passed: missing code -> 400 Bad Request");
}

#[tokio::test]
async fn test_logout_clears_session() {
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt; // For oneshot

    // Create minimal config for testing
    let config = AetherConfig {
        session: Some(aether_config::SessionConfig {
            secret_key: "test_secret_for_logout_test".to_string(),
            cookie_name: "test_session".to_string(),
            max_age: 3600,
        }),
        dev: Some(aether_config::DevConfig {
            local_dev_mode: true,
            local_dev_email: "test@example.com".to_string(),
            local_dev_role: "user".to_string(),
            local_dev_name: "Test User".to_string(),
        }),
        ..AetherConfig::default()
    };

    // Create router with MCP client
    let app = crate::create_router_with_mcp_client(&config, "http://localhost:9000")
        .await
        .expect("Router should be created successfully");

    // Test POST /auth/logout -> should redirect to /login
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/logout")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let location = response
        .headers()
        .get("location")
        .expect("Should have location header")
        .to_str()
        .expect("Location should be valid string");

    assert_eq!(location, "/login", "Logout should redirect to /login");

    println!("✅ Logout test passed: POST /auth/logout -> 302 to /login");
}

// --- Bounded IdP client on the web login (pep 0.5.22/0.5.23 hang class) -----
//
// `exchange_token_with_pkce` takes the caller's bounded client; these pin the
// call site itself: a black-holed token endpoint errors inside the budget
// instead of hanging the callback, and a healthy IdP round-trips under the
// shipped default budgets.

use std::time::{Duration, Instant};

use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

/// A discovered client pointing at the mock IdP, built through the crate's own
/// discovery path (discovery document + an empty JWKS), so the test exercises
/// the same `DiscoveredClient` shape production carries.
async fn discovered_client_at(idp: &MockServer) -> openid::DiscoveredClient {
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": idp.uri(),
            "authorization_endpoint": format!("{}/authorize", idp.uri()),
            "token_endpoint": format!("{}/token", idp.uri()),
            "userinfo_endpoint": format!("{}/userinfo", idp.uri()),
            "jwks_uri": format!("{}/jwks", idp.uri()),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256"],
        })))
        .mount(idp)
        .await;
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"keys": []})))
        .mount(idp)
        .await;

    openid::DiscoveredClient::discover(
        "test_client".to_string(),
        "test_secret".to_string(),
        Some("http://localhost/callback".to_string()),
        url::Url::parse(&idp.uri()).expect("mock uri parses"),
    )
    .await
    .expect("discovery against the mock IdP")
}

#[tokio::test]
async fn pkce_exchange_fails_inside_the_budget_against_a_black_holed_idp() {
    let idp = MockServer::start().await;
    // The IdP accepts the connection and never answers (far beyond any budget).
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .expect(1)
        .mount(&idp)
        .await;

    let http =
        aether_auth::idp_http_client_with(Duration::from_secs(1), Duration::from_millis(300))
            .expect("client builds");
    let client = discovered_client_at(&idp).await;

    let started = Instant::now();
    let result = crate::auth::exchange_token_with_pkce(&client, "code", "verifier", &http).await;

    assert!(
        result.is_err(),
        "a black-holed token endpoint must not answer"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the exchange must fail inside the budget, took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn pkce_exchange_round_trips_against_a_healthy_idp_under_the_default_budget() {
    let idp = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "access-token",
            "token_type": "Bearer",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&idp)
        .await;
    Mock::given(method("GET"))
        .and(path("/userinfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "sub": "user-1",
            "email": "user@example.com",
            "name": "Example User",
        })))
        .expect(1)
        .mount(&idp)
        .await;

    let http = aether_auth::idp_http_client().expect("default client builds");
    let client = discovered_client_at(&idp).await;

    let user_info = crate::auth::exchange_token_with_pkce(&client, "code", "verifier", &http)
        .await
        .expect("healthy IdP completes the exchange");

    assert_eq!(user_info.sub, "user-1");
    assert_eq!(user_info.email, "user@example.com");
    assert_eq!(user_info.name, "Example User");
}
