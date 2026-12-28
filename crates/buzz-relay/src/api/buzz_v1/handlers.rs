use super::auth::{self, Error};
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
        self, Cursor, FollowChanges, Marker, Page, Removed, Row, RowKind, Select, Totals,
        UnreadMentions, DEFAULT_LIMIT, MAX_LIMIT,
    },
    personal_read::{parse_event_id, FollowPage, ReadIntent, ReadTarget, MAX_INTENTS},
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FollowsQuery {
    /// The `next` of an earlier read: only what changed after it.
    after: Option<u64>,
    limit: Option<usize>,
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
    unread_mentions: Option<&'a UnreadMentions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    follow_changes: Option<FollowChanges>,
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
/// The most `unread_from_person` adds to a serialized row
/// (`,"unread_from_person":false`).
const HUMAN_UNREAD_BYTES: usize = 28;
/// The most `unread_mentions` adds to a response: each quoted id and its
/// comma, and the object around them.
const UNREAD_MENTIONS_BYTES: usize = activity::MAX_UNREAD_MENTIONS * 67 + 64;

impl Shape {
    /// The response limit. A `since` read has room for every changed row's
    /// read anchor, `unread_from_person` field, and the unread mentions on top
    /// of the usual limit, so a delta does not start over only because it
    /// carries them.
    fn limit(self) -> usize {
        match self {
            Shape::Since => {
                auth::MAX_RESPONSE_BYTES
                    + activity::MAX_SINCE_ROWS * (ANCHOR_BYTES + HUMAN_UNREAD_BYTES)
                    + UNREAD_MENTIONS_BYTES
            }
            Shape::Page | Shape::Mentions => auth::MAX_RESPONSE_BYTES,
        }
    }
}

/// The serialized response body, at most `limit` bytes unless a single row
/// is larger. A page too large is cut and continues from `next`; a `since`
/// read too large asks the caller to start over.
fn body(mut page: Page, filter: &str, shape: Shape, limit: usize) -> Result<Vec<u8>, Error> {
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
                unread_mentions: page.unread_mentions.as_ref(),
                follow_changes: page.follow_changes,
            }),
        }
        .map_err(|_| Error::unavailable())?;
        if bytes.len() <= limit || page.rows.len() <= 1 {
            return Ok(bytes);
        }
        if shape == Shape::Since {
            page = Page {
                reset: true,
                ..Page::default()
            };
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
        let shape = match query.select {
            Select::Since(_) => Shape::Since,
            _ => Shape::Page,
        };
        auth::json_response(body(page, &filter, shape, shape.limit())?, shape.limit())
    })
    .await
    .map_err(|_| Error::unavailable())?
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
        auth::json_response(body(page, filter, shape, shape.limit())?, shape.limit())
    })
    .await
    .map_err(|_| Error::unavailable())?
}

/// Read rows and [`release`] them.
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
            state.config.buzz_v1_human_unread_since,
            query,
        )
        .await
        .map_err(|error| match error {
            buzz_db::DbError::InvalidData(_) | buzz_db::DbError::InvalidTimestamp(_) => {
                Error::invalid()
            }
            _ => Error::unavailable(),
        })?;
    release(state, headers, principal, page).await
}

/// Release a page only after admission and the actor's membership of the
/// channel of every row and unread mention are rechecked outside the read's
/// snapshot.
pub(super) async fn release(
    state: &AppState,
    headers: &HeaderMap,
    principal: &auth::Principal,
    page: Page,
) -> Result<Page, Error> {
    let mentioned = page
        .unread_mentions
        .iter()
        .flat_map(|unread| &unread.channels);
    let channels = page
        .rows
        .iter()
        .map(|row| row.channel_id)
        .chain(mentioned.copied())
        .collect();
    recheck_members(state, headers, principal, channels).await?;
    Ok(page)
}

/// Admission, and the actor's membership of every channel in `channels`, as
/// they are now.
async fn recheck_members(
    state: &AppState,
    headers: &HeaderMap,
    principal: &auth::Principal,
    channels: BTreeSet<Uuid>,
) -> Result<(), Error> {
    auth::recheck(state, headers, principal).await?;
    let memberships = state
        .db
        .membership_pairs(
            Scope::Channels(
                principal.tenant.community(),
                channels.iter().copied().collect(),
            ),
            &[principal.actor.to_bytes().to_vec()],
        )
        .await
        .map_err(|_| Error::unavailable())?;
    if memberships.len() != channels.len() {
        return Err(Error::unavailable());
    }
    Ok(())
}

/// The person's thread choices, released as [`read`] releases rows.
async fn read_follows(
    state: &AppState,
    headers: &HeaderMap,
    principal: &auth::Principal,
    after: i64,
    limit: usize,
    roots: Option<&[[u8; 32]]>,
) -> Result<FollowPage, Error> {
    let page = state
        .db
        .personal_thread_follows(
            Scope::User(principal.tenant.community(), principal.actor),
            after,
            limit,
            roots,
        )
        .await
        .map_err(|_| Error::unavailable())?;
    let channels = page
        .follows
        .iter()
        .map(|follow| follow.channel_id)
        .collect();
    recheck_members(state, headers, principal, channels).await?;
    Ok(page)
}

/// `GET /me/follows`: the person's thread choices, in the order they changed.
pub(super) async fn follows(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    query: Result<Query<FollowsQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Error> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let principal = auth::authorize(&state, &slot, &headers, &uri, "GET", None).await?;
        let Query(query) = query.map_err(|_| Error::invalid())?;
        let after = i64::try_from(query.after.unwrap_or(0)).map_err(|_| Error::invalid())?;
        let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(Error::invalid());
        }
        let page = read_follows(&state, &headers, &principal, after, limit, None).await?;
        auth::response(json!(page))
    })
    .await
    .map_err(|_| Error::unavailable())?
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
    let mut followed = BTreeSet::new();
    let mut changed = false;
    for item in batch.intents {
        let Ok(intent) = serde_json::from_value::<ReadIntent>(item) else {
            outcomes.push(json!({"status":"invalid"}));
            continue;
        };
        // A deadline/DB failure after commit is ambiguous, not a false failure.
        // Earlier acknowledged commits survive all later projection/item failures.
        let (outcome, intent_changed, conversation) = tokio::time::timeout_at(
            deadline,
            write_intent(&state, &headers, &principal, &intent),
        )
        .await
        .unwrap_or_else(|_| (json!({"status":"unknown","retryable":true}), false, false));
        if outcome["status"] == "applied" && !applied.contains(intent.target()) {
            applied.push(intent.target().clone());
        }
        if outcome["status"] == "applied" && matches!(intent, ReadIntent::SetFollow { .. }) {
            // An applied intent's root was valid.
            followed.extend(intent.target().root_id.as_deref().and_then(parse_event_id));
        }
        if conversation {
            let channel = ReadTarget {
                channel_id: intent.target().channel_id,
                root_id: None,
            };
            if !applied.contains(&channel) {
                applied.push(channel);
            }
        }
        changed |= intent_changed;
        outcomes.push(outcome);
    }
    // One signal per request that changed read state, to every connection
    // of this person that asked for it, the writing device's included. An
    // `applied` intent that changed nothing tells no other device anything.
    let signal = changed
        .then(|| super::signal::spawn(&state, &principal.tenant, principal.actor))
        .flatten();
    let mut body = json!({ "outcomes": outcomes });
    // The content of the signal that covers this request and no other, so
    // the device that sent it can tell its own.
    if let Some(signal) = signal {
        body["signal"] = json!(signal);
    }
    // Committed outcomes stand even when their rows cannot be read in the
    // remaining budget: omit them. The person's other devices learn of the
    // change from their next `since` read.
    if let Ok(Ok(rows)) =
        tokio::time::timeout_at(deadline, refreshed(&state, &headers, &principal, &applied)).await
    {
        body["rows"] = json!(rows);
    }
    // What each followed thread is now: a newer choice may have stood, and a
    // thread with no reply has no row to say so.
    if !followed.is_empty() {
        let roots: Vec<[u8; 32]> = followed.into_iter().collect();
        let read = read_follows(&state, &headers, &principal, 0, roots.len(), Some(&roots));
        if let Ok(Ok(page)) = tokio::time::timeout_at(deadline, read).await {
            body["follows"] = json!(page.follows);
        }
    }
    auth::response(body)
}

// Preserve earlier committed outcomes while distinguishing a definite denial
// before the transaction from an ambiguous storage/timeout failure. The
// outcome is the wire value. The two flags, which the wire does not carry,
// say whether the intent changed read state and whether it also changed its
// conversation's row.
pub(super) async fn write_intent(
    state: &AppState,
    headers: &HeaderMap,
    principal: &auth::Principal,
    intent: &ReadIntent,
) -> (Value, bool, bool) {
    if let Err(error) = auth::recheck(state, headers, principal).await {
        return (
            if error.terminal_denial() {
                json!({"status":"blocked"})
            } else {
                json!({"status":"unknown","retryable":true})
            },
            false,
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
        Ok(result) => (json!(result.outcome), result.changed, result.conversation),
        Err(_) => (json!({"status":"unknown","retryable":true}), false, false),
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
            unread_from_person: None,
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
        let whole =
            body(page(), &filter, Shape::Page, usize::MAX).unwrap_or_else(|_| panic!("body"));
        assert_eq!(parse(&whole)["rows"].as_array().unwrap().len(), 40);
        assert!(parse(&whole)["next"].is_null());
        let limit = whole.len() / 3;

        // A page keeps the newest rows that fit and continues after the last.
        let cut = body(page(), &filter, Shape::Page, limit).unwrap_or_else(|_| panic!("body"));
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
        let since =
            parse(&body(page(), &filter, Shape::Since, limit).unwrap_or_else(|_| panic!("body")));
        assert_eq!(
            since,
            json!({"rows":[],"removed":[],"totals":null,"next":null,"marker":null,
                "reset":true,"unread_mentions":null})
        );

        // The mention feed is only rows and where they continue, cut the same way.
        let feed =
            parse(&body(page(), "m", Shape::Mentions, limit).unwrap_or_else(|_| panic!("body")));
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
        let with_human = Row {
            unread_from_person: Some(false),
            ..anchored.clone()
        };
        assert!(row_bytes(&with_human) <= row_bytes(&anchored) + HUMAN_UNREAD_BYTES);

        // A `since` read returns every row, each with the largest anchor,
        // `unread_from_person`, and as many unread mentions as it names.
        let since = Shape::Since.limit();
        let mut fullest = Page {
            unread_mentions: Some(UnreadMentions {
                ids: vec!["ab".repeat(32); activity::MAX_UNREAD_MENTIONS],
                after: i64::MIN,
                channels: BTreeSet::new(),
            }),
            follow_changes: Some(FollowChanges {
                after: i64::MAX,
                next: i64::MAX,
                changed: true,
            }),
            ..page(&text, Some(&largest))
        };
        for row in &mut fullest.rows {
            row.unread_from_person = Some(false);
        }
        let bytes = body(fullest, &filter, Shape::Since, since).unwrap_or_else(|_| panic!("body"));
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
        // Each thread intent can also return its conversation's row.
        let rows: Vec<Row> = (0..2 * MAX_INTENTS)
            .map(|i| Row {
                anchor: Some(anchor.clone()),
                ..row(i, &text)
            })
            .collect();
        let outcomes = vec![json!({"status":"unknown","retryable":true}); MAX_INTENTS];
        let body = json!({ "outcomes": outcomes, "rows": rows, "signal": "ab".repeat(16) });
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
