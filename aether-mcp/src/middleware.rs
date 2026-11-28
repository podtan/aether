//! Authentication middleware for MCP endpoints

use aether_config::McpAuthConfig;
use axum::{
    extract::State,
    http::{header, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use pep::oidc::resource_server::ResourceServerClient;
use pep::PepError;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tracing::{debug, info, warn};

/// Extension that carries the forwarded Authorization header value
/// from the incoming client request for use by the passthrough auth type.
#[derive(Clone, Debug)]
pub struct ForwardedAuth(pub String);

/// Shared state for auth middleware
#[derive(Clone)]
pub struct AuthMiddlewareState {
    pub config: McpAuthConfig,
    pub validator: Arc<ResourceServerClient>,
    pub server_base_url: Option<String>,
    pub api_name: Option<String>,
}

impl AuthMiddlewareState {
    pub async fn new(config: McpAuthConfig) -> anyhow::Result<Self> {
        Self::new_with_base_url(config, None, None).await
    }

    pub async fn new_with_base_url(
        config: McpAuthConfig,
        server_base_url: Option<String>,
        api_name: Option<String>,
    ) -> anyhow::Result<Self> {
        if !config.enabled {
            return Ok(Self {
                config,
                validator: Arc::new(ResourceServerClient::new()),
                server_base_url,
                api_name,
            });
        }

        let issuer_url = config
            .issuer_url
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("issuer_url required when mcp_auth.enabled=true"))?;

        let (validator, created) = shared_validator(issuer_url).await;
        if created {
            info!("Created auth middleware for issuer: {}", issuer_url);
            warm_idp_caches(&validator, issuer_url).await;
            spawn_idp_refresher(validator.clone(), issuer_url.clone());
        } else {
            debug!("Reusing shared IdP validator for issuer: {}", issuer_url);
        }

        Ok(Self {
            config,
            validator,
            server_base_url,
            api_name,
        })
    }
}

/// Process-wide validators keyed by issuer URL. PEP's discovery/JWKS caches live
/// inside the `ResourceServerClient`, so every API that builds its own client
/// pays its own cold IdP fetches (and its own hourly expiry) against the SAME
/// identity provider. Sharing one validator per issuer makes that once per
/// process, not once per API.
static IDP_VALIDATORS: OnceLock<tokio::sync::RwLock<HashMap<String, Arc<ResourceServerClient>>>> =
    OnceLock::new();

/// Returns the shared validator for `issuer_url` and whether it was just created
/// (the caller warms and attaches a refresher only on creation).
async fn shared_validator(issuer_url: &str) -> (Arc<ResourceServerClient>, bool) {
    let registry = IDP_VALIDATORS.get_or_init(|| tokio::sync::RwLock::new(HashMap::new()));
    if let Some(existing) = registry.read().await.get(issuer_url) {
        return (existing.clone(), false);
    }
    let mut write = registry.write().await;
    match write.get(issuer_url) {
        Some(existing) => (existing.clone(), false),
        None => {
            let fresh = Arc::new(ResourceServerClient::new());
            write.insert(issuer_url.to_string(), fresh.clone());
            (fresh, true)
        }
    }
}

/// Process-level backstop on one IdP warm-up (discovery + JWKS). PEP's IdP
/// client is itself bounded (connect 5 s / total 15 s per fetch, by default
/// since 0.5.22), so this budget is sized to cover PEP's own worst case — two
/// fetches at its total timeout — plus margin: it must never preempt a fetch
/// PEP would complete. It exists only so boot can never hang on an IdP outage
/// (zero-downtime law) even if PEP's bound were to regress.
const AUTH_WARMUP_TIMEOUT: Duration =
    Duration::from_secs(2 * pep::oidc::resource_server::DEFAULT_IDP_TIMEOUT.as_secs() + 5);

/// PEP expires its discovery/JWKS caches after 1 h; re-warm just past expiry
/// so the next IdP round-trip never lands on a user request. PEP 0.5 serves
/// stale keys while a single-flight forced refresh runs, which bounds the
/// residual — but only a warm fetch moves that cost off the request path.
const IDP_REFRESH_INTERVAL: Duration = Duration::from_secs(3630);

async fn warm_idp_caches(validator: &ResourceServerClient, issuer_url: &str) {
    // PEP fetches the discovery document and JWKS lazily, inside the first
    // validated request: a slow IdP lands its FULL round-trip latency on a
    // user call — measured at 2 x IdP latency (6.0 s with a 3 s IdP; ~13 s
    // per call reported live). `warm` performs exactly those two fetches up
    // front, each bounded by PEP's own IdP client timeouts; a failure only
    // logs — the request path retries (and fails loud as 503 if it persists).
    match tokio::time::timeout(AUTH_WARMUP_TIMEOUT, validator.warm(issuer_url)).await {
        Ok(Ok(())) => info!("IdP caches warmed for issuer: {}", issuer_url),
        Ok(Err(e)) => warn!(
            "IdP warm-up failed for issuer {} (requests will retry and surface 503 if it persists): {}",
            issuer_url, e
        ),
        Err(_) => warn!(
            "IdP warm-up timed out after {:?} for issuer {} (requests will retry and surface 503 if it persists)",
            AUTH_WARMUP_TIMEOUT, issuer_url
        ),
    }
}

fn spawn_idp_refresher(validator: Arc<ResourceServerClient>, issuer_url: String) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(IDP_REFRESH_INTERVAL);
        ticker.tick().await; // fires immediately — the warm-up just ran
        loop {
            ticker.tick().await;
            warm_idp_caches(&validator, &issuer_url).await;
        }
    });
}

/// Middleware to validate Bearer tokens on MCP endpoints
pub async fn mcp_auth_middleware(
    State(auth_state): State<AuthMiddlewareState>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    // Skip auth if disabled
    if !auth_state.config.enabled {
        debug!("MCP auth disabled, allowing request");
        return Ok(next.run(request).await);
    }

    // Skip auth for public endpoints (OAuth facade, health, etc.)
    let path = request.uri().path();
    if is_public_endpoint_single(path) {
        debug!("Skipping auth for public endpoint: {}", path);
        return Ok(next.run(request).await);
    }

    // Extract Authorization header
    let auth_header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());

    // Store the raw Bearer token in extensions for passthrough auth downstream
    let raw_bearer = auth_header
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(|t| t.to_string());

    let token = match auth_header {
        Some(header_value) => {
            // Parse "Bearer <token>"
            match header_value.strip_prefix("Bearer ") {
                Some(token) => token,
                None => {
                    warn!("Invalid Authorization header format (expected 'Bearer <token>')");
                    if auth_state.config.require_auth {
                        return Ok(unauthorized_response(
                            auth_state.api_name.as_deref(),
                            auth_state.server_base_url.as_deref(),
                        ));
                    } else {
                        // Auth not required, allow request without token
                        return Ok(next.run(request).await);
                    }
                }
            }
        }
        None => {
            debug!("No Authorization header present");
            if auth_state.config.require_auth {
                warn!("Missing Authorization header, rejecting request");
                return Ok(unauthorized_response(
                    auth_state.api_name.as_deref(),
                    auth_state.server_base_url.as_deref(),
                ));
            } else {
                // Auth not required, allow request
                return Ok(next.run(request).await);
            }
        }
    };

    // Get issuer URL from config
    let issuer_url = match &auth_state.config.issuer_url {
        Some(url) => url.clone(),
        None => {
            warn!("No issuer_url configured for auth");
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    // Get client_id (audience) from config
    let client_id = auth_state
        .config
        .audience
        .clone()
        .unwrap_or_else(|| "unknown".to_string());

    // Validate token using PEP's ResourceServerClient
    match auth_state
        .validator
        .validate_jwt(token, &issuer_url, &client_id)
        .await
    {
        Ok(claims) => {
            info!(
                "MCP auth successful: user={} sub={}",
                claims.email.as_deref().unwrap_or("unknown"),
                claims.sub
            );

            // Attach claims and raw Bearer token to request for downstream
            // handlers. Handlers read aether_auth::oidc::UserClaims (the
            // shape the OIDC-login flow established) — build it from the
            // validated JWT claims; dropping this insertion is exactly the
            // regression the revived integration tests caught.
            let user_claims = aether_auth::oidc::UserClaims {
                sub: claims.sub.clone(),
                email: claims
                    .email
                    .clone()
                    .unwrap_or_else(|| "unknown@example.com".to_string()),
                name: claims
                    .name
                    .clone()
                    .unwrap_or_else(|| "Unknown User".to_string()),
                preferred_username: None,
            };
            let mut request = request;
            request.extensions_mut().insert(user_claims);
            if let Some(bearer) = raw_bearer {
                request.extensions_mut().insert(ForwardedAuth(bearer));
            }

            Ok(next.run(request).await)
        }
        Err(e) => match e {
            // Upstream IdP failure (discovery / JWKS fetch) is NOT a bad token.
            // Surface it as 503 auth_degraded, retryable — never as a lying 401
            // that sends the client into a re-auth loop while the IdP is down.
            PepError::OidcDiscovery(msg) | PepError::JwksFetch(msg) => {
                warn!(
                    "auth_degraded: IdP lookup failed for issuer {}: {}",
                    issuer_url, msg
                );
                Ok(auth_degraded_response(
                    auth_state.api_name.as_deref(),
                    auth_state.server_base_url.as_deref(),
                ))
            }
            // PEP 0.5: an authorization-critical upstream failure after the
            // token itself validated (e.g. claims enrichment unavailable).
            // Retryable is the same fail-loud 503 class; non-retryable is a
            // deny and falls through to the 401 arm below.
            PepError::AuthDegraded {
                retryable: true,
                detail,
            } => {
                warn!(
                    "auth_degraded: authorization claims unavailable for issuer {}: {}",
                    issuer_url, detail
                );
                Ok(auth_degraded_response(
                    auth_state.api_name.as_deref(),
                    auth_state.server_base_url.as_deref(),
                ))
            }
            other => {
                warn!("Token validation failed: {}", other);
                Ok(unauthorized_response(
                    auth_state.api_name.as_deref(),
                    auth_state.server_base_url.as_deref(),
                ))
            }
        },
    }
}

/// Retryable 503 for upstream auth (IdP) degradation — the caller's token was
/// never judged; the identity provider could not be reached. Carries the same
/// RFC 9728 WWW-Authenticate hint as the 401 so clients can still discover the
/// authorization server.
pub fn auth_degraded_response(api_name: Option<&str>, server_base_url: Option<&str>) -> Response {
    let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("5"));
    if let Some(www) = unauthorized_response(api_name, server_base_url)
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .cloned()
    {
        response.headers_mut().insert(header::WWW_AUTHENTICATE, www);
    }
    *response.body_mut() = axum::body::Body::from(
        serde_json::json!({
            "error": "auth_degraded",
            "message": "identity provider unavailable; retry later",
        })
        .to_string(),
    );
    response
}

/// Check if endpoint should be public (no auth required) - single-config mode
fn is_public_endpoint_single(path: &str) -> bool {
    path == "/health"
        || path.starts_with("/api/")
        || path == "/authorize"
        || path == "/token"
        || path == "/.well-known/oauth-authorization-server"
        || path == "/.well-known/oauth-protected-resource"
}

/// Error response with WWW-Authenticate header (RFC 6750 + RFC 9728)
pub fn unauthorized_response(api_name: Option<&str>, server_base_url: Option<&str>) -> Response {
    let mut response = StatusCode::UNAUTHORIZED.into_response();

    // Build WWW-Authenticate header with resource_metadata per RFC 9728
    let www_authenticate = if let (Some(name), Some(base_url)) = (api_name, server_base_url) {
        // Per-API mode: include resource_metadata pointing to PRM endpoint
        let resource_metadata = format!(
            "{}/{}/.well-known/oauth-protected-resource",
            base_url.trim_end_matches('/'),
            name
        );
        format!(
            r#"Bearer realm="aether-mcp", resource_metadata="{}""#,
            resource_metadata
        )
    } else if let Some(base_url) = server_base_url {
        // Single-config mode: include resource_metadata for global PRM endpoint
        let resource_metadata = format!(
            "{}/.well-known/oauth-protected-resource",
            base_url.trim_end_matches('/')
        );
        format!(
            r#"Bearer realm="aether-mcp", resource_metadata="{}""#,
            resource_metadata
        )
    } else {
        // Fallback without resource_metadata (shouldn't happen in normal operation)
        r#"Bearer realm="aether-mcp", error="invalid_token""#.to_string()
    };

    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, www_authenticate.parse().unwrap());
    response
}

/// Per-API authentication middleware for multi-config mode
pub async fn per_api_auth_middleware(
    State(app_state): State<crate::transport::MultiAppState>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    // Extract API name from path
    let path = request.uri().path();
    let api_name = extract_api_name(path);

    // Skip auth for public endpoints
    if is_public_endpoint(path) {
        debug!("Skipping auth for public endpoint: {}", path);
        return Ok(next.run(request).await);
    }

    // Get auth config for this API
    let auth_state = if let Some(ref name) = api_name {
        app_state.get_auth_config(name).await
    } else {
        None
    };

    // If no auth configured for this API, allow request
    let auth_state = match auth_state {
        Some(state) => state,
        None => {
            debug!(
                "No auth configured for API {:?}, allowing request",
                api_name
            );
            return Ok(next.run(request).await);
        }
    };

    // Create a new state with API name and base URL for proper RFC 9728 WWW-Authenticate header
    let auth_state_with_url = AuthMiddlewareState {
        config: auth_state.config,
        validator: auth_state.validator,
        server_base_url: Some(app_state.get_server_base_url().to_string()),
        api_name: api_name.clone(),
    };

    // Use existing auth validation logic
    mcp_auth_middleware(State(auth_state_with_url), request, next).await
}

/// Extract API name from request path
fn extract_api_name(path: &str) -> Option<String> {
    // Path patterns: /{api_name}/sse, /{api_name}/message, etc.
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();

    // First segment should be the API name (skip empty and special paths)
    if segments.is_empty() {
        return None;
    }

    let first = segments[0];

    // Skip special paths
    if first.is_empty() || first == "api" || first == "health" || first == "stats" {
        return None;
    }

    Some(first.to_string())
}

/// Check if endpoint should be public (no auth required)
fn is_public_endpoint(path: &str) -> bool {
    path.starts_with("/health")
        || path.starts_with("/api/")
        || path.ends_with("/authorize")
        || path.ends_with("/token")
        || path.ends_with("/.well-known/oauth-authorization-server")
        || path.ends_with("/.well-known/oauth-protected-resource")
        || path.ends_with("/.well-known/openid-configuration")
}

/// Authentication middleware for dedicated API ports (root-level endpoints)
pub async fn dedicated_api_auth_middleware(
    State(state): State<crate::transport::DedicatedApiState>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    // Skip auth for public endpoints (root-level OAuth, health, etc.)
    let path = request.uri().path();
    if is_public_endpoint_dedicated(path) {
        debug!(
            "Skipping auth for public endpoint on dedicated port: {}",
            path
        );
        return Ok(next.run(request).await);
    }

    // Get auth config for this API
    let auth_state = match &state.auth_config {
        Some(auth_state) => auth_state,
        None => {
            debug!(
                "No auth configured for API {}, allowing request",
                state.api_name
            );
            return Ok(next.run(request).await);
        }
    };

    // Create modified auth state with dedicated port URL for WWW-Authenticate header
    let dedicated_auth_state = crate::middleware::AuthMiddlewareState {
        config: auth_state.config.clone(),
        validator: auth_state.validator.clone(),
        server_base_url: Some(state.dedicated_port_url.clone()),
        api_name: None, // No API name in URL path for dedicated port (root-level)
    };

    // Use existing auth validation logic with dedicated port URL
    mcp_auth_middleware(State(dedicated_auth_state), request, next).await
}

/// Check if endpoint should be public (no auth required) on dedicated port
fn is_public_endpoint_dedicated(path: &str) -> bool {
    path == "/health"
        || path == "/authorize"
        || path == "/token"
        || path.starts_with("/.well-known/")
}
