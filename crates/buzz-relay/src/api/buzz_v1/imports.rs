//! Source-agnostic historical channel import session endpoints under `/buzz/v1/imports`.
//!
//! All endpoints require NIP-98 / NIP-FI authentication through [`super::auth::authorize`]
//! and return `404` when `BUZZ_CHANNEL_IMPORT_ENABLED` is false.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{OriginalUri, Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use buzz_auth::DenialClass;
use buzz_core::kind::KIND_STREAM_MESSAGE;
use buzz_core::CommunityId;
use buzz_db::channel_import::{
    BatchCommitOutcome, ChannelImportAuth, ChannelImportSession, ImportSessionStatus,
    StartImportSessionParams,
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
use uuid::Uuid;

use super::auth::{self, Error, Principal};
use crate::api::media_access::MediaReadMode;
use crate::channel_import::{
    current_unix_secs, extract_batch_attachment_hashes, prepare_import_batch, SigningPolicy,
};
use crate::handlers::auth::BanSource;
use crate::handlers::ingest::{BanRefusal, IngestError};
use crate::state::AppState;

/// Maximum distinct local media attachment references permitted per import batch
/// (matching `handlers/media_access.rs`).
const MAX_BATCH_MEDIA_REFERENCES: usize = 512;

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

fn invalid_data_code(message: &str) -> &'static str {
    if message.contains("parent_source_message_id")
        || message.contains("reply parent")
        || message.contains("thread root")
    {
        "missing_parent"
    } else if message.contains("already committed in this import session") {
        "duplicate_source_id"
    } else if message.contains("source_namespace") || message.contains("resume_job_id") {
        "source_mismatch"
    } else if message.contains("attachment") {
        "invalid_attachment"
    } else if message.contains("created_at") || message.contains("future") {
        "invalid_timestamp"
    } else if message.contains("depth") {
        "thread_depth_exceeded"
    } else {
        "invalid_request"
    }
}

fn map_db_error(err: DbError, has_token_owner: bool) -> Error {
    match err {
        DbError::ChannelImportDisconnected => Error::Admission(Box::new(
            crate::nip_fi_core::http_denial(DenialClass::AuthorizationDenied),
        )),
        DbError::ChannelImportRestricted { banned, own_banned } if banned && has_token_owner => {
            crate::handlers::ingest::reject_with_transport("http", "auth");
            if !own_banned {
                crate::nip_fi_http::owner_refused(DenialClass::AuthorizationDenied, "owner_banned");
            }
            Error::Admission(Box::new(crate::nip_fi_core::http_denial(
                DenialClass::AuthorizationDenied,
            )))
        }
        DbError::ChannelImportRestricted { .. } => Error::new(StatusCode::FORBIDDEN, "forbidden"),
        DbError::NotFound(_) | DbError::ChannelNotFound(_) => {
            Error::new(StatusCode::NOT_FOUND, "not_found")
        }
        DbError::AccessDenied(_) => Error::new(StatusCode::FORBIDDEN, "forbidden"),
        DbError::Conflict(_) => Error::new(StatusCode::CONFLICT, "active_session_exists"),
        DbError::InvalidData(ref msg) => {
            Error::new(StatusCode::BAD_REQUEST, invalid_data_code(msg))
        }
        DbError::InvalidTimestamp(_) => Error::new(StatusCode::BAD_REQUEST, "invalid_timestamp"),
        DbError::CreatedAtFloorRejected => Error::new(StatusCode::TOO_EARLY, "warming_up"),
        _ => Error::unavailable(),
    }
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

fn build_import_auth<'a>(
    state: &AppState,
    principal: &'a Principal,
    actor_bytes: &'a [u8; 32],
) -> Result<ChannelImportAuth<'a>, Error> {
    let fallback_owner = principal.token_owner.as_ref().map(|t| t.key.to_bytes());
    let nip_fi = match principal.deferred_nip_fi.as_ref() {
        Some(nf) => Some(
            nf.admission_context(fallback_owner)
                .map_err(|_| Error::unavailable())?,
        ),
        None => None,
    };
    let actor_hex = principal.actor.to_hex();
    let allow_operator_override = state.config.channel_import.is_operator(&actor_hex);
    let nip_fi_modes = crate::handlers::scheduled_send::deferred_disconnect_modes(state);
    Ok(ChannelImportAuth {
        requester_pubkey: actor_bytes,
        allow_operator_override,
        nip_fi,
        nip_fi_modes,
    })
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
) -> Result<HashSet<String>, Error> {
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
            return Err(Error::new(StatusCode::BAD_REQUEST, "invalid_attachment"));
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
                    return Err(error);
                }
                authorized.insert(hash);
            }
        }
    }
    Ok(authorized)
}

/// Every caller (including allowlisted import operators) must have read access
/// to the target channel before viewing session metadata.
async fn can_view_session(
    state: &AppState,
    community: CommunityId,
    principal: &Principal,
    session: &ChannelImportSession,
) -> Result<bool, Error> {
    state
        .can_read_channel_cached(community, &principal.actor.to_bytes(), session.channel_id)
        .await
        .map_err(|_| Error::unavailable())
}

async fn filter_viewable_sessions(
    state: &AppState,
    community: CommunityId,
    principal: &Principal,
    sessions: Vec<ChannelImportSession>,
) -> Result<Vec<ChannelImportSession>, Error> {
    let actor_bytes = principal.actor.to_bytes();
    let mut cache: HashMap<Uuid, bool> = HashMap::new();
    let mut visible = Vec::with_capacity(sessions.len());
    for session in sessions {
        let allowed = match cache.get(&session.channel_id).copied() {
            Some(v) => v,
            None => {
                let v = state
                    .can_read_channel_cached(community, &actor_bytes, session.channel_id)
                    .await
                    .map_err(|_| Error::unavailable())?;
                cache.insert(session.channel_id, v);
                v
            }
        };
        if allowed {
            visible.push(session);
        }
    }
    Ok(visible)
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
) -> Result<Response, Error> {
    require_import_enabled(&state)?;
    if body.len() > buzz_import::wire::MAX_START_REQUEST_BYTES {
        return Err(Error::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
        ));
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
    let import_auth = build_import_auth(&state, &principal, &actor_bytes)?;

    let session = state
        .db
        .start_or_resume_channel_import_session(
            Scope::Community(community),
            &import_auth,
            StartImportSessionParams {
                channel_id: req.channel_id,
                resume_job_id: req.resume_job_id,
                source_namespace: req.source_namespace.trim().to_string(),
                source_channel_id: req.source_channel_id.trim().to_string(),
                source_channel_name: req.source_channel_name.trim().to_string(),
                total_messages: req.total_messages,
            },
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

/// `GET /buzz/v1/imports/jobs`
///
/// List recent channel import sessions visible to the authenticated principal.
pub(super) async fn list_jobs(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, Error> {
    require_import_enabled(&state)?;
    let principal = auth::authorize(&state, &slot, &headers, &uri, "GET", None).await?;
    let community = principal.tenant.community();

    let all_sessions = state
        .db
        .list_channel_import_sessions(Scope::Community(community))
        .await
        .map_err(|_| Error::unavailable())?;
    let sessions = filter_viewable_sessions(&state, community, &principal, all_sessions)
        .await?
        .into_iter()
        .map(session_to_response)
        .collect();

    Ok(no_store_json(
        StatusCode::OK,
        &ImportSessionListResponse { sessions },
    ))
}

/// `GET /buzz/v1/imports/jobs/{id}`
///
/// Fetch live progress and cursor state for one import session visible to the
/// authenticated principal (`404` if missing or targeting an unreadable private
/// channel).
pub(super) async fn get_job(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path(job_id): Path<Uuid>,
) -> Result<Response, Error> {
    require_import_enabled(&state)?;
    let principal = auth::authorize(&state, &slot, &headers, &uri, "GET", None).await?;
    let community = principal.tenant.community();

    let session = state
        .db
        .get_channel_import_session(Scope::Community(community), job_id)
        .await
        .map_err(|_| Error::unavailable())?
        .ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "not_found"))?;

    if !can_view_session(&state, community, &principal, &session).await? {
        return Err(Error::new(StatusCode::NOT_FOUND, "not_found"));
    }

    Ok(no_store_json(StatusCode::OK, &session_to_response(session)))
}

/// `POST /buzz/v1/imports/jobs/{id}/batches`
///
/// Commit one sequential, bounded batch of canonical `ImportMessage` items
/// atomically into Postgres, bypassing live WebSocket fan-out and push wakes.
pub(super) async fn commit_batch(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path(job_id): Path<Uuid>,
    body: Bytes,
) -> Result<Response, Error> {
    require_import_enabled(&state)?;
    if body.len() > MAX_BATCH_BYTES {
        return Err(Error::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
        ));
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
    let actor_bytes = principal.actor.to_bytes();
    let import_auth = build_import_auth(&state, &principal, &actor_bytes)?;

    // Derive canonical tenant media base (`wss://` -> `https://<host>/media`)
    // and authorize every referenced local Blossom blob against the
    // authenticated importer before signing or persisting.
    let media_base_url = crate::api::media::media_base_url_for_tenant(
        &state.config.relay_url,
        principal.tenant.host(),
    );
    let authorized_media_hashes = authorize_batch_media(
        &state,
        &principal,
        &actor_bytes,
        &media_base_url,
        &req.messages,
    )
    .await?;

    // Collect distinct external parent IDs referenced by this batch so the DB
    // loads only the needed rows from `channel_import_event_map`.
    let mut parent_ids_set: HashSet<&str> = HashSet::new();
    for msg in &req.messages {
        if let Some(ref parent) = msg.parent_source_message_id {
            parent_ids_set.insert(parent.as_str());
        }
    }
    let parent_ids: Vec<String> = parent_ids_set.into_iter().map(str::to_string).collect();

    let policy = SigningPolicy {
        allow_trusted_actor_attribution: import_auth.allow_operator_override,
        media_base_url,
        enforce_media_authorization: state.config.media_read_mode == MediaReadMode::Enforce,
        authorized_media_hashes,
        now_secs: current_unix_secs(),
    };
    let relay_keys = state.relay_keypair.clone();
    let messages = req.messages;

    let outcome = state
        .db
        .commit_channel_import_batch(
            Scope::Community(community),
            job_id,
            &import_auth,
            req.seq,
            digest,
            &parent_ids,
            move |session, persisted_parents| {
                prepare_import_batch(&relay_keys, session, &messages, persisted_parents, &policy)
            },
        )
        .await
        .map_err(|err| map_db_error(err, has_token_owner))?;

    match outcome {
        BatchCommitOutcome::Committed {
            session,
            newly_inserted,
        } => Ok(no_store_json(
            StatusCode::OK,
            &CommitImportBatchResponse {
                session: session_to_response(session),
                newly_inserted,
                duplicate: false,
            },
        )),
        BatchCommitOutcome::DuplicateAck { session } => Ok(no_store_json(
            StatusCode::OK,
            &CommitImportBatchResponse {
                session: session_to_response(session),
                newly_inserted: 0,
                duplicate: true,
            },
        )),
        BatchCommitOutcome::WarmingUp {
            warm_until,
            retry_after_secs,
        } => {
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
            Ok(resp)
        }
        BatchCommitOutcome::SessionExpired => Err(Error::new(StatusCode::GONE, "session_expired")),
        BatchCommitOutcome::SequenceConflict { expected_seq } => Ok(no_store_json(
            StatusCode::CONFLICT,
            &json!({
                "error": {
                    "code": "sequence_conflict",
                    "expected_seq": expected_seq,
                }
            }),
        )),
        BatchCommitOutcome::SessionClosed { .. } => {
            Err(Error::new(StatusCode::CONFLICT, "session_closed"))
        }
    }
}

/// `POST /buzz/v1/imports/jobs/{id}/complete`
pub(super) async fn complete_job(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path(job_id): Path<Uuid>,
) -> Result<Response, Error> {
    finish_job_with_status(
        state,
        slot,
        headers,
        uri,
        job_id,
        ImportSessionStatus::Completed,
    )
    .await
}

/// `POST /buzz/v1/imports/jobs/{id}/abort`
pub(super) async fn abort_job(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path(job_id): Path<Uuid>,
) -> Result<Response, Error> {
    finish_job_with_status(
        state,
        slot,
        headers,
        uri,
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
    job_id: Uuid,
    target_status: ImportSessionStatus,
) -> Result<Response, Error> {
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
    let import_auth = build_import_auth(&state, &principal, &actor_bytes)?;

    let session = state
        .db
        .finish_channel_import_session(
            Scope::Community(community),
            job_id,
            &import_auth,
            target_status,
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
            map_db_error(DbError::CreatedAtFloorRejected, false)
                .into_response()
                .status(),
            StatusCode::TOO_EARLY
        );
    }
}
