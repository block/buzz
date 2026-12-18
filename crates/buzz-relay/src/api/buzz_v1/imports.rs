//! Opt-in historical channel import endpoints under `/buzz/v1/imports`.
//!
//! All endpoints require NIP-98 / NIP-FI authentication through [`super::auth::authorize`]
//! and return `404` when `BUZZ_CHANNEL_IMPORT_S3_BUCKET` is not configured.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{OriginalUri, Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use buzz_core::kind::KIND_STREAM_MESSAGE;
use buzz_core::CommunityId;
use buzz_db::channel_import::{
    ChannelImportJob, EnqueueChannelImportNipFi, EnqueueChannelImportParams, ImportSourceType,
    ImportTargetMode,
};
use buzz_db::scheduled_send::NipFiAdmissionTime;
use buzz_db::{DbError, Scope};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::auth::{self, Error};
use crate::channel_import::archive::{ArchiveChannelEntry, ArchiveError, S3ImportArchive};
use crate::handlers::ingest::{enforce_write_restriction, BanRefusal, IngestError};
use crate::state::AppState;

/// Maximum JSON request body accepted by `POST /buzz/v1/imports/jobs`.
const MAX_REQUEST_BYTES: usize = 16 * 1024;
/// Maximum length for a newly created target channel name.
const MAX_CHANNEL_NAME_LEN: usize = 80;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateImportJobRequest {
    /// Archive format (defaults to `"slack"`).
    #[serde(default = "default_source_type")]
    source_type: String,
    /// External channel ID from `GET /buzz/v1/imports/catalog`.
    source_channel_id: String,
    /// `"existing"` or `"new"`.
    target_mode: String,
    /// Required when `target_mode == "existing"`; must be omitted when `"new"`.
    #[serde(default)]
    target_channel_id: Option<Uuid>,
    /// Required when `target_mode == "new"` (e.g. `"payments-slack"`).
    #[serde(default)]
    target_channel_name: Option<String>,
    /// Optional explicit Unix-second upper bound (exclusive) for imported messages.
    #[serde(default)]
    cutoff_before_ts: Option<i64>,
    /// When true on an `existing` channel, automatically stops importing before
    /// the channel's earliest existing Buzz message so live chat is not interleaved.
    #[serde(default)]
    stop_before_first_message: bool,
}

fn default_source_type() -> String {
    "slack".to_string()
}

#[derive(Debug, Serialize)]
struct JobResponse {
    id: Uuid,
    source_type: &'static str,
    source_channel_id: String,
    source_channel_name: String,
    target_mode: &'static str,
    target_channel_id: Option<Uuid>,
    target_channel_name: String,
    cutoff_before_ts: Option<i64>,
    status: &'static str,
    total_messages: i32,
    imported_messages: i32,
    imported_threads: i32,
    error_message: Option<String>,
    created_at: i64,
    started_at: Option<i64>,
    completed_at: Option<i64>,
}

impl From<ChannelImportJob> for JobResponse {
    fn from(job: ChannelImportJob) -> Self {
        Self {
            id: job.id,
            source_type: job.source_type.as_str(),
            source_channel_id: job.source_channel_id,
            source_channel_name: job.source_channel_name,
            target_mode: job.target_mode.as_str(),
            target_channel_id: job.target_channel_id,
            target_channel_name: job.target_channel_name,
            cutoff_before_ts: job.cutoff_before_ts,
            status: job.status.as_str(),
            total_messages: job.total_messages,
            imported_messages: job.imported_messages,
            imported_threads: job.imported_threads,
            error_message: job.error_message,
            created_at: job.created_at.timestamp(),
            started_at: job.started_at.map(|t| t.timestamp()),
            completed_at: job.completed_at.map(|t| t.timestamp()),
        }
    }
}

#[derive(Debug, Serialize)]
struct CatalogEntryResponse {
    source_channel_id: String,
    name: String,
    purpose: Option<String>,
    topic: Option<String>,
    message_count: i32,
    thread_count: i32,
    first_ts: Option<String>,
    last_ts: Option<String>,
    existing_job: Option<JobResponse>,
}

#[derive(Debug, Serialize)]
struct CatalogResponse {
    version: u32,
    source_type: String,
    channels: Vec<CatalogEntryResponse>,
}

#[derive(Debug, Serialize)]
struct JobListResponse {
    jobs: Vec<JobResponse>,
}

fn no_store_json<T: Serialize>(status: StatusCode, payload: &T) -> Response {
    let mut response = (status, Json(payload)).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response
}

fn require_import_configured(state: &AppState) -> Result<(), Error> {
    if state.config.channel_import.is_none() {
        return Err(Error::new(StatusCode::NOT_FOUND, "not_found"));
    }
    Ok(())
}

fn require_archive(state: &AppState, community: CommunityId) -> Result<S3ImportArchive, Error> {
    let Some(cfg) = state.config.channel_import.as_ref() else {
        return Err(Error::new(StatusCode::NOT_FOUND, "not_found"));
    };
    S3ImportArchive::for_community(cfg, community).map_err(map_archive_error)
}

fn map_archive_error(err: ArchiveError) -> Error {
    match err {
        ArchiveError::NotFound { .. } => Error::new(StatusCode::NOT_FOUND, "not_found"),
        _ => Error::unavailable(),
    }
}

fn map_write_restriction_error(err: IngestError) -> Error {
    match err {
        IngestError::Ban {
            refusal: BanRefusal::Unavailable,
            ..
        }
        | IngestError::Internal(_)
        | IngestError::Migration(_) => Error::unavailable(),
        IngestError::Ban {
            refusal: BanRefusal::Banned(_),
            ..
        }
        | IngestError::AuthFailed(_)
        | IngestError::NipFiDenied(_)
        | IngestError::Rejected(_)
        | IngestError::CanvasConflict(_) => Error::new(StatusCode::FORBIDDEN, "forbidden"),
    }
}

/// Whether an import job without a `target_channel_id` yet is readable by
/// authenticated community members.
///
/// Pending `new`-channel jobs will create an open channel, so they are readable.
/// An `existing`-channel job without a target ID is unexpected and fails closed.
fn can_view_unassigned_target_mode(target_mode: ImportTargetMode) -> bool {
    matches!(target_mode, ImportTargetMode::New)
}

/// Whether `actor_bytes` is allowed to read metadata for `job`.
///
/// Jobs with a `target_channel_id` require read access to that channel so
/// private channel UUIDs and names are never exposed to non-members.
async fn can_view_import_job(
    state: &AppState,
    community: CommunityId,
    actor_bytes: &[u8],
    job: &ChannelImportJob,
) -> Result<bool, Error> {
    let Some(ch_id) = job.target_channel_id else {
        return Ok(can_view_unassigned_target_mode(job.target_mode));
    };
    state
        .can_read_channel_cached(community, actor_bytes, ch_id)
        .await
        .map_err(|_| Error::unavailable())
}

/// Filter import jobs to those `actor_bytes` is allowed to see, deduplicating
/// per-channel read checks within a single request.
async fn filter_viewable_import_jobs(
    state: &AppState,
    community: CommunityId,
    actor_bytes: &[u8],
    jobs: Vec<ChannelImportJob>,
) -> Result<Vec<ChannelImportJob>, Error> {
    let mut channel_access: HashMap<Uuid, bool> = HashMap::new();
    let mut visible = Vec::with_capacity(jobs.len());
    for job in jobs {
        let allowed = match job.target_channel_id {
            Some(ch_id) => {
                if let Some(&cached) = channel_access.get(&ch_id) {
                    cached
                } else {
                    let readable = can_view_import_job(state, community, actor_bytes, &job).await?;
                    channel_access.insert(ch_id, readable);
                    readable
                }
            }
            None => can_view_import_job(state, community, actor_bytes, &job).await?,
        };
        if allowed {
            visible.push(job);
        }
    }
    Ok(visible)
}

/// Validate a user-supplied name for a new archive channel.
fn validate_new_channel_name(raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim().trim_start_matches('#').trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_CHANNEL_NAME_LEN
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err(Error::invalid());
    }
    Ok(trimmed.to_string())
}

/// Whether a channel role authorizes importing history into an existing channel.
fn role_may_import_existing(role: Option<&str>) -> bool {
    matches!(role, Some("owner" | "admin"))
}

/// `GET /buzz/v1/imports/catalog`
///
/// Lists channels available in the community's pre-staged S3 `index.json`,
/// annotated with the requester's most recent visible import job per source
/// channel (if any).
pub(super) async fn catalog(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, Error> {
    require_import_configured(&state)?;
    let principal = auth::authorize(&state, &slot, &headers, &uri, "GET", None).await?;
    let community = principal.tenant.community();
    let actor_bytes = principal.actor.to_bytes();
    let archive = require_archive(&state, community)?;

    let index = archive.load_index().await.map_err(map_archive_error)?;
    let jobs = state
        .db
        .list_channel_import_jobs(Scope::Community(community))
        .await
        .map_err(|_| Error::unavailable())?;
    let jobs = filter_viewable_import_jobs(&state, community, &actor_bytes, jobs).await?;

    // list_channel_import_jobs is ordered newest-first; keep the newest non-failed
    // job per source_channel_id (falling back to newest failed job if none active).
    let mut jobs_by_source: HashMap<String, ChannelImportJob> = HashMap::new();
    for job in jobs {
        jobs_by_source
            .entry(job.source_channel_id.clone())
            .and_modify(|current| {
                if current.status == buzz_db::channel_import::ChannelImportStatus::Failed
                    && job.status != buzz_db::channel_import::ChannelImportStatus::Failed
                {
                    *current = job.clone();
                }
            })
            .or_insert(job);
    }

    let channels = index
        .channels
        .into_iter()
        .map(|entry: ArchiveChannelEntry| {
            let existing_job = jobs_by_source
                .remove(&entry.source_channel_id)
                .map(JobResponse::from);
            CatalogEntryResponse {
                source_channel_id: entry.source_channel_id,
                name: entry.name,
                purpose: entry.purpose,
                topic: entry.topic,
                message_count: entry.message_count,
                thread_count: entry.thread_count,
                first_ts: entry.first_ts,
                last_ts: entry.last_ts,
                existing_job,
            }
        })
        .collect();

    Ok(no_store_json(
        StatusCode::OK,
        &CatalogResponse {
            version: index.version,
            source_type: index.source_type,
            channels,
        },
    ))
}

/// `GET /buzz/v1/imports/jobs`
///
/// Lists recent opt-in channel import jobs visible to the authenticated requester.
pub(super) async fn list_jobs(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, Error> {
    require_import_configured(&state)?;
    let principal = auth::authorize(&state, &slot, &headers, &uri, "GET", None).await?;
    let community = principal.tenant.community();
    let actor_bytes = principal.actor.to_bytes();
    let _archive = require_archive(&state, community)?;

    let jobs = state
        .db
        .list_channel_import_jobs(Scope::Community(community))
        .await
        .map_err(|_| Error::unavailable())?;
    let jobs = filter_viewable_import_jobs(&state, community, &actor_bytes, jobs)
        .await?
        .into_iter()
        .map(JobResponse::from)
        .collect();

    Ok(no_store_json(StatusCode::OK, &JobListResponse { jobs }))
}

/// `GET /buzz/v1/imports/jobs/{id}`
///
/// Returns live status and progress for one import job visible to the requester.
pub(super) async fn get_job(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path(job_id): Path<Uuid>,
) -> Result<Response, Error> {
    require_import_configured(&state)?;
    let principal = auth::authorize(&state, &slot, &headers, &uri, "GET", None).await?;
    let community = principal.tenant.community();
    let actor_bytes = principal.actor.to_bytes();
    let _archive = require_archive(&state, community)?;

    let job = state
        .db
        .get_channel_import_job(Scope::Community(community), job_id)
        .await
        .map_err(|_| Error::unavailable())?
        .ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "not_found"))?;

    if !can_view_import_job(&state, community, &actor_bytes, &job).await? {
        return Err(Error::new(StatusCode::NOT_FOUND, "not_found"));
    }

    Ok(no_store_json(StatusCode::OK, &JobResponse::from(job)))
}

/// `POST /buzz/v1/imports/jobs`
///
/// Enqueues an opt-in server-side import job for one channel from the community's
/// S3 catalog. Existing-channel imports require the requester to be an `owner`
/// or `admin` of the target channel.
pub(super) async fn create_job(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Result<Response, Error> {
    require_import_configured(&state)?;
    if body.len() > MAX_REQUEST_BYTES {
        return Err(Error::invalid());
    }
    let principal = auth::authorize(&state, &slot, &headers, &uri, "POST", Some(&body)).await?;
    enforce_write_restriction(
        &state,
        &principal.tenant,
        KIND_STREAM_MESSAGE,
        &principal.actor,
    )
    .await
    .map_err(map_write_restriction_error)?;

    let community = principal.tenant.community();
    let archive = require_archive(&state, community)?;
    let actor_bytes = principal.actor.to_bytes().to_vec();

    let req: CreateImportJobRequest =
        serde_json::from_slice(&body).map_err(|_| Error::invalid())?;
    let source_type = ImportSourceType::parse(&req.source_type).map_err(|_| Error::invalid())?;
    let target_mode = ImportTargetMode::parse(&req.target_mode).map_err(|_| Error::invalid())?;
    let source_channel_id = req.source_channel_id.trim().to_string();
    if source_channel_id.is_empty() || source_channel_id.len() > 128 {
        return Err(Error::invalid());
    }
    if let Some(ts) = req.cutoff_before_ts {
        if ts <= 0 {
            return Err(Error::invalid());
        }
    }

    // Verify source channel exists in the community's S3 archive catalog.
    let index = archive.load_index().await.map_err(map_archive_error)?;
    let entry = index
        .channels
        .into_iter()
        .find(|c| c.source_channel_id == source_channel_id)
        .ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "source_channel_not_found"))?;

    let (target_channel_id, target_channel_name, cutoff_before_ts) = match target_mode {
        ImportTargetMode::Existing => {
            let ch_id = req.target_channel_id.ok_or_else(Error::invalid)?;
            let ch_scope = Scope::Channel(community, ch_id);
            let channel =
                state
                    .db
                    .get_channel(ch_scope.clone())
                    .await
                    .map_err(|err| match err {
                        DbError::ChannelNotFound(_) => {
                            Error::new(StatusCode::NOT_FOUND, "target_channel_not_found")
                        }
                        _ => Error::unavailable(),
                    })?;
            if channel.deleted_at.is_some()
                || channel.archived_at.is_some()
                || channel.channel_type == "dm"
            {
                return Err(Error::new(
                    StatusCode::BAD_REQUEST,
                    "channel_not_importable",
                ));
            }
            let role = state
                .db
                .get_member_role(ch_scope, &actor_bytes)
                .await
                .map_err(|_| Error::unavailable())?;
            if !role_may_import_existing(role.as_deref()) {
                return Err(Error::new(StatusCode::FORBIDDEN, "forbidden"));
            }

            let cutoff = if req.stop_before_first_message {
                let earliest = state
                    .db
                    .earliest_channel_message_ts(Scope::Community(community), ch_id)
                    .await
                    .map_err(|_| Error::unavailable())?;
                match (req.cutoff_before_ts, earliest) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                }
            } else {
                req.cutoff_before_ts
            };
            (Some(ch_id), channel.name, cutoff)
        }
        ImportTargetMode::New => {
            if req.target_channel_id.is_some() {
                return Err(Error::invalid());
            }
            let default_name = format!("{}-slack", entry.name);
            let raw_name = req
                .target_channel_name
                .as_deref()
                .unwrap_or(default_name.as_str());
            let name = validate_new_channel_name(raw_name)?;
            (None, name, req.cutoff_before_ts)
        }
    };

    let nip_fi = match principal.deferred_nip_fi.as_ref() {
        Some(nf) => {
            let admission = if let Some((secs, nanos)) = nf.admitted_at_storage {
                NipFiAdmissionTime::Exact(secs, nanos)
            } else if let Some(mono) = nf.admitted_at_mono {
                NipFiAdmissionTime::Monotonic(mono)
            } else {
                return Err(Error::unavailable());
            };
            Some(EnqueueChannelImportNipFi {
                issuer: nf.issuer.clone(),
                owner: nf
                    .owner
                    .or_else(|| principal.token_owner.as_ref().map(|k| k.key.to_bytes())),
                iat_secs: nf.iat_secs,
                iat_nanos: nf.iat_nanos,
                admission,
                disconnect_modes: crate::handlers::scheduled_send::deferred_disconnect_modes(
                    &state,
                )
                .to_vec(),
            })
        }
        None => None,
    };

    let job = state
        .db
        .enqueue_channel_import_job(
            Scope::Community(community),
            EnqueueChannelImportParams {
                source_type,
                source_channel_id: entry.source_channel_id,
                source_channel_name: entry.name,
                target_mode,
                target_channel_id,
                target_channel_name,
                cutoff_before_ts,
                requester_pubkey: actor_bytes,
                total_messages: entry.message_count,
                nip_fi,
            },
        )
        .await
        .map_err(|err| match err {
            DbError::Conflict(_) => Error::new(StatusCode::CONFLICT, "already_imported"),
            DbError::ChannelImportDisconnected => Error::Admission(Box::new(
                crate::nip_fi_core::http_denial(buzz_auth::DenialClass::AuthorizationDenied),
            )),
            DbError::InvalidData(_) => Error::invalid(),
            _ => Error::unavailable(),
        })?;

    Ok(no_store_json(StatusCode::ACCEPTED, &JobResponse::from(job)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_new_channel_names() {
        assert_eq!(
            validate_new_channel_name(" #engineering-slack ")
                .ok()
                .as_deref(),
            Some("engineering-slack")
        );
        assert!(validate_new_channel_name("").is_err());
        assert!(validate_new_channel_name("###").is_err());
        assert!(validate_new_channel_name("bad\nname").is_err());
        assert!(validate_new_channel_name(&"a".repeat(MAX_CHANNEL_NAME_LEN + 1)).is_err());
    }

    #[test]
    fn existing_channel_import_requires_owner_or_admin() {
        assert!(role_may_import_existing(Some("owner")));
        assert!(role_may_import_existing(Some("admin")));
        assert!(!role_may_import_existing(Some("member")));
        assert!(!role_may_import_existing(Some("guest")));
        assert!(!role_may_import_existing(Some("writer")));
        assert!(!role_may_import_existing(None));
    }

    #[test]
    fn create_request_rejects_unknown_fields() {
        let bad = r#"{"source_channel_id":"C1","target_mode":"new","unexpected":true}"#;
        assert!(serde_json::from_str::<CreateImportJobRequest>(bad).is_err());

        let good =
            r#"{"source_channel_id":"C1","target_mode":"new","target_channel_name":"team-slack"}"#;
        let parsed: CreateImportJobRequest = serde_json::from_str(good).unwrap();
        assert_eq!(parsed.source_type, "slack");
        assert_eq!(parsed.target_channel_name.as_deref(), Some("team-slack"));
    }

    #[test]
    fn write_restriction_error_maps_denials_to_403_and_outage_to_503() {
        let timeout_err = map_write_restriction_error(IngestError::AuthFailed(
            "restricted: you are timed out until 1700000000".to_string(),
        ));
        assert!(matches!(
            timeout_err,
            Error::Application {
                status: StatusCode::FORBIDDEN,
                code: "forbidden",
            }
        ));

        let own_ban_err = map_write_restriction_error(IngestError::Ban {
            refusal: BanRefusal::Banned(crate::handlers::auth::BanSource::Own),
            legacy: Box::new(IngestError::AuthFailed(
                "blocked: you are banned from this community".to_string(),
            )),
        });
        assert!(matches!(
            own_ban_err,
            Error::Application {
                status: StatusCode::FORBIDDEN,
                code: "forbidden",
            }
        ));

        let owner_ban_err = map_write_restriction_error(IngestError::Ban {
            refusal: BanRefusal::Banned(crate::handlers::auth::BanSource::Owner),
            legacy: Box::new(IngestError::AuthFailed(
                "blocked: you are banned from this community".to_string(),
            )),
        });
        assert!(matches!(
            owner_ban_err,
            Error::Application {
                status: StatusCode::FORBIDDEN,
                code: "forbidden",
            }
        ));

        let unavailable_err = map_write_restriction_error(IngestError::Ban {
            refusal: BanRefusal::Unavailable,
            legacy: Box::new(IngestError::Internal(
                "error: internal error checking restriction state".to_string(),
            )),
        });
        assert!(matches!(
            unavailable_err,
            Error::Application {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "unavailable",
            }
        ));

        let internal_err = map_write_restriction_error(IngestError::Internal(
            "error: unexpected storage fault".to_string(),
        ));
        assert!(matches!(
            internal_err,
            Error::Application {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "unavailable",
            }
        ));
    }

    #[test]
    fn unassigned_target_mode_visibility_allows_new_and_fails_closed_for_existing() {
        assert!(can_view_unassigned_target_mode(ImportTargetMode::New));
        assert!(!can_view_unassigned_target_mode(ImportTargetMode::Existing));
    }

    #[test]
    fn archive_error_mapping_maps_config_failure_to_503() {
        let err = map_archive_error(ArchiveError::Config("bad region".to_string()));
        assert!(matches!(
            err,
            Error::Application {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "unavailable",
            }
        ));
    }
}
