use axum::{
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

#[derive(Serialize)]
struct ErrorEnvelope<'a> {
    error: ErrorBody<'a>,
    /// Typed result fields an error answer carries beside the envelope.
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrorBody<'a> {
    code: &'a str,
    message: String,
    request_id: uuid::Uuid,
}

impl ApiError {
    pub fn bad_request(code: &'static str, message: &str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code,
            message: message.to_owned(),
        }
    }

    pub fn conflict(message: &str) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "conflict",
            message: message.to_owned(),
        }
    }

    pub fn unprocessable(message: &str) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            code: "enforcement_failed",
            message: message.to_owned(),
        }
    }

    pub fn forbidden() -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: "forbidden",
            message: "request is not authorized".to_owned(),
        }
    }

    pub fn forbidden_with_message(message: &'static str) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: "forbidden",
            message: message.to_owned(),
        }
    }

    pub fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: "unauthorized",
            message: "a valid admin credential is required".to_owned(),
        }
    }

    pub fn not_found() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "not_found",
            message: "record was not found".to_owned(),
        }
    }

    /// The 409 `dual_control_required` answer for a direct write the store
    /// refused under the mode lock; the same body as the early gate's.
    pub fn dual_control_required() -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "dual_control_required",
            message: crate::api::commands::DUAL_CONTROL_REQUIRED.to_owned(),
        }
    }

    pub fn internal() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal_error",
            message: "request failed".to_owned(),
        }
    }
}

impl ApiError {
    /// The error envelope beside the typed result fields in `extra`, which
    /// must not have an `error` key.
    pub fn into_response_with(self, extra: serde_json::Map<String, serde_json::Value>) -> Response {
        let mut response = (
            self.status,
            Json(ErrorEnvelope {
                error: ErrorBody {
                    code: self.code,
                    message: self.message,
                    request_id: uuid::Uuid::new_v4(),
                },
                extra,
            }),
        )
            .into_response();
        // RFC 9110 requires a challenge on every 401 so clients know which
        // scheme to present. The admin API authenticates only via NIP-98, so
        // the challenge is always `Nostr`.
        if self.status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                axum::http::header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Nostr"),
            );
        }
        response
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        self.into_response_with(serde_json::Map::new())
    }
}

/// The admin envelope for a refusal in the operator origin's flat form,
/// `{"error": "<message>", "code": "<code>", ...}`: the shared command
/// handlers and the dual-control gate answer that way on both hosts. Other
/// fields stay beside the envelope; a body without a code takes the status's.
pub(crate) fn nested(
    (status, axum::Json(body)): (StatusCode, axum::Json<serde_json::Value>),
) -> Response {
    let mut extra = match body {
        serde_json::Value::Object(object) => object,
        _ => serde_json::Map::new(),
    };
    let message = match extra.remove("error") {
        Some(serde_json::Value::String(message)) => message,
        _ => "request failed".to_owned(),
    };
    let code = match extra.remove("code") {
        Some(serde_json::Value::String(code)) => code,
        _ => match status {
            StatusCode::BAD_REQUEST => "invalid_request",
            StatusCode::UNAUTHORIZED => "unauthorized",
            StatusCode::FORBIDDEN => "forbidden",
            StatusCode::NOT_FOUND => "not_found",
            StatusCode::CONFLICT => "conflict",
            _ => "internal_error",
        }
        .to_owned(),
    };
    let mut response = (
        status,
        Json(ErrorEnvelope {
            error: ErrorBody {
                code: &code,
                message,
                request_id: uuid::Uuid::new_v4(),
            },
            extra,
        }),
    )
        .into_response();
    if status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            axum::http::header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Nostr"),
        );
    }
    response
}

impl From<buzz_db::DbError> for ApiError {
    fn from(err: buzz_db::DbError) -> Self {
        tracing::error!(error = %err, "admin API database error");
        Self::internal()
    }
}
