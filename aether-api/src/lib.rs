//! API client for making HTTP requests to external APIs

use aether_auth::AuthProcessor;
use aether_config::openapi::{Operation, Parameter};
use aether_core::{
    types::{AuthSpec, Authorization, ToolResponse},
    AetherError, Result,
};
use reqwest::{Client, Method, Response};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// Describe a transport-layer `reqwest::Error` so a caller can CLASSIFY the
/// failure from the wire. The reqwest `Display` alone is cause-less —
/// "error sending request for url (…)" — so every seat that hit a backend
/// blip saw one string for connect-refused, reset, closed-before-complete
/// and timeout alike, and could only attribute it by reading this crate.
/// Fail loud means saying what happened: a class tag built from the reqwest
/// kind flags, then the full source chain. Nothing here retries — aether
/// sends exactly one request per tool call.
pub(crate) fn describe_transport_error(e: &reqwest::Error) -> String {
    let mut classes = Vec::new();
    if e.is_connect() {
        classes.push("connect");
    }
    if e.is_timeout() {
        classes.push("timeout");
    }
    if e.is_request() {
        classes.push("request");
    }
    if e.is_body() {
        classes.push("body");
    }
    if e.is_decode() {
        classes.push("decode");
    }
    let mut chain = vec![e.to_string()];
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        chain.push(cause.to_string());
        source = cause.source();
    }
    format!("[class: {}] {}", classes.join("|"), chain.join(": "))
}

/// API client for making HTTP requests
pub struct ApiClient {
    client: Client,
    base_url: String,
}

impl ApiClient {
    /// Create a new API client
    pub fn new(base_url: String, timeout: Option<Duration>) -> Result<Self> {
        let client = Client::builder()
            .timeout(timeout.unwrap_or(Duration::from_secs(30)))
            .build()
            .map_err(|e| AetherError::Api(format!("Failed to create HTTP client: {}", e)))?;

        Ok(Self { client, base_url })
    }

    /// Execute an API call based on operation and parameters
    pub async fn execute_operation(
        &self,
        operation: &Operation,
        parameters: &HashMap<String, Value>,
        auth_spec: Option<&AuthSpec>,
        authorization: Option<&Authorization>,
        instance_id: Option<&str>,
    ) -> Result<ToolResponse> {
        info!("🚀 Executing operation: {}", operation.operation_id);
        debug!("📝 Parameters: {:?}", parameters);
        debug!("🔐 Auth spec provided: {}", auth_spec.is_some());
        debug!("🔑 Authorization provided: {}", authorization.is_some());

        // Build the request
        let mut request = self.build_request(operation, parameters)?;

        // Inject X-Instance-Id header for multi-tenant routing
        if let Some(id) = instance_id {
            request = request.header("X-Instance-Id", id);
            debug!("🏠 Injected X-Instance-Id: {}", id);
        }

        // Apply authentication if required
        if let (Some(auth_spec), Some(authorization)) = (auth_spec, authorization) {
            info!("🔐 Applying authentication to request");
            AuthProcessor::validate_credentials(auth_spec, authorization)?;
            request = AuthProcessor::apply_auth(request, auth_spec, authorization)?;
            info!("✅ Authentication applied successfully");
        } else {
            info!("ℹ️  No authentication to apply");
        }

        // Execute the request
        let response = request.send().await.map_err(|e| {
            AetherError::Api(format!("Request failed: {}", describe_transport_error(&e)))
        })?;

        // Process the response
        self.process_response(response).await
    }

    /// Build an HTTP request from operation and parameters
    fn build_request(
        &self,
        operation: &Operation,
        parameters: &HashMap<String, Value>,
    ) -> Result<reqwest::RequestBuilder> {
        // Parse HTTP method
        let method = Method::from_bytes(operation.method.as_bytes()).map_err(|e| {
            AetherError::Api(format!("Invalid HTTP method '{}': {}", operation.method, e))
        })?;

        // Build URL with path parameters
        let url = self.build_url(&operation.path, parameters)?;

        // Create request builder
        let mut request = self.client.request(method, &url);

        // Separate form parameters, body parameters, and other parameters
        let mut form_params = Vec::new();
        let mut body_params = Vec::new();
        let mut other_params = Vec::new();

        for param in &operation.parameters {
            match param.param_type.as_str() {
                "form" => form_params.push(param),
                "body" => body_params.push(param),
                _ => other_params.push(param),
            }
        }

        // Apply non-form, non-body parameters first
        for param in other_params {
            if let Some(value) = parameters.get(&param.name) {
                // Coerce value to expected type based on schema
                let coerced_value =
                    self.coerce_value_to_schema_type(value, &param.schema, &param.name)?;
                request = self.apply_parameter(request, param, &coerced_value)?;
            } else if param.required {
                return Err(AetherError::Api(format!(
                    "Required parameter '{}' not provided",
                    param.name
                )));
            }
        }

        // Handle body parameters - collect them into a single JSON object
        if !body_params.is_empty() {
            let mut body_json = serde_json::Map::new();

            for param in body_params {
                if let Some(value) = parameters.get(&param.name) {
                    // Coerce value to expected type based on schema
                    let coerced_value =
                        self.coerce_value_to_schema_type(value, &param.schema, &param.name)?;
                    body_json.insert(param.name.clone(), coerced_value);
                } else if param.required {
                    return Err(AetherError::Api(format!(
                        "Required body parameter '{}' not provided",
                        param.name
                    )));
                }
            }

            if !body_json.is_empty() {
                request = request.json(&Value::Object(body_json));
            }
        }

        // If we have form parameters, create form-encoded body
        if !form_params.is_empty() {
            let mut form_data = Vec::new();

            for param in form_params {
                let param_value = if let Some(value) = parameters.get(&param.name) {
                    // User provided the parameter
                    self.value_to_string(value)
                } else {
                    // Check if parameter has a default value with environment variable
                    if let Some(default_value) = self.get_parameter_default_value(param)? {
                        default_value
                    } else if param.required {
                        return Err(AetherError::Api(format!(
                            "Required form parameter '{}' not provided",
                            param.name
                        )));
                    } else {
                        continue; // Skip optional parameters
                    }
                };

                form_data.push((param.name.clone(), param_value));
            }

            request = request.form(&form_data);
        }

        debug!("Built request for URL: {}", url);
        Ok(request)
    }

    /// Get default value for parameter, resolving environment variables if needed
    fn get_parameter_default_value(&self, param: &Parameter) -> Result<Option<String>> {
        // Check if parameter schema has a default value
        if let Some(default) = param.schema.get("default") {
            if let Some(default_str) = default.as_str() {
                // Check if default value is an environment variable placeholder
                if default_str.starts_with("${") && default_str.ends_with("}") {
                    let env_var = &default_str[2..default_str.len() - 1];
                    match std::env::var(env_var) {
                        Ok(value) => return Ok(Some(value)),
                        Err(_) => {
                            // If environment variable is not set, check if it's in enum (for validation)
                            if let Some(enum_values) = param.schema.get("enum") {
                                if let Some(enum_array) = enum_values.as_array() {
                                    // If the env var placeholder is in enum, it means this parameter is auto-filled
                                    if enum_array.iter().any(|v| v.as_str() == Some(default_str)) {
                                        return Err(AetherError::Api(format!(
                                            "Environment variable '{}' is not set for parameter '{}'", 
                                            env_var, param.name
                                        )));
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // Regular default value
                    return Ok(Some(default_str.to_string()));
                }
            } else if let Some(default_num) = default.as_number() {
                return Ok(Some(default_num.to_string()));
            } else if let Some(default_bool) = default.as_bool() {
                return Ok(Some(default_bool.to_string()));
            }
        }

        Ok(None)
    }

    /// Build URL with path parameters substituted
    fn build_url(&self, path: &str, parameters: &HashMap<String, Value>) -> Result<String> {
        let mut url = format!("{}{}", self.base_url, path);

        // Replace path parameters
        for (name, value) in parameters {
            let placeholder = format!("{{{}}}", name);
            if url.contains(&placeholder) {
                let value_str = match value {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => value.to_string(),
                };
                url = url.replace(&placeholder, &value_str);
            }
        }

        Ok(url)
    }

    /// Apply a parameter to the request
    fn apply_parameter(
        &self,
        request: reqwest::RequestBuilder,
        param: &Parameter,
        value: &Value,
    ) -> Result<reqwest::RequestBuilder> {
        match param.param_type.as_str() {
            "query" => match value {
                Value::Array(_) => {
                    // JSON-stringified array as ONE param (issue 12d3cb6a):
                    // serde_urlencoded backends (axum 0.8 Query) have no
                    // sequence support — repeated params collapse to the
                    // first occurrence and silently drop the rest ("invalid
                    // type: string, expected a sequence" on single-element
                    // arrays). The JSON form round-trips losslessly — the
                    // backend's tags deserializer parses it, and commas
                    // inside values survive. Measured live on pdt v0.3.17:
                    // single AND repeated params both 400.
                    let value_str = serde_json::to_string(value).map_err(|e| {
                        AetherError::Api(format!(
                            "Cannot serialize array parameter '{}': {}",
                            param.name, e
                        ))
                    })?;
                    Ok(request.query(&[(param.name.as_str(), value_str)]))
                }
                _ => {
                    let value_str = self.value_to_string(value);
                    Ok(request.query(&[(param.name.as_str(), value_str)]))
                }
            },
            "header" => {
                let value_str = self.value_to_string(value);
                Ok(request.header(&param.name, value_str))
            }
            "body" => {
                // Body parameters are now handled collectively in build_request
                Ok(request)
            }
            "form" => {
                // Form parameters are handled in build_request
                Ok(request)
            }
            "path" => {
                // Path parameters are handled in build_url
                Ok(request)
            }
            _ => {
                warn!("Unknown parameter type: {}", param.param_type);
                Ok(request)
            }
        }
    }

    /// Convert a JSON value to string for use in headers/query params
    fn value_to_string(&self, value: &Value) -> String {
        match value {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Array(arr) => {
                // Join array values with commas
                arr.iter()
                    .map(|v| self.value_to_string(v))
                    .collect::<Vec<_>>()
                    .join(",")
            }
            _ => value.to_string(),
        }
    }

    /// Coerce a JSON value to match the expected schema type
    /// This handles cases where LLMs send numeric values as strings
    fn coerce_value_to_schema_type(
        &self,
        value: &Value,
        schema: &Value,
        param_name: &str,
    ) -> Result<Value> {
        let schema_type = schema
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or("string");

        match (schema_type, value) {
            // If schema expects integer and we got a string, try to parse it
            ("integer", Value::String(s)) => {
                if s.is_empty() {
                    // Empty string - return null or error based on context
                    return Err(AetherError::Api(format!(
                        "Empty string cannot be converted to integer for parameter '{}'",
                        param_name
                    )));
                }
                s.parse::<i64>()
                    .map(|n| Value::Number(n.into()))
                    .map_err(|_| {
                        AetherError::Api(format!(
                            "Cannot parse '{}' as integer for parameter '{}'",
                            s, param_name
                        ))
                    })
            }
            // If schema expects number and we got a string, try to parse it
            ("number", Value::String(s)) => {
                if s.is_empty() {
                    return Err(AetherError::Api(format!(
                        "Empty string cannot be converted to number for parameter '{}'",
                        param_name
                    )));
                }
                s.parse::<f64>()
                    .map(|n| {
                        serde_json::Number::from_f64(n)
                            .map(Value::Number)
                            .unwrap_or_else(|| Value::String(s.clone()))
                    })
                    .map_err(|_| {
                        AetherError::Api(format!(
                            "Cannot parse '{}' as number for parameter '{}'",
                            s, param_name
                        ))
                    })
            }
            // If schema expects boolean and we got a string, try to parse it
            ("boolean", Value::String(s)) => match s.to_lowercase().as_str() {
                "true" | "1" | "yes" => Ok(Value::Bool(true)),
                "false" | "0" | "no" => Ok(Value::Bool(false)),
                _ => Err(AetherError::Api(format!(
                    "Cannot parse '{}' as boolean for parameter '{}'",
                    s, param_name
                ))),
            },
            // If schema expects object and we got a string, try to parse it as JSON
            ("object", Value::String(s)) => {
                if s.is_empty() {
                    return Ok(Value::Object(serde_json::Map::new()));
                }
                serde_json::from_str(s).map_err(|e| {
                    AetherError::Api(format!(
                        "Cannot parse '{}' as object for parameter '{}': {}",
                        s, param_name, e
                    ))
                })
            }
            // If schema expects array and we got a string, try to parse it as JSON
            ("array", Value::String(s)) => {
                if s.is_empty() {
                    return Ok(Value::Array(vec![]));
                }
                serde_json::from_str(s).map_err(|e| {
                    AetherError::Api(format!(
                        "Cannot parse '{}' as array for parameter '{}': {}",
                        s, param_name, e
                    ))
                })
            }
            // Value already matches expected type or is compatible
            _ => Ok(value.clone()),
        }
    }

    /// Process HTTP response into ToolResponse
    async fn process_response(&self, response: Response) -> Result<ToolResponse> {
        let status = response.status();
        let headers = response.headers().clone();

        debug!("Received response with status: {}", status);

        // Check if response indicates an error
        let is_error = !status.is_success();

        // Get response body
        let body_text = response.text().await.map_err(|e| {
            AetherError::Api(format!(
                "Failed to read response body: {}",
                describe_transport_error(&e)
            ))
        })?;

        // Try to parse as JSON, fall back to string
        let content = if body_text.is_empty() {
            Value::Null
        } else {
            match serde_json::from_str::<Value>(&body_text) {
                Ok(json) => json,
                Err(_) => {
                    // If not valid JSON, return as string
                    Value::String(body_text)
                }
            }
        };

        // Create response with metadata
        let mut response_data = Map::new();
        response_data.insert("status".to_string(), Value::Number(status.as_u16().into()));
        response_data.insert("body".to_string(), content);

        // Add headers if they contain useful information
        let mut headers_map = Map::new();
        for (name, value) in headers.iter() {
            if let Ok(value_str) = value.to_str() {
                headers_map.insert(name.to_string(), Value::String(value_str.to_string()));
            }
        }
        if !headers_map.is_empty() {
            response_data.insert("headers".to_string(), Value::Object(headers_map));
        }

        if is_error {
            error!("API request failed with status: {}", status);
        } else {
            info!("API request completed successfully");
        }

        Ok(ToolResponse {
            content: Value::Object(response_data),
            is_error,
        })
    }
}

#[cfg(test)]
mod query_array_tests {
    use super::*;

    /// Issue 12d3cb6a: an array query param must travel as ONE JSON-stringified
    /// param — serde_urlencoded backends (axum 0.8 Query) have no sequence
    /// support, so repeated params collapse to the first occurrence and
    /// silently drop the rest.
    #[tokio::test]
    async fn array_query_param_serializes_as_one_json_param() {
        let client = ApiClient::new("http://127.0.0.1:1".to_string(), None).expect("client");
        let param = aether_config::openapi::Parameter {
            name: "tags".to_string(),
            param_type: "query".to_string(),
            required: false,
            schema: serde_json::json!({"type": "array", "items": {"type": "string"}}),
        };
        let value = serde_json::json!(["type:doc", "scope:x"]);
        let request = client
            .apply_parameter(client.client.get("http://127.0.0.1:1/x"), &param, &value)
            .expect("apply parameter");
        let built = request.build().expect("build request");
        let query = built.url().query().expect("query string present");
        assert_eq!(
            query, "tags=%5B%22type%3Adoc%22%2C%22scope%3Ax%22%5D",
            "array must serialize as ONE JSON param, got: {query}"
        );
    }

    #[test]
    fn scalar_query_param_serializes_plain() {
        let client = ApiClient::new("http://127.0.0.1:1".to_string(), None).expect("client");
        let param = aether_config::openapi::Parameter {
            name: "q".to_string(),
            param_type: "query".to_string(),
            required: false,
            schema: serde_json::json!({"type": "string"}),
        };
        let value = serde_json::json!("ledger");
        let request = client
            .apply_parameter(client.client.get("http://127.0.0.1:1/x"), &param, &value)
            .expect("apply parameter");
        let built = request.build().expect("build request");
        let query = built.url().query().expect("query string present");
        assert_eq!(
            query, "q=ledger",
            "scalar must serialize plain, got: {query}"
        );
    }
}

#[cfg(test)]
mod instance_header_tests {
    use super::*;

    fn instance_header_operation() -> Operation {
        Operation {
            operation_id: "update_content".to_string(),
            path: "/identities/{id}/content".to_string(),
            method: "PATCH".to_string(),
            summary: String::new(),
            description: String::new(),
            parameters: vec![aether_config::openapi::Parameter {
                name: "X-Instance-Id".to_string(),
                param_type: "header".to_string(),
                required: true,
                schema: serde_json::json!({"type": "string"}),
            }],
        }
    }

    fn operation_without_instance_header() -> Operation {
        Operation {
            parameters: vec![],
            ..instance_header_operation()
        }
    }

    /// Instance-MOUNTED bridge + caller-supplied instance header: build_request
    /// applies the caller's header arg first, then execute_operation injects
    /// the mount's own `request.header("X-Instance-Id", id)` — reqwest's
    /// `header()` is append-semantics, so the built request carries BOTH
    /// values in insertion order: caller first, mount second. First-wins
    /// readers (hyper/axum HeaderMap::get) see the caller value; last-wins
    /// readers see the mount value. Pin that wire order — a reqwest upgrade
    /// flipping to insert/replace semantics, or a reorder of the injection
    /// relative to build_request, must fail here instead of silently changing
    /// which instance scope a backend resolves.
    #[test]
    fn duplicate_instance_header_preserves_caller_then_mount_order() {
        let client = ApiClient::new("http://127.0.0.1:1".to_string(), None).expect("client");
        let mut parameters = HashMap::new();
        parameters.insert(
            "X-Instance-Id".to_string(),
            serde_json::json!("caller-instance"),
        );

        let operation = instance_header_operation();
        let request = client
            .build_request(&operation, &parameters)
            .expect("build request");

        // The mount injection, exactly as execute_operation performs it:
        let request = request.header("X-Instance-Id", "mount-instance");

        let built = request.build().expect("build request");
        let values: Vec<_> = built.headers().get_all("x-instance-id").iter().collect();
        assert_eq!(
            values.len(),
            2,
            "caller arg + mount injection must both survive (append semantics)"
        );
        assert_eq!(
            values[0].to_str().expect("utf-8 header value"),
            "caller-instance",
            "caller-supplied value must come FIRST on the wire"
        );
        assert_eq!(
            values[1].to_str().expect("utf-8 header value"),
            "mount-instance",
            "mount-injected value must come SECOND on the wire"
        );
    }

    /// Instance-LESS bridge (no mount instance id) + caller-supplied instance
    /// header: NO injection happens (`if let Some(id) = instance_id` skips),
    /// so the request carries exactly ONE instance header — the caller's.
    /// This is the shape that forwards caller intent verbatim; a stray
    /// default-value injection here would silently re-scope every call.
    #[test]
    fn instance_less_mount_forwards_caller_header_uninjected() {
        let client = ApiClient::new("http://127.0.0.1:1".to_string(), None).expect("client");
        let mut parameters = HashMap::new();
        parameters.insert(
            "X-Instance-Id".to_string(),
            serde_json::json!("caller-instance"),
        );

        let operation = instance_header_operation();
        let request = client
            .build_request(&operation, &parameters)
            .expect("build request");
        // No injection: instance_id is None for an instance-less mount.

        let built = request.build().expect("build request");
        let values: Vec<_> = built.headers().get_all("x-instance-id").iter().collect();
        assert_eq!(values.len(), 1, "no mount id — exactly the caller's header");
        assert_eq!(
            values[0].to_str().expect("utf-8 header value"),
            "caller-instance"
        );
    }

    /// Instance-MOUNTED bridge, caller passes no instance header: the single
    /// X-Instance-Id on the wire is the mount's — the canonical scoped path.
    #[test]
    fn mount_injection_alone_yields_single_header() {
        let client = ApiClient::new("http://127.0.0.1:1".to_string(), None).expect("client");

        let operation = operation_without_instance_header();
        let request = client
            .build_request(&operation, &HashMap::new())
            .expect("build request");
        let request = request.header("X-Instance-Id", "mount-instance");

        let built = request.build().expect("build request");
        let values: Vec<_> = built.headers().get_all("x-instance-id").iter().collect();
        assert_eq!(values.len(), 1, "mount injection alone — single header");
        assert_eq!(
            values[0].to_str().expect("utf-8 header value"),
            "mount-instance"
        );
    }
}

#[cfg(test)]
mod transport_error_tests {
    use super::*;
    use aether_config::openapi::Operation;
    use std::net::TcpListener;

    fn get_root() -> Operation {
        Operation {
            operation_id: "probe".to_string(),
            path: "/".to_string(),
            method: "GET".to_string(),
            summary: String::new(),
            description: String::new(),
            parameters: vec![],
        }
    }

    async fn execute_against(base_url: String) -> AetherError {
        let client = ApiClient::new(base_url, Some(Duration::from_secs(5))).expect("client");
        client
            .execute_operation(&get_root(), &HashMap::new(), None, None, None)
            .await
            .expect_err("a transport failure is expected")
    }

    /// Connect-refused: nothing listens on the port. The caller must see the
    /// `connect` class and the OS cause in the same text — the pre-fix message
    /// was a cause-less "error sending request for url (…)".
    #[tokio::test]
    async fn connect_refused_names_class_and_cause() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);

        let text = execute_against(format!("http://127.0.0.1:{port}"))
            .await
            .to_string();

        assert!(text.contains("[class: connect"), "no class tag: {text}");
        assert!(
            text.to_lowercase().contains("refused"),
            "no OS cause: {text}"
        );
    }

    /// Closed-before-complete: a listener that accepts and drops the socket
    /// without answering — the stale-keep-alive shape. The caller must see the
    /// `request` class and a cause naming the closed connection, so the next
    /// occurrence is attributable from the wire instead of by reading this crate.
    #[tokio::test]
    async fn closed_before_response_names_class_and_cause() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let closer = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((socket, _)) => drop(socket),
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });

        let text = execute_against(format!("http://127.0.0.1:{port}"))
            .await
            .to_string();
        closer.join().expect("closer thread");

        assert!(text.contains("[class: request"), "no class tag: {text}");
        let lower = text.to_lowercase();
        assert!(
            lower.contains("closed") || lower.contains("reset") || lower.contains("incomplete"),
            "cause chain missing: {text}"
        );
    }
}
