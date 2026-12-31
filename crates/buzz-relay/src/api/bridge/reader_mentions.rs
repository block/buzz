//! `POST /query` for mentions of me through my groups: the history-only form
//! of the `buzz:mentions` plus `buzz:mentions-groups` pair (see
//! [`crate::reader_groups`] and NIP-LM).
//!
//! The filter is validated exactly as a WebSocket REQ's is, and read the same
//! way: the `p` side from `event_mentions`, the group side from the `tags`
//! index over the reader's cached groups, merged into one page ordered
//! `created_at DESC, id ASC`, so `until` plus `before_id` paging works. There
//! is no live delivery here.

use axum::{http::StatusCode, Json};
use buzz_core::filter::filters_match;
use buzz_core::TenantContext;
use serde_json::Value;

use crate::api::{api_error, db_read_error, internal_error};
use crate::state::AppState;

use super::{
    event_in_accessible_channel, extract_before_id, resolve_read_route, BeforeId, ProvenCaller,
    ReadRoute,
};

/// One branch's statement, on the pool the client's `consistency` chose:
/// `"strong"` pins the writer under the per-pod strong-read cap (one permit
/// per statement), absent takes the replica-eligible path. The same two
/// directions as every other `/query` read.
async fn read(
    db: &buzz_db::Db,
    route: ReadRoute,
    query: &buzz_db::EventQuery,
) -> Result<Vec<buzz_core::StoredEvent>, buzz_db::DbError> {
    match route {
        ReadRoute::Writer => {
            db.query_events_strong("bridge_query", query.scope(), query)
                .await
        }
        ReadRoute::Routed => {
            db.query_events_routed(query.scope(), "bridge_query", query)
                .await
        }
    }
}

/// The error of a failed branch read, as the general path answers it. A strong
/// read the writer could not serve (a full cap or a writer acquire timeout) is
/// also named by the filter's shape and the caller's actor type.
fn read_failed(
    e: &buzz_db::DbError,
    route: ReadRoute,
    filter: &nostr::Filter,
    caller: &ProvenCaller,
) -> (StatusCode, Json<Value>) {
    if route == ReadRoute::Writer && e.is_connection_unavailable() {
        let kinds: Vec<u16> = filter.kinds.iter().flatten().map(|k| k.as_u16()).collect();
        let tag_keys: String = filter.generic_tags.keys().map(|t| t.as_char()).collect();
        tracing::warn!(
            ?kinds,
            tag_keys,
            actor = crate::metrics::actor_type(caller.admitted_agent),
            "strong read failed: database unavailable"
        );
    }
    db_read_error("query error", e)
}

/// Whether a filter of the request is for [`query`]: it carries
/// `buzz:mentions-groups` and group mentions are on (`mentionable_groups`), or
/// it carries the marker pair and they are off, which [`query`] refuses. With
/// them off a lone value is an ordinary `#t` constraint, as on a relay without
/// this feature.
pub(super) fn requested(filters: &[Value], mentionable_groups: bool) -> bool {
    filters.iter().any(|filter| {
        let values = filter.get("#t").and_then(Value::as_array);
        let has =
            |marker| values.is_some_and(|values| values.iter().any(|v| v.as_str() == Some(marker)));
        has(crate::addressed::GROUPS_MARKER)
            && (mentionable_groups || has(crate::addressed::MARKER))
    })
}

pub(crate) async fn query(
    state: &AppState,
    tenant: &TenantContext,
    pubkey: &nostr::PublicKey,
    caller: &ProvenCaller,
    raw_filters: &[Value],
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let bad = |message: &str| api_error(StatusCode::BAD_REQUEST, message);
    if !state.config.live_mentions_enabled {
        return Err(bad(crate::addressed::NOT_ENABLED));
    }
    let filters: Vec<nostr::Filter> = raw_filters
        .iter()
        .map(|v| serde_json::from_value(v.clone()))
        .collect::<Result<_, _>>()
        .map_err(|e| bad(&format!("invalid filters: {e}")))?;
    let filter =
        crate::addressed::parse_req(&filters, state.config.mentionable_groups, &pubkey.to_hex())
            .map_err(|reason| bad(&reason))?;
    let filter = crate::addressed::clamp_history_limit(filter, state.config.send_buffer_size);
    let before_id = match extract_before_id(&raw_filters[0]) {
        BeforeId::Absent => None,
        BeforeId::Malformed => return Err(bad("before_id must be a 64-char hex event id")),
        BeforeId::Valid(id) if filter.until.is_some() => Some(id),
        BeforeId::Valid(_) => return Err(bad("before_id requires until to be set")),
    };
    // Read-your-writes opt-in, rejected before any DB work as on the general
    // path. The pair is one filter, so its `consistency` governs every
    // statement of both sides.
    let route = resolve_read_route(&raw_filters[0])
        .map_err(|()| bad("consistency must be \"strong\" when present"))?;

    let community = tenant.community();
    let pubkey_bytes = pubkey.to_bytes();
    let groups = state
        .member_groups_cached(community, &pubkey_bytes)
        .await
        .map_err(|e| internal_error(&format!("group membership lookup: {e}")))?;
    if groups.len() > crate::reader_groups::MAX_READER_GROUPS {
        return Err(bad(crate::reader_groups::TOO_MANY_GROUPS));
    }
    let side = crate::reader_groups::GroupSide::new(
        &filter,
        &groups,
        &pubkey_bytes,
        nostr::Timestamp::now(),
    );
    let p_filter = crate::reader_groups::p_side(&filter);

    let mut access = state
        .get_channel_access_cached(community, &pubkey_bytes)
        .await
        .map_err(|e| internal_error(&format!("channel access lookup: {e}")))?;
    let accessible = std::mem::take(&mut access.implicit);

    let before = before_id.as_ref();
    let own = build_query(
        state,
        community,
        &pubkey_bytes,
        &accessible,
        before,
        &p_filter,
    )
    .await;
    let mut group_queries = Vec::new();
    if let Some(side) = &side {
        for read in side.read_filters() {
            let mut query =
                build_query(state, community, &pubkey_bytes, &accessible, before, &read).await;
            // Channel-less events and the reader's own are not group mentions.
            side.narrow(&mut query);
            group_queries.push(query);
        }
    }

    let db = state.db.clone();
    let read_groups = |concurrency| {
        crate::reader_groups::read_branches_at(group_queries, concurrency, |query| {
            let db = db.clone();
            async move { read(&db, route, &query).await }
        })
    };
    // A strong read takes one strong-read permit per statement, so its
    // statements run one at a time: one request holds at most one permit, as
    // a general strong read does per filter. A routed read takes no permit
    // and keeps the group side's concurrency beside the `p` side.
    let (own, groups) = match route {
        ReadRoute::Writer => match read(&db, route, &own).await {
            Ok(own) => (Ok(own), read_groups(1).await),
            // No group statement after the `p` side failed.
            Err(e) => return Err(read_failed(&e, route, &filter, caller)),
        },
        ReadRoute::Routed => tokio::join!(
            read(&db, route, &own),
            read_groups(crate::reader_groups::STATEMENT_CONCURRENCY)
        ),
    };
    let fail = |e: &buzz_db::DbError| read_failed(e, route, &filter, caller);
    let mut branches = groups.map_err(|e| fail(&e))?;
    branches.push(own.map_err(|e| fail(&e))?);
    let page = crate::reader_groups::merge(branches, filter.limit);

    let events = page
        .iter()
        .filter(|se| event_in_accessible_channel(se, &accessible))
        .filter(|se| {
            filters_match(std::slice::from_ref(&p_filter), se)
                || side.as_ref().is_some_and(|side| side.matches(se))
        })
        .filter(|se| crate::handlers::req::event_visible_to_reader(&se.event, &pubkey_bytes))
        .filter_map(|se| serde_json::to_value(&se.event).ok())
        .collect();
    Ok(Json(Value::Array(events)))
}

/// The stored read of `filter` for `reader`, in `accessible` channels.
async fn build_query(
    state: &AppState,
    community: buzz_core::CommunityId,
    reader: &[u8; 32],
    accessible: &[uuid::Uuid],
    before_id: Option<&Vec<u8>>,
    filter: &nostr::Filter,
) -> buzz_db::EventQuery {
    let mut query =
        crate::handlers::req::build_event_query_from_filter(filter, reader, None, state, community)
            .await;
    crate::handlers::req::push_remaining_tag_values(&mut query, filter);
    crate::handlers::req::push_literal_p_tag(&mut query, filter);
    crate::handlers::req::apply_channel_scope_to_query(&mut query, filter, None, accessible);
    query.reader = Some(reader.to_vec());
    query.before_id = before_id.cloned();
    query
}
