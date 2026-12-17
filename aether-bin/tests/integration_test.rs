//! Integration tests for the Aether MCP server using rmcp client

use aether_config::AetherConfig;
use aether_mcp::{protocol::McpRequest, McpServer};
use anyhow::Result;
use rmcp::{
    model::{CallToolRequestParam, ClientCapabilities, Implementation, InitializeRequestParam},
    object,
    transport::{ConfigureCommandExt, SseClientTransport, TokioChildProcess},
    ServiceExt,
};
use std::path::PathBuf;
use tokio::process::Command;

/// Test configuration path
// Absolute path: cargo test runs with the PACKAGE dir as CWD, and the
// example configs live at the workspace root.
const TEST_CONFIG_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../examples/configs/jsonplaceholder/config.yaml"
);
// The server binary under test — cargo's own contract. This test lives in
// the BIN's package, so `cargo test` builds `aether` and sets its path here.
// Never a hard-coded target/debug path: `cargo test` does not build a plain
// bin a test spawns by path, so a fresh tree fails ENOENT and a warm tree
// tests whatever stale artifact happens to sit there.
const AETHER_BIN: &str = env!("CARGO_BIN_EXE_aether");

struct KillOnDrop(tokio::process::Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
    }
}

#[tokio::test]
async fn test_rmcp_sse_client_connection() -> Result<()> {
    println!("🔍 Testing rmcp SSE client connection to our server...");

    // HERMETIC: spawn OUR server (HTTP mode, port from the test config) —
    // the old form connected to a manually-started localhost:8000.
    let mut child = KillOnDrop(
        Command::new(AETHER_BIN)
            .arg("--config")
            .arg(TEST_CONFIG_PATH)
            .spawn()?,
    );
    let http = reqwest::Client::new();
    let mut up = false;
    for _ in 0..50 {
        if http
            .get("http://127.0.0.1:9000/health")
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            up = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert!(up, "spawned aether server did not come up on :9000");
    let _ = &mut child;

    // This test replicates exactly what the user's client code does
    let server_url = "http://127.0.0.1:9000/sse";

    println!("   🔗 Attempting to connect to: {}", server_url);
    println!("   🔍 Debug: About to call SseClientTransport::start()...");

    // This is where the user reports hanging - let's see if we can reproduce it
    let transport = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        SseClientTransport::start(server_url.to_string()),
    )
    .await
    {
        Ok(Ok(t)) => {
            println!("   ✅ Debug: Successfully created SSE transport!");
            t
        }
        Ok(Err(e)) => {
            println!("   ❌ Debug: Failed to start SSE transport: {:?}", e);
            return Err(e.into());
        }
        Err(_) => {
            println!("   ⏰ Debug: SseClientTransport::start() timed out after 5 seconds!");
            println!(
                "   This confirms the user's report - rmcp hangs at SseClientTransport::start()"
            );
            return Err(anyhow::anyhow!("SSE transport start timed out"));
        }
    };

    println!("   🔍 Debug: Transport created, now creating client info...");
    let client_info = InitializeRequestParam {
        protocol_version: Default::default(),
        capabilities: ClientCapabilities::default(),
        client_info: Implementation {
            name: "rmcp test client".to_string(),
            version: "0.1.0".to_string(),
        },
    };

    println!("   🔍 Debug: About to call client_info.serve(transport)...");
    let _client = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client_info.serve(transport),
    )
    .await
    {
        Ok(Ok(c)) => {
            println!("   ✅ Debug: Successfully created client service!");
            c
        }
        Ok(Err(e)) => {
            println!("   ❌ Debug: Failed to serve client: {:?}", e);
            return Err(e.into());
        }
        Err(_) => {
            println!("   ⏰ Debug: client_info.serve() timed out after 5 seconds!");
            return Err(anyhow::anyhow!("Client serve timed out"));
        }
    };

    println!("   ✅ Successfully connected to MCP server via SSE!");

    Ok(())
}

#[tokio::test]
async fn test_server_initialization_with_rmcp() -> Result<()> {
    // Create a client that connects to our aether server via stdio
    let client = ()
        .serve(TokioChildProcess::new(Command::new(AETHER_BIN).configure(
            |cmd| {
                cmd.arg("--config").arg(TEST_CONFIG_PATH).arg("--stdio");
            },
        ))?)
        .await?;

    // Get server info to verify connection
    let server_info = client.peer_info();
    println!("✅ Connected to Aether MCP server: {:#?}", server_info);

    // Verify this is our Aether server
    if let Some(info) = server_info {
        assert_eq!(info.server_info.name, "aether-mcp");
    }

    Ok(())
}

#[tokio::test]
async fn test_tools_list_with_rmcp() -> Result<()> {
    let client = ()
        .serve(TokioChildProcess::new(Command::new(AETHER_BIN).configure(
            |cmd| {
                cmd.arg("--config").arg(TEST_CONFIG_PATH).arg("--stdio");
            },
        ))?)
        .await?;

    // List all available tools
    let tools = client.list_all_tools().await?;
    println!("📋 Available tools: {:#?}", tools);

    // Verify we have the expected JSONPlaceholder tools
    assert!(!tools.is_empty(), "Should have at least one tool");

    let tool_names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();

    // Verify specific tools exist
    assert!(
        tool_names.contains(&"jsonplaceholder_getPosts".to_string()),
        "Should have getPosts tool"
    );
    assert!(
        tool_names.contains(&"jsonplaceholder_getUsers".to_string()),
        "Should have getUsers tool"
    );
    assert!(
        tool_names.contains(&"jsonplaceholder_getPost".to_string()),
        "Should have getPost tool"
    );
    assert!(
        tool_names.contains(&"jsonplaceholder_createPost".to_string()),
        "Should have createPost tool"
    );

    println!(
        "✅ Tools list test successful - found {} tools",
        tools.len()
    );

    Ok(())
}

#[tokio::test]
async fn test_tool_call_get_users_with_rmcp() -> Result<()> {
    let client = ()
        .serve(TokioChildProcess::new(Command::new(AETHER_BIN).configure(
            |cmd| {
                cmd.arg("--config").arg(TEST_CONFIG_PATH).arg("--stdio");
            },
        ))?)
        .await?;

    // Call the getUsers tool
    let tool_result = client
        .call_tool(CallToolRequestParam {
            name: "jsonplaceholder_getUsers".into(),
            arguments: None,
        })
        .await?;

    println!("✅ Tool call successful: {:#?}", tool_result);

    // Verify response has content
    assert!(
        !tool_result.content.is_empty(),
        "Tool response should have content"
    );

    Ok(())
}

#[tokio::test]
async fn test_tool_call_get_posts_with_params() -> Result<()> {
    let client = ()
        .serve(TokioChildProcess::new(Command::new(AETHER_BIN).configure(
            |cmd| {
                cmd.arg("--config").arg(TEST_CONFIG_PATH).arg("--stdio");
            },
        ))?)
        .await?;

    // Call the getPosts tool with userId parameter
    let tool_result = client
        .call_tool(CallToolRequestParam {
            name: "jsonplaceholder_getPosts".into(),
            arguments: Some(object!({ "userId": 1 })),
        })
        .await?;

    println!("✅ Parameterized tool call successful: {:#?}", tool_result);

    // Verify response has content
    assert!(
        !tool_result.content.is_empty(),
        "Tool response should have content"
    );

    Ok(())
}

/// Test the server directly (network-free test)
#[tokio::test]
async fn test_server_direct() -> Result<()> {
    // Load test configuration
    let config_path = PathBuf::from(TEST_CONFIG_PATH);
    let config = AetherConfig::load_from_file(&config_path).await?;

    // Create server directly
    let server = McpServer::new(config).await?;

    // Test tools listing (this doesn't require network)
    let tools = server.list_tools().await?;
    assert!(!tools.is_empty(), "Should have tools loaded");

    let tool_names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
    println!("🔧 Direct server test - tools: {:?}", tool_names);

    // Verify we have the expected tools
    assert!(
        tool_names.contains(&"jsonplaceholder_getPosts".to_string()),
        "Should have getPosts tool"
    );
    assert!(
        tool_names.contains(&"jsonplaceholder_getUsers".to_string()),
        "Should have getUsers tool"
    );
    assert!(
        tool_names.contains(&"jsonplaceholder_getPost".to_string()),
        "Should have getPost tool"
    );
    assert!(
        tool_names.contains(&"jsonplaceholder_createPost".to_string()),
        "Should have createPost tool"
    );
    assert_eq!(tool_names.len(), 4, "Should have exactly 4 tools");

    // Test server stats
    let stats = server.get_stats().await;
    println!("📊 Server stats: {:?}", stats);

    println!(
        "✅ Direct server test successful - manual MCP server implementation working correctly!"
    );

    Ok(())
}

/// Test MCP server protocol implementation without external dependencies
#[tokio::test]
async fn test_mcp_protocol_implementation() -> Result<()> {
    println!("🔍 Testing MCP protocol implementation...");

    // Create a minimal test config to avoid file dependencies
    let config = aether_config::AetherConfig {
        server: Some(aether_config::ServerConfig {
            host: "127.0.0.1".to_string(),
            port: 8080,
            log_level: "info".to_string(),
            public_url: None,
        }),
        apis: std::collections::HashMap::new(),
        tools: std::collections::HashMap::new(),
        enhanced_tools: std::collections::HashMap::new(),
        pinned_tools: Vec::new(),
        prm: None,
        max_body_bytes: aether_config::DEFAULT_MAX_BODY_BYTES,
        oidc: None,
        session: None,
        dev: None,
        mcp_auth: None,
    };

    let server = McpServer::new(config).await?;
    println!("   ✅ MCP server created successfully");

    // Test the exact sequence that rmcp does:
    // 1. Connect to SSE (rmcp hangs here)
    // 2. Send initialize via POST /messages/?session_id=<id>
    // 3. Receive response via SSE stream

    // Test initialize request handling
    let test_request = McpRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(serde_json::Value::Number(1.into())),
        method: "initialize".to_string(),
        params: Some(serde_json::json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "rmcp test client", "version": "0.1.0"}
        })),
        forwarded_authorization: None,
        instance_id: None,
    };

    let response = server.handle_request(test_request).await;
    println!("   📨 Initialize response: {:?}", response);

    // Verify response structure matches what rmcp expects
    assert!(
        response.error.is_none(),
        "Initialize should not return error"
    );
    assert!(response.result.is_some(), "Initialize should return result");

    if let Some(result) = &response.result {
        assert!(
            result.get("serverInfo").is_some(),
            "Should include serverInfo"
        );
        assert!(
            result.get("capabilities").is_some(),
            "Should include capabilities"
        );
        assert_eq!(
            result["protocolVersion"], "2025-06-18",
            "Should match the current MCP protocol version (rmcp 0.3)"
        );

        // Check server info matches what we expect
        let server_info = &result["serverInfo"];
        assert_eq!(
            server_info["name"], "aether-mcp",
            "Server name should be aether-mcp"
        );
    }

    println!("   ✅ Initialize handshake works correctly");

    // Test tools/list (what rmcp does after initialize)
    let tools_request = McpRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(serde_json::Value::Number(2.into())),
        method: "tools/list".to_string(),
        params: Some(serde_json::json!({})),
        forwarded_authorization: None,
        instance_id: None,
    };

    let tools_response = server.handle_request(tools_request).await;
    println!("   📋 Tools response: {:?}", tools_response);

    assert!(
        tools_response.error.is_none(),
        "Tools/list should not return error"
    );
    assert!(
        tools_response.result.is_some(),
        "Tools/list should return result"
    );

    if let Some(result) = &tools_response.result {
        assert!(result.get("tools").is_some(), "Should include tools array");
        let tools = result["tools"].as_array().unwrap();
        println!("   📋 Found {} tools", tools.len());

        // With empty config, should have 0 tools but still valid response
        assert_eq!(tools.len(), 0, "Should have 0 tools with empty config");
    }

    println!("   ✅ Tools listing works correctly");

    // Test initialized notification
    let initialized_request = McpRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(serde_json::Value::Number(3.into())),
        method: "initialized".to_string(),
        params: Some(serde_json::json!({})),
        forwarded_authorization: None,
        instance_id: None,
    };

    let initialized_response = server.handle_request(initialized_request).await;
    assert!(
        initialized_response.error.is_none(),
        "Initialized should not return error"
    );
    println!("   ✅ Initialized notification works correctly");

    println!("🎉 MCP protocol implementation test completed!");
    println!("   The manual MCP server implementation correctly:");
    println!("   - Handles initialize requests with proper capabilities");
    println!("   - Returns server info that matches aether-mcp");
    println!("   - Processes tools/list requests correctly");
    println!("   - Handles initialized notifications");
    println!("   - Follows MCP protocol structure exactly");
    println!("   - Should work with rmcp once SSE transport connects");

    // The key insight: our MCP protocol implementation is correct!
    // The issue must be in the SSE transport connection establishment,
    // not in the MCP message handling itself.

    Ok(())
}

/// Regression pins for the 2026-12-15 pdt binding-gap class (issue 3eb0f8e8
/// family): compact-mode pin resolution must survive catalog name-form drift
/// (camelCase-era pins vs a snake_case catalog render), and a pin that
/// resolves to NOTHING must be OBSERVABLE in the serve state, never a silent
/// warn-and-drop that collapses every agent seat's surface to the meta verbs.
#[tokio::test]
async fn test_pinned_tools_nameform_drift_and_unresolved_surface() -> Result<()> {
    println!("🔍 Testing pinned-tool name-form drift + unresolved-pin surfacing...");

    // snake_case catalog (the json-render form) …
    let mut enhanced_tools = std::collections::HashMap::new();
    enhanced_tools.insert(
        "jsonplaceholder_get_post".to_string(),
        aether_core::types::EnhancedToolConfig {
            name: "jsonplaceholder_get_post".to_string(),
            description: "Retrieve a specific post by ID".to_string(),
            api_name: "jsonplaceholder".to_string(),
            operation_id: "get_post".to_string(),
            path: "/posts/{id}".to_string(),
            method: "GET".to_string(),
            parameters: vec![aether_core::types::ParameterInfo {
                name: "id".to_string(),
                param_type: "path".to_string(),
                required: true,
                schema: serde_json::json!({"type": "integer"}),
                source: aether_core::types::ParameterSource::User,
                env_var: None,
                description: None,
            }],
            auth_spec: None,
        },
    );
    enhanced_tools.insert(
        "jsonplaceholder_create_post".to_string(),
        aether_core::types::EnhancedToolConfig {
            name: "jsonplaceholder_create_post".to_string(),
            description: "Create a new post".to_string(),
            api_name: "jsonplaceholder".to_string(),
            operation_id: "create_post".to_string(),
            path: "/posts".to_string(),
            method: "POST".to_string(),
            parameters: vec![],
            auth_spec: None,
        },
    );

    // … pinned by the camelCase-era form (the incident shape) + one pin
    // that matches nothing (the loud-path specimen).
    let config = AetherConfig {
        server: Some(aether_config::ServerConfig {
            host: "127.0.0.1".to_string(),
            port: 8080,
            log_level: "info".to_string(),
            public_url: None,
        }),
        apis: {
            let mut apis = std::collections::HashMap::new();
            apis.insert(
                "jsonplaceholder".to_string(),
                aether_config::ApiConfig {
                    base_url: "https://jsonplaceholder.typicode.com".to_string(),
                    openapi_spec: String::new(),
                    timeout: Some(30),
                    authentication: None,
                },
            );
            apis
        },
        tools: std::collections::HashMap::new(),
        enhanced_tools,
        pinned_tools: vec![
            "jsonplaceholder_getPost".to_string(),
            "jsonplaceholder_createPost".to_string(),
            "jsonplaceholder_gone_tool".to_string(),
        ],
        prm: None,
        max_body_bytes: aether_config::DEFAULT_MAX_BODY_BYTES,
        oidc: None,
        session: None,
        dev: None,
        mcp_auth: None,
    };

    let server = McpServer::new(config.clone()).await?;
    let tools = server.list_tools().await?;
    let names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();

    // 1. The camelCase-era pins RESOLVE to the snake_case catalog tools.
    assert!(
        names.contains(&"jsonplaceholder_get_post".to_string()),
        "camelCase-era pin must resolve to the snake_case catalog tool; served: {:?}",
        names
    );
    assert!(
        names.contains(&"jsonplaceholder_create_post".to_string()),
        "camelCase-era pin must resolve to the snake_case catalog tool; served: {:?}",
        names
    );

    // 2. The meta verbs are still served in compact mode.
    assert!(
        names.contains(&"jsonplaceholder_search_tools".to_string()),
        "compact mode must serve the search meta verb"
    );
    assert!(
        names.contains(&"jsonplaceholder_list_tools".to_string()),
        "compact mode must serve the list meta verb"
    );

    // 3. The unresolved pin is NOT silently swallowed — the serve state
    //    carries it loud (and /health reads the same state).
    let pin_serve = server.get_pin_serve().await;
    assert_eq!(pin_serve.mode, "compact");
    assert_eq!(pin_serve.pinned_total, 3);
    assert_eq!(pin_serve.resolved.len(), 2, "two pins resolve");
    assert_eq!(
        pin_serve.unresolved,
        vec!["jsonplaceholder_gone_tool".to_string()],
        "the unresolvable pin must be surfaced by name, never dropped silent"
    );

    // 4. Full mode records its own honest state.
    let mut full_config = config.clone();
    full_config.pinned_tools = Vec::new();
    let full_server = McpServer::new(full_config).await?;
    let full_tools = full_server.list_tools().await?;
    assert_eq!(full_tools.len(), 2, "full mode serves the whole catalog");
    let full_state = full_server.get_pin_serve().await;
    assert_eq!(full_state.mode, "full");
    assert_eq!(full_state.pinned_total, 0);
    assert!(full_state.unresolved.is_empty());

    println!("✅ Name-form drift resolution + unresolved-pin surfacing verified");
    Ok(())
}
