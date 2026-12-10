//! Keep custody HTTP metadata separate from response bodies and transport errors.
use super::{invalid_response, RemoteSigner, SignerError, MAX_RESPONSE};
use crate::{
    lookup_failure::{LookupFailure, Step},
    relay_client::bounded_body,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub(super) enum CallError {
    InvalidUrl,
    Request(&'static str),
    Status(u16),
    Decode {
        category: &'static str,
        status: u16,
        content_type: Option<String>,
    },
}

impl CallError {
    pub(super) fn lookup(self, request: Step, decode: Step) -> LookupFailure {
        match self {
            Self::InvalidUrl => request.failed("invalid_url"),
            Self::Request(category) => request.failed(category),
            Self::Status(status) => request.failed("http_status").with_status(status),
            Self::Decode {
                category,
                status,
                content_type,
            } => LookupFailure {
                content_type,
                ..decode.failed(category).with_status(status)
            },
        }
    }

    pub(super) fn sign_message(self) -> SignerError {
        match self {
            Self::Status(status) => {
                let message = format!("custody service sign-message returned {status}");
                match status {
                    400 | 401 | 403 | 404 | 413 | 422 => SignerError::Unconfigured(message),
                    _ => SignerError::Unavailable(message),
                }
            }
            Self::InvalidUrl | Self::Decode { .. } => invalid_response(),
            Self::Request(_) => SignerError::Unavailable("custody service request failed".into()),
        }
    }
}

impl RemoteSigner {
    pub(super) async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        body: Value,
    ) -> Result<T, CallError> {
        let url = self.base.join(method).map_err(|_| CallError::InvalidUrl)?;
        let response = self
            .client
            .post(url)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                CallError::Request(if e.is_timeout() {
                    "timeout"
                } else {
                    "transport"
                })
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(CallError::Status(status.as_u16()));
        }
        let header = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .cloned();
        let decode = |category| CallError::Decode {
            category,
            status: status.as_u16(),
            // Retain the common UTF-8 charset. Opaque parameters such as multipart
            // boundaries do not belong in logs.
            content_type: header
                .as_ref()
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.parse::<mime::Mime>().ok())
                .map(|mime| {
                    if mime.get_param(mime::CHARSET) == Some(mime::UTF_8) {
                        format!("{}; charset=utf-8", mime.essence_str())
                    } else {
                        mime.essence_str().to_owned()
                    }
                }),
        };
        let body = bounded_body(response, MAX_RESPONSE + 1)
            .await
            .map_err(|_| decode("body_read"))?;
        if body.len() > MAX_RESPONSE {
            return Err(decode("body_too_large"));
        }
        serde_json::from_str(&body).map_err(|e| {
            decode(if e.is_data() {
                "invalid_response"
            } else {
                "invalid_json"
            })
        })
    }
}
