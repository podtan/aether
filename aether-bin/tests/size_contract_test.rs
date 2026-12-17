//! End-to-end regression for the fail-loud size contract.
//!
//! The defect class pinned here: a large create body vanished in the MCP
//! transport, and the only symptom the caller saw was the bridge's own
//! `Required body parameter 'title' not provided` — a body that never arrived
//! reported as a field that was missing. The contract makes that shape
//! impossible: an over-limit body is refused with the size AND the limit
//! named; a call that arrives with EMPTY arguments for a tool that requires
//! arguments is reported as exactly that; nothing is ever sent on the
//! caller's behalf in either case.
//!
//! Hermetic: the backend is a wiremock server on localhost; the bridge is the
//! real binary spawned with a generated config whose `max_body_bytes` is small
//! enough to exercise the boundary quickly. The positive case proves the
//! other direction — a create within the limit reaches the backend intact.

use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::process::Command;
use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

// The bridge under test — cargo's own contract: this test lives in the BIN's
// package, so `cargo test` builds `aether` and sets its path here (a
// hard-coded target/debug path is never built by `cargo test`: a fresh tree
// fails ENOENT, a warm tree tests a stale artifact).
const AETHER_BIN: &str = env!("CARGO_BIN_EXE_aether");
const LIMIT: usize = 2048;

struct KillOnDrop(tokio::process::Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
    }
}

async fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("addr").port()
}

/// One create tool with a required `content` body parameter, backed by the
/// mock; the contract's limit set low for a fast boundary. `tag` is baked
/// into the tool description — the per-instance fingerprint the identity
/// verify reads back off the wire (every size-contract bridge carries the
/// same tool COUNT, so only a unique marker distinguishes mine from a
/// parallel test's).
fn write_config(mock: &MockServer, port: u16, tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("aether-size-contract-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join(format!("config-{tag}.yaml"));
    let yaml = format!(
        r#"
server:
  host: 127.0.0.1
  port: {port}
  log_level: info
max_body_bytes: {LIMIT}
enhanced_tools:
  notes_create:
    name: notes_create
    description: "Create a note ({tag})"
    api_name: notes
    operation_id: createNote
    path: /notes
    method: POST
    parameters:
    - name: content
      param_type: body
      required: true
      schema:
        type: string
      source: user
      env_var: null
      description: null
    auth_spec: null
apis:
  notes:
    base_url: '{uri}'
    openapi_spec: ''
    timeout: 30
    authentication: null
"#,
        port = port,
        LIMIT = LIMIT,
        uri = mock.uri(),
        tag = tag
    );
    std::fs::write(&path, yaml).expect("write config");
    path
}

async fn spawn_bridge(config: &PathBuf, port: u16) -> KillOnDrop {
    let child = KillOnDrop(
        Command::new(AETHER_BIN)
            .arg("--config")
            .arg(config)
            // The binary's CLI defaults win over the config's server section;
            // bind explicitly so parallel test binaries never share a port.
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .spawn()
            .expect("spawn aether"),
    );
    let http = reqwest::Client::new();
    for _ in 0..100 {
        if http
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            return child;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("spawned aether did not come up on :{port}");
}

/// Spawn + IDENTITY-VERIFY: free_port() releases the bind before the child
/// re-binds it, so under a parallel suite another test's bridge can steal
/// the port in that window — the client then talks to a FOREIGN bridge
/// (wrong catalog: "Tool not found", wrong size limit: no 413, wrong
/// backend mock: spurious 404). Health alone cannot prove identity here —
/// every size-contract bridge carries exactly one enhanced tool — so the
/// verify round-trips a real tools/list and matches the per-leg fingerprint
/// baked into the tool description; on mismatch, respawn on a fresh port
/// (the config is rewritten per attempt because the port is baked into it —
/// config validation rejects port 0, so the CLI override alone can't carry
/// the identity).
async fn spawn_verified_bridge(
    make_config: impl Fn(u16) -> PathBuf,
    fingerprint: &str,
) -> (KillOnDrop, u16, PathBuf) {
    let http = reqwest::Client::new();
    for _ in 0..3 {
        let port = free_port().await;
        let config = make_config(port);
        let child = spawn_bridge(&config, port).await;
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        // One round-trip: the served catalog must carry THIS leg's
        // fingerprint in a tool description — else the port was stolen by a
        // parallel test's bridge and we respawn elsewhere.
        let ours = match http
            .post(format!("http://127.0.0.1:{port}/message"))
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => match resp.json::<Value>().await {
                Ok(envelope) => envelope["result"]["tools"]
                    .as_array()
                    .map(|tools| {
                        tools.iter().any(|t| {
                            t["description"]
                                .as_str()
                                .map(|d| d.contains(fingerprint))
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false),
                Err(_) => false,
            },
            Err(_) => false,
        };
        if ours {
            return (child, port, config);
        }
        // Not ours (or unreadable) — kill and retry; the child's Drop kills it.
        drop(child);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    panic!("could not spawn an identity-verified bridge (port-theft race persisted)");
}

async fn call_tool(
    http: &reqwest::Client,
    port: u16,
    params: Value,
) -> (reqwest::StatusCode, Value) {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
    let resp = http
        .post(format!("http://127.0.0.1:{port}/message"))
        .json(&body)
        .send()
        .await
        .expect("send");
    let status = resp.status();
    let text = resp.text().await.expect("response body");
    let envelope: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text}));
    (status, envelope)
}

async fn backend_requests(mock: &MockServer) -> Vec<wiremock::Request> {
    mock.received_requests().await.expect("request recording")
}

/// Leg 1 — inbound over-limit: refused with 413, the size and the limit
/// named, and nothing reaches the backend.
#[tokio::test]
async fn over_limit_create_is_refused_loud_and_never_reaches_the_backend() -> Result<()> {
    let mock = MockServer::start().await;
    let (_child, port, _config) = spawn_verified_bridge(
        |p| write_config(&mock, p, "over-limit-leg"),
        "over-limit-leg",
    )
    .await;
    let http = reqwest::Client::new();

    let (status, envelope) = call_tool(
        &http,
        port,
        json!({"name": "notes_create", "arguments": {"content": "x".repeat(4000)}}),
    )
    .await;

    assert_eq!(status, reqwest::StatusCode::PAYLOAD_TOO_LARGE, "{envelope}");
    let error = &envelope["error"];
    assert_eq!(error["code"], -32600, "{envelope}");
    assert_eq!(error["data"]["limit_bytes"], LIMIT as u64, "{envelope}");
    assert!(
        error["data"]["received_bytes"].as_u64().unwrap() > LIMIT as u64,
        "the received size must be named: {envelope}"
    );
    let message = error["message"].as_str().unwrap_or_default();
    assert!(message.contains("SIZE CONTRACT"), "{message}");
    assert!(message.contains("NOT executed"), "{message}");
    assert!(message.contains("max_body_bytes"), "{message}");
    assert!(
        !message.contains("not provided"),
        "the misleading symptom must be gone: {message}"
    );
    assert!(
        backend_requests(&mock).await.is_empty(),
        "an over-limit call must never reach the backend"
    );
    Ok(())
}

/// Leg 2 — empty arguments, both spellings (`{}` and the field omitted):
/// reported as EMPTY ARGUMENTS with the required names, never as a missing
/// field; nothing reaches the backend.
#[tokio::test]
async fn empty_arguments_are_reported_as_empty_never_as_a_missing_field() -> Result<()> {
    let mock = MockServer::start().await;
    let (_child, port, _config) = spawn_verified_bridge(
        |p| write_config(&mock, p, "empty-args-leg"),
        "empty-args-leg",
    )
    .await;
    let http = reqwest::Client::new();

    for params in [
        json!({"name": "notes_create", "arguments": {}}),
        json!({"name": "notes_create"}),
    ] {
        let (status, envelope) = call_tool(&http, port, params.clone()).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{envelope}");
        let message = envelope["error"]["message"].as_str().unwrap_or_default();
        // The envelope prefixes every MCP-layer error with its class; the
        // contract's text follows it verbatim.
        assert!(
            message.contains(
                "EMPTY ARGUMENTS: tools/call 'notes_create' arrived with an EMPTY arguments map"
            ),
            "params {params}: reported as {message:?}"
        );
        assert!(
            message.contains("0 keys"),
            "the key count must be named: {message}"
        );
        assert!(message.contains("notes_create"), "{message}");
        assert!(
            message.contains("requires 1 argument(s): content"),
            "{message}"
        );
        assert!(message.contains("dropped BEFORE the bridge"), "{message}");
        assert!(
            !message.contains("Required body parameter"),
            "the misleading symptom must be gone: {message}"
        );
    }
    assert!(
        backend_requests(&mock).await.is_empty(),
        "an empty-arguments call must never reach the backend"
    );
    Ok(())
}

/// Leg 3 — the positive direction: a create within the limit reaches the
/// backend byte-for-byte, and its answer comes back as a tool result.
#[tokio::test]
async fn create_within_the_limit_reaches_the_backend_intact() -> Result<()> {
    let mock = MockServer::start().await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/notes"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 7})))
        .expect(1)
        .mount(&mock)
        .await;
    let (_child, port, _config) = spawn_verified_bridge(
        |p| write_config(&mock, p, "within-limit-leg"),
        "within-limit-leg",
    )
    .await;
    let http = reqwest::Client::new();

    let content = "x".repeat(1500);
    let (status, envelope) = call_tool(
        &http,
        port,
        json!({"name": "notes_create", "arguments": {"content": content}}),
    )
    .await;

    assert_eq!(status, reqwest::StatusCode::OK, "{envelope}");
    assert!(
        envelope.get("error").is_none(),
        "a within-limit create is not an error: {envelope}"
    );
    let text = envelope["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.contains("\"status\": 201"),
        "the backend's answer must come back: {text}"
    );

    let requests = backend_requests(&mock).await;
    assert_eq!(requests.len(), 1, "exactly one backend call");
    let sent: Value = serde_json::from_slice(&requests[0].body).expect("backend body is JSON");
    assert_eq!(
        sent["content"].as_str().map(str::len),
        Some(1500),
        "the body must arrive intact"
    );
    assert_eq!(sent["content"].as_str(), Some(content.as_str()));
    Ok(())
}
