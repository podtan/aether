//! FAIL-LOUD SIZE CONTRACT on the bridge's inbound MCP message path.
//!
//! The defect this closes: large tool-call bodies (observed at 34–46 KB)
//! vanished in the MCP transport, and the only symptom the caller saw was the
//! bridge's own `Required body parameter 'title' not provided` — a body that
//! never arrived was reported as a field that was missing. A silent loss that
//! wears the costume of a caller error is the worst failure shape a bridge
//! can have: the caller "fixes" the wrong thing.
//!
//! A size-ladder probe through the bridge later found no deterministic size
//! threshold — 46 KB bodies land; the observed drops were a transient window
//! in which whole large-argument objects vanished while a 100-byte control
//! passed. The limit here is therefore a safety bound, and the arguments leg
//! is the one that makes that transient class loud: it tells the caller
//! nothing was sent and the loss happened before the bridge, so the right
//! reaction is a retry of the same payload, not a hunt for a missing field.
//!
//! The law: a body that is over the limit, truncated in transport, or not a
//! valid JSON-RPC message is rejected with the received size AND the limit
//! named — never dropped, never reported as a downstream symptom. The
//! arguments leg of the same law lives in `handlers.rs`: a `tools/call` that
//! arrives with an EMPTY arguments map for a tool that requires arguments is
//! reported as exactly that. The upstream leg lives in `aether-api`: the
//! JSON body is measured before it is sent and refused loud over the limit.
//!
//! Mechanism: one tower layer over the message routes. It buffers the body
//! (bounded: limit + 1 bytes), compares the declared Content-Length with what
//! actually arrived (a mismatch is a truncation in transport), parses the
//! JSON-RPC envelope here so a parse failure can name the size and the
//! position at which the JSON broke, and only then hands the bytes onward.
//! Non-message routes (OpenAPI upload, config generator, OAuth, health) pass
//! through untouched — their bodies are never buffered here.

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header::CONTENT_LENGTH, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use futures::StreamExt;
use serde_json::json;
use std::sync::Arc;
use tracing::{debug, warn};

use crate::multi_server::MultiConfigServer;
use crate::protocol::McpRequest;

/// JSON-RPC error code for a request the bridge could not accept as sent.
const INVALID_REQUEST: i32 = -32600;

/// Which limit applies to a given message route.
///
/// Single-config and dedicated modes resolve to one number (the dedicated
/// router reads its API's config per request so a reload that changes the
/// limit takes effect without a restart). Multi-config mode resolves per
/// request from the `{api_name}` path segment; the legacy single-API routes
/// (`/message`, `/messages`, `/sse`) use the default.
#[derive(Clone)]
pub struct SizeContract {
    default: usize,
    multi: Option<Arc<MultiConfigServer>>,
    fixed_api: Option<String>,
}

impl SizeContract {
    /// One limit for every message endpoint (single-config mode).
    pub fn fixed(limit: usize) -> Self {
        Self {
            default: limit,
            multi: None,
            fixed_api: None,
        }
    }

    /// Per-API limits resolved from the path segment (multi-config mode).
    pub fn multi(multi: Arc<MultiConfigServer>, default: usize) -> Self {
        Self {
            default,
            multi: Some(multi),
            fixed_api: None,
        }
    }

    /// One API's limit, read per request (dedicated mode).
    pub fn dedicated(multi: Arc<MultiConfigServer>, api_name: String, default: usize) -> Self {
        Self {
            default,
            multi: Some(multi),
            fixed_api: Some(api_name),
        }
    }

    async fn limit_for(&self, path: &str) -> usize {
        let Some(multi) = &self.multi else {
            return self.default;
        };
        let api = match &self.fixed_api {
            Some(api) => api.clone(),
            None => match path.trim_start_matches('/').split('/').next() {
                Some(seg) if !seg.is_empty() && !is_legacy_route_name(seg) => seg.to_string(),
                _ => return self.default,
            },
        };
        match multi.get_server(&api).await {
            Some(server) => server.max_body_bytes().await,
            None => self.default,
        }
    }
}

fn is_legacy_route_name(seg: &str) -> bool {
    matches!(seg, "message" | "messages" | "sse")
}

/// True for the MCP message endpoints the contract guards: POSTs whose path
/// ends in `/message`, `/messages` (optionally with a trailing slash) or
/// `/sse` (the Streamable HTTP message endpoint). Everything else passes.
fn is_message_endpoint(method: &Method, path: &str) -> bool {
    if method != Method::POST {
        return false;
    }
    let p = path.trim_end_matches('/');
    p.ends_with("/message") || p.ends_with("/messages") || p.ends_with("/sse")
}

/// The loud response: a JSON-RPC error envelope whose `data` carries the
/// numbers — what arrived, what was declared, what is allowed.
fn loud(
    status: StatusCode,
    message: String,
    received: Option<usize>,
    declared: Option<u64>,
    limit: usize,
) -> Response {
    (
        status,
        Json(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {
                "code": INVALID_REQUEST,
                "message": message,
                "data": {
                    "received_bytes": received,
                    "declared_content_length": declared,
                    "limit_bytes": limit,
                }
            }
        })),
    )
        .into_response()
}

/// Tower layer: the inbound leg of the fail-loud size contract.
pub async fn body_size_contract(
    State(contract): State<SizeContract>,
    req: Request,
    next: Next,
) -> Response {
    if !is_message_endpoint(req.method(), req.uri().path()) {
        return next.run(req).await;
    }

    let limit = contract.limit_for(req.uri().path()).await;
    let declared = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    let (parts, body) = req.into_parts();

    // Accumulate the body with an explicit cap: stop as soon as the running
    // total passes the limit — one byte past it is proof enough, and nothing
    // beyond that is buffered. The three outcomes are kept apart on purpose,
    // because each names a different fact: (1) over the limit, (2) the
    // transport failed before the body was whole (a truncation), (3) a body
    // of known size that is then checked against what was declared and
    // parsed. Relying on Content-Length alone would miss an over-limit body
    // sent chunked; relying on a read error alone would conflate the two.
    let mut stream = body.into_data_stream();
    let mut bytes: Vec<u8> = Vec::new();
    let received: usize = loop {
        match stream.next().await {
            Some(Ok(chunk)) => {
                let total = bytes.len() + chunk.len();
                if total > limit {
                    // The body is at least `total` bytes; it is not read further.
                    break total;
                }
                bytes.extend_from_slice(&chunk);
            }
            Some(Err(e)) => {
                let message = format!(
                    "SIZE CONTRACT: request body could not be read whole — {} bytes arrived before the transport failed (declared Content-Length: {}), read error: {}. The call was NOT executed.",
                    bytes.len(),
                    declared.map(|d| d.to_string()).unwrap_or_else(|| "none".to_string()),
                    e
                );
                warn!("❌ {message}");
                return loud(
                    StatusCode::BAD_REQUEST,
                    message,
                    Some(bytes.len()),
                    declared,
                    limit,
                );
            }
            None => break bytes.len(),
        }
    };

    if received > limit {
        let message = format!(
            "SIZE CONTRACT: request body is at least {} bytes (Content-Length declares {}), over the bridge limit of {} bytes (config: max_body_bytes). The call was NOT executed — split the content into smaller calls or raise the limit.",
            received,
            declared.map(|d| d.to_string()).unwrap_or_else(|| "none".to_string()),
            limit
        );
        warn!("❌ {message}");
        return loud(
            StatusCode::PAYLOAD_TOO_LARGE,
            message,
            Some(received),
            declared,
            limit,
        );
    }

    if let Some(d) = declared {
        if d as usize != received {
            let message = format!(
                "SIZE CONTRACT: request body length mismatch — Content-Length declares {} bytes but {} bytes arrived (truncated in transport?). The call was NOT executed.",
                d, received
            );
            warn!("❌ {message}");
            return loud(
                StatusCode::BAD_REQUEST,
                message,
                Some(received),
                Some(d),
                limit,
            );
        }
    }

    if let Err(e) = serde_json::from_slice::<McpRequest>(&bytes) {
        let message = format!(
            "SIZE CONTRACT: request body is not a valid JSON-RPC message — {} bytes received (limit {} bytes): {}. The call was NOT executed.",
            received, limit, e
        );
        warn!("❌ {message}");
        return loud(
            StatusCode::BAD_REQUEST,
            message,
            Some(received),
            declared,
            limit,
        );
    }

    debug!(
        "size contract: {} bytes received, within the limit of {} bytes",
        received, limit
    );
    let req = Request::from_parts(parts, Body::from(bytes));
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Router};
    use tower::ServiceExt;

    const LIMIT: usize = 256;

    /// A router shaped like the bridge's: a message route that echoes the
    /// body it received, plus a non-message route the contract must not touch.
    fn app() -> Router {
        Router::new()
            .route("/message", post(|body: String| async move { body }))
            .route(
                "/api/upload-openapi",
                post(|body: String| async move { body.len().to_string() }),
            )
            .layer(axum::middleware::from_fn_with_state(
                SizeContract::fixed(LIMIT),
                body_size_contract,
            ))
    }

    fn post_bytes(path: &str, bytes: Vec<u8>) -> Request {
        Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(bytes))
            .expect("request")
    }

    async fn error_text(resp: Response) -> (StatusCode, i64, serde_json::Value, String) {
        let status = resp.status();
        let envelope: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .expect("body"),
        )
        .expect("json");
        let error = &envelope["error"];
        (
            status,
            error["code"].as_i64().expect("code"),
            error["data"].clone(),
            error["message"].as_str().unwrap_or_default().to_string(),
        )
    }

    /// A valid message within the limit passes through to the handler untouched.
    #[tokio::test]
    async fn within_limit_passes_through() {
        let body = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_vec();
        let resp = app()
            .oneshot(post_bytes("/message", body.clone()))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        let echoed = axum::body::to_bytes(resp.into_body(), 1024)
            .await
            .expect("echo");
        assert_eq!(
            echoed.as_ref(),
            body.as_slice(),
            "the handler must see the exact bytes"
        );
    }

    /// The defect's shape: a body over the limit is refused with 413 and the
    /// error names both the received size and the limit.
    #[tokio::test]
    async fn over_limit_is_refused_with_size_and_limit_named() {
        let content = "x".repeat(1000);
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"t","arguments":{{"content":"{content}"}}}}}}"#
        );
        let resp = app()
            .oneshot(post_bytes("/message", body.into_bytes()))
            .await
            .expect("response");
        let (status, code, data, message) = error_text(resp).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(code, INVALID_REQUEST as i64);
        assert_eq!(data["limit_bytes"], LIMIT as u64);
        assert!(data["received_bytes"].as_u64().unwrap() > LIMIT as u64);
        assert!(
            message.contains(&format!("{} bytes", LIMIT)),
            "limit named: {message}"
        );
        assert!(
            message.contains("at least"),
            "an over-limit read is a lower bound: {message}"
        );
        assert!(
            message.contains("NOT executed"),
            "states the call did not run: {message}"
        );
        assert!(
            message.contains("max_body_bytes"),
            "names the knob: {message}"
        );
    }

    /// A body cut mid-JSON (what a transport truncation leaves behind) is
    /// refused with the size and the position at which the JSON broke.
    #[tokio::test]
    async fn unparseable_body_is_refused_with_size_and_parse_error() {
        let body = br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"t","arguments":{"content":"AAAA"#;
        let resp = app()
            .oneshot(post_bytes("/message", body.to_vec()))
            .await
            .expect("response");
        let (status, code, data, message) = error_text(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(code, INVALID_REQUEST as i64);
        assert_eq!(data["received_bytes"], body.len() as u64);
        assert!(
            message.contains(&format!("{} bytes received", body.len())),
            "{message}"
        );
        assert!(
            message.contains("EOF while parsing"),
            "the serde error is carried: {message}"
        );
        assert!(message.contains("NOT executed"), "{message}");
    }

    /// A declared length that does not match what arrived is a truncation in
    /// transport — refused with BOTH numbers named.
    #[tokio::test]
    async fn content_length_mismatch_is_refused_with_both_numbers() {
        let req = Request::post("/message")
            .header("content-type", "application/json")
            .header(CONTENT_LENGTH, "4096")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .expect("request");
        let resp = app().oneshot(req).await.expect("response");
        let (status, code, data, message) = error_text(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(code, INVALID_REQUEST as i64);
        assert_eq!(data["declared_content_length"], 4096u64);
        assert!(
            message.contains("4096")
                && message.contains(&format!("{}", data["received_bytes"].as_u64().unwrap())),
            "{message}"
        );
        assert!(message.contains("mismatch"), "{message}");
    }

    /// The contract guards only the message endpoints: a large body on the
    /// OpenAPI upload route is passed to its handler untouched.
    #[tokio::test]
    async fn non_message_routes_are_not_guarded() {
        let big = vec![b'x'; LIMIT * 4];
        let resp = app()
            .oneshot(post_bytes("/api/upload-openapi", big.clone()))
            .await
            .expect("response");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the upload route must not be size-guarded"
        );
        let echoed = axum::body::to_bytes(resp.into_body(), 1024)
            .await
            .expect("len");
        assert_eq!(echoed.as_ref(), big.len().to_string().as_bytes());
    }

    /// Every message-route spelling is guarded, including the instance- and
    /// api-scoped ones and the trailing-slash form.
    #[test]
    fn message_endpoints_are_matched_exactly() {
        for p in [
            "/message",
            "/messages",
            "/messages/",
            "/sse",
            "/fame/message",
            "/fame/messages",
            "/fame/sse",
            "/fame/ff766ee2/message",
            "/fame/ff766ee2/messages",
            "/fame/ff766ee2/sse",
        ] {
            assert!(
                is_message_endpoint(&Method::POST, p),
                "POST {p} must be guarded"
            );
        }
        for (m, p) in [
            (Method::GET, "/sse"),
            (Method::POST, "/api/upload-openapi"),
            (Method::POST, "/api/generate-config"),
            (Method::POST, "/token"),
            (Method::POST, "/api/fame/config"),
            (Method::POST, "/web/login"),
            (Method::GET, "/health"),
            (Method::POST, "/messages-endpoint"),
        ] {
            assert!(!is_message_endpoint(&m, p), "{m} {p} must NOT be guarded");
        }
    }

    /// A body exactly at the limit is accepted; one byte more is refused.
    #[tokio::test]
    async fn the_boundary_is_exact() {
        let pad = |n: usize| {
            let mut body =
                r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{"pad":""#.to_string();
            body.push_str(&"x".repeat(n));
            body.push_str(r#""}}"#);
            body.into_bytes()
        };
        let overhead = pad(0).len();
        let exact = LIMIT - overhead;

        let resp = app()
            .oneshot(post_bytes("/message", pad(exact)))
            .await
            .expect("response");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "a body exactly at the limit passes"
        );

        let resp = app()
            .oneshot(post_bytes("/message", pad(exact + 1)))
            .await
            .expect("response");
        assert_eq!(
            resp.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "one byte over is refused"
        );
    }
}
