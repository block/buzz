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

/// The ordinary filter that reads the caller's recent wakes back, or `None`
/// when they have none.
pub(super) async fn resolve(
    state: &AppState,
    tenant: &TenantContext,
    reader: &nostr::PublicKey,
    filters: &[Value],
) -> Result<Option<Vec<Value>>, (StatusCode, Json<Value>)> {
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
    let ids = group_only_wakes(state, tenant, reader, request.limit as usize)
        .await
        .map_err(|error| {
            tracing::error!(%error, "push wakes read failed");
            api_error(StatusCode::SERVICE_UNAVAILABLE, "push wakes unavailable")
        })?;
    if ids.is_empty() {
        return Ok(None);
    }
    Ok(Some(vec![read_filter(&ids, request.since)]))
}

/// Candidates one page of the outbox read holds; small under test, so the
/// tests' few dozen wakes span several pages.
const PAGE: i64 = if cfg!(test) { 10 } else { 100 };
/// The most pages one read takes. Wakes stay live for an hour, so this bounds
/// a reader who was woken for thousands of direct mentions in that hour.
const MAX_PAGES: usize = 20;

/// The event ids of `reader`'s newest live wakes that do not mention them,
/// at most `limit`. The outbox supplies candidates newest first; one counts
/// only when its stored event is found, is a mention kind, and does not
/// mention the reader by [`mentions_reader`]'s rule alone, so no number of
/// newer direct mentions crowds out an older group mention. Pages until
/// `limit` are found or the candidates run out.
async fn group_only_wakes(
    state: &AppState,
    tenant: &TenantContext,
    reader: &nostr::PublicKey,
    limit: usize,
) -> buzz_db::Result<Vec<Vec<u8>>> {
    let reader_hex = reader.to_hex();
    let scope = buzz_db::Scope::User(tenant.community(), *reader);
    let mut found = Vec::new();
    let mut after = None;
    for _ in 0..MAX_PAGES {
        let page = state
            .db
            .recent_push_wake_event_ids(scope.clone(), after.as_ref(), PAGE)
            .await?;
        let ids: Vec<&[u8]> = page.iter().map(|(_, id)| id.as_slice()).collect();
        let events = state
            .db
            .get_events_by_ids(buzz_db::Scope::Community(tenant.community()), &ids)
            .await?;
        // A candidate counts only when its event is found (not deleted), is
        // a kind a group can be mentioned in, and does not mention the
        // reader: anything else the read-back would drop, so it must not
        // take a place in the limit.
        let keep: std::collections::HashSet<&[u8]> = events
            .iter()
            .filter(|stored| {
                KINDS.contains(&stored.event.kind.as_u16())
                    && !mentions_reader(&stored.event, &reader_hex)
            })
            .map(|stored| stored.event.id.as_bytes().as_slice())
            .collect();
        for (_, id) in &page {
            if keep.contains(id.as_slice()) {
                found.push(id.clone());
                if found.len() == limit {
                    return Ok(found);
                }
            }
        }
        if page.len() < PAGE as usize {
            break;
        }
        after = page.last().cloned();
    }
    Ok(found)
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
