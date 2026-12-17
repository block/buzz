//! The push-wakes read: a woken client's own recent group-only wakes, as
//! events. A push wake carries no event data (NIP-PL), so a client woken for
//! a group mention, which its `#p` read cannot find, asks for it here instead.
//!
//! `[{"push_wakes": 1, "limit": <1..=50>, "since": <unix seconds>}]` names the
//! caller's wakes the push gateway was asked to deliver and that are still
//! useful, newest first. Each is read back as an ordinary `ids` filter, so
//! every read gate applies to it as to any other read; a wake grants nothing.
//! Only events whose `p` tags do not name the caller are returned: those its
//! own `#p` read already finds.
use crate::{api::api_error, state::AppState};
use axum::{http::StatusCode, Json};
use buzz_core::TenantContext;
use serde::Deserialize;
use serde_json::{json, Value};

/// The kinds a wake can be for that mention groups (see
/// `handlers::groups::mentions_groups`).
const KINDS: [u16; 5] = [9, 40002, 40003, 45001, 45003];
/// The most wakes one read returns.
pub(super) const MAX_LIMIT: u32 = 50;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    push_wakes: u32,
    #[serde(default = "default_limit")]
    limit: u32,
    #[serde(default)]
    since: Option<u64>,
}

fn default_limit() -> u32 {
    20
}

/// Whether the request asks for push wakes.
pub(super) fn requested(filters: &[Value]) -> bool {
    filters
        .iter()
        .any(|filter| filter.get("push_wakes").is_some())
}

/// Candidates one page of the outbox read holds; small under test, so the
/// tests' few dozen wakes span several pages.
const PAGE: i64 = if cfg!(test) { 10 } else { 100 };
/// The most pages one read takes. Wakes stay live for an hour, so this bounds
/// a reader who was woken for thousands of events in that hour.
const MAX_PAGES: usize = 20;

/// Answer a push-wakes read: the events of the caller's newest live wakes
/// that the ordinary read returns them and that do not mention them, at most
/// `limit`. The outbox supplies candidates newest first, a page at a time;
/// each page goes through the whole ordinary read (`read_member_filters`:
/// every route and gate), and only what comes out of it and passes
/// [`mentions_reader`] counts toward the limit. So no filter after
/// selection can starve it: candidates it drops make room for older ones.
/// Pages until `limit` events or the candidates run out. Each page is
/// recorded and counted as the read it is.
pub(super) async fn query(
    state: &std::sync::Arc<AppState>,
    tenant: &TenantContext,
    caller: &super::ProvenCaller,
    filters: &[Value],
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let invalid = || {
        api_error(
            StatusCode::BAD_REQUEST,
            "push_wakes requires one version-1 filter, limit 1..50 and an optional since",
        )
    };
    let [filter] = filters else {
        return Err(invalid());
    };
    let request: Request = serde_json::from_value(filter.clone()).map_err(|_| invalid())?;
    if request.push_wakes != 1 || !(1..=MAX_LIMIT).contains(&request.limit) {
        return Err(invalid());
    }
    let limit = request.limit as usize;
    let reader_hex = caller.pubkey.to_hex();
    let scope = buzz_db::Scope::User(tenant.community(), caller.pubkey);
    let unavailable = |error: buzz_db::DbError| {
        tracing::error!(%error, "push wakes read failed");
        api_error(StatusCode::SERVICE_UNAVAILABLE, "push wakes unavailable")
    };
    let mut found: Vec<Value> = Vec::new();
    let mut after = None;
    for _ in 0..MAX_PAGES {
        let page = state
            .db
            .recent_push_wake_event_ids(scope.clone(), after.as_ref(), PAGE)
            .await
            .map_err(unavailable)?;
        if page.is_empty() {
            if after.is_none() {
                // No page is read, so record the request itself.
                caller.read_artifact(filters);
            }
            break;
        }
        let ids: Vec<Vec<u8>> = page.iter().map(|(_, id)| id.clone()).collect();
        let Json(read) = super::read_member_filters(
            state,
            tenant,
            vec![read_filter(&ids, request.since)],
            caller,
        )
        .await?;
        let mut events: std::collections::HashMap<String, Value> = read
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|value| {
                let event: nostr::Event = serde_json::from_value(value.clone()).ok()?;
                (!mentions_reader(&event, &reader_hex)).then(|| (event.id.to_hex(), value.clone()))
            })
            .collect();
        // In candidate order: newest wake first.
        for id in &ids {
            if let Some(event) = events.remove(&hex::encode(id)) {
                found.push(event);
                if found.len() == limit {
                    return Ok(Json(Value::Array(found)));
                }
            }
        }
        if page.len() < PAGE as usize {
            break;
        }
        after = page.last().cloned();
    }
    Ok(Json(Value::Array(found)))
}

/// The ordinary filter that reads the events of wakes `ids` back. The ids
/// came from the writer, so their events are read there too
/// (`consistency: strong`): a replica behind it could miss an event that was
/// just woken for.
fn read_filter(ids: &[Vec<u8>], since: Option<u64>) -> Value {
    let ids: Vec<String> = ids.iter().map(hex::encode).collect();
    let mut read = json!({"ids": ids, "kinds": KINDS, "limit": ids.len(), "consistency": "strong"});
    if let Some(since) = since {
        read["since"] = json!(since);
    }
    read
}

/// Whether `event`'s `p` tags name `reader_hex`, by the rule push matches
/// mentions with (a workflow's owner attribution is no mention).
fn mentions_reader(event: &nostr::Event, reader_hex: &str) -> bool {
    event.tags.iter().any(|tag| {
        tag.as_slice().first().map(String::as_str) == Some("p")
            && tag.content() == Some(reader_hex)
            && !buzz_core::filter::is_workflow_owner_attribution(event, tag)
    })
}

#[cfg(test)]
mod tests {
    /// The read-back runs on the writer the wake ids came from.
    /// Mutation: drop `consistency: strong` → RED.
    #[test]
    fn wakes_are_read_back_on_the_writer() {
        let read = super::read_filter(&[vec![1; 32]], Some(5));
        assert_eq!(read["consistency"], "strong");
        assert_eq!(read["ids"], serde_json::json!([hex::encode([1u8; 32])]));
        assert_eq!(read["since"], 5);
        assert_eq!(read["limit"], 1);
    }
}
