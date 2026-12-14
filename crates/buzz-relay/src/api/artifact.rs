//! Raw artifact filters must be parsed before nostr::Filter discards extensions.
use super::api_error;
use crate::state::AppState;
use axum::{http::StatusCode, Json};
use buzz_core::artifact::{canonical_uuid, event_id, route_filter, ArtifactView, FilterRoute};
use buzz_core::TenantContext;
use serde_json::Value;
use std::sync::Arc;

/// Serve explicit artifact queries; `None` leaves the request to the generic
/// path (including existing extensions such as `#buzz-channel`). `routed`
/// runs once the request is known to be an artifact read, before any of its
/// work awaits, so a request dropped mid-read is still described.
pub(super) async fn query(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &nostr::PublicKey,
    filters: &[Value],
    count: bool,
    routed: impl FnOnce(),
) -> Option<Result<Json<Value>, (StatusCode, Json<Value>)>> {
    let mut artifact = Ok(false);
    for filter in filters {
        match route_filter(filter) {
            FilterRoute::Generic => {}
            FilterRoute::Artifact => artifact = Ok(true),
            FilterRoute::Rejected(reason) => {
                artifact = Err(reason);
                break;
            }
        }
    }
    match artifact {
        Ok(false) => None,
        Ok(true) => {
            routed();
            Some(execute(state, tenant, reader, filters, count).await)
        }
        Err(reason) => {
            routed();
            Some(Err(api_error(StatusCode::BAD_REQUEST, reason)))
        }
    }
}

async fn execute(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &nostr::PublicKey,
    filters: &[Value],
    count: bool,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // One filter avoids ambiguous OR-union count/page semantics. AND/OR inside
    // exact predicates still supports cross-channel multi-value lists.
    if filters.len() != 1 {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "artifact queries require exactly one filter",
        ));
    }
    let filter = &filters[0];
    match (filter.get("artifact").and_then(Value::as_str), count) {
        (Some("source"), true) => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "artifact source requires /query",
            ))
        }
        (Some("summary"), true) => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "summary requires /query",
            ))
        }
        (Some("incremental"), true) => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "incremental requires /query",
            ))
        }
        (Some("source"), false) => {
            return super::artifact_source::query(state, tenant, reader, filter).await
        }
        (Some("summary"), false) => return summaries(state, tenant, reader, filter).await,
        (Some("incremental"), false) => {
            return super::artifact_sync::query(state, tenant, reader, filter).await
        }
        _ => {}
    }
    ordinary_query(state, tenant, reader, filter, count).await
}

async fn ordinary_query(
    state: &AppState,
    tenant: &TenantContext,
    reader: &nostr::PublicKey,
    filter: &Value,
    count: bool,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let query = buzz_core::artifact::parse_query(filter)
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, e))?;
    // The query's statement_timeout is the enforced execution budget.
    let (events, n) = state
        .db
        .query_artifacts(
            crate::handlers::artifact_sync::query_scope(tenant.community(), &query),
            reader.as_bytes(),
            &query,
            count,
        )
        .await
        .map_err(|_| {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "artifact query failed or execution budget exceeded",
            )
        })?;
    if count {
        return Ok(Json(serde_json::json!({"count":n})));
    }
    let events = events
        .into_iter()
        .map(|e| serde_json::to_value(e.event))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "artifact serialization failed",
            )
        })?;
    Ok(Json(Value::Array(events)))
}

async fn summaries(
    state: &AppState,
    tenant: &TenantContext,
    reader: &nostr::PublicKey,
    filter: &Value,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let invalid = |reason: &str| api_error(StatusCode::BAD_REQUEST, reason);
    let object = filter
        .as_object()
        .filter(|o| {
            o.keys()
                .all(|k| matches!(k.as_str(), "artifact" | "query" | "bodyContains" | "cursor"))
        })
        .ok_or_else(|| invalid("invalid summary filter"))?;
    let query = object
        .get("query")
        .ok_or_else(|| invalid("summary requires a query"))?;
    let query = buzz_core::artifact::parse_query(query).map_err(invalid)?;
    if query.limit > 100 {
        return Err(invalid("summary limit must be at most 100"));
    }
    let history = query.view == ArtifactView::History;
    if history
        && (query.offset != 0
            || !["d", "h"].iter().all(|tag| {
                query.tags.iter().any(|(name, values)| {
                    name == tag && values.len() == 1 && canonical_uuid(&values[0]).is_ok()
                })
            }))
    {
        return Err(invalid(
            "history summaries require one #h and one #d and use cursor paging",
        ));
    }
    let before = object
        .get("cursor")
        .map(|value| {
            let cursor = value
                .as_str()
                .filter(|s| history && s.len() <= 85)
                .ok_or_else(|| invalid("invalid history cursor"))?;
            let (time, id) = cursor
                .split_once(':')
                .ok_or_else(|| invalid("invalid history cursor"))?;
            let time = time
                .parse::<i64>()
                .ok()
                .filter(|time| *time >= 0)
                .and_then(chrono::DateTime::from_timestamp_micros)
                .ok_or_else(|| invalid("invalid history cursor"))?;
            let id = event_id(id).map_err(|_| invalid("invalid history cursor"))?;
            Ok::<_, (StatusCode, Json<Value>)>((time, id))
        })
        .transpose()?;
    let body_contains = object
        .get("bodyContains")
        .map(|value| {
            value
                .as_str()
                .filter(|term| !term.is_empty() && term.len() <= 32_768 && !term.contains('\0'))
                .ok_or_else(|| invalid("invalid bodyContains"))
        })
        .transpose()?;
    if body_contains.is_some()
        && (history
            || !query
                .tags
                .iter()
                .any(|(name, values)| name == "d" && values.len() <= 100)
            || !query.tags.iter().any(|(name, _)| name == "h"))
    {
        return Err(invalid(
            "bodyContains requires current or head with #h and at most 100 #d values",
        ));
    }
    let rows = state
        .db
        .query_artifact_summaries(
            tenant.community(),
            reader.as_bytes(),
            &query,
            body_contains,
            before,
        )
        .await
        .map_err(|_| {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "artifact summary query failed",
            )
        })?;
    Ok(Json(serde_json::json!({ "summaries": rows })))
}
