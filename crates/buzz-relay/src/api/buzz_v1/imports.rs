//! Source-agnostic historical channel import session endpoints under `/buzz/v1/imports`.
//!
//! All endpoints require NIP-98 / NIP-FI authentication through [`super::auth::authorize`]
//! and return `404` when `BUZZ_CHANNEL_IMPORT_ENABLED` is false. Every job
//! lookup and mutation is channel-scoped (`Scope::Channel`) for M3 sharding.

use std::collections::HashSet;
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{OriginalUri, Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use buzz_audit::{AuditAction, NewAuditEntry};
use buzz_auth::DenialClass;
use buzz_core::kind::KIND_STREAM_MESSAGE;
use buzz_core::CommunityId;
use buzz_db::channel_import::{
    BatchCommitOutcome, BatchPreflightOutcome, ChannelImportAuth, ChannelImportSession,
    ImportCommitHook, ImportSessionStatus, StartImportSessionParams,
};
use buzz_db::{DbError, Scope};
use buzz_import::{
    compute_batch_digest, validate_batch_request, validate_start_request, CommitImportBatchRequest,
    CommitImportBatchResponse, ImportMessage, ImportSessionListResponse, ImportSessionResponse,
    StartImportSessionRequest, MAX_BATCH_BYTES, MAX_BATCH_MESSAGES,
};
use chrono::Utc;
use serde::Serialize;
use serde_json::json;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::auth::{self, Error, Principal};
use crate::api::admin::auth::{lookup_admin_principal, AdminRole, AdminSource};
use crate::api::media_access::MediaReadMode;
use crate::channel_import::{
    compute_in_batch_parent_ids, current_unix_secs, extract_batch_attachment_hashes,
    prepare_import_batch, SigningPolicy,
};
use crate::handlers::auth::BanSource;
use crate::handlers::ingest::{BanRefusal, IngestError};
use crate::state::AppState;

/// Maximum distinct local media attachment references permitted per import batch
/// (matching `handlers/media_access.rs`).
const MAX_BATCH_MEDIA_REFERENCES: usize = 512;

/// Relay-wide per-pod concurrency bound for batch commits so back-to-back
/// imports across many channels cannot saturate the Aurora writer.
static IMPORT_BATCH_PERMITS: Semaphore = Semaphore::const_new(2);

/// Retry-After seconds returned with `429 Too Many Requests` when all per-pod
/// import batch permits are currently occupied.
const BATCH_BUSY_RETRY_AFTER_SECS: &str = "2";

/// Retry-After seconds returned with `429 Too Many Requests` when the search
/// outbox has reached the backfill queue ceiling so imports never queue an
/// archive ahead of fresh posts while the indexer is paused or catching up.
const SEARCH_OUTBOX_BUSY_RETRY_AFTER_SECS: &str = "5";

/// Retry-After seconds returned with `425 Too Early` when a floor check fails
/// because the session warm-up barrier has not yet elapsed.
const FLOOR_WARMUP_RETRY_AFTER_SECS: &str = "5";

/// Boxed HTTP error response keeping `Result<_, RespErr>` small for clippy.
pub(super) struct RespErr(Box<Response>);

impl RespErr {
    fn from_response(resp: Response) -> Self {
        Self(Box::new(resp))
    }
}

impl From<Error> for RespErr {
    fn from(err: Error) -> Self {
        Self(Box::new(err.into_response()))
    }
}

impl IntoResponse for RespErr {
    fn into_response(self) -> Response {
        *self.0
    }
}

fn no_store_json<T: Serialize>(status: StatusCode, payload: &T) -> Response {
    let mut response = (status, Json(payload)).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response
}

fn require_import_enabled(state: &AppState) -> Result<(), Error> {
    if !state.config.channel_import.enabled {
        return Err(Error::new(StatusCode::NOT_FOUND, "not_found"));
    }
    Ok(())
}

fn map_write_restriction_error(err: IngestError, has_token_owner: bool) -> Error {
    match err {
        IngestError::Ban { refusal, .. } if has_token_owner => {
            crate::handlers::ingest::reject_with_transport("http", "auth");
            let class = match refusal {
                BanRefusal::Banned(_) => DenialClass::AuthorizationDenied,
                BanRefusal::Unavailable => DenialClass::AuthorizationUnavailable,
            };
            match refusal {
                BanRefusal::Banned(BanSource::Owner) => {
                    crate::nip_fi_http::owner_refused(class, "owner_banned");
                }
                BanRefusal::Unavailable => {
                    crate::nip_fi_http::owner_refused(class, "owner_ban_unavailable");
                }
                BanRefusal::Banned(BanSource::Own) => {}
            }
            Error::Admission(Box::new(crate::nip_fi_core::http_denial(class)))
        }
        IngestError::Ban {
            refusal: BanRefusal::Unavailable,
            ..
        }
        | IngestError::Internal(_)
        | IngestError::Migration(_) => Error::unavailable(),
        _ => Error::new(StatusCode::FORBIDDEN, "forbidden"),
    }
}

fn map_db_error(err: DbError, has_token_owner: bool) -> RespErr {
    let resp = match err {
        DbError::ChannelImportDisconnected => Error::Admission(Box::new(
            crate::nip_fi_core::http_denial(DenialClass::AuthorizationDenied),
        ))
        .into_response(),
        DbError::ChannelImportRestricted { banned, own_banned } if banned && has_token_owner => {
            crate::handlers::ingest::reject_with_transport("http", "auth");
            if !own_banned {
                crate::nip_fi_http::owner_refused(DenialClass::AuthorizationDenied, "owner_banned");
            }
            Error::Admission(Box::new(crate::nip_fi_core::http_denial(
                DenialClass::AuthorizationDenied,
            )))
            .into_response()
        }
        DbError::ChannelImportRestricted { .. } => {
            Error::new(StatusCode::FORBIDDEN, "forbidden").into_response()
        }
        DbError::NotFound(_) | DbError::ChannelNotFound(_) => {
            Error::new(StatusCode::NOT_FOUND, "not_found").into_response()
        }
        DbError::AccessDenied(_) => Error::new(StatusCode::FORBIDDEN, "forbidden").into_response(),
        DbError::Conflict(_) | DbError::ChannelImportConflict(_) => {
            Error::new(StatusCode::CONFLICT, "conflict").into_response()
        }
        DbError::InvalidData(_) => {
            Error::new(StatusCode::BAD_REQUEST, "invalid_request").into_response()
        }
        DbError::InvalidTimestamp(_) => {
            Error::new(StatusCode::BAD_REQUEST, "invalid_timestamp").into_response()
        }
        DbError::CreatedAtFloorRejected => {
            let mut resp = no_store_json(
                StatusCode::TOO_EARLY,
                &json!({ "error": { "code": "warming_up" } }),
            );
            resp.headers_mut().insert(
                header::RETRY_AFTER,
                header::HeaderValue::from_static(FLOOR_WARMUP_RETRY_AFTER_SECS),
            );
            resp
        }
        _ => Error::unavailable().into_response(),
    };
    RespErr::from_response(resp)
}

fn session_to_response(session: ChannelImportSession) -> ImportSessionResponse {
    let now = Utc::now();
    let retry_after_secs = if session.warm_until > now {
        (session.warm_until - now).num_seconds().max(0) as u64 + 1
    } else {
        0
    };
    ImportSessionResponse {
        id: session.id,
        channel_id: session.channel_id,
        source_namespace: session.source_namespace,
        source_channel_id: session.source_channel_id,
        source_channel_name: session.source_channel_name,
        status: session.status.as_str().to_string(),
        require_private_target: session.require_private_target,
        warm_until: session.warm_until.timestamp(),
        retry_after_secs,
        session_expires_at: session.session_expires_at.map(|t| t.timestamp()),
        last_batch_seq: session.last_batch_seq,
        last_batch_digest: session.last_batch_digest.as_deref().map(hex::encode),
        total_messages: session.total_messages,
        imported_messages: session.imported_messages,
        imported_threads: session.imported_threads,
        max_batch_messages: MAX_BATCH_MESSAGES,
        max_batch_bytes: MAX_BATCH_BYTES,
        created_at: session.created_at.timestamp(),
        updated_at: session.updated_at.timestamp(),
        completed_at: session.completed_at.map(|t| t.timestamp()),
    }
}

fn admin_source_label(source: &AdminSource) -> &'static str {
    match source {
        AdminSource::Config => "config",
        AdminSource::OwnerFallback => "owner_fallback",
        AdminSource::Db => "db",
    }
}

/// Resolve whether the authenticated principal holds the relay's Operator role
/// (`RELAY_OPERATOR_PUBKEYS`, owner fallback, or `relay_operators` DB table).
async fn resolve_operator_source(
    state: &AppState,
    actor_bytes: [u8; 32],
) -> Result<Option<AdminSource>, Error> {
    let principal = lookup_admin_principal(state, actor_bytes)
        .await
        .map_err(|_| Error::unavailable())?;
    Ok(principal.and_then(|p| (p.role == AdminRole::Operator).then_some(p.source)))
}

async fn build_import_auth<'a>(
    state: &AppState,
    principal: &'a Principal,
    actor_bytes: &'a [u8; 32],
) -> Result<(ChannelImportAuth<'a>, Option<AdminSource>), Error> {
    let fallback_owner = principal.token_owner.as_ref().map(|t| t.key.to_bytes());
    let nip_fi = match principal.deferred_nip_fi.as_ref() {
        Some(nf) => Some(
            nf.admission_context(fallback_owner)
                .map_err(|_| Error::unavailable())?,
        ),
        None => None,
    };
    let operator_source = resolve_operator_source(state, *actor_bytes).await?;
    let nip_fi_modes = crate::handlers::scheduled_send::deferred_disconnect_modes(state);
    Ok((
        ChannelImportAuth {
            requester_pubkey: actor_bytes,
            allow_operator_override: operator_source.is_some(),
            nip_fi,
            nip_fi_modes,
        },
        operator_source,
    ))
}

/// Build a transaction-scoped commit hook that appends a tamper-evident audit
/// log entry atomically inside the channel-import DB transaction whenever a
/// relay Operator exercises operator privileges.
///
/// Always persists directly to `audit_log` via `AuditService::log_in_transaction`
/// (even when the background async audit worker is disabled) so operator
/// overrides can never commit without a durable audit record. If audit
/// persistence fails, the import transaction rolls back.
fn build_operator_import_audit_hook(
    community_id: CommunityId,
    actor_bytes: [u8; 32],
    operator_source: Option<&AdminSource>,
    operation: &'static str,
    channel_id: Uuid,
    detail_extra: serde_json::Value,
) -> Option<ImportCommitHook<'static>> {
    let source = operator_source?;
    let source_label = admin_source_label(source);
    Some(Box::new(move |tx, job_id| {
        Box::pin(async move {
            let detail = json!({
                "operation": operation,
                "operator_source": source_label,
                "channel_id": channel_id.to_string(),
                "job_id": job_id.to_string(),
                "extra": detail_extra,
            });
            buzz_audit::AuditService::log_in_transaction(
                tx,
                NewAuditEntry {
                    community_id,
                    action: AuditAction::ChannelImport,
                    actor_pubkey: Some(actor_bytes.to_vec()),
                    object_id: Some(job_id.to_string()),
                    detail,
                },
            )
            .await
            .map(|_| ())
            .map_err(|err| match err {
                buzz_audit::AuditError::Database(e) | buzz_audit::AuditError::Admission(e) => e,
                other => {
                    DbError::InvalidData(format!("operator import audit append failed: {other}"))
                }
            })
        })
    }))
}

/// Authorize every local Blossom media attachment referenced by `messages`
/// against the authenticated importer (`actor_bytes`) — independently of the
/// relay signing key and any `trusted_actor_pubkey` — matching
/// `handlers/media_access.rs`.
async fn authorize_batch_media(
    state: &AppState,
    principal: &Principal,
    actor_bytes: &[u8; 32],
    media_base_url: &str,
    messages: &[ImportMessage],
) -> Result<HashSet<String>, RespErr> {
    let has_token_owner = principal.token_owner.is_some();
    let hashes = extract_batch_attachment_hashes(messages, media_base_url)
        .map_err(|err| map_db_error(err, has_token_owner))?;
    if hashes.is_empty() {
        return Ok(HashSet::new());
    }
    let mode = state.config.media_read_mode;
    if hashes.len() > MAX_BATCH_MEDIA_REFERENCES {
        metrics::counter!(
            "buzz_media_publication_access_total",
            "mode" => mode.label(),
            "reason" => "limit"
        )
        .increment(1);
        if mode == MediaReadMode::Enforce {
            return Err(Error::new(StatusCode::BAD_REQUEST, "invalid_attachment").into());
        }
        return Ok(hashes.into_iter().collect());
    }
    if mode == MediaReadMode::Off {
        return Ok(hashes.into_iter().collect());
    }

    let community = principal.tenant.community();
    let mut authorized = HashSet::with_capacity(hashes.len());
    for hash in hashes {
        let checked: Result<(), (&'static str, Error)> = async {
            let meta = state
                .media_storage
                .get_sidecar(&principal.tenant, &hash)
                .await
                .map_err(|error| {
                    if matches!(error, buzz_media::MediaError::NotFound) {
                        (
                            "missing_sidecar",
                            Error::new(StatusCode::FORBIDDEN, "attachment_not_accessible"),
                        )
                    } else {
                        ("lookup_error", Error::unavailable())
                    }
                })?;
            let access = state
                .db
                .media_access(
                    Scope::Community(community),
                    &hash,
                    &meta.ext,
                    media_base_url,
                    actor_bytes,
                    true,
                    crate::handlers::req::event_visible_to_reader,
                )
                .await
                .map_err(|error| {
                    (
                        if matches!(error, DbError::MediaAuthorizationCapacity) {
                            "capacity"
                        } else {
                            "lookup_error"
                        },
                        Error::unavailable(),
                    )
                })?;
            if matches!(
                access,
                buzz_db::media::MediaAccess::Allowed | buzz_db::media::MediaAccess::UploaderPreview
            ) {
                Ok(())
            } else {
                Err((
                    "denied",
                    Error::new(StatusCode::FORBIDDEN, "attachment_not_accessible"),
                ))
            }
        }
        .await;

        let reason = checked
            .as_ref()
            .err()
            .map_or("allow", |(reason, _)| *reason);
        metrics::counter!(
            "buzz_media_publication_access_total",
            "mode" => mode.label(),
            "reason" => reason
        )
        .increment(1);
        match checked {
            Ok(()) => {
                authorized.insert(hash);
            }
            Err((_, error)) => {
                if mode == MediaReadMode::Enforce {
                    return Err(error.into());
                }
                authorized.insert(hash);
            }
        }
    }
    Ok(authorized)
}

fn warming_up_response(warm_until: chrono::DateTime<Utc>, retry_after_secs: u64) -> Response {
    let mut resp = no_store_json(
        StatusCode::TOO_EARLY,
        &json!({
            "error": {
                "code": "warming_up",
                "warm_until": warm_until.timestamp(),
                "retry_after_secs": retry_after_secs,
            }
        }),
    );
    if let Ok(val) = header::HeaderValue::from_str(&retry_after_secs.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    resp
}

/// Effective search indexer worker count for the backfill queue bound,
/// applying the live `buzz.relay.search.indexer-workers` cap under the startup
/// `BUZZ_SEARCH_INDEXER_WORKERS` ceiling (matching `buzz_search::Indexer`).
fn effective_search_indexer_workers(startup_workers: usize, flag_limit: i64) -> usize {
    let ceiling = startup_workers.max(1);
    if flag_limit <= 0 {
        return ceiling;
    }
    usize::try_from(flag_limit).map_or(ceiling, |limit| limit.min(ceiling))
}

/// Read the live effective search indexer worker count from `state`, falling
/// back to the conservative one-worker bound while the flag provider has not
/// initialized.
fn live_search_indexer_workers(state: &AppState) -> usize {
    let settings = state.feature_flags.settings();
    if !settings.provider_initialized() {
        return 1;
    }
    let context = crate::settings::flags::EvaluationContext::for_process();
    let limit = settings.get(&crate::settings::SEARCH_INDEXER_WORKER_LIMIT, &context);
    effective_search_indexer_workers(state.config.search_indexer_workers, limit)
}

fn search_outbox_busy_response() -> Response {
    let mut resp = no_store_json(
        StatusCode::TOO_MANY_REQUESTS,
        &json!({ "error": { "code": "search_outbox_busy" } }),
    );
    resp.headers_mut().insert(
        header::RETRY_AFTER,
        header::HeaderValue::from_static(SEARCH_OUTBOX_BUSY_RETRY_AFTER_SECS),
    );
    resp
}

fn sequence_conflict_response(expected_seq: i64) -> Response {
    no_store_json(
        StatusCode::CONFLICT,
        &json!({
            "error": {
                "code": "sequence_conflict",
                "expected_seq": expected_seq,
            }
        }),
    )
}

/// `POST /buzz/v1/imports/jobs`
///
/// Start a new historical import session or resume an existing open session for
/// an active permanent `stream` channel. Returns `202 Accepted` immediately
/// with the replica warm-up deadline (`warm_until` / `retry_after_secs`).
pub(super) async fn start_or_resume_job(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Result<Response, RespErr> {
    require_import_enabled(&state)?;
    if body.len() > buzz_import::wire::MAX_START_REQUEST_BYTES {
        return Err(Error::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large").into());
    }
    let principal = auth::authorize(&state, &slot, &headers, &uri, "POST", Some(&body)).await?;
    let has_token_owner = principal.token_owner.is_some();
    crate::handlers::ingest::enforce_write_restriction(
        &state,
        &principal.tenant,
        KIND_STREAM_MESSAGE,
        &principal.actor,
    )
    .await
    .map_err(|err| map_write_restriction_error(err, has_token_owner))?;

    let req: StartImportSessionRequest =
        serde_json::from_slice(&body).map_err(|_| Error::invalid())?;
    validate_start_request(&req).map_err(|_| Error::invalid())?;

    let community = principal.tenant.community();
    let actor_bytes = principal.actor.to_bytes();
    let (import_auth, operator_source) =
        build_import_auth(&state, &principal, &actor_bytes).await?;

    let audit_hook = build_operator_import_audit_hook(
        community,
        actor_bytes,
        operator_source.as_ref(),
        if req.resume_job_id.is_some() {
            "resume_session"
        } else {
            "start_session"
        },
        req.channel_id,
        json!({
            "source_namespace": req.source_namespace,
            "require_private_target": req.require_private_target,
            "total_messages": req.total_messages,
        }),
    );

    let session = state
        .db
        .start_or_resume_channel_import_session_with_hook(
            Scope::Channel(community, req.channel_id),
            &import_auth,
            StartImportSessionParams {
                channel_id: req.channel_id,
                resume_job_id: req.resume_job_id,
                source_namespace: req.source_namespace,
                source_channel_id: req.source_channel_id,
                source_channel_name: req.source_channel_name,
                total_messages: req.total_messages,
                require_private_target: req.require_private_target,
            },
            audit_hook,
        )
        .await
        .map_err(|err| map_db_error(err, has_token_owner))?;

    let response_payload = session_to_response(session);
    let mut response = no_store_json(StatusCode::ACCEPTED, &response_payload);
    if response_payload.retry_after_secs > 0 {
        if let Ok(val) =
            header::HeaderValue::from_str(&response_payload.retry_after_secs.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, val);
        }
    }
    Ok(response)
}

/// `GET /buzz/v1/imports/channels/{channel_id}/jobs`
///
/// List recent channel import sessions for one channel visible to the
/// authenticated principal (or relay operator).
pub(super) async fn list_jobs(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path(channel_id): Path<Uuid>,
) -> Result<Response, Error> {
    require_import_enabled(&state)?;
    let principal = auth::authorize(&state, &slot, &headers, &uri, "GET", None).await?;
    let community = principal.tenant.community();
    let actor_bytes = principal.actor.to_bytes();
    let is_operator = resolve_operator_source(&state, actor_bytes)
        .await?
        .is_some();

    let sessions = state
        .db
        .list_channel_import_sessions_for_reader(
            Scope::Channel(community, channel_id),
            &actor_bytes,
            is_operator,
        )
        .await
        .map_err(|_| Error::unavailable())?
        .into_iter()
        .map(session_to_response)
        .collect();

    Ok(no_store_json(
        StatusCode::OK,
        &ImportSessionListResponse { sessions },
    ))
}

/// `GET /buzz/v1/imports/channels/{channel_id}/jobs/{id}`
///
/// Fetch live progress and cursor state for one import session visible to the
/// authenticated principal or relay operator (`404` if missing or unreadable).
pub(super) async fn get_job(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path((channel_id, job_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, Error> {
    require_import_enabled(&state)?;
    let principal = auth::authorize(&state, &slot, &headers, &uri, "GET", None).await?;
    let community = principal.tenant.community();
    let actor_bytes = principal.actor.to_bytes();
    let is_operator = resolve_operator_source(&state, actor_bytes)
        .await?
        .is_some();

    let session = state
        .db
        .get_channel_import_session_for_reader(
            Scope::Channel(community, channel_id),
            job_id,
            &actor_bytes,
            is_operator,
        )
        .await
        .map_err(|_| Error::unavailable())?
        .ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "not_found"))?;

    Ok(no_store_json(StatusCode::OK, &session_to_response(session)))
}

/// `POST /buzz/v1/imports/channels/{channel_id}/jobs/{id}/batches`
///
/// Commit one sequential, bounded batch of canonical `ImportMessage` items
/// atomically into Postgres, bypassing live WebSocket fan-out and push wakes.
pub(super) async fn commit_batch(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path((channel_id, job_id)): Path<(Uuid, Uuid)>,
    body: Bytes,
) -> Result<Response, RespErr> {
    require_import_enabled(&state)?;
    if body.len() > MAX_BATCH_BYTES {
        return Err(Error::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large").into());
    }
    let principal = auth::authorize(&state, &slot, &headers, &uri, "POST", Some(&body)).await?;
    let has_token_owner = principal.token_owner.is_some();
    crate::handlers::ingest::enforce_write_restriction(
        &state,
        &principal.tenant,
        KIND_STREAM_MESSAGE,
        &principal.actor,
    )
    .await
    .map_err(|err| map_write_restriction_error(err, has_token_owner))?;

    let req: CommitImportBatchRequest =
        serde_json::from_slice(&body).map_err(|_| Error::invalid())?;
    validate_batch_request(&req).map_err(|_| Error::invalid())?;
    let digest = compute_batch_digest(&req).map_err(|_| Error::invalid())?;

    let community = principal.tenant.community();
    let scope = Scope::Channel(community, channel_id);
    let actor_bytes = principal.actor.to_bytes();
    let (import_auth, operator_source) =
        build_import_auth(&state, &principal, &actor_bytes).await?;

    // Reject non-operator trusted_actor_pubkey early before any media or DB work.
    let trusted_actor_count = req
        .messages
        .iter()
        .filter(|m| m.author.trusted_actor_pubkey.is_some())
        .count();
    if trusted_actor_count > 0 && !import_auth.allow_operator_override {
        return Err(Error::new(StatusCode::FORBIDDEN, "forbidden").into());
    }

    // Acquire one per-pod batch permit so concurrent imports cannot saturate
    // the writer pool; clients already honor 429 + Retry-After.
    let Ok(_batch_permit) = IMPORT_BATCH_PERMITS.try_acquire() else {
        let mut resp = no_store_json(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({ "error": { "code": "import_busy" } }),
        );
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            header::HeaderValue::from_static(BATCH_BUSY_RETRY_AFTER_SECS),
        );
        return Ok(resp);
    };

    let parent_ids: Vec<String> = req
        .messages
        .iter()
        .filter_map(|m| m.parent_source_message_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let media_base_url = crate::api::media::media_base_url_for_tenant(
        &state.config.relay_url,
        principal.tenant.host(),
    );

    let mut authorized_media_hashes: Option<HashSet<String>> = None;

    // Up to 2 attempts: attempt 2 only runs if a live parent delete raced
    // between preflight and the locked commit transaction (`ParentStale`).
    for attempt in 0..2 {
        // Step 1: Run read-only authorization + session + duplicate-ack +
        // parent preflight BEFORE any media I/O or Schnorr signing.
        let (session, parent_map) = match state
            .db
            .preflight_channel_import_batch(
                scope.clone(),
                job_id,
                &import_auth,
                req.seq,
                digest,
                &parent_ids,
            )
            .await
            .map_err(|err| map_db_error(err, has_token_owner))?
        {
            BatchPreflightOutcome::Ready {
                session,
                parent_map,
            } => (session, parent_map),
            BatchPreflightOutcome::DuplicateAck { session } => {
                return Ok(no_store_json(
                    StatusCode::OK,
                    &CommitImportBatchResponse {
                        session: session_to_response(session),
                        newly_inserted: 0,
                        duplicate: true,
                    },
                ));
            }
            BatchPreflightOutcome::WarmingUp {
                warm_until,
                retry_after_secs,
            } => return Ok(warming_up_response(warm_until, retry_after_secs)),
            BatchPreflightOutcome::SessionExpired => {
                return Err(Error::new(StatusCode::GONE, "session_expired").into());
            }
            BatchPreflightOutcome::SequenceConflict { expected_seq } => {
                return Ok(sequence_conflict_response(expected_seq));
            }
            BatchPreflightOutcome::SessionClosed { .. } => {
                return Err(Error::new(StatusCode::CONFLICT, "session_closed").into());
            }
        };

        // Step 1.5: Apply the search indexer's live backfill queue bound before
        // admitting more work (after duplicate-ack preflight so idempotent
        // retries still succeed), returning 429 + Retry-After when the outbox
        // is already at or above the bound (e.g. while the indexer is paused or
        // its live worker cap is lowered). Note: this is a preflight threshold
        // rather than a queue reservation, so batches already admitted
        // concurrently across pods can briefly overshoot the bound.
        let effective_workers = live_search_indexer_workers(&state);
        let search_bound = buzz_db::search_backfill::effective_backfill_bound(
            state.config.search_indexer_batch_size,
            effective_workers,
            None,
        );
        if !state
            .db
            .search_outbox_has_backfill_headroom(search_bound)
            .await
            .map_err(|err| map_db_error(err, has_token_owner))?
        {
            return Ok(search_outbox_busy_response());
        }

        // Step 2: Authorize referenced local Blossom media once (only after
        // session/role/duplicate-ack checks have passed).
        if authorized_media_hashes.is_none() {
            let hashes = authorize_batch_media(
                &state,
                &principal,
                &actor_bytes,
                &media_base_url,
                &req.messages,
            )
            .await?;
            authorized_media_hashes = Some(hashes);
        }

        let policy = SigningPolicy {
            allow_trusted_actor_attribution: import_auth.allow_operator_override,
            media_base_url: media_base_url.clone(),
            enforce_media_authorization: state.config.media_read_mode == MediaReadMode::Enforce,
            authorized_media_hashes: authorized_media_hashes.clone().unwrap_or_default(),
            now_secs: current_unix_secs(),
        };

        // Step 3: Load previously imported source_message_ids for this
        // channel+source so re-importing a reply whose parent was deleted never
        // republishes deleted text (or duplicates a live reply) under a new
        // top-level event ID, then detect any soft-deleted deterministic
        // in-batch parents (roots AND nested replies) in a fixed-point loop.
        let batch_source_ids: Vec<String> = req
            .messages
            .iter()
            .filter(|m| m.parent_source_message_id.is_some())
            .map(|m| m.source_message_id.clone())
            .collect();
        let prior_source_ids = state
            .db
            .lookup_prior_source_message_ids(
                scope.clone(),
                &session.source_namespace,
                &session.source_channel_id,
                &batch_source_ids,
            )
            .await
            .map_err(|err| map_db_error(err, has_token_owner))?;

        let mut checked_parent_ids: HashSet<[u8; 32]> = HashSet::new();
        let mut tombstoned_ids: HashSet<[u8; 32]> = HashSet::new();
        loop {
            let candidate_ids = compute_in_batch_parent_ids(
                &state.relay_keypair,
                &session,
                &req.messages,
                &parent_map,
                &tombstoned_ids,
                &prior_source_ids,
                &policy,
            )
            .map_err(|err| map_db_error(err, has_token_owner))?;
            let unchecked: Vec<[u8; 32]> = candidate_ids
                .into_iter()
                .filter(|id| checked_parent_ids.insert(*id))
                .collect();
            if unchecked.is_empty() {
                break;
            }
            let found = state
                .db
                .lookup_tombstoned_event_ids(scope.clone(), &unchecked)
                .await
                .map_err(|err| map_db_error(err, has_token_owner))?;
            if found.is_empty() {
                break;
            }
            tombstoned_ids.extend(found);
        }

        // Step 4: Perform all Schnorr signing on a blocking thread OUTSIDE any
        // DB transaction or lock hold.
        let relay_keys = state.relay_keypair.clone();
        let messages_for_sign = req.messages.clone();
        let session_for_sign = session.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            prepare_import_batch(
                &relay_keys,
                &session_for_sign,
                &messages_for_sign,
                &parent_map,
                &tombstoned_ids,
                &prior_source_ids,
                &policy,
            )
        })
        .await
        .map_err(|_| RespErr::from(Error::unavailable()))?
        .map_err(|err| map_db_error(err, has_token_owner))?;

        let batch_item_count = prepared.items.len();
        let skipped_item_count = prepared.skipped_source_message_ids.len();
        let audit_hook = build_operator_import_audit_hook(
            community,
            actor_bytes,
            operator_source.as_ref(),
            "commit_batch",
            channel_id,
            json!({
                "seq": req.seq,
                "batch_messages": batch_item_count,
                "skipped_messages": skipped_item_count,
                "trusted_actor_count": trusted_actor_count,
            }),
        );

        // Step 5: Commit pre-signed batch with set-based UNNEST writes (and
        // transactional operator audit append if applicable).
        let outcome = state
            .db
            .commit_channel_import_batch_with_hook(
                scope.clone(),
                job_id,
                &import_auth,
                req.seq,
                digest,
                prepared,
                audit_hook,
            )
            .await
            .map_err(|err| map_db_error(err, has_token_owner))?;

        match outcome {
            BatchCommitOutcome::Committed {
                session,
                newly_inserted,
            } => {
                return Ok(no_store_json(
                    StatusCode::OK,
                    &CommitImportBatchResponse {
                        session: session_to_response(session),
                        newly_inserted,
                        duplicate: false,
                    },
                ));
            }
            BatchCommitOutcome::DuplicateAck { session } => {
                return Ok(no_store_json(
                    StatusCode::OK,
                    &CommitImportBatchResponse {
                        session: session_to_response(session),
                        newly_inserted: 0,
                        duplicate: true,
                    },
                ));
            }
            BatchCommitOutcome::WarmingUp {
                warm_until,
                retry_after_secs,
            } => return Ok(warming_up_response(warm_until, retry_after_secs)),
            BatchCommitOutcome::SessionExpired => {
                return Err(Error::new(StatusCode::GONE, "session_expired").into());
            }
            BatchCommitOutcome::SequenceConflict { expected_seq } => {
                return Ok(sequence_conflict_response(expected_seq));
            }
            BatchCommitOutcome::SessionClosed { .. } => {
                return Err(Error::new(StatusCode::CONFLICT, "session_closed").into());
            }
            BatchCommitOutcome::ParentStale if attempt == 0 => continue,
            BatchCommitOutcome::ParentStale => {
                return Err(Error::new(StatusCode::CONFLICT, "parent_stale").into());
            }
        }
    }

    Err(Error::unavailable().into())
}

/// `POST /buzz/v1/imports/channels/{channel_id}/jobs/{id}/complete`
pub(super) async fn complete_job(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path((channel_id, job_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, RespErr> {
    finish_job_with_status(
        state,
        slot,
        headers,
        uri,
        channel_id,
        job_id,
        ImportSessionStatus::Completed,
    )
    .await
}

/// `POST /buzz/v1/imports/channels/{channel_id}/jobs/{id}/abort`
pub(super) async fn abort_job(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path((channel_id, job_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, RespErr> {
    finish_job_with_status(
        state,
        slot,
        headers,
        uri,
        channel_id,
        job_id,
        ImportSessionStatus::Aborted,
    )
    .await
}

async fn finish_job_with_status(
    state: Arc<AppState>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    uri: axum::http::Uri,
    channel_id: Uuid,
    job_id: Uuid,
    target_status: ImportSessionStatus,
) -> Result<Response, RespErr> {
    require_import_enabled(&state)?;
    let principal = auth::authorize(&state, &slot, &headers, &uri, "POST", None).await?;
    let has_token_owner = principal.token_owner.is_some();
    crate::handlers::ingest::enforce_write_restriction(
        &state,
        &principal.tenant,
        KIND_STREAM_MESSAGE,
        &principal.actor,
    )
    .await
    .map_err(|err| map_write_restriction_error(err, has_token_owner))?;

    let community = principal.tenant.community();
    let actor_bytes = principal.actor.to_bytes();
    let (import_auth, operator_source) =
        build_import_auth(&state, &principal, &actor_bytes).await?;

    let audit_hook = build_operator_import_audit_hook(
        community,
        actor_bytes,
        operator_source.as_ref(),
        match target_status {
            ImportSessionStatus::Completed => "complete_session",
            _ => "abort_session",
        },
        channel_id,
        json!({
            "target_status": target_status.as_str(),
        }),
    );

    let session = state
        .db
        .finish_channel_import_session_with_hook(
            Scope::Channel(community, channel_id),
            job_id,
            &import_auth,
            target_status,
            audit_hook,
        )
        .await
        .map_err(|err| map_db_error(err, has_token_owner))?;

    Ok(no_store_json(StatusCode::OK, &session_to_response(session)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_restriction_error_maps_denials_to_403_and_outage_to_503() {
        let timeout_resp =
            map_write_restriction_error(IngestError::AuthFailed("timed out".into()), false)
                .into_response();
        assert_eq!(timeout_resp.status(), StatusCode::FORBIDDEN);

        let own_ban_resp = map_write_restriction_error(
            IngestError::ban(
                BanRefusal::Banned(BanSource::Own),
                IngestError::AuthFailed("banned".into()),
            ),
            false,
        )
        .into_response();
        assert_eq!(own_ban_resp.status(), StatusCode::FORBIDDEN);

        let agent_owner_ban_resp = map_write_restriction_error(
            IngestError::ban(
                BanRefusal::Banned(BanSource::Owner),
                IngestError::AuthFailed("owner banned".into()),
            ),
            true,
        )
        .into_response();
        assert_eq!(agent_owner_ban_resp.status(), StatusCode::FORBIDDEN);

        let outage_resp = map_write_restriction_error(
            IngestError::ban(
                BanRefusal::Unavailable,
                IngestError::Internal("db down".into()),
            ),
            false,
        )
        .into_response();
        assert_eq!(outage_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn db_error_mapping_preserves_http_contract() {
        assert_eq!(
            map_db_error(DbError::ChannelImportDisconnected, false)
                .into_response()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            map_db_error(
                DbError::ChannelImportRestricted {
                    banned: true,
                    own_banned: false,
                },
                true,
            )
            .into_response()
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            map_db_error(DbError::AccessDenied("nope".into()), false)
                .into_response()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            map_db_error(DbError::ChannelNotFound(Uuid::new_v4()), false)
                .into_response()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            map_db_error(DbError::ChannelImportConflict("dup".into()), false)
                .into_response()
                .status(),
            StatusCode::CONFLICT
        );
        let floor = map_db_error(DbError::CreatedAtFloorRejected, false).into_response();
        assert_eq!(floor.status(), StatusCode::TOO_EARLY);
        assert!(floor.headers().contains_key(header::RETRY_AFTER));

        let ts = map_db_error(DbError::InvalidTimestamp(1_700_000_000), false).into_response();
        assert_eq!(ts.status(), StatusCode::BAD_REQUEST);

        let busy = search_outbox_busy_response();
        assert_eq!(busy.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            busy.headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some(SEARCH_OUTBOX_BUSY_RETRY_AFTER_SECS)
        );
    }

    #[test]
    fn search_indexer_worker_cap_bounds_import_backpressure() {
        // 500-row batches with 8 startup workers lowered to 1 via live flag must
        // stop at 2,000 rows (4 * 500), not 8,000 (2 * 8 * 500).
        let capped = effective_search_indexer_workers(8, 1);
        assert_eq!(capped, 1);
        assert_eq!(
            buzz_db::search_backfill::effective_backfill_bound(500, capped, None),
            2_000
        );
        assert_eq!(effective_search_indexer_workers(8, 0), 8);
        assert_eq!(effective_search_indexer_workers(8, -2), 8);
        assert_eq!(effective_search_indexer_workers(8, 4), 4);
        assert_eq!(effective_search_indexer_workers(8, 16), 8);
        assert_eq!(effective_search_indexer_workers(0, 0), 1);
    }
}
