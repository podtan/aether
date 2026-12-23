//! End-to-end regression for the upstream-send failure journal line.
//!
//! The defect class pinned here: an upstream transport failure (connect
//! refused, timeout, reset, closed-before-complete) was classified and
//! returned to the caller — and the bridge logged NOTHING at the send site.
//! The journal was blind to the class: the caller saw the error, an
//! ERROR-line census over the journal saw nothing. The cure is ONE warn line
//! in the request-log form — method · path · operation · class · elapsed —
//! and nothing else: no body, no resolved URL.
//!
//! Hermetic: the "backend" is a loopback port nobody listens on (a freed
//! bind), so the connect is refused in milliseconds; the bridge is the real
//! binary spawned with a generated config whose stdout and stderr land in a
//! file the test reads back.

use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::process::Command;

// The bridge under test — cargo's own contract (see size_contract_test.rs).
const AETHER_BIN: &str = env!("CARGO_BIN_EXE_aether");
const TAG: &str = "send-failure-leg";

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

fn scratch_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("aether-send-failure-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

/// One argument-less GET tool backed by an API whose base_url is a port
/// nobody listens on. `tag` is the per-instance fingerprint the identity
/// verify reads back off the wire (a parallel test's bridge would carry a
/// different one).
fn write_config(port: u16, dead_port: u16, tag: &str) -> PathBuf {
    let path = scratch_dir().join(format!("config-{tag}.yaml"));
    let yaml = format!(
        r#"
server:
  host: 127.0.0.1
  port: {port}
  log_level: info
max_body_bytes: 2048
enhanced_tools:
  notes_list:
    name: notes_list
    description: "List notes ({tag})"
    api_name: notes
    operation_id: listNotes
    path: /notes
    method: GET
    parameters: []
    auth_spec: null
apis:
  notes:
    base_url: 'http://127.0.0.1:{dead_port}'
    openapi_spec: ''
    timeout: 30
    authentication: null
"#,
        port = port,
        dead_port = dead_port,
        tag = tag
    );
    std::fs::write(&path, yaml).expect("write config");
    path
}

/// One shared append-mode file for both streams (O_APPEND keeps every write
/// at the end, so the two handles never overwrite each other).
fn journal_path(tag: &str) -> PathBuf {
    let path = scratch_dir().join(format!("bridge-{tag}.log"));
    std::fs::write(&path, b"").expect("fresh journal");
    path
}

async fn spawn_bridge(config: &PathBuf, port: u16, journal: &PathBuf, tag: &str) -> KillOnDrop {
    let out = std::fs::OpenOptions::new()
        .append(true)
        .open(journal)
        .expect("open journal");
    let err = out.try_clone().expect("clone journal handle");
    let child = KillOnDrop(
        Command::new(AETHER_BIN)
            .arg("--config")
            .arg(config)
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            // The journal line is a WARN in aether_api: pin the filter so an
            // inherited RUST_LOG can never hide it.
            .env(
                "RUST_LOG",
                "aether_api=warn,aether_mcp=info,aether_bin=info",
            )
            .stdout(std::process::Stdio::from(out))
            .stderr(std::process::Stdio::from(err))
            .spawn()
            .expect("spawn aether"),
    );
    let _ = tag;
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

/// Spawn + IDENTITY-VERIFY (the port-theft race is real under a parallel
/// suite — see size_contract_test.rs): the served catalog must carry THIS
/// leg's fingerprint, else respawn on a fresh port.
async fn spawn_verified_bridge(dead_port: u16) -> (KillOnDrop, u16, PathBuf) {
    let http = reqwest::Client::new();
    for _ in 0..3 {
        let port = free_port().await;
        let journal = journal_path(&format!("{TAG}-{port}"));
        let config = write_config(port, dead_port, TAG);
        let child = spawn_bridge(&config, port, &journal, TAG).await;
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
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
                                .map(|d| d.contains(TAG))
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false),
                Err(_) => false,
            },
            Err(_) => false,
        };
        if ours {
            return (child, port, journal);
        }
        drop(child);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    panic!("could not spawn an identity-verified bridge (port-theft race persisted)");
}

/// The one regression: a refused upstream connect reaches the caller as the
/// classified error (unchanged) AND leaves exactly the request-log line in
/// the bridge's own journal — method, path, operation, class, elapsed; no
/// body, no URL.
#[tokio::test]
async fn refused_upstream_connect_is_journaled_at_the_send_site() -> Result<()> {
    // The "backend": bind, read the port, release — nobody listens there.
    let dead_port = free_port().await;
    let (_child, port, journal) = spawn_verified_bridge(dead_port).await;
    let http = reqwest::Client::new();

    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "notes_list", "arguments": {}}});
    let resp = http
        .post(format!("http://127.0.0.1:{port}/message"))
        .json(&body)
        .send()
        .await
        .expect("send");
    let status = resp.status();
    let envelope: Value = resp.json().await.expect("envelope");

    // The caller's side is unchanged: the classified error still arrives.
    assert_eq!(status, reqwest::StatusCode::OK, "{envelope}");
    let message = envelope["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("Request failed: [class: connect"),
        "the caller must still receive the classified error, got: {message:?}"
    );

    // The journal's side is new: the line is written before the response
    // leaves the bridge, so it is already there — poll briefly anyway.
    let mut text = String::new();
    for _ in 0..20 {
        text = std::fs::read_to_string(&journal).expect("read journal");
        if text.contains("upstream send failed:") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let line = text
        .lines()
        .find(|l| l.contains("upstream send failed:"))
        .unwrap_or_else(|| panic!("no send-failure line in the journal:\n{text}"));
    assert!(
        line.contains("WARN"),
        "the line is a WARN in the bridge journal: {line}"
    );
    assert!(
        line.contains("upstream send failed: GET /notes (operation: listNotes) — class: connect"),
        "method · path template · operation · class: {line}"
    );
    assert!(line.contains(" ms"), "the elapsed time is named: {line}");
    assert!(
        !line.contains("127.0.0.1"),
        "never the resolved URL in the journal: {line}"
    );
    Ok(())
}
