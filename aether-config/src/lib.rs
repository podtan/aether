//! Configuration management for Aether

use aether_core::{
    types::{AuthSpec, AuthType, EnhancedToolConfig, ToolConfig},
    AetherError, Result,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use tracing::{info, warn};

pub mod directory;
pub mod generator;
pub mod openapi;
pub mod spec_guard;

/// Fail-loud size contract — the largest request body, in bytes, the bridge
/// (a) accepts inbound on its MCP message endpoints and (b) forwards upstream
/// as a JSON request body.
///
/// The law: a body over the limit is REJECTED with the actual size AND the
/// limit named in the error. The alternative — a body that vanishes in the
/// transport and surfaces as a misleading downstream symptom ("Required body
/// parameter 'title' not provided" for a body that never arrived) — is the
/// silent-loss class this contract exists to make impossible.
///
/// The default is a SAFETY BOUND, not a discovered transport limit: a
/// size-ladder probe through the bridge found no deterministic threshold (46 KB
/// bodies land; the observed drops were a transient window, which the
/// arguments leg of the contract now reports loud). The bound therefore sits
/// far above every legitimate tool-call body and below the framework's own
/// bare 413 (2 MiB), so this contract always names the size and the limit
/// first; deployments tune it with `max_body_bytes`.
pub const DEFAULT_MAX_BODY_BYTES: usize = 1024 * 1024;

/// Serde default for [`AetherConfig::max_body_bytes`].
pub fn default_max_body_bytes() -> usize {
    DEFAULT_MAX_BODY_BYTES
}

/// Main configuration structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AetherConfig {
    #[serde(default)]
    pub server: Option<ServerConfig>,
    #[serde(default)]
    pub tools: HashMap<String, ToolConfig>,
    #[serde(default)]
    pub enhanced_tools: HashMap<String, EnhancedToolConfig>,
    #[serde(default)]
    pub apis: HashMap<String, ApiConfig>,
    #[serde(default)]
    pub oidc: Option<OidcConfig>,
    #[serde(default)]
    pub session: Option<SessionConfig>,
    #[serde(default)]
    pub dev: Option<DevConfig>,
    #[serde(default)]
    pub mcp_auth: Option<McpAuthConfig>,
    #[serde(default)]
    pub pinned_tools: Vec<String>,
    #[serde(default)]
    pub prm: Option<PrmConfig>,
    /// Fail-loud size contract: bodies larger than this (bytes) are rejected
    /// with the size and the limit named — inbound on the MCP message
    /// endpoints and upstream on the JSON request body. See
    /// [`DEFAULT_MAX_BODY_BYTES`].
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: usize,
}

/// Server configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub log_level: String,
    /// Public-facing URL for this server (e.g., https://test.aether.example.com)
    /// Used for WWW-Authenticate headers and OAuth metadata.
    /// If not set, defaults to http://{host}:{port}
    #[serde(default)]
    pub public_url: Option<String>,
}

/// API configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiConfig {
    pub base_url: String,
    pub openapi_spec: String,
    pub timeout: Option<u64>,
    pub authentication: Option<ApiAuthentication>,
}

/// API-level authentication configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiAuthentication {
    #[serde(rename = "type")]
    pub auth_type: String,
    /// Token value for bearer authentication (supports ${ENV_VAR} substitution)
    pub token: Option<String>,
    /// Custom headers for custom authentication (values support ${ENV_VAR} substitution)
    pub headers: Option<HashMap<String, String>>,
}

/// OIDC configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcConfig {
    pub provider: String,
    pub issuer_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub redirect_url: String,
    #[serde(default = "default_code_challenge_method")]
    pub code_challenge_method: String,
    #[serde(default = "default_scope")]
    pub scope: String,
}

/// Session configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionConfig {
    pub secret_key: String,
    #[serde(default = "default_cookie_name")]
    pub cookie_name: String,
    #[serde(default = "default_max_age")]
    pub max_age: u64, // in seconds
}

/// Development configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevConfig {
    #[serde(default)]
    pub local_dev_mode: bool,
    #[serde(default = "default_dev_email")]
    pub local_dev_email: String,
    #[serde(default = "default_dev_role")]
    pub local_dev_role: String,
    #[serde(default = "default_dev_name")]
    pub local_dev_name: String,
}

fn default_code_challenge_method() -> String {
    "S256".to_string()
}

fn default_scope() -> String {
    // Canonical scope set: every RP on a shared IdP client must request exactly
    // this set or the provider's per-user consent record flip-flops (kanidm
    // demands exact set equality with the user's last consent).
    "openid profile email groups".to_string()
}

fn default_cookie_name() -> String {
    "aether_web_session".to_string()
}

fn default_max_age() -> u64 {
    28800 // 8 hours
}

fn default_dev_email() -> String {
    "developer@example.com".to_string()
}

fn default_dev_role() -> String {
    "user".to_string()
}

fn default_dev_name() -> String {
    "Local Developer".to_string()
}

/// MCP authentication configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpAuthConfig {
    /// Enable OAuth2.1 protection for MCP endpoints
    #[serde(default)]
    pub enabled: bool,

    /// Require authentication (reject unauthenticated requests)
    #[serde(default)]
    pub require_auth: bool,

    /// Keep health endpoint public
    #[serde(default = "default_true")]
    pub public_health: bool,

    /// Override OIDC issuer URL (optional, defaults to [oidc].issuer_url)
    pub issuer_url: Option<String>,

    /// Expected audience claim (optional, defaults to http://HOST:PORT)
    pub audience: Option<String>,
}

fn default_true() -> bool {
    true
}

/// RFC 9728 Protected Resource Metadata configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrmConfig {
    /// The protected resource's resource identifier URL
    pub resource: String,
    /// List of OAuth authorization server issuer identifiers
    #[serde(default)]
    pub authorization_servers: Vec<String>,
    /// URL of the protected resource's JWK Set document
    #[serde(default)]
    pub jwks_uri: Option<String>,
    /// List of scope values supported
    #[serde(default)]
    pub scopes_supported: Vec<String>,
    /// List of supported bearer token methods
    #[serde(default = "default_bearer_methods")]
    pub bearer_methods_supported: Vec<String>,
    /// List of JWS signing algorithms supported
    #[serde(default)]
    pub resource_signing_alg_values_supported: Vec<String>,
    /// Human-readable name of the protected resource
    #[serde(default)]
    pub resource_name: Option<String>,
    /// URL of documentation for developers
    #[serde(default)]
    pub resource_documentation: Option<String>,
    /// URL of policy information
    #[serde(default)]
    pub resource_policy_uri: Option<String>,
    /// URL of terms of service
    #[serde(default)]
    pub resource_tos_uri: Option<String>,
}

fn default_bearer_methods() -> Vec<String> {
    vec!["header".to_string()]
}

impl Default for PrmConfig {
    fn default() -> Self {
        Self {
            resource: String::new(),
            authorization_servers: Vec::new(),
            jwks_uri: None,
            scopes_supported: Vec::new(),
            bearer_methods_supported: default_bearer_methods(),
            resource_signing_alg_values_supported: Vec::new(),
            resource_name: None,
            resource_documentation: None,
            resource_policy_uri: None,
            resource_tos_uri: None,
        }
    }
}

impl McpAuthConfig {
    /// Validate configuration at startup
    pub fn validate(&self, oidc_config: Option<&OidcConfig>) -> Result<()> {
        if self.enabled {
            // If auth enabled, OIDC config must be present
            if oidc_config.is_none() {
                return Err(AetherError::Configuration(
                    "[mcp_auth] enabled=true requires [oidc] configuration. \
                     See docs/oauth2/CLIENTS.md for setup instructions."
                        .to_string(),
                ));
            }
        }

        if self.require_auth && !self.enabled {
            return Err(AetherError::Configuration(
                "[mcp_auth] require_auth=true requires enabled=true".to_string(),
            ));
        }

        Ok(())
    }
}

impl ApiAuthentication {
    /// Convert API authentication config to AuthSpec
    pub fn to_auth_spec(&self) -> Result<AuthSpec> {
        let auth_type = match self.auth_type.as_str() {
            "custom" => {
                if let Some(headers) = &self.headers {
                    // Resolve environment variables in header values
                    let mut resolved_headers = HashMap::new();
                    for (key, value) in headers {
                        let resolved_value = Self::resolve_env_var(value)?;
                        resolved_headers.insert(key.clone(), resolved_value);
                    }
                    AuthType::Custom {
                        headers: resolved_headers,
                    }
                } else {
                    return Err(AetherError::Configuration(
                        "Custom authentication requires headers".to_string(),
                    ));
                }
            }
            "bearer" => AuthType::Bearer,
            "basic" => AuthType::Basic,
            "passthrough" => AuthType::Passthrough,
            _ => {
                return Err(AetherError::Configuration(format!(
                    "Unsupported authentication type: {}",
                    self.auth_type
                )))
            }
        };

        Ok(AuthSpec {
            auth_type,
            required: true,
        })
    }

    /// Resolve environment variables in format ${VAR_NAME}
    ///
    /// Handles both:
    /// - Exact matches: "${VAR}" → replaces entire string
    /// - Embedded refs: "Bearer ${TOKEN}" → substitutes in place
    /// - Multiple refs: "User ${USER} token ${TOKEN}" → all resolved
    pub fn resolve_env_var(value: &str) -> Result<String> {
        let mut result = String::new();
        let mut remaining = value;

        while let Some(start) = remaining.find("${") {
            // Push everything before the ${
            result.push_str(&remaining[..start]);

            // Find the closing }
            let after_start = &remaining[start + 2..];
            if let Some(end) = after_start.find('}') {
                let var_name = &after_start[..end];
                match std::env::var(var_name) {
                    Ok(resolved) => result.push_str(&resolved),
                    Err(_) => {
                        return Err(AetherError::Configuration(format!(
                            "Environment variable '{}' not found",
                            var_name
                        )))
                    }
                }
                remaining = &after_start[end + 1..];
            } else {
                // No closing brace — keep as-is
                result.push_str(&remaining[start..]);
                remaining = "";
            }
        }

        result.push_str(remaining);
        Ok(result)
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8080,
            log_level: "info".to_string(),
            public_url: None,
        }
    }
}

impl Default for AetherConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl AetherConfig {
    /// Load configuration from YAML file
    pub async fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        info!("Loading configuration from {:?}", path.as_ref());

        let content = tokio::fs::read_to_string(path).await.map_err(|e| {
            AetherError::Configuration(format!("Failed to read config file: {}", e))
        })?;

        let config: AetherConfig = serde_yaml::from_str(&content)
            .map_err(|e| AetherError::Configuration(format!("Failed to parse config: {}", e)))?;

        config.validate()?;
        info!("Configuration loaded successfully");
        Ok(config)
    }

    /// Validate configuration
    pub fn validate(&self) -> Result<()> {
        if self.max_body_bytes == 0 {
            return Err(AetherError::Configuration(
                "max_body_bytes must be greater than 0 (the fail-loud size contract needs a limit to name)"
                    .to_string(),
            ));
        }

        // Only validate server config if present (optional in multi-config mode)
        if let Some(server) = &self.server {
            if server.host.is_empty() {
                return Err(AetherError::Configuration(
                    "Server host cannot be empty".to_string(),
                ));
            }

            if server.port == 0 {
                return Err(AetherError::Configuration(
                    "Server port must be greater than 0".to_string(),
                ));
            }
        }

        for (name, api_config) in &self.apis {
            if api_config.base_url.is_empty() {
                return Err(AetherError::Configuration(format!(
                    "API '{}' base_url cannot be empty",
                    name
                )));
            }

            // openapi_spec may be empty when either (a) enhanced tools are
            // provided inline (legacy layout) or (b) tools are derived from
            // a sibling spec file at load time (spec-driven layout, see
            // directory::ConfigDirectoryManager).  The directory loader
            // enforces (b) itself; here we only guard the legacy case.
            let has_enhanced_tools_for_api = self
                .enhanced_tools
                .values()
                .any(|tool| tool.api_name == *name);

            if api_config.openapi_spec.is_empty() && !has_enhanced_tools_for_api {
                warn!(
                    "API '{}': openapi_spec is empty and no inline enhanced_tools — \
                     ensure a sibling <api>-openapi.yaml exists (spec-driven layout) \
                     or tools will be empty",
                    name
                );
            }
        }

        Ok(())
    }

    /// Create a default configuration
    pub fn new() -> Self {
        Self {
            server: None,
            tools: HashMap::new(),
            enhanced_tools: HashMap::new(),
            apis: HashMap::new(),
            oidc: None,
            session: None,
            dev: None,
            mcp_auth: None,
            pinned_tools: Vec::new(),
            prm: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }

    /// Load configuration from TOML file
    pub async fn load_toml_from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        info!("Loading TOML configuration from {:?}", path.as_ref());

        let content = tokio::fs::read_to_string(path).await.map_err(|e| {
            AetherError::Configuration(format!("Failed to read config file: {}", e))
        })?;

        let config: AetherConfig = toml::from_str(&content).map_err(|e| {
            AetherError::Configuration(format!("Failed to parse TOML config: {}", e))
        })?;

        config.validate()?;
        info!("TOML configuration loaded successfully");
        Ok(config)
    }

    /// Check if web authentication is configured (has OIDC, session, or dev config)
    pub fn has_web_authentication(&self) -> bool {
        self.oidc.is_some() || self.session.is_some() || self.dev.is_some()
    }

    /// Get dedicated port if configured (for per-API dedicated listener)
    /// Returns None if server block is absent or port is not specified
    pub fn dedicated_port(&self) -> Option<u16> {
        self.server.as_ref().map(|s| s.port)
    }
}
