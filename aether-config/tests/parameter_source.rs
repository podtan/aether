//! Parameter-source derivation must not hide caller inputs.
//!
//! A server-sourced parameter is excluded from the MCP tool schema and is
//! never sent unless an env var fills it. The classifier therefore has to
//! reserve `server` for credential names: a caller input such as an
//! `Idempotency-Key` header or an `idempotency_key` body field that merely
//! contains `key` must stay a user parameter, or the backend's idempotency
//! guard is silently unreachable through aether (and every call logs a WARN).

use aether_config::generator::generate_config_from_openapi;
use aether_core::types::ParameterSource;
use serde_json::json;

fn spec() -> String {
    json!({
        "openapi": "3.0.3",
        "info": {"title": "Messaging API", "version": "1.0.0"},
        "paths": {
            "/api/v1/messages": {
                "post": {
                    "operationId": "send_message",
                    "summary": "Send a message",
                    "parameters": [
                        {"name": "Idempotency-Key", "in": "header", "required": false,
                         "schema": {"type": "string"}},
                        {"name": "api_key", "in": "query", "required": true,
                         "schema": {"type": "string"}}
                    ],
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/SendMessageRequest"}
                            }
                        }
                    },
                    "responses": {"201": {"description": "Sent"}}
                }
            },
            "/api/v1/inbox": {
                "get": {
                    "operationId": "list_messages",
                    "summary": "List messages",
                    "parameters": [
                        {"name": "next_page_token", "in": "query", "required": false,
                         "schema": {"type": "string"}},
                        {"name": "Authorization", "in": "header", "required": true,
                         "schema": {"type": "string"}}
                    ],
                    "responses": {"200": {"description": "OK"}}
                }
            }
        },
        "components": {
            "schemas": {
                "SendMessageRequest": {
                    "type": "object",
                    "required": ["to"],
                    "properties": {
                        "to": {"type": "string"},
                        "idempotency_key": {"type": "string"},
                        "author": {"type": "string"},
                        "max_tokens": {"type": "integer"}
                    }
                }
            }
        }
    })
    .to_string()
}

fn source_of(tool: &aether_core::types::EnhancedToolConfig, name: &str) -> ParameterSource {
    tool.parameters
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("parameter {name} missing from {}", tool.name))
        .source
        .clone()
}

#[tokio::test]
async fn idempotency_key_stays_a_caller_input_while_credentials_stay_server_side() {
    let config = generate_config_from_openapi(&spec(), "messaging", "https://api.example.com")
        .await
        .expect("spec generates");

    let send = config
        .enhanced_tools
        .get("messaging_send_message")
        .unwrap_or_else(|| {
            panic!(
                "tool missing; generated: {:?}",
                config.enhanced_tools.keys().collect::<Vec<_>>()
            )
        });
    for caller_input in [
        "Idempotency-Key",
        "idempotency_key",
        "to",
        "author",
        "max_tokens",
    ] {
        assert_eq!(
            source_of(send, caller_input),
            ParameterSource::User,
            "{caller_input} must be exposed to the caller"
        );
    }
    let api_key = send
        .parameters
        .iter()
        .find(|p| p.name == "api_key")
        .expect("api_key present");
    assert_eq!(api_key.source, ParameterSource::Server);
    assert_eq!(api_key.env_var, None);

    let list = &config.enhanced_tools["messaging_list_messages"];
    assert_eq!(source_of(list, "next_page_token"), ParameterSource::User);
    assert_eq!(source_of(list, "Authorization"), ParameterSource::Server);
}
