//! OpenAPI specification processing

use aether_core::{AetherError, Result};
use serde_json::Value;
use std::path::Path;
use tracing::{info, warn};

/// OpenAPI specification loader and processor
#[derive(Debug, Clone)]
pub struct OpenApiProcessor {
    spec: Value,
}

impl OpenApiProcessor {
    /// Load OpenAPI specification from file
    pub async fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        info!("Loading OpenAPI specification from {:?}", path.as_ref());

        let content = tokio::fs::read_to_string(path.as_ref())
            .await
            .map_err(|e| {
                AetherError::Configuration(format!("Failed to read OpenAPI file: {}", e))
            })?;

        // Try parsing as JSON first, then YAML
        let spec = if path.as_ref().extension().is_some_and(|ext| ext == "json") {
            serde_json::from_str(&content).map_err(|e| {
                AetherError::Configuration(format!("Failed to parse OpenAPI JSON: {}", e))
            })?
        } else {
            serde_yaml::from_str(&content).map_err(|e| {
                AetherError::Configuration(format!("Failed to parse OpenAPI YAML: {}", e))
            })?
        };

        let processor = Self { spec };
        processor.validate()?;

        info!("OpenAPI specification loaded successfully");
        Ok(processor)
    }

    /// Create OpenAPI processor from parsed specification
    pub fn from_spec(spec: Value) -> Self {
        Self { spec }
    }

    /// Validate the OpenAPI specification
    pub fn validate(&self) -> Result<()> {
        if !self.spec.is_object() {
            return Err(AetherError::Configuration(
                "OpenAPI spec must be an object".to_string(),
            ));
        }

        let obj = self.spec.as_object().unwrap();

        if !obj.contains_key("openapi") && !obj.contains_key("swagger") {
            return Err(AetherError::Configuration(
                "Invalid OpenAPI specification: missing version field".to_string(),
            ));
        }

        if !obj.contains_key("paths") {
            return Err(AetherError::Configuration(
                "OpenAPI specification must contain 'paths'".to_string(),
            ));
        }

        Ok(())
    }

    /// Extract all operations from the OpenAPI specification
    pub fn extract_operations(&self) -> Result<Vec<Operation>> {
        let paths = self
            .spec
            .get("paths")
            .and_then(|p| p.as_object())
            .ok_or_else(|| {
                AetherError::Configuration("Invalid paths in OpenAPI spec".to_string())
            })?;

        let mut operations = Vec::new();

        for (path, path_item) in paths {
            if let Some(path_obj) = path_item.as_object() {
                for (method, operation) in path_obj {
                    if !is_operation_method(method) {
                        continue;
                    }

                    if let Some(op_obj) = operation.as_object() {
                        let operation_id = operation_key(op_obj, method, path);

                        let summary = op_obj
                            .get("summary")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();

                        let description = op_obj
                            .get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&summary)
                            .to_string();

                        let mut parameters = extract_parameters(op_obj, &self.spec)?;

                        // Also extract parameters from requestBody, passing the full spec for $ref resolution
                        if let Some(request_body_params) =
                            extract_request_body_parameters(op_obj, &self.spec)?
                        {
                            parameters.extend(request_body_params);
                        }

                        operations.push(Operation {
                            operation_id,
                            path: path.clone(),
                            method: method.to_uppercase(),
                            summary,
                            description,
                            parameters,
                        });
                    }
                }
            }
        }

        info!(
            "Extracted {} operations from OpenAPI spec",
            operations.len()
        );
        Ok(operations)
    }
}

/// Represents an OpenAPI operation
#[derive(Debug, Clone)]
pub struct Operation {
    pub operation_id: String,
    pub path: String,
    pub method: String,
    pub summary: String,
    pub description: String,
    pub parameters: Vec<Parameter>,
}

/// Represents an OpenAPI parameter
#[derive(Debug, Clone)]
pub struct Parameter {
    pub name: String,
    pub param_type: String, // "query", "path", "header", "body"
    pub required: bool,
    pub schema: Value,
}

/// The key a rendered tool is derived from: the operation's `operationId`,
/// or `{method}_{path}` (slashes as underscores) when the spec omits it.
///
/// ONE definition for the renderer (`extract_operations`) and the spec-shrink
/// guard (`spec_guard`): a guard that keyed operations differently from the
/// renderer could pass a re-render that drops tools.
pub(crate) fn operation_key(
    op_obj: &serde_json::Map<String, Value>,
    method: &str,
    path: &str,
) -> String {
    match op_obj.get("operationId").and_then(|v| v.as_str()) {
        Some(operation_id) => operation_id.to_string(),
        None => format!("{}_{}", method, path.replace('/', "_")),
    }
}

fn is_http_method(method: &str) -> bool {
    matches!(
        method.to_lowercase().as_str(),
        "get" | "post" | "put" | "delete" | "patch" | "head" | "options"
    )
}

/// Whether a `paths` entry key is an HTTP operation (shared by the renderer
/// and the spec-shrink guard, so both walk the same operations).
pub(crate) fn is_operation_method(method: &str) -> bool {
    !method.starts_with('x') && is_http_method(method)
}

fn extract_parameters(
    operation: &serde_json::Map<String, Value>,
    spec: &Value,
) -> Result<Vec<Parameter>> {
    let mut parameters = Vec::new();

    if let Some(params) = operation.get("parameters").and_then(|p| p.as_array()) {
        for param in params {
            if let Some(param_obj) = param.as_object() {
                let name = param_obj
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                let param_type = param_obj
                    .get("in")
                    .and_then(|v| v.as_str())
                    .unwrap_or("query")
                    .to_string();

                let required = param_obj
                    .get("required")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let schema = param_obj
                    .get("schema")
                    .unwrap_or(&Value::Object(serde_json::Map::new()))
                    .clone();

                // Resolve $ref anywhere in the schema (top level, items,
                // nested properties, oneOf/anyOf/allOf variants, ...)
                let resolved_schema = resolve_schema_recursive(&schema, spec);

                parameters.push(Parameter {
                    name,
                    param_type,
                    required,
                    schema: resolved_schema,
                });
            }
        }
    }

    Ok(parameters)
}

/// Resolve a $ref reference in the OpenAPI spec
/// e.g., "#/components/schemas/CreateAssetRequest" -> the actual schema object
fn resolve_ref<'a>(spec: &'a Value, ref_path: &str) -> Option<&'a Value> {
    // Handle local references like "#/components/schemas/CreateAssetRequest"
    if !ref_path.starts_with('#') {
        return None; // External refs not supported
    }

    let path = ref_path.trim_start_matches('#').trim_start_matches('/');
    let parts: Vec<&str> = path.split('/').collect();

    let mut current = spec;
    for part in parts {
        current = current.get(part)?;
    }

    Some(current)
}

/// Get the effective schema, resolving $ref if present
fn get_effective_schema<'a>(schema: &'a Value, spec: &'a Value) -> &'a Value {
    if let Some(ref_path) = schema.get("$ref").and_then(|r| r.as_str()) {
        if let Some(resolved) = resolve_ref(spec, ref_path) {
            return resolved;
        }
    }
    schema
}

/// Maximum schema nesting depth before inlining gives up.  Guards against
/// infinitely recursive schemas (self-referencing `$ref`s) blowing the stack.
const MAX_SCHEMA_DEPTH: usize = 32;

/// Recursively resolve all `$ref` references anywhere in a schema.
///
/// Recurses into *every* schema-bearing keyword — `oneOf`/`anyOf`/`allOf`
/// variants, `items`/`prefixItems` (array elements), `properties`/
/// `additionalProperties` (object members) and the remaining compositional
/// keywords (`not`, `if`/`then`/`else`, `contains`, `propertyNames`,
/// `unevaluatedItems`, `unevaluatedProperties`).
///
/// The returned `Value` is fully self-contained (no `$ref` pointers remain,
/// modulo the depth guard) and safe to embed in MCP tool `inputSchema`
/// documents, which have no `components` section to resolve against.
fn resolve_schema_recursive(schema: &Value, spec: &Value) -> Value {
    resolve_schema_depth(schema, spec, 0)
}

fn resolve_schema_depth(schema: &Value, spec: &Value, depth: usize) -> Value {
    // Depth guard: recursive schemas (A -> B -> A) cannot be fully inlined.
    // Give up and emit a permissive schema instead of recursing forever.
    if depth > MAX_SCHEMA_DEPTH {
        warn!(
            "Schema nesting exceeds {} levels (likely recursive $ref); emitting permissive schema",
            MAX_SCHEMA_DEPTH
        );
        return serde_json::json!({});
    }

    // If this schema is a $ref, resolve it and recurse into the result
    if let Some(ref_path) = schema.get("$ref").and_then(|r| r.as_str()) {
        if let Some(resolved) = resolve_ref(spec, ref_path) {
            return resolve_schema_depth(resolved, spec, depth + 1);
        }
        // Unresolvable external ref — leave as-is; the post-generation
        // assertion in generator.rs will surface it loudly.
    }

    let mut result = schema.clone();

    // Array-valued compositional keywords: oneOf / anyOf / allOf / prefixItems
    for keyword in &["oneOf", "anyOf", "allOf", "prefixItems"] {
        if let Some(variants) = schema.get(keyword).and_then(|v| v.as_array()) {
            let resolved_variants: Vec<Value> = variants
                .iter()
                .map(|v| resolve_schema_depth(v, spec, depth + 1))
                .collect();
            result
                .as_object_mut()
                .unwrap()
                .insert((*keyword).to_string(), Value::Array(resolved_variants));
        }
    }

    // Single-schema keywords: items / not / if / then / else / contains /
    // propertyNames / unevaluatedItems / unevaluatedProperties
    for keyword in &[
        "items",
        "not",
        "if",
        "then",
        "else",
        "contains",
        "propertyNames",
        "unevaluatedItems",
        "unevaluatedProperties",
    ] {
        if let Some(sub) = schema.get(keyword) {
            // `additionalProperties`-style keywords may be a bare boolean
            // ("no restrictions") — only recurse into actual schemas.
            if sub.is_object() {
                let resolved = resolve_schema_depth(sub, spec, depth + 1);
                result
                    .as_object_mut()
                    .unwrap()
                    .insert((*keyword).to_string(), resolved);
            }
        }
    }

    // `additionalProperties`: may be a schema object or a boolean
    if let Some(additional) = schema.get("additionalProperties") {
        if additional.is_object() {
            let resolved = resolve_schema_depth(additional, spec, depth + 1);
            result
                .as_object_mut()
                .unwrap()
                .insert("additionalProperties".to_string(), resolved);
        }
    }

    // `properties`: map of property name -> schema
    if let Some(properties) = schema.get("properties").and_then(|p| p.as_object()) {
        let mut resolved_properties = serde_json::Map::new();
        for (name, property_schema) in properties {
            resolved_properties.insert(
                name.clone(),
                resolve_schema_depth(property_schema, spec, depth + 1),
            );
        }
        result
            .as_object_mut()
            .unwrap()
            .insert("properties".to_string(), Value::Object(resolved_properties));
    }

    result
}

fn extract_request_body_parameters(
    operation: &serde_json::Map<String, Value>,
    spec: &Value,
) -> Result<Option<Vec<Parameter>>> {
    let mut parameters = Vec::new();

    if let Some(request_body) = operation.get("requestBody") {
        if let Some(content) = request_body.get("content") {
            // Look for application/x-www-form-urlencoded content
            if let Some(form_content) = content.get("application/x-www-form-urlencoded") {
                if let Some(schema) = form_content.get("schema") {
                    // Resolve $ref if present
                    let effective_schema = get_effective_schema(schema, spec);

                    if let Some(properties) = effective_schema
                        .get("properties")
                        .and_then(|p| p.as_object())
                    {
                        let required_fields = effective_schema
                            .get("required")
                            .and_then(|r| r.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str())
                                    .collect::<std::collections::HashSet<_>>()
                            })
                            .unwrap_or_default();

                        for (name, property_schema) in properties {
                            // Resolve $ref in individual property schemas (including inside oneOf/anyOf/allOf)
                            let resolved_schema = resolve_schema_recursive(property_schema, spec);
                            parameters.push(Parameter {
                                name: name.clone(),
                                param_type: "form".to_string(), // Mark as form parameter
                                required: required_fields.contains(name.as_str()),
                                schema: resolved_schema,
                            });
                        }
                    }
                }
            }
            // Look for application/json content
            else if let Some(json_content) = content.get("application/json") {
                if let Some(schema) = json_content.get("schema") {
                    // Resolve $ref if present
                    let effective_schema = get_effective_schema(schema, spec);

                    // For JSON bodies, expand the schema properties into individual parameters
                    if let Some(properties) = effective_schema
                        .get("properties")
                        .and_then(|p| p.as_object())
                    {
                        let required_fields = effective_schema
                            .get("required")
                            .and_then(|r| r.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str())
                                    .collect::<std::collections::HashSet<_>>()
                            })
                            .unwrap_or_default();

                        for (name, property_schema) in properties {
                            // Resolve $ref in individual property schemas (including inside oneOf/anyOf/allOf)
                            let resolved_schema = resolve_schema_recursive(property_schema, spec);
                            parameters.push(Parameter {
                                name: name.clone(),
                                param_type: "body".to_string(), // Mark as body parameter
                                required: required_fields.contains(name.as_str()),
                                schema: resolved_schema,
                            });
                        }
                    } else {
                        // If no properties (e.g., free-form object), create a single body parameter
                        parameters.push(Parameter {
                            name: "body".to_string(),
                            param_type: "body".to_string(),
                            required: request_body
                                .get("required")
                                .and_then(|r| r.as_bool())
                                .unwrap_or(false),
                            schema: effective_schema.clone(),
                        });
                    }
                }
            }
        }
    }

    if parameters.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parameters))
    }
}
