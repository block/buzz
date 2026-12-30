//! Validates CEL expressions when a management request writes them, so a typo
//! fails the request instead of every delivery.
use crate::filter::{check_expression, CompileError, Returns};
use crate::http::{error, error_with_details};
use crate::store::IntegrationExpressions;
use axum::{http::StatusCode, response::Response};

/// Compile the expressions before opening a store transaction.
pub(super) async fn refuse_expressions(expressions: &IntegrationExpressions) -> Option<Response> {
    let expressions = expressions
        .fields()
        .into_iter()
        .filter_map(|(field, source)| {
            let returns = match field {
                "message_data_expr" => Returns::Any,
                "mentions_expr" => Returns::StringList,
                "thread_key_expr" => Returns::OptionalString,
                _ => Returns::String,
            };
            Some((field, source?.to_owned(), returns))
        })
        .collect();
    refuse(expressions).await
}

/// Check each expression off the async runtime: the parser runs on a scoped
/// thread with a large stack. `Some` is the response refusing the request.
async fn refuse(expressions: Vec<(&'static str, String, Returns)>) -> Option<Response> {
    if expressions.is_empty() {
        return None;
    }
    let checked = tokio::task::spawn_blocking(move || {
        expressions
            .into_iter()
            .find_map(|(field, source, returns)| {
                check_expression(&source, returns).err().map(|e| (field, e))
            })
    })
    .await;
    match checked {
        Ok(None) => None,
        Ok(Some((_, CompileError::Unavailable(_)))) | Err(_) => Some(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
        )),
        Ok(Some((field, e))) => Some(invalid_expression(field, &e.to_string())),
    }
}

pub(super) fn invalid_expression(field: &str, message: &str) -> Response {
    error_with_details(
        StatusCode::BAD_REQUEST,
        "invalid_expression",
        serde_json::json!({ "field": field, "message": message }),
    )
}
