//! Data backfill administration through the operator API
//! (`docs/data-backfills.md`).
use std::path::PathBuf;

use anyhow::{ensure, Context, Result};
use clap::{Args as ClapArgs, Subcommand};
use nostr::Keys;
use serde_json::Value;
use uuid::Uuid;

use crate::nip_fi_policy::{endpoint, read_bounded, signed_exchange};

const PATH: &str = "/operator/backfills";
/// Response cap. The list has one row per backfill ID that ever shipped, so
/// it stays far below this.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Explicit operator destination and signing key.
#[derive(Debug, ClapArgs)]
pub struct Args {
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
    let mut url = endpoint(&args.origin, PATH)?;
    let (action, control) = match &args.command {
        Command::List => (None, None),
        Command::Show { id } => {
            url.query_pairs_mut().append_pair("id", id);
            (None, None)
        }
        Command::Start(c) => (Some("start"), Some(c)),
        Command::Pause(c) => (Some("pause"), Some(c)),
        Command::Resume(c) => (Some("resume"), Some(c)),
        Command::Retry(c) => (Some("retry"), Some(c)),
        Command::Validate(c) => (Some("validate"), Some(c)),
    };
    let request_id = control.map(|c| c.request_id.unwrap_or_else(Uuid::new_v4));
    let body = match (action, control, request_id) {
        (Some(action), Some(control), Some(request_id)) => {
            ensure!(!request_id.is_nil(), "request-id must not be nil");
            // Printed before sending, so a lost response can be recovered.
            eprintln!("request_id: {request_id}");
            Some(serde_json::to_vec(&serde_json::json!({
                "id": control.id,
                "action": action,
                "request_id": request_id,
            }))?)
        }
        _ => None,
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

/// The exit code for a relay answer, or an error when the answer is not one
/// this command can report.
fn conclude(status: reqwest::StatusCode, value: &Value, request_id: Option<Uuid>) -> Result<i32> {
    if let Some(request_id) = request_id {
        // A control answer always carries its typed outcome; anything else
        // leaves the result unknown.
        let typed = value["request_id"].as_str() == Some(request_id.to_string().as_str())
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
    } else if !status.is_success() && value["code"].as_str() != Some("backfill_not_found") {
        anyhow::bail!(
            "operator API returned HTTP {} ({})",
            status.as_u16(),
            known_code(value)
        );
    }
    Ok(exit_code(value))
}

/// 0 when a read found its rows, or a control applied, converged or
/// validated cleanly; 1 for a missing backfill and every other typed outcome.
fn exit_code(value: &Value) -> i32 {
    match (value["outcome"].as_str(), value["code"].as_str()) {
        (None, None) | (Some("applied" | "unchanged" | "success"), _) => 0,
        _ => 1,
    }
}

/// A machine-readable error code from the relay, without echoing other text.
fn known_code(value: &Value) -> &'static str {
    match value["code"].as_str() {
        Some("invalid_request") => "invalid_request",
        Some("backfill_not_found") => "backfill_not_found",
        Some("backfill_conflict") => "backfill_conflict",
        Some("request_id_reused") => "request_id_reused",
        Some("backfills_unavailable") => "backfills_unavailable",
        Some(_) => "unrecognized error code",
        None => "no error code",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_codes_are_echoed() {
        assert_eq!(
            known_code(&serde_json::json!({ "code": "request_id_reused" })),
            "request_id_reused"
        );
        assert_eq!(
            known_code(&serde_json::json!({ "code": "<script>" })),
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
        let not_found =
            serde_json::json!({ "code": "backfill_not_found", "error": "backfill not found" });
        assert_eq!(
            conclude(StatusCode::NOT_FOUND, &not_found, None).unwrap(),
            1
        );
        let unavailable = serde_json::json!({ "code": "backfills_unavailable" });
        assert!(conclude(StatusCode::SERVICE_UNAVAILABLE, &unavailable, None).is_err());
        let list = serde_json::json!({ "backfills": [] });
        assert_eq!(conclude(StatusCode::OK, &list, None).unwrap(), 0);
    }

    #[test]
    fn a_control_answer_must_be_typed_for_its_request() {
        use reqwest::StatusCode;
        let id = Uuid::new_v4();
        let reused = serde_json::json!({ "request_id": id, "outcome": "reused", "code": "request_id_reused" });
        assert_eq!(
            conclude(StatusCode::CONFLICT, &reused, Some(id)).unwrap(),
            1
        );
        let other = serde_json::json!({ "request_id": Uuid::new_v4(), "outcome": "applied" });
        assert!(conclude(StatusCode::OK, &other, Some(id)).is_err());
        let untyped = serde_json::json!({ "code": "backfills_unavailable" });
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
