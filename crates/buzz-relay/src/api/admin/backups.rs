//! Backup administration: list, detail and verify.
//!
//! See "Relay admin API" in `docs/backups.md`. Every route needs a signed,
//! explicitly granted Operator, and an operator who set `BUZZ_BACKUP_DIR`
//! on the relay. Backups are read from that folder; verify results come from
//! PostgreSQL, so a restore rolls them back with everything else.

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use buzz_backup::Manifest;
use buzz_db::backup::{BackupVerification, VerifyOutcome};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::auth::{authorize_read, authorize_write};
use super::error::ApiError;
use crate::access::AccessSlot;
use crate::state::AppState;

/// Backups per list page.
const PAGE: usize = 50;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VerifyBody {
    request_id: Uuid,
}

#[derive(Deserialize)]
pub(super) struct ListQuery {
    cursor: Option<String>,
}

fn error(status: StatusCode, code: &'static str, message: &str) -> ApiError {
    ApiError {
        status,
        code,
        message: message.to_owned(),
    }
}

fn invalid() -> ApiError {
    ApiError::bad_request("invalid_request", "invalid backup request")
}

fn not_found() -> ApiError {
    error(
        StatusCode::NOT_FOUND,
        "backup_not_found",
        "backup not found",
    )
}

fn storage_unavailable() -> ApiError {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "backup_storage_unavailable",
        "the backup folder is missing or unreadable",
    )
}

fn db_unavailable(error: buzz_db::DbError) -> ApiError {
    tracing::warn!(error = %error.kind(), "backup administration unavailable");
    self::error(
        StatusCode::SERVICE_UNAVAILABLE,
        "backups_unavailable",
        "backup verify state unavailable",
    )
}

/// Run a read of the backup folder off the async workers, since slow or
/// stuck network storage would otherwise hold up live traffic.
async fn on_disk<T: Send + 'static>(
    read: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|_| storage_unavailable())?
}

/// The configured backup folder, which must be a readable directory.
async fn root(state: &AppState) -> Result<PathBuf, ApiError> {
    let root = state.config.backup_dir.clone().ok_or_else(|| {
        error(
            StatusCode::CONFLICT,
            "backups_not_configured",
            "BUZZ_BACKUP_DIR is not set on this relay",
        )
    })?;
    on_disk(move || match std::fs::metadata(&root) {
        Ok(meta) if meta.is_dir() => Ok(root),
        _ => Err(storage_unavailable()),
    })
    .await
}

/// The finished backup `id` under `root`, or `None` when there is none. A
/// manifest that exists but can't be read is storage trouble, not absence.
async fn find(root: PathBuf, id: &str) -> Result<Option<Manifest>, ApiError> {
    let Ok(dir) = buzz_backup::backup_dir(&root, id) else {
        return Ok(None);
    };
    on_disk(move || match buzz_backup::read_manifest(&dir) {
        Ok(manifest) => Ok(Some(manifest)),
        Err(error) if buzz_backup::is_unreadable(&error) => Err(storage_unavailable()),
        Err(_) => Ok(None),
    })
    .await
}

fn verify_view(verification: Option<&BackupVerification>, findings: bool) -> Value {
    let Some(v) = verification else {
        let mut view = json!({ "state": "never" });
        if findings {
            view["findings"] = json!([]);
            view["truncated"] = json!(false);
        }
        return view;
    };
    let mut view = json!({
        "state": v.state,
        "requestId": v.request_id,
        "startedAt": v.started_at,
        "finishedAt": v.finished_at,
        "error": v.error,
    });
    if findings {
        view["findings"] = v.findings.clone();
        view["truncated"] = Value::from(v.truncated);
    }
    view
}

fn view(manifest: &Manifest, verification: Option<&BackupVerification>, detail: bool) -> Value {
    let mut view = json!({
        "id": manifest.id,
        "createdAt": manifest.created_at,
        "buzzVersion": manifest.buzz_version,
        "postgresVersion": manifest.postgres_version,
        "sizeBytes": manifest.size_bytes,
        "objectCount": manifest.object_count,
        "location": manifest.id,
        "verify": verify_view(verification, detail),
    });
    if detail {
        view["manifest"] = serde_json::to_value(manifest).unwrap_or(Value::Null);
    }
    view
}

async fn verification(state: &AppState, id: &str) -> Result<Option<BackupVerification>, ApiError> {
    let mut rows = state
        .db
        .backup_verifications(&[id.to_owned()])
        .await
        .map_err(db_unavailable)?;
    Ok(rows.pop())
}

/// GET /backups?cursor=
///
/// Finished backups, newest first, a page at a time; `cursor` is the last id
/// of the previous page.
pub(super) async fn list(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri)
        .await?
        .explicit_operator(&state, &slot)
        .await?;
    if query
        .cursor
        .as_deref()
        .is_some_and(|c| !buzz_backup::is_backup_id(c))
    {
        return Err(invalid());
    }
    let root = root(&state).await?;
    let cursor = query.cursor;
    let mut page: Vec<Manifest> = on_disk(move || {
        let all = buzz_backup::list(&root).map_err(|_| storage_unavailable())?;
        Ok(all
            .into_iter()
            .filter(|m| cursor.as_deref().is_none_or(|c| m.id.as_str() < c))
            .take(PAGE + 1)
            .collect())
    })
    .await?;
    let more = page.len() > PAGE;
    page.truncate(PAGE);
    let ids: Vec<String> = page.iter().map(|m| m.id.clone()).collect();
    let verifications = state
        .db
        .backup_verifications(&ids)
        .await
        .map_err(db_unavailable)?;
    let backups: Vec<Value> = page
        .iter()
        .map(|m| view(m, verifications.iter().find(|v| v.backup_id == m.id), false))
        .collect();
    let mut body = json!({ "backups": backups });
    if more {
        body["cursor"] = Value::from(ids.last().cloned());
    }
    Ok(Json(body))
}

/// GET /backups/{id}
///
/// One backup, with its manifest and its latest verify's findings.
pub(super) async fn detail(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri)
        .await?
        .explicit_operator(&state, &slot)
        .await?;
    if !buzz_backup::is_backup_id(&id) {
        return Err(not_found());
    }
    let manifest = find(root(&state).await?, &id)
        .await?
        .ok_or_else(not_found)?;
    let verification = verification(&state, &id).await?;
    Ok(Json(view(&manifest, verification.as_ref(), true)))
}

/// POST /backups/{id}/verify
///
/// Queue a verify of one backup. A repeated `requestId` replays its first
/// answer, refusals included.
pub(super) async fn verify(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Result<Response, ApiError> {
    let operator = authorize_write(&state, &slot, &headers, &method, &uri, Some(&body_bytes))
        .await?
        .explicit_operator(&state, &slot)
        .await?;
    let request_id = serde_json::from_slice::<VerifyBody>(&body_bytes)
        .ok()
        .map(|body| body.request_id)
        .filter(|request_id| !request_id.is_nil())
        .ok_or_else(invalid)?;
    let root = root(&state).await?;
    // Only an exact id is ever recorded, which bounds what a caller can store.
    if !buzz_backup::is_backup_id(&id) {
        return Err(not_found());
    }
    let manifest = find(root, &id).await?;
    let answer = state
        .db
        .request_backup_verify(request_id, &operator.pubkey, &id, manifest.is_some())
        .await
        .map_err(db_unavailable)?;
    let refusal = match answer.outcome {
        VerifyOutcome::Started => None,
        VerifyOutcome::NotFound => Some(not_found()),
        VerifyOutcome::Running => Some(error(
            StatusCode::CONFLICT,
            "backup_verify_running",
            "a verify of this backup is already running",
        )),
        VerifyOutcome::Reused => Some(error(
            StatusCode::CONFLICT,
            "request_id_reused",
            "requestId belongs to another operator, action or backup",
        )),
    };
    if let Some(refusal) = refusal {
        return Ok(refusal.into_response());
    }
    let verification = verification(&state, &id).await?;
    let backup = manifest.map(|m| view(&m, verification.as_ref(), false));
    Ok((
        StatusCode::OK,
        Json(json!({
            "id": id,
            "requestId": request_id,
            "outcome": "started",
            "replayed": answer.replayed,
            "backup": backup,
        })),
    )
        .into_response())
}

#[cfg(test)]
#[path = "backups_tests.rs"]
mod postgres_tests;
