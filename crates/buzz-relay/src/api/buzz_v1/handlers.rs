use super::{
    auth::{self, Error},
    metrics::{
        self as v1_metrics, ActivityReadMode, MarkIntent, MarkOutcome, SinceResetReason,
        UnavailableReason,
    },
};
use crate::state::AppState;
use axum::{
    body::Bytes,
    extract::{OriginalUri, Query, State},
    http::HeaderMap,
    response::Response,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use buzz_db::Scope;
use buzz_db::{
    activity::{
        self, Cursor, Marker, Page, Removed, Row, RowKind, Select, Totals, DEFAULT_LIMIT, MAX_LIMIT,
    },
    personal_read::{parse_event_id, ReadIntent, ReadTarget, MAX_INTENTS},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ActivityQuery {
    /// Comma-separated conversation and thread kinds, the whole list when
    /// absent.
    kinds: Option<String>,
    /// Cursor of the next older page.
    before: Option<String>,
    /// Marker of an earlier read: only what changed.
    since: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MentionsQuery {
    /// Cursor of the next older page.
    before: Option<String>,
    limit: Option<usize>,
    /// Only the mentions not yet read.
    unread: Option<bool>,
}

/// Unique kinds in wire order; `None` when a name is unknown, repeated, or
/// not a kind of the list.
fn parse_kinds(value: Option<&str>) -> Option<Vec<RowKind>> {
    let Some(value) = value else {
        return Some(RowKind::LIST.to_vec());
    };
    let kinds = value
        .split(',')
        .map(RowKind::parse)
        .collect::<Option<BTreeSet<_>>>()?;
    (kinds.len() == value.split(',').count() && !kinds.contains(&RowKind::Mention))
        .then(|| kinds.into_iter().collect())
}

/// What a cursor is bound to: it continues only the listing that issued it.
fn filter_tag(kinds: &[RowKind]) -> String {
    RowKind::ALL
        .iter()
        .enumerate()
        .filter(|(_, kind)| kinds.contains(kind))
        .fold(0u8, |mask, (bit, _)| mask | (1 << bit))
        .to_string()
}

fn encode_cursor(cursor: &Cursor, filter: &str) -> String {
    URL_SAFE_NO_PAD.encode(format!(
        "{}.{}.{}.{filter}",
        cursor.micros, cursor.rank, cursor.id
    ))
}

/// A cursor names a row its listing can hold, at or after 1970: a
/// conversation (rank 0, a channel UUID) or a thread (rank 1, an event id) on
/// the list, a mention (rank 2, an event id) on the feed.
fn decode_cursor(value: &str, filter: &str, ranks: &[u8]) -> Option<Cursor> {
    let text = String::from_utf8(URL_SAFE_NO_PAD.decode(value).ok()?).ok()?;
    let mut parts = text.split('.');
    let cursor = Cursor {
        micros: parts.next()?.parse().ok()?,
        rank: parts.next()?.parse().ok()?,
        id: parts.next()?.to_owned(),
    };
    let valid_id = match cursor.rank {
        0 => Uuid::parse_str(&cursor.id).is_ok(),
        _ => parse_event_id(&cursor.id).is_some(),
    };
    (parts.next()? == filter
        && parts.next().is_none()
        && cursor.micros >= 0
        && ranks.contains(&cursor.rank)
        && valid_id)
        .then_some(cursor)
}

fn parse_page(
    before: Option<String>,
    limit: Option<usize>,
    filter: &str,
    ranks: &[u8],
) -> Option<Paging> {
    let before = match before {
        Some(before) => Some(decode_cursor(&before, filter, ranks)?),
        None => None,
    };
    let limit = limit.map_or(Some(DEFAULT_LIMIT), |limit| {
        (1..=MAX_LIMIT).contains(&limit).then_some(limit)
    })?;
    Some((before, limit))
}

type Paging = (Option<Cursor>, usize);

fn parse_query(query: ActivityQuery) -> Option<(activity::Query, String)> {
    let kinds = parse_kinds(query.kinds.as_deref())?;
    let filter = filter_tag(&kinds);
    let select = match (query.since, query.before) {
        (Some(since), None) if query.limit.is_none() => Select::Since(Marker::parse(&since)?),
        (None, before) => {
            let (before, limit) = parse_page(before, query.limit, &filter, &[0, 1])?;
            Select::Page { before, limit }
        }
        _ => return None,
    };
    Some((activity::Query { kinds, select }, filter))
}

fn parse_mentions(query: MentionsQuery) -> Option<(activity::Query, &'static str)> {
    let unread = query.unread.unwrap_or(false);
    // An unread feed and a full one are different listings.
    let filter = if unread { "mu" } else { "m" };
    let (before, limit) = parse_page(query.before, query.limit, filter, &[2])?;
    let select = Select::Mentions {
        before,
        limit,
        unread,
    };
    let kinds = vec![RowKind::Mention];
    Some((activity::Query { kinds, select }, filter))
}

/// A page of the list, or a `since` read.
#[derive(Serialize)]
struct Listing<'a> {
    rows: &'a [Row],
    removed: &'a [Removed],
    totals: Option<Totals>,
    next: Option<String>,
    marker: Option<String>,
    reset: bool,
}

/// A page of the mention feed: only rows and where they continue.
#[derive(Serialize)]
struct Feed<'a> {
    rows: &'a [Row],
    next: Option<String>,
}

/// What a read answers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Page,
    Since,
    Mentions,
}

/// The most a row's read anchor adds to its serialized row: both ids and the
/// longest `at`.
const ANCHOR_BYTES: usize = 196;

impl Shape {
    /// The response limit. A `since` read has room for every changed row's
    /// read anchor on top of the usual limit, so a delta does not start over
    /// only because its rows carry anchors.
    fn limit(self) -> usize {
        match self {
            Shape::Since => auth::MAX_RESPONSE_BYTES + activity::MAX_SINCE_ROWS * ANCHOR_BYTES,
            Shape::Page | Shape::Mentions => auth::MAX_RESPONSE_BYTES,
        }
    }
}

/// Serialized response body and whether a `since` read had to reset because
/// the serialized payload exceeded its byte limit.
struct SerializedBody {
    bytes: Vec<u8>,
    since_oversize_reset: bool,
}

/// The serialized response body, at most `limit` bytes unless a single row
/// is larger. A page too large is cut and continues from `next`; a `since`
/// read too large asks the caller to start over.
fn body(mut page: Page, filter: &str, shape: Shape, limit: usize) -> Result<SerializedBody, Error> {
    let mut since_oversize_reset = false;
    loop {
        let next = page
            .next
            .as_ref()
            .map(|cursor| encode_cursor(cursor, filter));
        let bytes = match shape {
            Shape::Mentions => serde_json::to_vec(&Feed {
                rows: &page.rows,
                next,
            }),
            Shape::Page | Shape::Since => serde_json::to_vec(&Listing {
                rows: &page.rows,
                removed: &page.removed,
                totals: page.totals,
                next,
                marker: page.marker.map(Marker::encode),
                reset: page.reset,
            }),
        }
        .map_err(|_| Error::unavailable_with(UnavailableReason::Other))?;
        if bytes.len() <= limit || page.rows.len() <= 1 {
            return Ok(SerializedBody {
                bytes,
                since_oversize_reset,
            });
        }
        if shape == Shape::Since {
            page = Page {
                reset: true,
                ..Page::default()
            };
            since_oversize_reset = true;
            continue;
        }
        page.rows.truncate(page.rows.len() / 2);
        page.next = page.rows.last().map(Row::cursor);
    }
}

pub(super) async fn activity(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    query: Result<Query<ActivityQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Error> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let principal = auth::authorize(&state, &slot, &headers, &uri, "GET", None).await?;
        let Query(query) = query.map_err(|_| Error::invalid())?;
        let (query, filter) = parse_query(query).ok_or_else(Error::invalid)?;
        let page = read(&state, &headers, &principal, &query).await?;
        let db_reset = page.reset;
        let shape = match query.select {
            Select::Since(_) => Shape::Since,
            _ => Shape::Page,
        };
        let serialized = body(page, &filter, shape, shape.limit())?;
        let response = auth::json_response(serialized.bytes, shape.limit())?;
        let (mode, reset_reason) = match shape {
            Shape::Since if serialized.since_oversize_reset => {
                (ActivityReadMode::Reset, Some(SinceResetReason::Oversize))
            }
            Shape::Since if db_reset => (ActivityReadMode::Reset, Some(SinceResetReason::Query)),
            Shape::Since => (ActivityReadMode::Since, None),
            Shape::Page | Shape::Mentions => (ActivityReadMode::Fill, None),
        };
        v1_metrics::record_activity_read(mode, reset_reason);
        Ok(response)
    })
    .await
    .map_err(|_| Error::unavailable_with(UnavailableReason::Timeout))?
}

/// `GET /me/mentions`: the person's mentions, newest first.
pub(super) async fn mentions(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    query: Result<Query<MentionsQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Error> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let principal = auth::authorize(&state, &slot, &headers, &uri, "GET", None).await?;
        let Query(query) = query.map_err(|_| Error::invalid())?;
        let (query, filter) = parse_mentions(query).ok_or_else(Error::invalid)?;
        let page = read(&state, &headers, &principal, &query).await?;
        let shape = Shape::Mentions;
        let serialized = body(page, filter, shape, shape.limit())?;
        auth::json_response(serialized.bytes, shape.limit())
    })
    .await
    .map_err(|_| Error::unavailable_with(UnavailableReason::Timeout))?
}

/// Read rows and release them only after admission and the actor's
/// membership of every row's channel are rechecked outside the read's
/// snapshot.
async fn read(
    state: &AppState,
    headers: &HeaderMap,
    principal: &auth::Principal,
    query: &activity::Query,
) -> Result<Page, Error> {
    let page = state
        .db
        .activity(
            principal.tenant.community(),
            &principal.actor,
            state.config.buzz_v1_retention_seconds,
            query,
        )
        .await
        .map_err(|error| match error {
            buzz_db::DbError::InvalidData(_) | buzz_db::DbError::InvalidTimestamp(_) => {
                Error::invalid()
            }
            error => Error::unavailable_with(v1_metrics::classify_db_error(&error)),
        })?;
    auth::recheck(state, headers, principal).await?;
    let channels: Vec<Uuid> = page
        .rows
        .iter()
        .map(|row| row.channel_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let memberships = state
        .db
        .membership_pairs(
            Scope::Channels(principal.tenant.community(), channels.to_vec()),
            &[principal.actor.to_bytes().to_vec()],
        )
        .await
        .map_err(|error| Error::unavailable_with(v1_metrics::classify_db_error(&error)))?;
    if memberships.len() != channels.len() {
        return Err(Error::unavailable_with(UnavailableReason::Other));
    }
    Ok(page)
}

/// Updated rows for the contexts a batch applied to. A context in a channel
/// the actor has not joined has no row.
async fn refreshed(
    state: &AppState,
    headers: &HeaderMap,
    principal: &auth::Principal,
    applied: &[ReadTarget],
) -> Result<Vec<Row>, Error> {
    let mut channels = BTreeSet::new();
    let mut roots = BTreeSet::new();
    for target in applied {
        match target.root_id.as_deref() {
            None => {
                channels.insert(target.channel_id);
            }
            // An applied intent's root was valid.
            Some(root) => roots.extend(parse_event_id(root)),
        }
    }
    if channels.is_empty() && roots.is_empty() {
        return Ok(Vec::new());
    }
    let query = activity::Query {
        kinds: RowKind::LIST.to_vec(),
        select: Select::Ids {
            channels: channels.into_iter().collect(),
            roots: roots.into_iter().collect(),
        },
    };
    Ok(read(state, headers, principal, &query).await?.rows)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    intents: Vec<Value>,
}

pub(super) async fn write(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Result<Response, Error> {
    if body.len() > 64 * 1024 {
        return Err(Error::invalid());
    }
    let principal = auth::authorize(&state, &slot, &headers, &uri, "POST", Some(&body)).await?;
    let batch: Batch = serde_json::from_slice(&body).map_err(|_| Error::invalid())?;
    if batch.intents.is_empty() || batch.intents.len() > MAX_INTENTS {
        return Err(Error::invalid());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut outcomes = Vec::with_capacity(batch.intents.len());
    let mut applied = Vec::new();
    let mut changed = false;
    for item in batch.intents {
        let intent_label = MarkIntent::from_wire_type(item.get("type").and_then(Value::as_str));
        let Ok(intent) = serde_json::from_value::<ReadIntent>(item) else {
            v1_metrics::record_mark(intent_label, MarkOutcome::Invalid);
            outcomes.push(json!({"status":"invalid"}));
            continue;
        };
        // A deadline/DB failure after commit is ambiguous, not a false failure.
        // Earlier acknowledged commits survive all later projection/item failures.
        let (outcome, intent_changed) = tokio::time::timeout_at(
            deadline,
            write_intent(&state, &headers, &principal, &intent),
        )
        .await
        .unwrap_or_else(|_| (json!({"status":"unknown","retryable":true}), false));
        let outcome_label =
            MarkOutcome::from_wire_status(outcome.get("status").and_then(Value::as_str));
        v1_metrics::record_mark(intent_label, outcome_label);
        if outcome_label == MarkOutcome::Applied && !applied.contains(intent.target()) {
            applied.push(intent.target().clone());
        }
        changed |= intent_changed;
        outcomes.push(outcome);
    }
    // One signal per request that changed read state, to every connection
    // of this person that asked for it, the writing device's included. An
    // `applied` intent that changed nothing tells no other device anything.
    if changed {
        super::signal::spawn(&state, &principal.tenant, principal.actor);
    }
    let mut body = json!({ "outcomes": outcomes });
    // Committed outcomes stand even when their rows cannot be read in the
    // remaining budget: omit them. The person's other devices learn of the
    // change from their next `since` read.
    if let Ok(Ok(rows)) =
        tokio::time::timeout_at(deadline, refreshed(&state, &headers, &principal, &applied)).await
    {
        body["rows"] = json!(rows);
    }
    auth::response(body)
}

// Preserve earlier committed outcomes while distinguishing a definite denial
// before the transaction from an ambiguous storage/timeout failure. The
// outcome is the wire value; the flag is whether the intent changed read
// state, which the wire does not say.
pub(super) async fn write_intent(
    state: &AppState,
    headers: &HeaderMap,
    principal: &auth::Principal,
    intent: &ReadIntent,
) -> (Value, bool) {
    if let Err(error) = auth::recheck(state, headers, principal).await {
        return (
            if error.terminal_denial() {
                json!({"status":"blocked"})
            } else {
                json!({"status":"unknown","retryable":true})
            },
            false,
        );
    }
    match state
        .db
        .apply_personal_read_intent(
            Scope::User(principal.tenant.community(), principal.actor),
            intent,
        )
        .await
    {
        Ok(result) => (json!(result.outcome), result.changed),
        Err(_) => (json!({"status":"unknown","retryable":true}), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(kinds: Option<&str>, before: Option<String>) -> ActivityQuery {
        ActivityQuery {
            kinds: kinds.map(str::to_owned),
            before,
            since: None,
            limit: None,
        }
    }

    fn feed(before: Option<String>, unread: bool) -> MentionsQuery {
        MentionsQuery {
            before,
            limit: None,
            unread: unread.then_some(true),
        }
    }

    /// A conversation row with the given preview text, `i` places down.
    fn row(i: usize, text: &str) -> Row {
        let channel = Uuid::from_u128(i as u128 + 1);
        Row {
            kind: RowKind::Channel,
            id: channel.to_string(),
            channel_id: channel,
            root_id: None,
            at: 1_700_000_000 - i as i64,
            preview: Some(activity::Preview {
                id: "ab".repeat(32),
                pubkey: "cd".repeat(32),
                created_at: 1_700_000_000,
                text: text.to_owned(),
            }),
            unread: true,
            state: "default",
            follow: None,
            anchor: None,
            sort_at: 1_700_000_000_000_000 - i as i64,
        }
    }

    #[test]
    fn a_body_too_large_is_cut_or_starts_over() {
        let text = "x".repeat(activity::PREVIEW_CHARS);
        let page = || Page {
            rows: (0..40).map(|i| row(i, &text)).collect(),
            totals: Some(Totals::default()),
            marker: Some(Marker { seq: 3, micros: 5 }),
            ..Page::default()
        };
        let filter = filter_tag(&RowKind::LIST);
        let parse = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
        let whole = body(page(), &filter, Shape::Page, usize::MAX)
            .unwrap_or_else(|_| panic!("body"))
            .bytes;
        assert_eq!(parse(&whole)["rows"].as_array().unwrap().len(), 40);
        assert!(parse(&whole)["next"].is_null());
        let limit = whole.len() / 3;

        // A page keeps the newest rows that fit and continues after the last.
        let cut = body(page(), &filter, Shape::Page, limit).unwrap_or_else(|_| panic!("body"));
        assert!(!cut.since_oversize_reset);
        let cut = cut.bytes;
        assert!(cut.len() <= limit, "{} > {limit}", cut.len());
        let cut = parse(&cut);
        let kept: Vec<&str> = cut["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        assert!(!kept.is_empty() && kept.len() < 40);
        let expected: Vec<String> = (0..kept.len()).map(|i| row(i, &text).id).collect();
        assert_eq!(kept, expected);
        let next = decode_cursor(cut["next"].as_str().unwrap(), &filter, &[0, 1]).unwrap();
        assert_eq!(next, row(kept.len() - 1, &text).cursor());
        assert_eq!(
            (&cut["marker"], &cut["reset"]),
            (&json!("3.5"), &json!(false))
        );

        // A `since` read that does not fit starts over.
        let since_body =
            body(page(), &filter, Shape::Since, limit).unwrap_or_else(|_| panic!("body"));
        assert!(since_body.since_oversize_reset);
        let since = parse(&since_body.bytes);
        assert_eq!(
            since,
            json!({"rows":[],"removed":[],"totals":null,"next":null,"marker":null,
                "reset":true})
        );

        // The mention feed is only rows and where they continue, cut the same way.
        let feed = parse(
            &body(page(), "m", Shape::Mentions, limit)
                .unwrap_or_else(|_| panic!("body"))
                .bytes,
        );
        let mut fields: Vec<&String> = feed.as_object().unwrap().keys().collect();
        fields.sort();
        assert_eq!(fields, ["next", "rows"]);
        assert_eq!(feed["rows"].as_array().unwrap().len(), kept.len());
    }

    #[test]
    fn a_since_read_that_fit_before_anchors_still_fits_with_them() {
        let page = |text: &str, anchor: Option<&activity::Anchor>| Page {
            rows: (0..activity::MAX_SINCE_ROWS)
                .map(|i| Row {
                    anchor: anchor.cloned(),
                    ..row(i, text)
                })
                .collect(),
            totals: Some(Totals::default()),
            marker: Some(Marker {
                seq: i64::MAX,
                micros: i64::MAX,
            }),
            ..Page::default()
        };
        let filter = filter_tag(&RowKind::LIST);
        let size = |page: Page| {
            body(page, &filter, Shape::Since, usize::MAX)
                .unwrap_or_else(|_| panic!("body"))
                .bytes
                .len()
        };

        // Previews as long as fit the response limit without anchors.
        let slack = auth::MAX_RESPONSE_BYTES - size(page("", None));
        let preview_bytes = slack / activity::MAX_SINCE_ROWS;
        let wide = "\u{4e2d}".repeat(preview_bytes / 3);
        let text = wide + &"x".repeat(preview_bytes % 3);
        assert!(text.chars().count() <= activity::PREVIEW_CHARS);

        // The anchor a read row carries pushes them over it.
        let read = activity::Anchor {
            read_through: Some(activity::ReadThrough {
                id: Some("ab".repeat(32)),
                at: 1_700_000_000,
            }),
            unread_from: None,
        };
        assert!(size(page(&text, None)) <= auth::MAX_RESPONSE_BYTES);
        assert!(size(page(&text, Some(&read))) > auth::MAX_RESPONSE_BYTES);

        // No anchor adds more than `ANCHOR_BYTES` to its row.
        let largest = activity::Anchor {
            read_through: Some(activity::ReadThrough {
                id: Some("ab".repeat(32)),
                at: i64::MIN,
            }),
            unread_from: Some("ab".repeat(32)),
        };
        let row_bytes = |row: &Row| serde_json::to_vec(row).unwrap().len();
        let plain = row(0, &text);
        let anchored = Row {
            anchor: Some(largest.clone()),
            ..plain.clone()
        };
        assert!(row_bytes(&anchored) <= row_bytes(&plain) + ANCHOR_BYTES);

        // A `since` read returns every row, each with the largest anchor.
        let since = Shape::Since.limit();
        let serialized = body(page(&text, Some(&largest)), &filter, Shape::Since, since)
            .unwrap_or_else(|_| panic!("body"));
        assert!(!serialized.since_oversize_reset);
        let bytes = serialized.bytes;
        let parsed = serde_json::from_slice::<Value>(&bytes).unwrap();
        assert_eq!(parsed["reset"], json!(false));
        assert_eq!(
            parsed["rows"].as_array().unwrap().len(),
            activity::MAX_SINCE_ROWS
        );
        assert!(auth::json_response(bytes, since).is_ok());
    }

    #[test]
    fn largest_write_response_fits_the_response_limit() {
        // A control character is the longest a preview character serializes.
        let text = "\u{1}".repeat(activity::PREVIEW_CHARS);
        // Every conversation row can carry both ids of its read anchor.
        let anchor = activity::Anchor {
            read_through: Some(activity::ReadThrough {
                id: Some("ab".repeat(32)),
                at: i64::MIN,
            }),
            unread_from: Some("ab".repeat(32)),
        };
        let rows: Vec<Row> = (0..MAX_INTENTS)
            .map(|i| Row {
                anchor: Some(anchor.clone()),
                ..row(i, &text)
            })
            .collect();
        let outcomes = vec![json!({"status":"unknown","retryable":true}); MAX_INTENTS];
        let body = json!({ "outcomes": outcomes, "rows": rows });
        let bytes = serde_json::to_vec(&body).unwrap().len();
        assert!(bytes <= auth::MAX_RESPONSE_BYTES, "{bytes} bytes");
    }

    #[test]
    fn a_cursor_continues_only_the_listing_that_issued_it() {
        let cursor = Cursor {
            micros: 1_700_000_000_123_456,
            rank: 1,
            id: "ab".repeat(32),
        };
        let (_, filter) = parse_query(query(Some("thread,dm"), None)).unwrap();
        let wire = encode_cursor(&cursor, &filter);
        let (parsed, _) = parse_query(query(Some("dm,thread"), Some(wire.clone()))).unwrap();
        assert!(matches!(
            parsed.select,
            Select::Page { before: Some(before), limit: DEFAULT_LIMIT } if before == cursor
        ));
        assert!(parse_query(query(Some("thread"), Some(wire.clone()))).is_none());
        assert!(parse_query(query(None, Some(wire.clone()))).is_none());
        assert!(parse_mentions(feed(Some(wire), false)).is_none());

        // A cursor names a row the list can hold, at or after 1970: a
        // conversation by UUID or a thread by event id, never a mention.
        let (_, filter) = parse_query(query(None, None)).unwrap();
        let accepts = |micros: i64, rank: u8, id: String| {
            let wire = encode_cursor(&Cursor { micros, rank, id }, &filter);
            parse_query(query(None, Some(wire))).is_some()
        };
        let (uuid, event) = (Uuid::nil().to_string(), "ab".repeat(32));
        assert!(accepts(0, 0, uuid.clone()));
        assert!(accepts(0, 1, event.clone()));
        assert!(!accepts(-1, 0, uuid.clone()));
        assert!(!accepts(i64::MIN, 1, event.clone()));
        assert!(!accepts(0, 0, event.clone()));
        assert!(!accepts(0, 1, uuid));
        assert!(!accepts(0, 2, event.clone()));
        assert!(!accepts(0, 3, event));
    }

    #[test]
    fn mentions_are_a_feed_of_their_own() {
        // The list is conversations and threads; a mention is not one of its kinds.
        let (list, _) = parse_query(query(None, None)).unwrap();
        assert_eq!(list.kinds, RowKind::LIST);
        assert!(parse_query(query(Some("mention"), None)).is_none());
        assert!(parse_query(query(Some("thread,mention"), None)).is_none());

        let (page, all) = parse_mentions(MentionsQuery {
            limit: Some(50),
            ..feed(None, false)
        })
        .unwrap();
        assert!(matches!(
            page.select,
            Select::Mentions {
                before: None,
                limit: 50,
                unread: false
            }
        ));
        let (page, unread) = parse_mentions(feed(None, true)).unwrap();
        assert!(matches!(page.select, Select::Mentions { unread: true, .. }));
        // A cursor of the full feed does not continue the unread one, and a
        // mention's cursor names an event.
        let cursor = Cursor {
            micros: 1_700_000_000_123_456,
            rank: 2,
            id: "ab".repeat(32),
        };
        let wire = encode_cursor(&cursor, all);
        assert!(parse_mentions(feed(Some(wire.clone()), false)).is_some());
        assert!(parse_mentions(feed(Some(wire), true)).is_none());
        let channel = Cursor {
            id: Uuid::nil().to_string(),
            ..cursor.clone()
        };
        assert!(parse_mentions(feed(Some(encode_cursor(&channel, unread)), true)).is_none());
        // Nor a thread's, nor one before 1970.
        for forged in [
            Cursor {
                rank: 1,
                ..cursor.clone()
            },
            Cursor {
                micros: -1,
                ..cursor
            },
        ] {
            assert!(parse_mentions(feed(Some(encode_cursor(&forged, all)), false)).is_none());
        }
    }

    #[test]
    fn selectors_are_exclusive_and_bounded() {
        let with = |edit: fn(&mut ActivityQuery)| {
            let mut q = query(None, None);
            edit(&mut q);
            parse_query(q).is_some()
        };
        assert!(with(|q| q.since = Some("3.1700000000000000".into())));
        assert!(!with(|q| q.since = Some("x".into())));
        assert!(!with(|q| {
            q.since = Some("3.1700000000000000".into());
            q.limit = Some(5);
        }));
        assert!(!with(|q| {
            q.since = Some("3.1700000000000000".into());
            q.before = Some("x".into());
        }));
        assert!(with(|q| q.limit = Some(MAX_LIMIT)));
        assert!(!with(|q| q.limit = Some(MAX_LIMIT + 1)));
        assert!(!with(|q| q.limit = Some(0)));
        assert!(!with(|q| q.kinds = Some("channel,channel".into())));
        assert!(!with(|q| q.kinds = Some("sidebar".into())));
    }
}
