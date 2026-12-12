//! Data backfill administration through the relay admin API
//! (`docs/data-backfills.md`).
use std::path::PathBuf;

use anyhow::{ensure, Context, Result};
use buzz_db::backfill::BackfillId;
use clap::{Args as ClapArgs, Subcommand};
use nostr::Keys;
use serde_json::Value;
use uuid::Uuid;

use crate::nip_fi_policy::{endpoint, read_bounded, signed_exchange};

const PATH: &str = "/api/admin/v1/backfills";
/// Response cap. The list has one row per backfill ID that ever shipped, so
/// it stays far below this.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Explicit admin destination and operator signing key.
#[derive(Debug, ClapArgs)]
pub struct Args {
    /// The relay's admin origin: `BUZZ_ADMIN_HOST`, with its scheme.
    #[arg(long)]
    origin: String,
    #[arg(long)]
    key_file: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print every backfill.
    List,
    /// Print one backfill.
    Show {
        /// Stable ID.
        id: String,
    },
    /// Capture the bound and begin execution.
    Start(Control),
    /// Stop execution, keeping progress.
    Pause(Control),
    /// Continue a paused backfill.
    Resume(Control),
    /// Leave `blocked` or `failed` with fresh attempt accounting.
    Retry(Control),
    /// Run read-only validation and record its outcome.
    Validate(Control),
}

#[derive(Debug, ClapArgs)]
struct Control {
    /// Stable ID.
    id: String,
    /// Request ID. Reuse the printed one to recover a lost response; a new
    /// one is generated when omitted.
    #[arg(long)]
    request_id: Option<Uuid>,
}

/// Run one signed call and print the relay's JSON answer. See [`exit_code`].
pub async fn run(args: Args) -> Result<i32> {
    let (id, action, control) = match &args.command {
        Command::List => (None, None, None),
        Command::Show { id } => (Some(id), None, None),
        Command::Start(c) => (Some(&c.id), Some("start"), Some(c)),
        Command::Pause(c) => (Some(&c.id), Some("pause"), Some(c)),
        Command::Resume(c) => (Some(&c.id), Some("resume"), Some(c)),
        Command::Retry(c) => (Some(&c.id), Some("retry"), Some(c)),
        Command::Validate(c) => (Some(&c.id), Some("validate"), Some(c)),
    };
    let url = url_for(&args.origin, id.map(String::as_str), action)?;
    let request_id = control.map(|c| c.request_id.unwrap_or_else(Uuid::new_v4));
    let body = match request_id {
        Some(request_id) => {
            ensure!(!request_id.is_nil(), "request-id must not be nil");
            // Printed before sending, so a lost response can be recovered.
            eprintln!("request_id: {request_id}");
            Some(serde_json::to_vec(
                &serde_json::json!({ "requestId": request_id }),
            )?)
        }
        None => None,
    };
    let secret = read_bounded(&args.key_file, 1024)?;
    let keys = std::str::from_utf8(&secret)
        .ok()
        .and_then(|s| Keys::parse(s.trim()).ok())
        .context("invalid operator key file")?;
    let correlation = match request_id {
        Some(id) => format!("--request-id {id}"),
        None => "read (reads are safe to retry)".to_owned(),
    };
    let (status, bytes) =
        signed_exchange(&keys, url, body, &correlation, MAX_RESPONSE_BYTES).await?;
    let value: Value = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "unconfirmed: invalid JSON response (HTTP {})",
            status.as_u16()
        )
    })?;
    let code = conclude(status, &value, request_id)?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(code)
}

/// The route for a list (no `id`), a read (no `action`) or a control. Each
/// part is one encoded path segment, so an ID can't change the route.
fn url_for(origin: &str, id: Option<&str>, action: Option<&str>) -> Result<url::Url> {
    if let Some(id) = id {
        // A dot segment would collapse into another route.
        ensure!(BackfillId::new(id).is_ok(), "invalid backfill id: {id:?}");
    }
    let mut url = endpoint(origin, PATH)?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("invalid admin origin"))?
        .extend(id)
        .extend(action);
    Ok(url)
}

/// The exit code for a relay answer, or an error when the answer is not one
/// this command can report.
fn conclude(status: reqwest::StatusCode, value: &Value, request_id: Option<Uuid>) -> Result<i32> {
    if let Some(request_id) = request_id {
        // A control answer always carries its typed outcome; anything else
        // leaves the result unknown.
        let typed = value["requestId"].as_str() == Some(request_id.to_string().as_str())
            && value["outcome"].is_string();
        if !typed {
            anyhow::bail!(
                "unconfirmed: HTTP {} ({}); retry with --request-id {request_id}",
                status.as_u16(),
                known_code(value)
            );
        }
        if value["outcome"].as_str() == Some("reused") {
            eprintln!(
                "request_id {request_id} belongs to another actor, action or backfill; use a new --request-id"
            );
        }
    } else if !status.is_success() && error_code(value) != Some("backfill_not_found") {
        anyhow::bail!(
            "admin API returned HTTP {} ({})",
            status.as_u16(),
            known_code(value)
        );
    }
    Ok(exit_code(value))
}

/// 0 when a read found its rows, or a control applied, converged or
/// validated cleanly; 1 for a missing backfill and every other typed outcome.
fn exit_code(value: &Value) -> i32 {
    match (value["outcome"].as_str(), error_code(value)) {
        (None, None) | (Some("applied" | "unchanged" | "success"), _) => 0,
        _ => 1,
    }
}

/// The admin error envelope's `error.code`.
fn error_code(value: &Value) -> Option<&str> {
    value["error"]["code"].as_str()
}

/// A machine-readable error code from the relay, without echoing other text.
fn known_code(value: &Value) -> &'static str {
    match error_code(value) {
        Some("invalid_request") => "invalid_request",
        Some("backfill_not_found") => "backfill_not_found",
        Some("backfill_conflict") => "backfill_conflict",
        Some("request_id_reused") => "request_id_reused",
        Some("backfills_unavailable") => "backfills_unavailable",
        Some("unauthorized") => "unauthorized",
        Some("forbidden") => "forbidden",
        Some(_) => "unrecognized error code",
        None => "no error code",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_command_names_its_admin_route() {
        let origin = "https://admin.example";
        for (id, action, url) in [
            (None, None, "https://admin.example/api/admin/v1/backfills"),
            (
                Some("example.backfill"),
                None,
                "https://admin.example/api/admin/v1/backfills/example.backfill",
            ),
            (
                Some("example.backfill"),
                Some("pause"),
                "https://admin.example/api/admin/v1/backfills/example.backfill/pause",
            ),
        ] {
            assert_eq!(url_for(origin, id, action).unwrap().as_str(), url);
        }
        for id in [".", "..", "../operators", "Example"] {
            assert!(url_for(origin, Some(id), None).is_err(), "{id}");
        }
    }

    #[test]
    fn only_known_codes_are_echoed() {
        assert_eq!(
            known_code(&serde_json::json!({ "error": { "code": "request_id_reused" } })),
            "request_id_reused"
        );
        assert_eq!(
            known_code(&serde_json::json!({ "error": { "code": "<script>" } })),
            "unrecognized error code"
        );
    }

    #[test]
    fn only_clean_outcomes_exit_zero() {
        for (outcome, code) in [
            ("applied", 0),
            ("unchanged", 0),
            ("success", 0),
            ("conflict", 1),
            ("missing", 1),
            ("failed", 1),
            ("failure", 1),
            ("current_state", 1),
            ("reused", 1),
        ] {
            assert_eq!(exit_code(&serde_json::json!({ "outcome": outcome })), code);
        }
        assert_eq!(exit_code(&serde_json::json!({ "backfills": [] })), 0);
    }

    #[test]
    fn a_missing_backfill_read_exits_one_and_other_read_errors_fail() {
        use reqwest::StatusCode;
        let not_found = serde_json::json!({ "error": { "code": "backfill_not_found" } });
        assert_eq!(
            conclude(StatusCode::NOT_FOUND, &not_found, None).unwrap(),
            1
        );
        let unavailable = serde_json::json!({ "error": { "code": "backfills_unavailable" } });
        assert!(conclude(StatusCode::SERVICE_UNAVAILABLE, &unavailable, None).is_err());
        let list = serde_json::json!({ "backfills": [] });
        assert_eq!(conclude(StatusCode::OK, &list, None).unwrap(), 0);
    }

    #[test]
    fn a_control_answer_must_be_typed_for_its_request() {
        use reqwest::StatusCode;
        let id = Uuid::new_v4();
        let reused = serde_json::json!({
            "requestId": id,
            "outcome": "reused",
            "error": { "code": "request_id_reused" },
        });
        assert_eq!(
            conclude(StatusCode::CONFLICT, &reused, Some(id)).unwrap(),
            1
        );
        let other = serde_json::json!({ "requestId": Uuid::new_v4(), "outcome": "applied" });
        assert!(conclude(StatusCode::OK, &other, Some(id)).is_err());
        let untyped = serde_json::json!({ "error": { "code": "backfills_unavailable" } });
        assert!(conclude(StatusCode::SERVICE_UNAVAILABLE, &untyped, Some(id)).is_err());
    }

    #[tokio::test]
    async fn a_nil_request_id_is_refused_before_sending() {
        let error = run(Args {
            origin: "http://127.0.0.1:1".into(),
            key_file: PathBuf::from("/nonexistent/operator.key"),
            command: Command::Pause(Control {
                id: "example.backfill".into(),
                request_id: Some(Uuid::nil()),
            }),
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("nil"), "{error}");
    }
}
