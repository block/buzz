//! Bounded synchronous OTLP/HTTP JSON log export. No caller auth or signer data.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::json;

use crate::schema::Record;

const MAX_ACK_BYTES: usize = 16 * 1024;

#[derive(Clone)]
pub(crate) struct Sink {
    client: reqwest::Client,
    endpoint: url::Url,
}
#[derive(Debug, thiserror::Error)]
#[error("collector did not acknowledge the batch")]
pub(crate) struct SinkError;

impl Sink {
    pub(crate) fn new(endpoint: url::Url) -> Result<Self, SinkError> {
        let client = buzz_core::http::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|_| SinkError)?;
        Ok(Self { client, endpoint })
    }
    pub(crate) async fn forward(&self, records: &[Record]) -> Result<(), SinkError> {
        let timestamp = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| SinkError)?
                .as_nanos(),
        )
        .map_err(|_| SinkError)?
        .to_string();
        let logs = records
            .iter()
            .map(|record| {
                let text = serde_json::to_string(record).map_err(|_| SinkError)?;
                let mut log = json!({
                    "timeUnixNano": timestamp, "observedTimeUnixNano": timestamp,
                    "severityNumber": 9, "severityText": "INFO", "body": {"stringValue": text}
                });
                if let Some((trace, span)) = record.trace_context() {
                    log["traceId"] = trace.into();
                    log["spanId"] = span.into();
                }
                Ok(log)
            })
            .collect::<Result<Vec<_>, SinkError>>()?;
        let body = serde_json::to_vec(&json!({"resourceLogs": [{
            "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "buzz-metrics-ingest"}}]},
            "scopeLogs": [{"scope": {"name": "buzz.client.metrics", "version": "1"}, "logRecords": logs}]
        }]})).map_err(|_| SinkError)?;
        if body.len() > 1024 * 1024 {
            return Err(SinkError);
        }
        let mut response = self
            .client
            .post(self.endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| SinkError)?;
        if !response.status().is_success()
            || response
                .content_length()
                .is_some_and(|size| size > MAX_ACK_BYTES as u64)
        {
            return Err(SinkError);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| SinkError)? {
            if chunk.len() > MAX_ACK_BYTES.saturating_sub(bytes.len()) {
                return Err(SinkError);
            }
            bytes.extend_from_slice(&chunk);
        }
        // Empty successful acknowledgements are used by OTLP collectors/proxies.
        // Nonempty content must still be JSON, never a successful HTML login page.
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let ack: Acknowledgement = serde_json::from_slice(&bytes).map_err(|_| SinkError)?;
        if let Some(partial) = ack.partial_success {
            let _discarded_warning = partial.error_message;
            if partial.rejected_log_records != 0 {
                return Err(SinkError);
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Acknowledgement {
    #[serde(default, alias = "partial_success")]
    partial_success: Option<PartialSuccess>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartialSuccess {
    #[serde(default, alias = "rejected_log_records", deserialize_with = "decimal")]
    rejected_log_records: u64,
    #[serde(default, alias = "error_message")]
    error_message: Option<String>,
}
fn decimal<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Number {
        String(String),
        Number(u64),
    }
    match Number::deserialize(deserializer)? {
        Number::Number(n) => Ok(n),
        Number::String(s) => s.parse().map_err(serde::de::Error::custom),
    }
}
