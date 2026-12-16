//! Classifying OpenSearch responses and transport errors into
//! [`SearchError`]s that carry only fixed descriptions: never upstream text,
//! a URL or a host name.

use std::time::Duration;

use opensearch::http::response::Response;
use serde_json::Value;

use crate::SearchError;

/// Whether an HTTP status means OpenSearch refused the request itself: a
/// malformed or too large request. Auth failures, a missing index (404),
/// throttling (429) and server errors are the cluster's state, not the
/// request's.
pub(super) fn rejects(status: u64) -> bool {
    matches!(status, 400 | 413)
}

/// Map recognized OpenSearch `error.type` values to fixed static strings so
/// arbitrary upstream text — even short identifier-shaped strings — can never
/// pass through into `SearchError` or logs.
pub(super) fn classify_opensearch_error_type(raw: &str) -> &'static str {
    match raw {
        "index_not_found_exception" => "index_not_found_exception",
        "resource_already_exists_exception" => "resource_already_exists_exception",
        "search_phase_execution_exception" => "search_phase_execution_exception",
        "query_shard_exception" => "query_shard_exception",
        "parsing_exception" => "parsing_exception",
        "illegal_argument_exception" => "illegal_argument_exception",
        "mapper_parsing_exception" => "mapper_parsing_exception",
        "strict_dynamic_mapping_exception" => "strict_dynamic_mapping_exception",
        "document_parsing_exception" => "document_parsing_exception",
        "version_conflict_engine_exception" => "version_conflict_engine_exception",
        "too_many_clauses" => "too_many_clauses",
        "es_rejected_execution_exception" => "es_rejected_execution_exception",
        "circuit_breaking_exception" => "circuit_breaking_exception",
        "cluster_block_exception" => "cluster_block_exception",
        "unavailable_shards_exception" => "unavailable_shards_exception",
        "no_shard_available_action_exception" => "no_shard_available_action_exception",
        "timeout_exception" => "timeout_exception",
        "security_exception" => "security_exception",
        "authorization_exception" => "authorization_exception",
        "authentication_exception" => "authentication_exception",
        "status_exception" => "status_exception",
        "content_too_long_exception" => "content_too_long_exception",
        _ => "unknown",
    }
}

/// Extract a recognized OpenSearch `error.type` (or first `root_cause` type)
/// as a fixed static string. Unrecognized values map to `"unknown"` so no
/// upstream-supplied text can pass through into `SearchError` or logs.
fn extract_error_type(body: &Value) -> Option<&'static str> {
    let top = body["error"]["type"].as_str();
    let root = body["error"]["root_cause"][0]["type"].as_str();
    if let Some(raw) = top {
        let classified = classify_opensearch_error_type(raw);
        if classified != "unknown" {
            return Some(classified);
        }
    }
    if let Some(raw) = root {
        let classified = classify_opensearch_error_type(raw);
        if classified != "unknown" {
            return Some(classified);
        }
    }
    if top.is_some() || root.is_some() {
        Some("unknown")
    } else {
        None
    }
}

const ERROR_BODY_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_ERROR_BODY_BYTES: u64 = 16 * 1024;

/// The longest action a refusal may name, and the most actions it may list:
/// OpenSearch action names such as `indices:data/write/bulk[s]` are far
/// shorter, and a refusal lists one or two.
const MAX_DENIED_ACTION_LEN: usize = 96;
const MAX_DENIED_ACTIONS: usize = 4;

/// The action an OpenSearch refusal names, such as
/// `indices:admin/aliases/get` from fine-grained access control or
/// `es:ESHttpGet` from an IAM policy, so a log names the permission to
/// grant. Only a whole action name made of the characters action names use
/// passes; the rest of the reason, such as the user it names, never does.
fn extract_denied_action(body: &Value) -> Option<String> {
    let error = &body["error"];
    let action = match error["type"].as_str().map(classify_opensearch_error_type) {
        Some("security_exception" | "authorization_exception") => error["reason"]
            .as_str()
            .and_then(|reason| reason.strip_prefix("no permissions for ["))
            .and_then(|rest| rest.split_once("] and ").map(|(actions, _)| actions)),
        Some(_) => None,
        // An IAM policy refusal has no `error` object: only `Message`.
        None => body["Message"]
            .as_str()
            .and_then(|message| message.split_once("not authorized to perform: "))
            .and_then(|(_, rest)| rest.split_whitespace().next()),
    }?;
    let valid = |action: &str| {
        !action.is_empty()
            && action.len() <= MAX_DENIED_ACTION_LEN
            && action
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_:/*[]-.".contains(&b))
    };
    let actions: Vec<&str> = action.split(", ").collect();
    (actions.len() <= MAX_DENIED_ACTIONS && actions.iter().all(|a| valid(a)))
        .then(|| actions.join(","))
}

/// The safe parts of a non-2xx response body: its OpenSearch error type and
/// the action a refusal names. A stalled or oversized error body gives
/// neither, without blocking the caller.
async fn read_error_detail(response: Response) -> (Option<&'static str>, Option<String>) {
    let Some(body) = read_error_body(response).await else {
        return (None, None);
    };
    (extract_error_type(&body), extract_denied_action(&body))
}

async fn read_error_body(response: Response) -> Option<Value> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_ERROR_BODY_BYTES)
    {
        return None;
    }
    if let Some(content_type) = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
    {
        if !content_type.to_ascii_lowercase().contains("json") {
            return None;
        }
    }
    let bytes = tokio::time::timeout(ERROR_BODY_TIMEOUT, response.bytes())
        .await
        .ok()?
        .ok()?;
    if bytes.len() as u64 > MAX_ERROR_BODY_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// The response body, or an error naming the operation `op` (a fixed name
/// such as `alias_get`), the status, the safe OpenSearch error type and the
/// action a refusal names.
pub(super) async fn checked(op: &'static str, response: Response) -> Result<Value, SearchError> {
    let status = response.status_code();
    if !status.is_success() {
        let code = status.as_u16();
        let (error_type, denied) = read_error_detail(response).await;
        let mut description = format!("{op}: HTTP {code}");
        if let Some(kind) = error_type {
            description.push_str(&format!(": {kind}"));
        }
        if let Some(action) = denied {
            description.push_str(&format!(": denied {action}"));
        }
        return Err(if rejects(u64::from(code)) {
            SearchError::Rejected(description)
        } else {
            SearchError::Engine(description)
        });
    }
    response.json().await.map_err(transport_error)
}

pub(super) fn transport_error(error: opensearch::Error) -> SearchError {
    if error.is_timeout() {
        return SearchError::Timeout("request timed out");
    }
    if error.is_json() {
        return SearchError::Engine("invalid JSON response".into());
    }
    if let Some(status) = error.status_code() {
        return SearchError::Engine(format!("HTTP {}", status.as_u16()));
    }
    match classify_transport_error(&error) {
        TransportCategory::Timeout => SearchError::Timeout("request timed out"),
        TransportCategory::Engine(category) => SearchError::Engine(category.into()),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TransportCategory {
    Timeout,
    Engine(&'static str),
}

/// Classify a transport error by walking its `std::error::Error::source()`
/// chain and inspecting typed `std::io::Error` causes rather than matching
/// against the outer `reqwest::Error` display text (which includes the URL
/// and hostname).
fn classify_transport_error(error: &opensearch::Error) -> TransportCategory {
    use std::error::Error as _;

    // `opensearch::Error::Kind::Lib` has no `source()` and carries fixed
    // library messages such as AWS SigV4 signing errors.
    let Some(first_source) = error.source() else {
        let msg = error.to_string();
        if msg.starts_with("AWSV4 Signing Failed")
            || msg.contains("credentials_provider")
            || msg.starts_with("SdkConfig ")
        {
            return TransportCategory::Engine("signing failed");
        }
        return TransportCategory::Engine("request failed");
    };

    // Walk the source chain. Skip text inspection on `first_source` itself
    // (which is typically `reqwest::Error` and embeds the request URL/host)
    // unless it downcasts directly to `std::io::Error`.
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(first_source);
    let mut depth = 0usize;
    let mut fallback_category: Option<&'static str> = None;
    while let Some(cause) = current {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            match io_err.kind() {
                std::io::ErrorKind::TimedOut => return TransportCategory::Timeout,
                std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::AddrNotAvailable
                | std::io::ErrorKind::NetworkUnreachable
                | std::io::ErrorKind::HostUnreachable
                | std::io::ErrorKind::BrokenPipe => {
                    return TransportCategory::Engine("connect failed");
                }
                _ => {
                    if let Some(cat) = classify_cause_message(&io_err.to_string()) {
                        return TransportCategory::Engine(cat);
                    }
                }
            }
        } else if depth > 0 {
            if let Some(cat) = classify_cause_message(&cause.to_string()) {
                // Keep walking in case a deeper typed `std::io::Error` is
                // more specific (e.g., DNS vs connect).
                fallback_category.get_or_insert(cat);
            }
        }
        current = cause.source();
        depth += 1;
    }

    TransportCategory::Engine(fallback_category.unwrap_or("request failed"))
}

/// Map an inner (non-URL-bearing) cause display string to a fixed static
/// category.
fn classify_cause_message(message: &str) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("dns")
        || lower.contains("failed to lookup")
        || lower.contains("nodename")
        || lower.contains("name or service not known")
    {
        Some("dns lookup failed")
    } else if lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("certificate")
        || lower.contains("handshake")
        || lower.contains("rustls")
    {
        Some("tls error")
    } else if lower.contains("tcp connect")
        || lower.contains("connect error")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("channel closed")
    {
        Some("connect failed")
    } else if lower.contains("error reading a body")
        || lower.contains("error decoding")
        || lower.contains("unexpected eof")
        || lower.contains("incomplete message")
    {
        Some("response decode failed")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::{OpenSearchConfig, SearchIndex};
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_error_type_maps_only_recognized_types_to_static_strings() {
        assert_eq!(
            extract_error_type(&json!({ "error": { "type": "too_many_clauses" } })),
            Some("too_many_clauses")
        );
        assert_eq!(
            extract_error_type(&json!({
                "error": { "root_cause": [{ "type": "index_not_found_exception" }] }
            })),
            Some("index_not_found_exception")
        );
        // Short, identifier-shaped upstream sentinels must never pass through.
        assert_eq!(
            extract_error_type(&json!({ "error": { "type": "tenant_secret_token_42" } })),
            Some("unknown")
        );
        assert_eq!(
            extract_error_type(&json!({ "error": { "type": "bad query: secret text" } })),
            Some("unknown")
        );
        assert_eq!(extract_error_type(&json!({})), None);
    }

    #[test]
    fn extract_denied_action_passes_only_whole_action_names() {
        let fgac =
            |kind: &str, reason: &str| json!({ "error": { "type": kind, "reason": reason } });
        let user = "and User [name=arn:aws:iam::123456789012:role/relay, backend_roles=[]]";
        let cases = [
            (
                fgac("security_exception", &format!("no permissions for [indices:admin/aliases/get] {user}")),
                Some("indices:admin/aliases/get"),
            ),
            (
                fgac(
                    "security_exception",
                    &format!("no permissions for [indices:data/write/bulk[s], indices:data/write/index] {user}"),
                ),
                Some("indices:data/write/bulk[s],indices:data/write/index"),
            ),
            (
                json!({ "Message": "User: arn:aws:sts::123456789012:assumed-role/relay/x is not authorized to perform: es:ESHttpGet because no identity-based policy allows it" }),
                Some("es:ESHttpGet"),
            ),
            // Text that is not an action name never passes.
            (fgac("security_exception", &format!("no permissions for [secret query text] {user}")), None),
            (fgac("security_exception", "no permissions for [indices:admin/aliases/get]"), None),
            // Only a refusal's reason is read.
            (fgac("illegal_argument_exception", &format!("no permissions for [a:b] {user}")), None),
            (json!({}), None),
        ];
        for (body, expected) in cases {
            assert_eq!(extract_denied_action(&body).as_deref(), expected, "{body}");
        }
    }

    #[tokio::test]
    async fn refused_call_names_the_operation_and_denied_action() {
        let app = axum::Router::new().fallback(|| async {
            (
                axum::http::StatusCode::FORBIDDEN,
                axum::Json(json!({
                    "error": {
                        "type": "security_exception",
                        "reason": "no permissions for [indices:admin/aliases/get] and User [name=arn:aws:iam::123456789012:role/relay]"
                    },
                    "status": 403
                })),
            )
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let config = OpenSearchConfig::parse_parts(Some(format!("http://{addr}")), None, None)
            .expect("config")
            .expect("configured");
        let index = SearchIndex::new(&config).expect("index");

        let err = index.preflight().await.expect_err("403");
        server.abort();
        assert_eq!(
            crate::indexer::IndexerError::from(err).to_string(),
            "search index: opensearch: alias_get: HTTP 403: security_exception: denied indices:admin/aliases/get"
        );
    }

    #[tokio::test]
    async fn closed_loopback_port_classifies_as_connect_failed() {
        // Bind an ephemeral loopback port and immediately drop the listener so
        // TCP connect is refused.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);

        let config = OpenSearchConfig::parse_parts(Some(format!("http://{addr}")), None, None)
            .expect("config")
            .expect("configured");
        let index = SearchIndex::new(&config).expect("index");
        let err = index.preflight().await.expect_err("connection refused");
        assert_eq!(err.kind(), "opensearch: connect failed", "{err:?}");
    }

    #[tokio::test]
    async fn stalled_error_body_falls_back_to_status_without_timing_out_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n",
                )
                .await;
            // Hold the connection open so the body stalls.
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let config = OpenSearchConfig::parse_parts(Some(format!("http://{addr}")), None, None)
            .expect("config")
            .expect("configured");
        let index = SearchIndex::new(&config).expect("index");

        let started = std::time::Instant::now();
        let err = index.preflight().await.expect_err("503");
        server.abort();
        assert_eq!(err.kind(), "opensearch: alias_get: HTTP 503");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stalled error body should not block until request timeout (took {:?})",
            started.elapsed()
        );
    }
}
