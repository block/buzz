//! Event storage and retrieval.
//!
//! AUTH events (kind 22242) are never stored — they carry bearer tokens.
//! Ephemeral events (kinds 20000–29999) are never stored — Redis pub/sub only.
//! Deduplication is application-layer: ON CONFLICT DO NOTHING.

use chrono::{DateTime, Utc};
use nostr::Event;
use sqlx::{PgPool, QueryBuilder, Row};
use uuid::Uuid;

use buzz_core::kind::{
    event_kind_i32, is_ephemeral, is_parameterized_replaceable, AUTHOR_ONLY_KINDS, KIND_AUTH,
    KIND_CANVAS, KIND_DELETION, KIND_EVENT_REMINDER, KIND_HUDDLE_STARTED, SHARED_GATED_KINDS,
};
use buzz_core::{CommunityId, StoredEvent};
use buzz_datastore_tracing::datastore_span;
use tracing::Instrument as _;

use crate::error::{DbError, Result};
use crate::store::recent_pass::Range;
use crate::{CommunityTx, Db, Scope};

// Compatibility exports preserve the pre-extraction public event-store paths.
pub use crate::reminder::{
    claim_due_reminder_with_stamp, query_due_reminders, release_due_reminder, DueReminder,
    DueReminderKey,
};

/// Largest page [`query_events`] will return when [`EventQuery::max_limit`] is
/// unset — the effective ceiling on any client-requested `limit`.
///
/// This is the value the relay advertises as NIP-11 `limitation.max_limit`, so
/// the advertised ceiling and the enforced one cannot drift.
pub const DEFAULT_MAX_PAGE_LIMIT: i64 = 1_000;

/// NIP-AR revision and removal kinds, whose stable identity is a `d` tag.
pub const ARTIFACT_KINDS: [i32; 2] = [
    buzz_core::kind::KIND_ARTIFACT as i32,
    buzz_core::kind::KIND_ARTIFACT_REMOVAL as i32,
];

/// Optional filters for [`query_events`].
#[derive(Debug, Clone)]
pub struct EventQuery {
    /// Server-resolved community scope.
    pub community_id: CommunityId,
    /// Restrict results to this channel.
    pub channel_id: Option<Uuid>,
    /// Restrict results to these kind values (stored as `i32` in Postgres).
    pub kinds: Option<Vec<i32>>,
    /// Restrict results to events from this pubkey.
    pub pubkey: Option<Vec<u8>>,
    /// Channels outside [`EventQuery::channel_ids`] whose kind:39000
    /// [`EventQuery::reader`] may read: a private authority channel's metadata
    /// for its authority, and for its creator until the authority's first list
    /// (see `Db::group_metadata_channels`). Resolved up front, once per reader,
    /// so the read keeps its `channel_id = ANY(..)` seek. A query that reads
    /// kind:39000 admits those channels' kind:39000 rows and no other kind from
    /// them.
    pub group_metadata_channels: Option<std::sync::Arc<crate::GrantSet>>,
    /// With [`EventQuery::pubkey`] set, also return a channel's member list
    /// (kind:39002) signed by that channel's own membership authority
    /// (NIP-MA). The relay's group-state reads set `pubkey` to the relay key,
    /// which signs every group-state row except an authority channel's list.
    pub authority_lists: bool,
    /// The member lists (kind:39002, NIP-MA) outside [`EventQuery::channel_ids`]
    /// that [`EventQuery::reader`] may read: an authority channel's current
    /// list for its authority, and, for a reader the list removed, that list
    /// alone, bound by its event id (see [`crate::membership_authority::ListGrant`]).
    /// Resolved up front, once per reader, with its member channels, so the
    /// read keeps its `channel_id = ANY(..)` seek. A query that reads
    /// kind:39002 admits those lists and no other kind from their channels.
    pub member_list_grants: Vec<crate::membership_authority::ListGrant>,
    /// Channels outside [`EventQuery::channel_ids`] whose membership requests
    /// and decisions [`EventQuery::reader`] may read in part (see
    /// [`RequestReads`], `Db::request_read_channels`). Resolved up front, once
    /// per reader. A query that reads the request kinds (9000, 9001, 9021,
    /// 9022) or kind:9023 admits those kinds' rows from those channels, as
    /// described there, and no other kind.
    pub request_reads: crate::membership_authority_requests::RequestReads,
    /// Return events created at or after this time.
    pub since: Option<DateTime<Utc>>,
    /// Return events created at or before this time.
    pub until: Option<DateTime<Utc>>,
    /// Maximum number of events to return.
    pub limit: Option<i64>,
    /// Number of events to skip (for pagination).
    pub offset: Option<i64>,
    /// Restrict to events with a `p` tag mentioning this hex pubkey.
    /// Joins against `event_mentions` table (indexed).
    pub p_tag_hex: Option<String>,
    /// Restrict to events with this exact `d_tag` value (NIP-33).
    /// Pushed into SQL via the `idx_events_parameterized` index.
    pub d_tag: Option<String>,
    /// Restrict to events with any of these `d_tag` values (multi-value NIP-33 pushdown).
    /// Used when a filter has multiple `#d` values and targets only NIP-33 kinds.
    pub d_tags: Option<Vec<String>>,
    /// Composite keyset cursor: exclude events at or "after" this (created_at, id) pair.
    /// Used with `until` for stable pagination: events where
    /// `created_at < until OR (created_at = until AND id > before_id)`.
    /// When set, `until` must also be set.
    pub before_id: Option<Vec<u8>>,
    /// When true, restricts results to global events: `channel_id` NULL or
    /// [`HOME_CHANNEL_ID`](crate::HOME_CHANNEL_ID).
    /// Use for endpoints that serve non-channel data (e.g. kind:1 notes) to
    /// defensively prevent leaking channel-scoped events if the ingest
    /// invariant (`is_global_only_kind`) ever changes.
    /// Mutually exclusive with `channel_id`.
    pub global_only: bool,
    /// Restrict results to events from any of these pubkeys (multi-author `IN` pushdown).
    pub authors: Option<Vec<Vec<u8>>>,
    /// Restrict results to events with any of these IDs (multi-id `IN` pushdown).
    pub ids: Option<Vec<Vec<u8>>>,
    /// Restrict results to events with an `e` tag referencing any of these event IDs (hex).
    /// Matched positionally, with JSONB containment as the index prefilter.
    pub e_tags: Option<Vec<String>>,
    /// Restrict results to events with an `a` tag referencing any of these
    /// NIP-01 addresses (`<kind>:<pubkey>:<d>`), so references to an
    /// addressable event can be read across its revisions. Matched
    /// positionally, with JSONB containment as the index prefilter, like
    /// [`EventQuery::e_tags`].
    pub a_tags: Option<Vec<String>>,
    /// Restrict artifact rows ([`ARTIFACT_KINDS`]) to those with a `d` tag
    /// matching any of these values, matched positionally. Their `d_tag`
    /// column is NULL (not NIP-33), so this lets identity lookups match before
    /// SQL `LIMIT`. Rows of other kinds are left to the caller's post-filter.
    pub d_tag_values: Option<Vec<String>>,
    /// Restrict results to events with an exact custom tag pair: a tag whose
    /// first element is the name and second the value, checked positionally
    /// (JSONB containment is only the index prefilter) before SQL `LIMIT`.
    pub custom_tag: Option<(String, String)>,
    /// Restrict results to events that, for every `(name, values)` entry,
    /// have a tag whose name is `name` and whose first value is one of
    /// `values` (NIP-01 tag matching), before SQL `LIMIT`. Entries with no
    /// values are ignored.
    pub tag_values: Vec<(String, Vec<String>)>,
    /// Restrict results to events in any of these channels. By default,
    /// channel-less global events are retained so this can enforce a viewer's
    /// accessible-channel scope without hiding global events. Set
    /// [`EventQuery::channel_ids_include_global`] to `false` for an explicit
    /// multi-channel `#h` filter, which must match only requested channels.
    /// Applied before SQL `LIMIT` so access- and filter-scoped historical pages
    /// have exact exhaustion semantics.
    pub channel_ids: Option<Vec<uuid::Uuid>>,
    /// Whether [`EventQuery::channel_ids`] also retains channel-less global
    /// events. Defaults to `true` for access-scope queries.
    pub channel_ids_include_global: bool,
    /// Override the default page clamp ([`DEFAULT_MAX_PAGE_LIMIT`]). Used by
    /// the COUNT fallback path, which needs to fetch all matching events for
    /// post-filter counting. When None, the default clamp applies.
    pub max_limit: Option<i64>,
    /// The reading user, for the two SQL visibility clauses applied before
    /// ORDER/LIMIT, so a hidden row can neither take a page slot nor reveal
    /// its existence or `created_at` through an empty page.
    /// `event_visible_to_reader` remains the post-filter.
    ///
    /// - [`SHARED_GATED_KINDS`]: only rows this reader wrote or that carry an
    ///   exact `["shared","true"]` tag. `None` leaves them unfiltered.
    /// - [`AUTHOR_ONLY_KINDS`], and NIP-09 deletions whose `k` tag names one:
    ///   only rows this reader wrote. `None` hides them all.
    pub reader: Option<Vec<u8>>,
    /// Check current repository visibility before paging or counting.
    pub git_reader: Option<crate::git_visibility::Reader>,
    /// The channel types whose membership notices (44100/44101) the query may
    /// return: the filter's `#t` values
    /// ([`buzz_core::filter::notice_channel_types`]). `None` means the legacy
    /// types only, so a read path that does not set it never returns a notice
    /// about a type added later, such as a system channel (NIP-CL).
    pub notice_channel_types: Option<Vec<String>>,
    /// Match every event NIP-01 would, never through the narrowed
    /// thread-reply route (see `docs/nips/NIP-CW.md`). Set by reads whose rows
    /// feed an exact COUNT, which must agree with the SQL COUNT path, and by
    /// filters with any `#p` value, which NIP-CW keeps on NIP-01 results.
    pub exact_match: bool,
}

impl EventQuery {
    /// Construct an unconstrained query inside a server-resolved community.
    ///
    /// `community_id` has no safe default. This keeps call sites concise while
    /// making tenant provenance explicit at construction.
    #[must_use]
    pub const fn for_community(community_id: CommunityId) -> Self {
        Self {
            community_id,
            channel_id: None,
            kinds: None,
            pubkey: None,
            group_metadata_channels: None,
            authority_lists: false,
            member_list_grants: Vec::new(),
            request_reads: crate::membership_authority_requests::RequestReads {
                authority_of: Vec::new(),
                involved_in: Vec::new(),
            },
            since: None,
            until: None,
            limit: None,
            offset: None,
            p_tag_hex: None,
            d_tag: None,
            d_tags: None,
            before_id: None,
            global_only: false,
            authors: None,
            ids: None,
            e_tags: None,
            a_tags: None,
            d_tag_values: None,
            custom_tag: None,
            tag_values: Vec::new(),
            channel_ids: None,
            channel_ids_include_global: true,
            max_limit: None,
            reader: None,
            git_reader: None,
            notice_channel_types: None,
            exact_match: false,
        }
    }

    /// The keys this query reads:
    ///
    /// - [`Scope::Channel`] when it names one channel.
    /// - [`Scope::Home`] when it reads only channel-less events
    ///   ([`EventQuery::global_only`]).
    /// - [`Scope::Channels`] when it names a channel list. The list gains
    ///   [`HOME_CHANNEL_ID`](crate::HOME_CHANNEL_ID) when the query keeps
    ///   channel-less events, and the channels of
    ///   [`EventQuery::group_metadata_channels`] when it reads kind:39000.
    /// - [`Scope::Community`] otherwise: the query reads every channel.
    ///
    /// The `Db` query methods require this scope.
    pub fn scope(&self) -> Scope {
        let community = self.community_id;
        if let Some(channel) = self.channel_id {
            return Scope::Channel(community, channel);
        }
        if self.global_only {
            return Scope::Home(community);
        }
        match &self.channel_ids {
            Some(channels) => {
                let mut keys = channels.clone();
                // The kind:39000 arm reads these channels too, so the scope
                // that routes the read names them. The grants beyond the
                // channels already named are found by indexing the smaller
                // side, and with no grants nothing is hashed at all.
                if let Some(grants) = group_metadata_channels(self) {
                    let beyond = crate::grant_set::grants_beyond(&keys, grants);
                    keys.extend(beyond);
                }
                if self.channel_ids_include_global && !keys.contains(&crate::HOME_CHANNEL_ID) {
                    keys.push(crate::HOME_CHANNEL_ID);
                }
                Scope::Channels(community, keys)
            }
            None => Scope::Community(community),
        }
    }

    /// Whether this query's channel scope also admits kind:39002 rows outside
    /// [`EventQuery::channel_ids`], from [`EventQuery::member_list_grants`].
    /// A kind:39002 row the query returns from a channel it does not name was
    /// admitted by the database for that reason alone.
    pub fn admits_member_lists(&self) -> bool {
        self.channel_ids.is_some()
            && self.channel_id.is_none()
            && member_list_grants(self).is_some()
    }

    /// The kinds this query's channel scope admits from channels it does not
    /// name: kind:39000 metadata ([`EventQuery::group_metadata_channels`]),
    /// member lists ([`EventQuery::member_list_grants`]) and the
    /// requests and decisions of [`EventQuery::request_reads`]. A row of one
    /// of those kinds from outside the scope was admitted by the database
    /// for that reason alone.
    pub fn outside_scope(&self) -> OutsideScope {
        let scoped = self.channel_ids.is_some() && self.channel_id.is_none();
        OutsideScope {
            metadata: scoped && group_metadata_channels(self).is_some(),
            lists: scoped && member_list_grants(self).is_some(),
            requests: scoped && request_reads(self).is_some(),
        }
    }
}

/// What a query's channel scope admits from channels it does not name
/// ([`EventQuery::outside_scope`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutsideScope {
    metadata: bool,
    lists: bool,
    requests: bool,
}

impl OutsideScope {
    /// Whether a row of `kind` from outside the scope was admitted.
    pub fn admits(self, kind: u32) -> bool {
        (self.metadata && kind == KIND_GROUP_METADATA)
            || (self.lists && kind == KIND_MEMBER_LIST)
            || (self.requests && is_request_read_kind(kind))
    }
}

/// The kinds of a channel with a membership authority that
/// [`EventQuery::request_reads`] opens: the four requests and the decision.
pub fn is_request_read_kind(kind: u32) -> bool {
    buzz_core::membership_authority::decision::is_request_kind(kind)
        || kind == buzz_core::kind::KIND_NIP29_REQUEST_DECISION
}

pub use crate::reaction::{insert_reaction_event_with_thread_metadata, ReactionEventInsertOutcome};

/// Maximum length for a `d_tag` value (bytes). NIP-33 d-tags are short identifiers;
/// anything beyond this is either a bug or abuse.
pub const D_TAG_MAX_LEN: usize = 1024;

/// Maximum huddle-start content bytes considered by the parent-link lookup.
///
/// The canonical content is a small JSON object containing one UUID. Rejecting
/// oversized candidates keeps a malformed lifecycle event from making audio
/// admission pull large text rows into memory.
const HUDDLE_LINK_CONTENT_MAX_BYTES: i64 = 512;
/// Maximum candidate rows inspected after SQL prefiltering by parent, creator,
/// kind, and UUID substring.
const HUDDLE_LINK_CANDIDATE_LIMIT: i64 = 32;

/// Extract the `d_tag` value for storage.
///
/// For NIP-33 parameterized replaceable events (kind 30000–39999): returns the first
/// `d` tag's value, or `""` if no `d` tag is present (per NIP-33 spec).
/// For all other events: returns `None` (column stays NULL).
pub fn extract_d_tag(event: &Event) -> Option<String> {
    let kind_u32 = event.kind.as_u16() as u32;
    if !is_parameterized_replaceable(kind_u32) {
        return None;
    }
    let val = event
        .tags
        .iter()
        .find_map(|tag| {
            let parts = tag.as_slice();
            if parts.len() >= 2 && parts[0] == "d" {
                Some(parts[1].to_string())
            } else {
                None
            }
        })
        .unwrap_or_default(); // Missing d tag → empty string per NIP-33
    Some(val)
}

/// Extract the `not_before` timestamp for materialization in the `events` table.
///
/// Only applies to `kind:30300` (NIP-ER event reminders). Returns the first
/// valid `not_before` tag value as an `i64` Unix timestamp, or `None` if the
/// event is not a reminder or has no `not_before` tag.
pub fn extract_not_before(event: &Event) -> Option<i64> {
    let kind_u32 = event.kind.as_u16() as u32;
    if kind_u32 != KIND_EVENT_REMINDER {
        return None;
    }
    event.tags.iter().find_map(|tag| {
        let parts = tag.as_slice();
        if parts.len() >= 2 && parts[0] == "not_before" {
            parts[1].parse::<i64>().ok()
        } else {
            None
        }
    })
}

fn huddle_started_content_links(content: &str, ephemeral_channel_id: Uuid) -> bool {
    serde_json::from_str::<serde_json::Value>(content)
        .ok()
        .and_then(|value| {
            value
                .get("ephemeral_channel_id")
                .and_then(serde_json::Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
        })
        .is_some_and(|id| id == ephemeral_channel_id)
}

/// Resolve creator-authenticated parent links for a bounded set of huddle sessions.
///
/// The creator constraint matters: a member of some unrelated channel can post
/// their own kind:48100 event there, but they cannot sign as the creator of the
/// target ephemeral channel. One set-based query replaces the liveness
/// endpoint's former session × parent lookup loop. Malformed historical start
/// content is ignored rather than aborting the complete liveness snapshot.
pub async fn huddle_started_links(
    pool: &PgPool,
    community_id: CommunityId,
    parent_channel_ids: &[Uuid],
    ephemeral_channel_ids: &[Uuid],
) -> Result<Vec<(Uuid, Uuid, Vec<u8>)>> {
    // scope-lint: manual: start.community_id = $1; channels joined on community_id
    if parent_channel_ids.is_empty() || ephemeral_channel_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await?;
    let rows = sqlx::query(
        r#"
        SELECT DISTINCT ON (backing.id)
               backing.id AS session_id,
               start.channel_id AS parent_channel_id,
               backing.created_by
        FROM events start
        JOIN channels backing
          ON backing.community_id = start.community_id
         AND backing.id::text = CASE
             WHEN start.content IS JSON OBJECT
             THEN (start.content::json ->> 'ephemeral_channel_id')
             ELSE NULL
         END
         AND backing.deleted_at IS NULL
        WHERE start.deleted_at IS NULL
          AND start.community_id = $1
          AND start.channel_id = ANY($2)
          AND start.kind = $3
          AND octet_length(start.content) <= $5
          AND backing.id = ANY($4)
          AND start.pubkey = backing.created_by
        ORDER BY backing.id, start.created_at DESC, start.id ASC
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(parent_channel_ids)
    .bind(KIND_HUDDLE_STARTED as i32)
    .bind(ephemeral_channel_ids)
    .bind(HUDDLE_LINK_CONTENT_MAX_BYTES)
    .fetch_all(&mut *connection)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok((
                row.try_get("session_id")?,
                row.try_get("parent_channel_id")?,
                row.try_get("created_by")?,
            ))
        })
        .collect()
}

/// Return whether a creator-signed huddle-start event links a parent channel
/// to the requested ephemeral huddle channel.
pub async fn huddle_started_link_exists(
    pool: &PgPool,
    community_id: CommunityId,
    parent_channel_id: Uuid,
    ephemeral_channel_id: Uuid,
    creator_pubkey: &[u8],
) -> Result<bool> {
    huddle_started_link_exists_with_operation(
        pool,
        community_id,
        parent_channel_id,
        ephemeral_channel_id,
        creator_pubkey,
        crate::observability::WriterOperation::Authorization,
    )
    .await
}

async fn huddle_started_link_exists_with_operation(
    pool: &PgPool,
    community_id: CommunityId,
    parent_channel_id: Uuid,
    ephemeral_channel_id: Uuid,
    creator_pubkey: &[u8],
    operation: crate::observability::WriterOperation,
) -> Result<bool> {
    let mut connection = crate::observability::acquire_writer(pool, operation).await?;
    let uuid_needle = format!("%{}%", ephemeral_channel_id);
    let candidates: Vec<String> = sqlx::query_scalar(
        r#"
        SELECT content
        FROM events
        WHERE deleted_at IS NULL
          AND community_id = $1
          AND channel_id = $2
          AND kind = $3
          AND pubkey = $4
          AND octet_length(content) <= $5
          AND content ILIKE $6
        ORDER BY created_at DESC, id ASC
        LIMIT $7
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(parent_channel_id)
    .bind(KIND_HUDDLE_STARTED as i32)
    .bind(creator_pubkey)
    .bind(HUDDLE_LINK_CONTENT_MAX_BYTES)
    .bind(uuid_needle)
    .bind(HUDDLE_LINK_CANDIDATE_LIMIT)
    .fetch_all(&mut *connection)
    .await?;

    Ok(candidates
        .iter()
        .any(|content| huddle_started_content_links(content, ephemeral_channel_id)))
}

/// Return whether a creator-signed huddle-start event links a parent channel
/// to the requested ephemeral huddle channel — checked inside an open
/// transaction with a shared row lock on matching rows.
///
/// Uses `SELECT ... FOR SHARE` so any concurrent `soft_delete_event_and_update_thread()` that
/// attempts `UPDATE events SET deleted_at = NOW() WHERE ...` on the same row
/// must wait until this transaction commits or rolls back. This makes the
/// re-read authoritative against concurrent deletion — "visibility" alone
/// (i.e. a plain SELECT) is insufficient under READ COMMITTED because deletion
/// can commit between the SELECT and the join commit in the same transaction.
///
/// Uses `tx.as_mut()` so the lock participates in the caller's transaction.
/// A `false` return means the link was deleted or was never inserted, and the
/// caller should abort the surrounding transaction.
pub async fn huddle_started_link_exists_in_transaction(
    tx: &mut CommunityTx,
    parent_channel_id: Uuid,
    ephemeral_channel_id: Uuid,
    creator_pubkey: &[u8],
) -> Result<bool> {
    let community_id = tx.community();
    let uuid_needle = format!("%{}%", ephemeral_channel_id);
    let candidates: Vec<String> = sqlx::query_scalar(
        r#"
        SELECT content
        FROM events
        WHERE deleted_at IS NULL
          AND community_id = $1
          AND channel_id = $2
          AND kind = $3
          AND pubkey = $4
          AND octet_length(content) <= $5
          AND content ILIKE $6
        ORDER BY created_at DESC, id ASC
        LIMIT $7
        FOR SHARE
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(parent_channel_id)
    .bind(KIND_HUDDLE_STARTED as i32)
    .bind(creator_pubkey)
    .bind(HUDDLE_LINK_CONTENT_MAX_BYTES)
    .bind(uuid_needle)
    .bind(HUDDLE_LINK_CANDIDATE_LIMIT)
    .fetch_all(tx.conn())
    .await?;

    Ok(candidates
        .iter()
        .any(|content| huddle_started_content_links(content, ephemeral_channel_id)))
}

/// Insert a Nostr event. Rejects AUTH and ephemeral kinds.
///
/// This raw-pool helper does not start application push production. Serving
/// callers should use [`Db::insert_event`] with a configured [`Db`].
///
/// Returns `(StoredEvent, was_inserted)` — `was_inserted` is `false` on duplicate.
pub async fn insert_event(
    pool: &PgPool,
    community_id: CommunityId,
    event: &Event,
    channel_id: Option<Uuid>,
) -> Result<(StoredEvent, bool)> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::channel_or_home(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let result = insert_event_in_transaction(&mut tx, event, channel_id).await?;
    tx.commit().await?;
    Ok(result)
}

/// Insert a Nostr event in a caller-owned admitted transaction, scoped to the
/// transaction's community.
///
/// This is the transaction-composition seam for callers that must keep the
/// event insert open while performing related work. The caller owns commit or
/// rollback. On error, roll back or drop the transaction: the event row may
/// already have been inserted before the app floor check rejected it.
pub async fn insert_event_in_transaction(
    tx: &mut CommunityTx,
    event: &Event,
    channel_id: Option<Uuid>,
) -> Result<(StoredEvent, bool)> {
    let result = insert_event_on(tx, event, channel_id).await?;
    if result.1 {
        crate::operator_listener::enqueue_mentions_in_transaction(tx, event).await?;
    }
    Ok(result)
}

async fn insert_event_on(
    tx: &mut CommunityTx,
    event: &Event,
    channel_id: Option<Uuid>,
) -> Result<(StoredEvent, bool)> {
    let community_id = tx.community();
    let kind_u16 = event.kind.as_u16();
    let kind_u32 = u32::from(kind_u16);

    if kind_u32 == KIND_AUTH {
        return Err(DbError::AuthEventRejected);
    }
    if is_ephemeral(kind_u32) {
        return Err(DbError::EphemeralEventRejected(kind_u16));
    }

    let id_bytes = event.id.as_bytes();
    let pubkey_bytes = event.pubkey.to_bytes();
    let sig_bytes = event.sig.serialize();
    let tags_json = serde_json::to_value(&event.tags)?;
    // Cast chain: nostr Kind (u16) → i32 (Postgres INT column). Safe: all Buzz kinds fit in i32.
    let kind_i32 = event_kind_i32(event);
    let created_at_secs = event.created_at.as_secs() as i64;
    let created_at = DateTime::from_timestamp(created_at_secs, 0)
        .ok_or(DbError::InvalidTimestamp(created_at_secs))?;
    let received_at = Utc::now();
    let d_tag = extract_d_tag(event);
    let not_before = extract_not_before(event);
    crate::channel_members::guard_channel_roster_event(tx, kind_i32, channel_id, &tags_json)
        .await?;
    let result = sqlx::query(
        r#"
        INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id, d_tag, not_before)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
        ON CONFLICT DO NOTHING
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(id_bytes.as_slice())
    .bind(pubkey_bytes.as_slice())
    .bind(created_at)
    .bind(kind_i32)
    .bind(&tags_json)
    .bind(&event.content)
    .bind(sig_bytes.as_slice())
    .bind(received_at)
    .bind(crate::channel_to_db(channel_id))
    .bind(d_tag.as_deref())
    .bind(not_before)
    .execute(tx.conn())
    .await?;

    let was_inserted = result.rows_affected() > 0;
    if was_inserted {
        crate::replica_fence::guard_event_created_at_floor(tx, created_at, channel_id).await?;
        crate::store::event_follow_up::after_admitted_insert(
            tx,
            id_bytes.as_slice(),
            created_at,
            kind_i32,
            channel_id,
        )
        .await?;
        crate::store::activity::stage(tx, event, created_at, received_at, channel_id, None);
    }

    Ok((
        StoredEvent::with_received_at(event.clone(), received_at, channel_id, true),
        was_inserted,
    ))
}

/// Query events with optional filters. Results ordered by `created_at DESC`.
///
/// Uses `QueryBuilder` for dynamic filter composition — avoids string concatenation
/// while keeping all user values in bind parameters.
pub async fn query_events(pool: &PgPool, q: &EventQuery) -> Result<Vec<StoredEvent>> {
    query_events_with_operation(
        pool,
        q,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await
}

pub(crate) async fn query_events_with_operation(
    pool: &PgPool,
    q: &EventQuery,
    operation: crate::observability::WriterOperation,
) -> Result<Vec<StoredEvent>> {
    if let Some(answer) = answer_without_db(q) {
        return answer;
    }
    let mut conn = crate::observability::acquire_writer(pool, operation).await?;
    query_events_on(&mut conn, q, ReadDeadline::PerRead).await
}

/// [`query_events`] on a specific session — the replica-routing path runs
/// follow-up (aux) queries on the exact reader connection whose heartbeat
/// observation proved coverage for the page they annotate.
pub(crate) async fn query_events_on(
    conn: &mut sqlx::PgConnection,
    q: &EventQuery,
    deadline: ReadDeadline,
) -> Result<Vec<StoredEvent>> {
    if let Some(answer) = answer_without_db(q) {
        return answer;
    }

    // A nested parent's replies are recorded under the thread's root, so only
    // a top-level target takes the thread route.
    let root = match thread_reply_root(q) {
        Some(root) if !is_recorded_reply(conn, q, &root, deadline).await? => Some(root),
        _ => None,
    };
    // Thread-reply reads must be planned with their root: a cached generic
    // plan sorts every reply of a large thread. Tag and `#d` matches likewise.
    let persistent = !plans_with_bound_values(q) && root.is_none();
    let limit = page_limit(q);
    // Recent-first (see `recent_pass`): the newest partitions answer a page
    // that fills there; older rows are read only for what is still missing.
    // A thread-reply read is a `#e` lookup, which is never split.
    let rows = match (root, recent_pass_split(q, Utc::now())) {
        (Some(root), _) => {
            let mut qb = build_thread_reply_sql(q, root);
            fetch_with_read_deadline(conn, qb.build().persistent(persistent), deadline).await?
        }
        (None, None) => {
            let mut qb = build_query_events_sql(q, Range::All, limit);
            fetch_with_read_deadline(conn, qb.build().persistent(persistent), deadline).await?
        }
        (None, Some(split)) => {
            let mut read = ReadTransaction::begin(conn, deadline).await?;
            let mut rows = Vec::new();
            let mut pass = Some((Range::Recent(split), limit));
            while let Some((range, pass_limit)) = pass {
                let mut qb = build_query_events_sql(q, range, pass_limit);
                rows.extend(read.fetch(qb.build().persistent(persistent)).await?);
                pass = crate::store::recent_pass::next(range, rows.len(), limit);
            }
            read.finish().await?;
            rows
        }
    };

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(ev) = row_to_stored_event(row)? {
            out.push(ev);
        }
    }
    Ok(out)
}

/// The result of `q` when its shape alone decides it: an invalid query, or one
/// that matches nothing. Every entry point checks this before it takes a
/// connection, so a match-nothing read (a NIP-01 `limit: 0` live REQ, say)
/// costs no pool acquire.
pub(crate) fn answer_without_db(q: &EventQuery) -> Option<Result<Vec<StoredEvent>>> {
    // Composite cursor requires both halves.
    if q.before_id.is_some() && q.until.is_none() {
        return Some(Err(DbError::InvalidData(
            "before_id requires until to be set".to_string(),
        )));
    }

    // global_only and channel_id are mutually exclusive.
    if q.global_only && q.channel_id.is_some() {
        return Some(Err(DbError::InvalidData(
            "global_only and channel_id are mutually exclusive".to_string(),
        )));
    }

    // A zero page, or an empty list, means "match nothing". So does a read of
    // ephemeral kinds alone, which [`insert_event_on`] never stores.
    let matches_nothing = page_limit(q) == 0
        || q.kinds.as_deref().is_some_and(|kinds| {
            let ephemeral = |kind: &i32| u32::try_from(*kind).is_ok_and(is_ephemeral);
            kinds.iter().all(ephemeral)
        })
        || q.authors.as_deref().is_some_and(|a| a.is_empty())
        || q.ids.as_deref().is_some_and(|i| i.is_empty())
        || q.e_tags.as_deref().is_some_and(|e| e.is_empty())
        || q.a_tags.as_deref().is_some_and(|a| a.is_empty());
    matches_nothing.then(|| Ok(vec![]))
}

/// Where to split `q` ([`crate::store::recent_pass`]), or `None` to read it
/// whole. Lookups by id, `e`, `a` or `d` tag, and fetch-everything
/// reads (`max_limit`, the COUNT fallback) match a fixed set of rows wherever
/// they sit, so a recent pass rarely fills their page. An `OFFSET` skips rows
/// on both sides of the floor, so its split point is unknown.
///
/// An artifact lookup ([`artifact_head_keys`]) probes its events by id alone,
/// in every partition, so a recent `since` still gives it the recent pass: that
/// is then the whole read, and its literal bounds prune the probes.
pub(super) fn recent_pass_split(
    q: &EventQuery,
    now: DateTime<Utc>,
) -> Option<crate::store::recent_pass::Split> {
    let lookup = q.offset.is_some_and(|o| o > 0)
        || q.ids.is_some()
        || q.e_tags.is_some()
        || q.a_tags.is_some()
        || q.d_tag.is_some()
        || q.d_tags.is_some()
        || q.d_tag_values.is_some()
        || q.max_limit.is_some();
    let split = crate::store::recent_pass::split_for(now, q.kinds.as_deref(), q.since, q.until);
    if lookup {
        return split.filter(|split| !split.older && artifact_head_keys(q).is_some());
    }
    split
}

/// The `LIMIT` [`query_events_on`] applies: the requested page, clamped.
pub(crate) fn page_limit(q: &EventQuery) -> i64 {
    q.limit
        .unwrap_or(100)
        .min(q.max_limit.unwrap_or(DEFAULT_MAX_PAGE_LIMIT))
}

/// Whether `q` filters inside a MATERIALIZED CTE and sorts/limits outside it:
/// any `#e` or `#a` read. With `ORDER BY created_at LIMIT n` in the same
/// scope, the planner overestimates matches and walks each partition's pkey
/// backward, testing every community row against the reference set; the
/// fence keeps it on the GIN tags index.
fn reference_tag_fence(q: &EventQuery) -> bool {
    q.e_tags.is_some() || q.a_tags.is_some()
}

/// Generic SQL for [`query_events_on`], after [`answer_without_db`]: the rows
/// of `q` inside `range` (see [`crate::store::recent_pass`]), at most
/// `limit_val`.
pub(crate) fn build_query_events_sql(
    q: &EventQuery,
    range: Range,
    limit_val: i64,
) -> QueryBuilder<sqlx::Postgres> {
    // scope-lint: manual: both branches bind e.community_id; helpers add only correlated filters
    let offset_val = q.offset.unwrap_or(0);

    let reference_tag_fence = reference_tag_fence(q);
    let per_channel = per_channel_scope(q);
    let mut qb: QueryBuilder<sqlx::Postgres> = if let Some(ref p_hex) = q.p_tag_hex {
        // Join against event_mentions for #p-filtered queries (indexed).
        let mut b = QueryBuilder::new(if reference_tag_fence {
            "WITH m AS MATERIALIZED ("
        } else {
            ""
        });
        b.push(
            "SELECT e.id, e.pubkey, e.created_at, e.kind, e.tags, e.content, \
             e.sig, e.received_at, e.channel_id \
             FROM events e \
             INNER JOIN event_mentions m ON ",
        );
        push_mention_join(&mut b, q, p_hex);
        b
    } else {
        // scope-lint: manual: binds community_id on events; the per-channel lateral reads only unnest
        let mut b = QueryBuilder::new(if reference_tag_fence {
            "WITH m AS MATERIALIZED ("
        } else {
            ""
        });
        if let Some(ids) = per_channel {
            b.push("SELECT e.* FROM (SELECT DISTINCT unnest(")
                .push_bind(ids.to_vec())
                .push("::uuid[]) AS ch) c CROSS JOIN LATERAL (");
        }
        b.push("SELECT id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id");
        push_events_source(&mut b, q, range);
        b.push(" WHERE community_id = ")
            .push_bind(q.community_id.as_uuid());
        b.push(" AND deleted_at IS NULL");
        b
    };

    // Use unqualified column names when no join, qualified when joined.
    let col_prefix = if q.p_tag_hex.is_some() { "e." } else { "" };
    push_event_filters(&mut qb, col_prefix, q);
    if let Some(reader) = q.git_reader.as_ref() {
        let table = col_prefix.strip_suffix('.').unwrap_or("events");
        crate::git_visibility::push_filter(&mut qb, table, reader);
    }
    // A per-channel read scopes each lateral to one channel of the set.
    if per_channel.is_some() {
        qb.push(" AND channel_id = c.ch");
    } else if let Some(ids) = unnested_channel_scope(q) {
        push_unnested_channel_scope(&mut qb, q, ids);
    } else {
        push_channel_scope(&mut qb, col_prefix, q);
    }
    // A `#p` read binds its time bounds on the mention row only, and repeats
    // the recent pass's literal range on `e` (see `push_mention_join`).
    let (created, id) = if q.p_tag_hex.is_some() {
        ("m.event_created_at", "m.event_id")
    } else {
        ("created_at", "id")
    };
    push_time_bounds(&mut qb, created, id, q);
    if let Some(bound) = range.predicate(created) {
        qb.push(bound);
    }
    if let Some(bound) = range
        .predicate("e.created_at")
        .filter(|_| q.p_tag_hex.is_some())
    {
        qb.push(bound);
    }

    // Composite ordering for deterministic pagination across ALL callers of
    // query_events (WebSocket REQ, REST endpoints, canvas, notes, etc.).
    // The `id ASC` tiebreaker ensures stable results when events share the
    // same second.  No existing index covers this trailing column — Postgres
    // sorts in memory, which is fine at current scale.  If query performance
    // degrades, add a composite index like `(pubkey, kind, created_at DESC, id ASC)`.
    if reference_tag_fence {
        qb.push(") SELECT * FROM m ORDER BY created_at DESC, id ASC LIMIT ");
    } else if per_channel.is_some() {
        qb.push(" ORDER BY created_at DESC, id ASC LIMIT ")
            .push_bind(limit_val)
            .push(") e ORDER BY e.created_at DESC, e.id ASC LIMIT ");
    } else {
        qb.push(format!(
            " ORDER BY {col_prefix}created_at DESC, {col_prefix}id ASC LIMIT "
        ));
    }
    qb.push_bind(limit_val);
    qb.push(" OFFSET ").push_bind(offset_val);
    qb
}

// scope-lint: manual: pushes tests on the caller's events row; the artifact_heads subquery joins on community_id
/// AND every [`EventQuery`] predicate except the community, the `deleted_at`
/// test, the channel scope (`push_channel_scope`), the time bounds
/// (`push_time_bounds`) and the `#p` join, on columns qualified by
/// `col_prefix` (`""` or `"e."`).
fn push_event_filters(qb: &mut QueryBuilder<sqlx::Postgres>, col_prefix: &str, q: &EventQuery) {
    // Generic reads return only current artifact revisions, including delete
    // tombstones; explicit revision IDs also read earlier revisions.
    if q.ids.is_none() {
        let table = col_prefix.strip_suffix('.').unwrap_or("events");
        qb.push(format!(" AND NOT ({table}.kind = 45010 AND NOT EXISTS (SELECT 1 FROM artifact_heads ah WHERE ah.community_id={table}.community_id AND ah.event_id={table}.id))"));
    }
    push_notice_visibility(qb, col_prefix, q);

    push_channel_test(qb, col_prefix, q);

    if let Some(ks) = q.kinds.as_deref().filter(|k| !k.is_empty()) {
        qb.push(format!(" AND {col_prefix}kind IN ("));
        let mut sep = qb.separated(", ");
        for k in ks {
            sep.push_bind(*k);
        }
        qb.push(")");
    }

    push_pubkey_filter(qb, col_prefix, q);

    // Multi-author IN pushdown (mutually exclusive with single pubkey in practice).
    if let Some(ref authors) = q.authors {
        if !authors.is_empty() {
            qb.push(format!(" AND {col_prefix}pubkey IN ("));
            let mut sep = qb.separated(", ");
            for a in authors {
                sep.push_bind(a.clone());
            }
            qb.push(")");
        }
    }

    // Multi-id IN pushdown.
    if let Some(ref ids) = q.ids {
        if !ids.is_empty() {
            qb.push(format!(" AND {col_prefix}id IN ("));
            let mut sep = qb.separated(", ");
            for id in ids {
                sep.push_bind(id.clone());
            }
            qb.push(")");
        }
    }

    // e-tag pushdown: exact positional match with a JSONB containment
    // prefilter, tags @> ANY('[["e","<hex>"]]', ...). Served by idx_events_tags_gin
    // (GIN, jsonb_path_ops — migrations/0004): the channel-window aux closure
    // fans this out once per retained row, which made unindexed containment
    // the dominant scroll-back cost (~1.7s/page on staging).
    if let Some(ref e_tags) = q.e_tags {
        if !e_tags.is_empty() {
            qb.push(" AND ");
            push_exact_tag_match(qb, col_prefix, "e", e_tags);
        }
    }

    // a-tag pushdown: the same exact match and GIN prefilter as `#e`.
    if let Some(ref a_tags) = q.a_tags {
        if !a_tags.is_empty() {
            qb.push(" AND ");
            push_exact_tag_match(qb, col_prefix, "a", a_tags);
        }
    }

    push_artifact_d_tag_predicate(qb, col_prefix, q);

    if let Some((ref name, ref value)) = q.custom_tag {
        qb.push(" AND ");
        push_exact_tag_match(qb, col_prefix, name, std::slice::from_ref(value));
    }

    push_tag_value_filters(qb, col_prefix, &q.tag_values);

    push_d_tag_filter(qb, col_prefix, q);

    // Shared-gated visibility pushdown: exclude SHARED_GATED_KINDS events that
    // are neither authored by the reader nor explicitly shared.  Applied BEFORE
    // ORDER/LIMIT so that a page of newer private events does not push visible
    // shared ones off the end of the result set (the catalog query pattern).
    //
    // Clause: AND (kind NOT IN (30175, 30178) OR pubkey = $reader
    //              OR <exact ["shared","true",...] tag>)
    //
    // The shared match is positional, like the other tag pushdowns: plain
    // containment would admit a private event carrying ["x","shared","true"],
    // which then wastes a page slot before the post-filter drops it.
    if let Some(reader_bytes) = q.reader.as_ref().filter(|_| {
        q.kinds.as_deref().is_none_or(|ks| {
            ks.iter()
                .any(|k| SHARED_GATED_KINDS.iter().any(|s| *s as i32 == *k))
        })
    }) {
        qb.push(format!(" AND ({col_prefix}kind NOT IN ("));
        let mut sep = qb.separated(", ");
        for kind in SHARED_GATED_KINDS {
            sep.push_bind(*kind as i32);
        }
        qb.push(format!(") OR {col_prefix}pubkey = "));
        qb.push_bind(reader_bytes.clone());
        qb.push(" OR ");
        push_exact_tag_match(qb, col_prefix, "shared", &["true".to_owned()]);
        qb.push(")");
    }
    push_author_only_visibility(qb, col_prefix, q);
    push_authority_pending_only(qb, col_prefix, q);
    push_current_list_only(qb, col_prefix, q);
}

/// Kinds whose single-root `#e` history read is answered from
/// `thread_metadata`: channel messages, whose clients always mark the root
/// with NIP-10 `root`/`reply` tags.
const THREAD_REPLY_KINDS: [i32; 2] = [
    buzz_core::kind::KIND_STREAM_MESSAGE as i32,
    buzz_core::kind::KIND_STREAM_MESSAGE_V2 as i32,
];

/// The candidate thread root of a "replies to this message" read: one channel,
/// one lowercase-hex `#e` value, only [`THREAD_REPLY_KINDS`], no `#p` join, no
/// author or id selector, and not an [`EventQuery::exact_match`] read.
/// [`query_events_on`] takes the thread route only when the target is not
/// itself a recorded reply (see [`is_recorded_reply`]).
///
/// Author and id selectors stay generic: the route tests them per reply, so an
/// author with no reply in a hot thread walks the whole thread, while the
/// generic read narrows by author first.
///
/// The generic `#e` read gathers every event that tags the root before it can
/// sort and keep a page, so a root with hundreds of thousands of replies cost
/// seconds per page. `thread_metadata` lists a root's replies newest-first in
/// `idx_thread_metadata_window`, so the page costs the same at any thread size.
///
/// The relay writes a `thread_metadata` row only for an event whose NIP-10
/// `reply` marker resolves to a valid ancestry. A message that names the root
/// only in a bare, `mention` or lone `root` `e` tag still matches NIP-01 `#e`,
/// but this read omits it (see `docs/nips/NIP-CW.md`).
fn thread_reply_root(q: &EventQuery) -> Option<Vec<u8>> {
    let [root] = q.e_tags.as_deref()? else {
        return None;
    };
    let kinds = q.kinds.as_deref()?;
    let routable = q.channel_id.is_some()
        && !q.exact_match
        && q.p_tag_hex.is_none()
        && q.pubkey.is_none()
        && q.authors.is_none()
        && q.ids.is_none()
        && !kinds.is_empty()
        && kinds.iter().all(|k| THREAD_REPLY_KINDS.contains(k))
        && root.len() == 64
        && root.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    routable.then(|| hex::decode(root).ok()).flatten()
}

/// Whether `id` is itself a reply. Its own replies are recorded under the
/// thread's root, so a read for them must take the generic path.
///
/// A message gains a `thread_metadata` row when it is recorded as a reply, or
/// as a depth-0 stub (no root) once something replies to it. A stub usually
/// marks a root, but ingest also stubs a reply that has no row of its own and
/// recovers its ancestry from its NIP-10 tags, so a stub is a root only when
/// the message's own markers do not resolve to a reply. No row means nothing
/// has replied to it. One probe of `idx_thread_metadata_event_id`.
async fn is_recorded_reply(
    conn: &mut sqlx::PgConnection,
    q: &EventQuery,
    id: &[u8],
    deadline: ReadDeadline,
) -> Result<bool> {
    // scope-lint: manual: tm.community_id = bind; events joined on community_id
    let mut qb = QueryBuilder::new(
        "SELECT tm.root_event_id IS NOT NULL AS has_root, e.tags FROM thread_metadata tm \
         LEFT JOIN events e ON e.community_id = tm.community_id \
         AND e.created_at = tm.event_created_at AND e.id = tm.event_id \
         WHERE tm.community_id = ",
    );
    qb.push_bind(q.community_id.as_uuid())
        .push(" AND tm.event_id = ")
        .push_bind(id.to_vec())
        // One id can carry a reply row and a stub with a fallback timestamp;
        // prefer the row that answers the question.
        .push(" ORDER BY (tm.root_event_id IS NOT NULL) DESC, (e.id IS NOT NULL) DESC LIMIT 1");
    let rows = fetch_with_read_deadline(conn, qb.build().persistent(true), deadline).await?;
    let Some(row) = rows.first() else {
        return Ok(false);
    };
    if row.try_get::<bool, _>("has_root")? {
        return Ok(true);
    }
    let tags: Option<serde_json::Value> = row.try_get("tags")?;
    let tags: Vec<Vec<String>> = tags
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| DbError::InvalidData("invalid message tags".into()))?
        .unwrap_or_default();
    let markers = buzz_core::nip10::parse_thread_markers_from_parts(tags.iter().map(Vec::as_slice));
    Ok(markers.resolve().is_some())
}

/// SQL for thread-route reads: walk the root's replies newest-first
/// in `idx_thread_metadata_window`, fetch each event by primary key, and apply
/// every query predicate (the `#e` match included) before `LIMIT`. The page
/// is a subset of the generic read's, in the same order.
fn build_thread_reply_sql(q: &EventQuery, root: Vec<u8>) -> QueryBuilder<sqlx::Postgres> {
    // scope-lint: manual: tm.community_id = bind; events lateral joined on community_id
    let mut qb = QueryBuilder::new(
        "SELECT e.id, e.pubkey, e.created_at, e.kind, e.tags, e.content, e.sig, e.received_at, \
         e.channel_id FROM thread_metadata tm \
         JOIN LATERAL (SELECT e.community_id, e.id, e.pubkey, e.created_at, e.kind, e.tags, \
         e.content, e.sig, e.received_at, e.channel_id, e.d_tag, e.deleted_at FROM events e \
         WHERE e.community_id = tm.community_id AND e.created_at = tm.event_created_at \
         AND e.id = tm.event_id LIMIT 1) e ON true WHERE tm.community_id = ",
    );
    qb.push_bind(q.community_id.as_uuid());
    qb.push(" AND tm.root_event_id = ").push_bind(root);
    // Bind the time window and keyset cursor on `tm` so the index scan is a
    // range; the lateral join copies them to `e`.
    push_time_bounds(&mut qb, "tm.event_created_at", "tm.event_id", q);
    qb.push(" AND e.deleted_at IS NULL");
    push_event_filters(&mut qb, "e.", q);
    push_channel_scope(&mut qb, "e.", q);
    qb.push(" ORDER BY tm.event_created_at DESC, tm.event_id ASC LIMIT ");
    qb.push_bind(page_limit(q));
    qb.push(" OFFSET ").push_bind(q.offset.unwrap_or(0));
    qb
}

/// Most candidate rows a per-channel read ([`per_channel_scope`]) may fetch:
/// channels in the set × page limit.
///
/// A per-channel read fetches up to `n` rows from every channel, where the set
/// read stops once the page fills. 128 busy channels at `limit 500` fetched
/// 64,000 rows (114 ms) where the set read fetched 500 (2.3 ms), and the
/// larger plan cost turned on JIT (about 0.9 s). At 7,500 candidates the
/// per-channel read was still faster than the set read and stayed under the
/// JIT threshold. Above the budget the set read runs as before.
const PER_CHANNEL_CANDIDATE_BUDGET: usize = 8_192;

/// The channels of a read that takes them one at a time: an explicit `#h` set
/// (no global events), without a `#p` join, reference-tag fence
/// ([`reference_tag_fence`]), artifact lookup ([`artifact_head_keys`]) or
/// offset, whose channels × page limit fit [`PER_CHANNEL_CANDIDATE_BUDGET`].
///
/// `channel_id = ANY($set) ORDER BY created_at DESC LIMIT n` leaves the
/// planner to guess how many rows the set matches. With the ids as literals
/// (the custom plans a prepared statement runs first) it overestimates a quiet
/// set, walks each partition's pkey backward and tests every community row
/// until the page fills or the partition ends; the inflated cost adds JIT too.
/// The cold unread repair (every joined channel, no `since`) is that read.
/// Reading each channel through `idx_events_community_channel_created` up to
/// `n` rows, then keeping the newest `n` of those, returns the same page,
/// since every row of the overall top `n` is in its own channel's top `n`.
/// At most distinct channels × `n` candidates reach the outer sort, whatever
/// the statistics say; how many index entries each channel scans for them
/// still depends on the other predicates.
fn per_channel_scope(q: &EventQuery) -> Option<&[Uuid]> {
    let ids = q.channel_ids.as_deref().filter(|ids| !ids.is_empty())?;
    let eligible = !q.channel_ids_include_global
        && q.channel_id.is_none()
        && !q.global_only
        && q.p_tag_hex.is_none()
        && group_metadata_channels(q).is_none()
        && member_list_grants(q).is_none()
        && request_reads(q).is_none()
        && !reference_tag_fence(q)
        && artifact_head_keys(q).is_none()
        && q.offset.unwrap_or(0) == 0
        && usize::try_from(page_limit(q))
            .is_ok_and(|n| ids.len().saturating_mul(n) <= PER_CHANNEL_CANDIDATE_BUDGET);
    eligible.then_some(ids)
}

// scope-lint: manual: pushes time tests on the caller's row; the caller binds community_id
/// AND `q`'s `since` and `until`, and its `(until, before_id)` keyset cursor,
/// on the `created` and `id` columns.
fn push_time_bounds(
    qb: &mut QueryBuilder<sqlx::Postgres>,
    created: &str,
    id: &str,
    q: &EventQuery,
) {
    if let Some(s) = q.since {
        qb.push(format!(" AND {created} >= ")).push_bind(s);
    }
    if let Some(u) = q.until {
        qb.push(format!(" AND {created} <= ")).push_bind(u);
        if let Some(ref bid) = q.before_id {
            // Composite keyset cursor for stable pagination.
            // With ORDER BY created_at DESC, id ASC, "next page" means:
            //   created_at < cursor_ts OR (created_at = cursor_ts AND id > cursor_id)
            // The redundant upper bound above gives PostgreSQL an index range
            // start instead of filtering every newer row at a deep cursor.
            qb.push(format!(" AND ({created} < "));
            qb.push_bind(u);
            qb.push(format!(" OR ({created} = "));
            qb.push_bind(u);
            qb.push(format!(" AND {id} > "));
            qb.push_bind(bid.clone());
            qb.push("))");
        }
    }
}

// scope-lint: manual: pushes e.community_id = and m.community_id = the bound community
/// `#p` reads join `event_mentions` by the full event key, including
/// `created_at`: mention rows copy the event's `created_at` at insert, so the
/// equality is exact and turns each joined row into one primary-key probe on
/// the right partition instead of a channel-index range scan.
///
/// The caller binds `since`, `until` and the keyset cursor on the mention row
/// only (`m.event_created_at`, `m.event_id`), so the outer scan of
/// `idx_event_mentions_pubkey_created` is a range, not every mention of the
/// pubkey ever. Without a mention-side bound a busy agent reconnecting with
/// an old `since` produced (all of its mentions) × (channel rows since
/// `since`) work; one such REQ ran for over 45 minutes. The join copies the
/// bounds to `e`. Binding them on `e.created_at` as well let the planner
/// range-scan the community's events in a short window once per mention row,
/// even for a poll that matched nothing, instead of probing each row by its
/// key. The recent pass's literal range (whole months) stays on both sides:
/// on `e` it prunes `events` partitions at plan time.
fn push_mention_join(b: &mut QueryBuilder<sqlx::Postgres>, q: &EventQuery, p_hex: &str) {
    b.push(
        "e.community_id = m.community_id AND e.id = m.event_id \
         AND e.created_at = m.event_created_at \
         WHERE e.community_id = ",
    );
    b.push_bind(q.community_id.as_uuid());
    b.push(" AND m.community_id = ");
    b.push_bind(q.community_id.as_uuid());
    b.push(" AND e.deleted_at IS NULL AND m.pubkey_hex = ");
    b.push_bind(p_hex.to_ascii_lowercase());
    // Every mention insert copies the event's kind, so repeating the `kinds`
    // filter on `m` drops no rows and lets the planner range-scan
    // `idx_event_mentions_pubkey_kind_created`.
    if let Some(ks) = q.kinds.as_deref().filter(|k| !k.is_empty()) {
        b.push(" AND m.event_kind IN (");
        let mut sep = b.separated(", ");
        for k in ks {
            sep.push_bind(*k);
        }
        b.push(")");
    }
}

/// [`READ_STATEMENT_TIMEOUT`] in seconds, as a literal, so
/// [`BEGIN_WITH_READ_DEADLINE_SQL`] can splice it into a static statement.
macro_rules! read_statement_timeout_secs {
    () => {
        20
    };
}

/// Server-side deadline for every generic event read ([`query_events_on`] and
/// [`count_events_on`]: REQ history, `/query`, `/count`, aux closures), kept
/// under the desktop's 30 s request timeout so a runaway query is cancelled
/// once no client can still be waiting for it. It only ever tightens the
/// effective `statement_timeout`: a shorter operator or caller cap is kept,
/// and a disabled (`0`) or longer one is lowered to 20 s. The limit is per
/// read, not per request: the passes of a split read share one (see
/// [`ReadTransaction`]).
pub const READ_STATEMENT_TIMEOUT: &str = concat!(read_statement_timeout_secs!(), "s");

/// [`READ_STATEMENT_TIMEOUT`] as a duration, for the budget a split read's
/// later passes run under.
pub(crate) const READ_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(read_statement_timeout_secs!());

/// Lower `statement_timeout` to `$1` unless it is already tighter; `$2`
/// selects transaction-local (`true`) or session (`false`) scope.
pub(crate) const TIGHTEN_STATEMENT_TIMEOUT_SQL: &str = "SELECT set_config('statement_timeout', \
     CASE WHEN current_setting('statement_timeout')::interval = interval '0' \
            OR current_setting('statement_timeout')::interval > $1::text::interval \
          THEN $1::text ELSE current_setting('statement_timeout') END, $2)";

/// Opens a [`ReadTransaction`]: `REPEATABLE READ, READ ONLY`, so every
/// statement in it reads one snapshot.
const BEGIN_READ_SQL: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY";

/// [`BEGIN_READ_SQL`] plus the [`TIGHTEN_STATEMENT_TIMEOUT_SQL`] tighten to
/// [`READ_STATEMENT_TIMEOUT`], transaction-local, as one simple-query message:
/// one round trip instead of two.
const BEGIN_WITH_READ_DEADLINE_SQL: &str = concat!(
    "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY; \
     SELECT set_config('statement_timeout', \
     CASE WHEN current_setting('statement_timeout')::interval = interval '0' \
            OR current_setting('statement_timeout')::interval > interval '",
    read_statement_timeout_secs!(),
    "s' THEN '",
    read_statement_timeout_secs!(),
    "s' ELSE current_setting('statement_timeout') END, true)"
);

/// How an event read runs under [`READ_STATEMENT_TIMEOUT`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadDeadline {
    /// The session already runs under it: every reader-pool connection
    /// tightens its session `statement_timeout` once, at connect (see
    /// `Db::read_pool_options_with`), so the read skips the tighten.
    Session,
    /// Tighten it for this read only, as writer sessions run under a longer
    /// timeout of their own.
    PerRead,
}

/// Lower `conn`'s session `statement_timeout` to [`READ_STATEMENT_TIMEOUT`]
/// unless it is already tighter. For pools whose every statement is a read:
/// run it once per new connection (`after_connect`), so no statement on that
/// pool is unbounded.
pub async fn tighten_session_read_statement_timeout(
    conn: &mut sqlx::PgConnection,
) -> sqlx::Result<()> {
    sqlx::query(TIGHTEN_STATEMENT_TIMEOUT_SQL)
        .bind(READ_STATEMENT_TIMEOUT)
        .bind(false)
        .execute(conn)
        .await
        .map(|_| ())
}

/// The statements of one event read, in one transaction that reads one
/// snapshot under one deadline.
///
/// A read split at the recent-pass floor (see `recent_pass`) runs its passes
/// as separate statements, and they must see the same rows: under
/// `READ COMMITTED` a replacement that commits between them (a replaceable
/// event, an artifact head) can move a live row from below the floor to
/// above it, out of both passes. Outside a transaction this opens
/// `REPEATABLE READ, READ ONLY`, whose snapshot every statement reads. Inside
/// one it takes a savepoint, so a failed or cancelled statement leaves the
/// transaction usable and its locks are released when the read ends; the
/// callers that read inside a transaction are routed replica reads, already
/// `REPEATABLE READ`.
///
/// The read runs under [`READ_STATEMENT_TIMEOUT`] without changing the
/// deadline for anything else on the connection, and its statements share
/// it: each after the first runs under what the earlier ones left.
/// [`ReadDeadline::PerRead`] tightens the deadline in the transaction or
/// savepoint. Rolling it back (the read has no writes to keep) reverts every
/// tighten.
pub(crate) struct ReadTransaction<'c> {
    tx: sqlx::Transaction<'c, sqlx::Postgres>,
    started: std::time::Instant,
    statements: usize,
}

impl<'c> ReadTransaction<'c> {
    /// Open the read on `conn`.
    pub(crate) async fn begin(
        conn: &'c mut sqlx::PgConnection,
        deadline: ReadDeadline,
    ) -> Result<Self> {
        use sqlx::Connection as _;
        let per_read = deadline == ReadDeadline::PerRead;
        let tx = if conn.is_in_transaction() {
            let mut tx = conn.begin().await?;
            if per_read {
                tighten_read_deadline(&mut tx, READ_STATEMENT_TIMEOUT).await?;
            }
            tx
        } else if per_read {
            conn.begin_with(BEGIN_WITH_READ_DEADLINE_SQL).await?
        } else {
            conn.begin_with(BEGIN_READ_SQL).await?
        };
        Ok(Self {
            tx,
            started: std::time::Instant::now(),
            statements: 0,
        })
    }

    /// Run one statement of the read.
    pub(crate) async fn fetch(
        &mut self,
        query: sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
    ) -> Result<Vec<sqlx::postgres::PgRow>> {
        if self.statements > 0 {
            let left = READ_DEADLINE
                .saturating_sub(self.started.elapsed())
                .max(std::time::Duration::from_millis(1));
            tighten_read_deadline(&mut self.tx, &format!("{}ms", left.as_millis())).await?;
        }
        self.statements += 1;
        Ok(query.fetch_all(&mut *self.tx).await?)
    }

    /// End the read, rolling back everything it set.
    pub(crate) async fn finish(self) -> Result<()> {
        Ok(self.tx.rollback().await?)
    }
}

/// Lower the transaction-local `statement_timeout` to `timeout`.
async fn tighten_read_deadline(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    timeout: &str,
) -> Result<()> {
    sqlx::query(TIGHTEN_STATEMENT_TIMEOUT_SQL)
        .bind(timeout)
        .bind(true)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Run a single-statement event read as a [`ReadTransaction`], except on an
/// autocommit session already under the deadline, where the statement alone
/// is the read.
pub(crate) async fn fetch_with_read_deadline(
    conn: &mut sqlx::PgConnection,
    query: sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
    deadline: ReadDeadline,
) -> Result<Vec<sqlx::postgres::PgRow>> {
    use sqlx::Connection as _;
    if !conn.is_in_transaction() && deadline == ReadDeadline::Session {
        return Ok(query.fetch_all(conn).await?);
    }
    let mut read = ReadTransaction::begin(conn, deadline).await?;
    let rows = read.fetch(query).await?;
    read.finish().await?;
    Ok(rows)
}

// scope-lint: manual: pushes tag tests on the caller's row; reads no table
/// Match a tag whose first element is `name` and whose second is any of
/// `values` (NIP-01), as one parenthesized predicate.
///
/// JSONB containment alone ignores element position and multiplicity:
/// `[["t","t"]]` is contained in `["t","other"]`, and `[["e",id]]` in
/// `["x","e",id]`. Over-matching before `LIMIT` lets a non-matching newer row
/// take the slot, so containment stays only as the GIN-indexed prefilter
/// (one array-bound test, so planner cost does not scale with `values`) and
/// the positional check makes the predicate exact.
fn push_exact_tag_match(
    qb: &mut QueryBuilder<sqlx::Postgres>,
    col_prefix: &str,
    name: &str,
    values: &[String],
) {
    let containments: Vec<serde_json::Value> = values
        .iter()
        .map(|value| serde_json::json!([[name, value]]))
        .collect();
    qb.push(format!("({col_prefix}tags @> ANY("))
        .push_bind(containments)
        .push(format!(
            "::jsonb[]) AND EXISTS (SELECT 1 FROM jsonb_array_elements({col_prefix}tags) AS tag \
             WHERE tag->>0 = "
        ))
        .push_bind(name.to_owned())
        .push(" AND tag->>1 = ANY(")
        .push_bind(values.to_vec())
        .push(")))");
}

/// Whether `q` must run as an unnamed statement, so Postgres plans it with the
/// bound values. After a few runs on a connection, Postgres can switch a named
/// statement to a cached generic plan that ignores the values:
/// - a [`EventQuery::tag_values`] match then scans every group-state row in
///   the community instead of using the `tags` GIN index;
/// - a multi-value `#d` ([`EventQuery::d_tags`]) match walks the author's
///   `created_at` index and filters `d_tag` row by row. Its `LIMIT` is never
///   reached when it asks for one row per value, so it reads every stored
///   version of the kind (relay-signed channel metadata, say) instead of
///   probing `idx_events_parameterized` once per value.
fn plans_with_bound_values(q: &EventQuery) -> bool {
    q.tag_values.iter().any(|(_, values)| !values.is_empty())
        || q.d_tags.as_ref().is_some_and(|ds| !ds.is_empty())
}

/// Whether the member list (kind:39002) at `outer` is its channel's current
/// one (NIP-MA): the newest list the channel's authority accepted, a handoff or
/// upgrade list until the new authority publishes (the channel row records the
/// last list it accepted), or, in a channel with no authority, the relay's own
/// list, which is the one no kept list stands for. A list that was taken down is
/// the current one no longer: nothing stands in for it.
pub(crate) fn current_list_sql(outer: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM channels cur \
           WHERE cur.community_id = {outer}community_id AND cur.id = {outer}channel_id \
             AND ((cur.membership_authority IS NOT NULL \
                   AND cur.membership_authority_list_id = {outer}id) \
                  OR (cur.membership_authority IS NULL \
                      AND NOT EXISTS (SELECT 1 FROM membership_authority_lists kept \
                                      WHERE kept.community_id = cur.community_id \
                                        AND kept.channel_id = cur.id \
                                        AND kept.list_id = {outer}id))))"
    )
}

// scope-lint: manual: tests the caller's own row by its own community_id and channel_id; reads the channel row and its kept lists by them
/// AND keep, of the member lists (kind:39002) a query would return, only the
/// channel's current one ([`current_list_sql`]): a query that names no author
/// (a `#d`, an `#h`, a `#p`, any other) is served the one list a client should
/// read, never the chain of earlier lists behind it, and a `#p` query gets it
/// only if it names a `#p` key. A query that names `authors` reads those
/// signers' lists, so the chain stays reachable. With the current list taken
/// down the answer is nothing, not an older list. Skipped for a query whose
/// kinds cannot match a member list.
fn push_current_list_only(qb: &mut QueryBuilder<sqlx::Postgres>, col_prefix: &str, q: &EventQuery) {
    // The relay's own group-state reads pin `pubkey` to its key and set
    // `authority_lists` (a filter that named no author): that is no author of
    // the client's, so the rule applies to them.
    let names_pubkey = q.pubkey.is_some() && !q.authority_lists;
    if names_pubkey
        || q.authors
            .as_deref()
            .is_some_and(|authors| !authors.is_empty())
    {
        return;
    }
    if q.kinds
        .as_deref()
        .is_some_and(|ks| !ks.contains(&(KIND_MEMBER_LIST as i32)))
    {
        return;
    }
    let outer = if col_prefix.is_empty() {
        "events."
    } else {
        col_prefix
    };
    qb.push(format!(
        " AND ({col_prefix}kind <> {KIND_MEMBER_LIST} OR {})",
        current_list_sql(outer)
    ));
}

// scope-lint: manual: tests the caller's own row by its own community_id and channel_id; reads the channel row and its request row by them
/// AND hide a membership request (kind:9000, 9001, 9021 or 9022) that is not
/// pending from the channel's current membership authority, unless the
/// authority wrote it (NIP-MA): in a channel it reads, whether as a member or
/// of an open channel, it is returned the requests still waiting on its
/// decision and its own, and not what it or an earlier authority decided, or
/// what its requester withdrew. Applies to the authority only and to those
/// four kinds only; any other reader, and kind:9023, are unaffected.
///
/// It is the one rule of the read: an `ids` lookup, a COUNT and a page all
/// carry it, as the live fan-out does (`request_event_readers`), so a decided
/// request can not be fetched by id either. Skipped for a query with no reader
/// or whose kinds cannot match a request.
fn push_authority_pending_only(
    qb: &mut QueryBuilder<sqlx::Postgres>,
    col_prefix: &str,
    q: &EventQuery,
) {
    use buzz_core::membership_authority::decision::REQUEST_KINDS;
    let Some(reader) = q.reader.as_ref() else {
        return;
    };
    if q.kinds.as_deref().is_some_and(|ks| {
        !ks.iter()
            .any(|k| REQUEST_KINDS.iter().any(|r| *r as i32 == *k))
    }) {
        return;
    }
    let outer = if col_prefix.is_empty() {
        "events."
    } else {
        col_prefix
    };
    let request_kinds: Vec<i32> = REQUEST_KINDS.iter().map(|kind| *kind as i32).collect();
    qb.push(format!(" AND ({col_prefix}kind <> ALL("))
        .push_bind(request_kinds)
        .push(format!(") OR {col_prefix}pubkey = "))
        .push_bind(reader.clone())
        .push(format!(
            " OR NOT EXISTS (SELECT 1 FROM channels authority_of \
               WHERE authority_of.community_id = {outer}community_id \
                 AND authority_of.id = {outer}channel_id \
                 AND authority_of.deleted_at IS NULL \
                 AND authority_of.membership_authority = "
        ))
        .push_bind(reader.clone())
        .push(format!(
            ") OR EXISTS (SELECT 1 FROM membership_authority_requests pending \
               WHERE pending.community_id = {outer}community_id \
                 AND pending.channel_id = {outer}channel_id \
                 AND pending.request_id = {outer}id AND pending.decision_id IS NULL))"
        ));
}

// scope-lint: manual: pushes kind/pubkey/tag tests on the caller's row; reads no table
/// AND hide [`AUTHOR_ONLY_KINDS`] events, and NIP-09 deletions whose `k` tag
/// names one (`is_author_only_event_kind`), unless
/// [`EventQuery::reader`] wrote them. With no reader they are all
/// hidden. Skipped when the requested kinds can match neither.
fn push_author_only_visibility(
    qb: &mut QueryBuilder<sqlx::Postgres>,
    col_prefix: &str,
    q: &EventQuery,
) {
    if q.kinds.as_deref().is_some_and(|ks| {
        !ks.is_empty()
            && !ks.iter().any(|k| {
                *k == KIND_DELETION as i32 || AUTHOR_ONLY_KINDS.iter().any(|a| *a as i32 == *k)
            })
    }) {
        return;
    }
    qb.push(format!(" AND (NOT ({col_prefix}kind IN ("));
    let mut sep = qb.separated(", ");
    for kind in AUTHOR_ONLY_KINDS {
        sep.push_bind(*kind as i32);
    }
    qb.push(format!(") OR ({col_prefix}kind = "));
    qb.push_bind(KIND_DELETION as i32);
    qb.push(" AND ");
    let kinds: Vec<String> = AUTHOR_ONLY_KINDS.iter().map(u32::to_string).collect();
    push_exact_tag_match(qb, col_prefix, "k", &kinds);
    qb.push("))");
    if let Some(ref reader) = q.reader {
        qb.push(format!(" OR {col_prefix}pubkey = "));
        qb.push_bind(reader.clone());
    }
    qb.push(")");
}

// scope-lint: manual: pushes a d_tag test only; reads no table
/// AND the NIP-33 `d` match: one value, or any of [`EventQuery::d_tags`] as
/// one array bind, so the number of values does not change the SQL text.
fn push_d_tag_filter(qb: &mut QueryBuilder<sqlx::Postgres>, col_prefix: &str, q: &EventQuery) {
    if let Some(ref d) = q.d_tag {
        qb.push(format!(" AND {col_prefix}d_tag = "))
            .push_bind(d.clone());
    } else if let Some(ref ds) = q.d_tags {
        if !ds.is_empty() {
            qb.push(format!(" AND {col_prefix}d_tag = ANY("))
                .push_bind(ds.clone())
                .push(")");
        }
    }
}

/// A channel's member list, the one group-state kind its authority signs.
const KIND_MEMBER_LIST: u32 = buzz_core::kind::KIND_NIP29_GROUP_MEMBERS;

/// AND [`EventQuery::pubkey`], with a channel's authority lists added when
/// [`EventQuery::authority_lists`] is set: kind:39002 that the row's channel
/// keeps as a list of a key besides the relay (its authority's current list, and
/// every handoff list it still serves), whoever signed it.
///
/// Two shapes, chosen so the read keeps its index:
/// - With `d` values (the list's `d` is its channel id), the signers of the
///   named channels' live lists are looked up once, in an uncorrelated
///   subquery, and the signer test stays one `pubkey = ANY(array)` the
///   `(community_id, kind, pubkey, d_tag)` index can seek on. A correlated
///   test cannot be an index condition and widened that read to every
///   kind:39002 head with a matching `d`.
/// - Otherwise (`#p` reads, which the mention join drives) the test is a
///   primary-key probe of the list's own history row, run only for rows the
///   relay's key did not already match.
// scope-lint: manual: both subqueries pin community_id (the bound community or the row's own)
fn push_pubkey_filter(qb: &mut QueryBuilder<sqlx::Postgres>, col_prefix: &str, q: &EventQuery) {
    let Some(ref pk) = q.pubkey else {
        return;
    };
    if !q.authority_lists {
        qb.push(format!(" AND {col_prefix}pubkey = "))
            .push_bind(pk.clone());
        return;
    }
    // `events` unless the caller aliased it (`e.`), so the subquery's own
    // unqualified names cannot capture the row's columns.
    let row = col_prefix.strip_suffix('.').unwrap_or("events");
    let named: Vec<&str> = match (&q.d_tag, &q.d_tags) {
        (Some(d), _) => vec![d.as_str()],
        (None, Some(ds)) => ds.iter().map(String::as_str).collect(),
        (None, None) => Vec::new(),
    };
    if named.is_empty() {
        qb.push(format!(" AND ({row}.pubkey = "))
            .push_bind(pk.clone())
            .push(format!(
                " OR ({row}.kind = {KIND_MEMBER_LIST} AND EXISTS \
                 (SELECT 1 FROM membership_authority_lists kept \
                  WHERE kept.community_id = {row}.community_id \
                    AND kept.channel_id = {row}.channel_id AND kept.list_id = {row}.id)))"
            ));
        return;
    }
    // A `d` that is not a channel id names no channel with lists.
    let channels: Vec<Uuid> = named
        .iter()
        .filter_map(|d| Uuid::parse_str(d).ok())
        .collect();
    qb.push(format!(" AND {row}.pubkey = ANY (ARRAY["))
        .push_bind(pk.clone())
        .push("]::bytea[] || COALESCE((SELECT array_agg(DISTINCT signed.pubkey) FROM events signed WHERE signed.community_id = ")
        .push_bind(q.community_id.as_uuid())
        .push(" AND signed.channel_id = ANY(")
        .push_bind(channels)
        .push(format!(
            ") AND signed.kind = {KIND_MEMBER_LIST} AND signed.deleted_at IS NULL), ARRAY[]::bytea[])) \
             AND ({row}.kind = {KIND_MEMBER_LIST} OR {row}.pubkey = "
        ))
        .push_bind(pk.clone())
        .push(")");
}

// scope-lint: manual: pushes tag tests through push_exact_tag_match; reads no table
/// AND one [`push_exact_tag_match`] per non-empty [`EventQuery::tag_values`]
/// entry, so entries are ANDed and values within an entry are ORed.
fn push_tag_value_filters(
    qb: &mut QueryBuilder<sqlx::Postgres>,
    col_prefix: &str,
    tag_values: &[(String, Vec<String>)],
) {
    for (name, values) in tag_values {
        if values.is_empty() {
            continue;
        }
        qb.push(" AND ");
        push_exact_tag_match(qb, col_prefix, name, values);
    }
}

// scope-lint: manual: pushes a channel_id test only; reads no table
/// AND the [`EventQuery::channel_id`] or [`EventQuery::global_only`] test.
fn push_channel_test(qb: &mut QueryBuilder<sqlx::Postgres>, col_prefix: &str, q: &EventQuery) {
    if let Some(ch) = q.channel_id {
        qb.push(format!(" AND {col_prefix}channel_id = "))
            .push_bind(ch);
    } else if q.global_only {
        qb.push(" AND ")
            .push(crate::channel_less_sql(&format!("{col_prefix}channel_id")));
    }
}

// scope-lint: manual: pushes a channel_id test only; reads no table
/// AND the [`EventQuery::channel_ids`] scope, before `LIMIT`. Access-scope
/// queries retain channel-less global events; explicit multi-value `#h`
/// filters do not.
///
/// SECURITY: `Some(empty vec)` means "match no channels": access-scope queries
/// still retain globals, explicit `#h` queries match nothing.
///
/// The set is one array bind, so a viewer's channel count does not change the
/// SQL text. One `IN ($n, …)` bind per channel made a new statement for every
/// arity, so a read rarely reused its cached plan and was planned again on
/// each call, over every `events` partition when it has no `since`.
///
/// A query that reads kind:39000 or kind:39002 also admits that kind from
/// [`EventQuery::group_metadata_channels`] or [`EventQuery::member_list_grants`],
/// the channels whose metadata or member list the
/// reader may read outside the set; no other kind gains a channel.
fn push_channel_scope(qb: &mut QueryBuilder<sqlx::Postgres>, col_prefix: &str, q: &EventQuery) {
    let Some(ref ch_ids) = q.channel_ids else {
        return;
    };
    let metadata_channels = group_metadata_channels(q);
    let list_grants = member_list_grants(q);
    let requests = request_reads(q);
    if ch_ids.is_empty()
        && metadata_channels.is_none()
        && list_grants.is_none()
        && requests.is_none()
    {
        if q.channel_ids_include_global {
            qb.push(" AND ")
                .push(crate::channel_less_sql(&format!("{col_prefix}channel_id")));
        } else {
            qb.push(" AND FALSE");
        }
        return;
    }
    qb.push(" AND (");
    let mut first = true;
    if q.channel_ids_include_global {
        qb.push(crate::channel_less_sql(&format!("{col_prefix}channel_id")));
        first = false;
    }
    if !ch_ids.is_empty() {
        if !first {
            qb.push(" OR ");
        }
        qb.push(format!("{col_prefix}channel_id = ANY("))
            .push_bind(ch_ids.clone());
        qb.push(")");
        first = false;
    }
    if let Some(channels) = metadata_channels {
        if !first {
            qb.push(" OR ");
        }
        push_metadata_grant(qb, col_prefix, channels.as_slice());
        first = false;
    }
    if let Some(grants) = list_grants {
        if !first {
            qb.push(" OR ");
        }
        push_list_grant(qb, col_prefix, grants);
        first = false;
    }
    if let Some((reads, reader)) = requests {
        push_request_arms(qb, col_prefix, request_kinds_read(q), reads, reader, !first);
    }
    qb.push(")");
}

// scope-lint: manual: pushes kind and channel_id tests on the caller's row; reads no table
/// The channel-scope term that admits kind:39000, and no other kind, from
/// `channels` ([`group_metadata_channels`]).
fn push_metadata_grant(qb: &mut QueryBuilder<sqlx::Postgres>, col_prefix: &str, channels: &[Uuid]) {
    qb.push(format!(
        "({col_prefix}kind = {KIND_GROUP_METADATA} AND {col_prefix}channel_id = ANY("
    ))
    .push_bind(channels.to_vec());
    qb.push("))");
}

// scope-lint: manual: pushes kind, channel_id and id tests on the caller's row; reads no table
/// The channel-scope term that admits kind:39002, and no other kind, from the
/// lists `grants` covers ([`member_list_grants`]).
fn push_list_grant(
    qb: &mut QueryBuilder<sqlx::Postgres>,
    col_prefix: &str,
    grants: &[crate::membership_authority::ListGrant],
) {
    // Each grant covers lists by event id: the lists of a channel a reader
    // may read, and nothing else of the channel (a list the reader does not
    // name is never returned, nor a replacement for one that removed it).
    let (channels, ids): (Vec<Uuid>, Vec<Vec<u8>>) = grants
        .iter()
        .map(|grant| (grant.channel, grant.list_id.clone()))
        .unzip();
    qb.push(format!(
        "({col_prefix}kind = {KIND_MEMBER_LIST} AND {col_prefix}channel_id = ANY("
    ))
    .push_bind(channels);
    qb.push(format!(") AND {col_prefix}id = ANY("))
        .push_bind(ids);
    qb.push("))");
}

/// A channel's relay-signed metadata, the one kind its authority and creator
/// read without reading the channel (NIP-MA).
const KIND_GROUP_METADATA: u32 = buzz_core::kind::KIND_NIP29_GROUP_METADATA;

/// The channels whose kind:39000 a query reads past
/// [`EventQuery::channel_ids`]: set when the query reads kind:39000 and the
/// reader may read some channel's metadata without reading the channel.
fn group_metadata_channels(q: &EventQuery) -> Option<&crate::GrantSet> {
    let reads_metadata = q
        .kinds
        .as_ref()
        .is_some_and(|kinds| kinds.contains(&(KIND_GROUP_METADATA as i32)));
    q.group_metadata_channels
        .as_deref()
        .filter(|channels| reads_metadata && !channels.is_empty())
}

/// Fewest channels in an access scope that [`push_unnested_channel_scope`]
/// takes.
///
/// To estimate `channel_id = ANY($set)`, Postgres compares every id in the set
/// with every common `channel_id` in the statistics of every `events`
/// partition it plans. Over 17 partitions, a set of more than 10,000 channels
/// took about 150 ms to plan, for a page that then ran in under 1 ms.
/// Unnesting the set hides its ids from the planner, at a cost: each partition
/// with a row to test hashes the set again, 1 to 2 ms at that size. So a read
/// that Postgres already ran from a cached generic plan, which plans nothing,
/// can get slower: up to about 25 ms for a page that reads every partition.
///
/// The gain grows with the set. From this size up, every eligible page shape
/// timed was faster when planned with its values, with JIT on and off, but for
/// one: with JIT on, a Git visibility read compiles for seconds in either form,
/// and the hashes make that about 12% longer. Smaller sets take less time to
/// plan and keep the array test.
///
/// The hash must fit in `work_mem * hash_mem_multiplier`, or Postgres scans the
/// whole set for each row. The Postgres 16 defaults (4 MB, 2) hold about
/// 200,000 ids; 1 MB holds about 50,000.
const UNNESTED_CHANNEL_SCOPE_MIN: usize = 6_000;

/// The access scope of a page read that hides it from the planner
/// ([`push_unnested_channel_scope`]).
///
/// Only an access scope qualifies: it is `<channel-less> OR <in set>`, and the
/// `OR` keeps the subquery a hashed filter. In an explicit `#h` set the
/// subquery stands alone, so Postgres turns it into a join, and a page that
/// took 13 ms took 1.9 s.
///
/// A `#p` page keeps the array test: the hashes raise its estimated cost, which
/// can turn on JIT or replace its nested loops with a scan of every partition.
/// So does [`count_events_sql`], which reads every match, so the row estimate
/// decides its plan. A COUNT that falls back to a page read is a page here.
fn unnested_channel_scope(q: &EventQuery) -> Option<&[Uuid]> {
    let ids = q.channel_ids.as_deref()?;
    let eligible = q.channel_ids_include_global
        && q.p_tag_hex.is_none()
        && ids.len() >= UNNESTED_CHANNEL_SCOPE_MIN;
    eligible.then_some(ids)
}

// scope-lint: manual: pushes a channel_id test only; the subquery reads only the bound array
/// [`push_channel_scope`] for a large access scope
/// ([`unnested_channel_scope`]): the same rows, from a set the planner does not
/// estimate id by id.
fn push_unnested_channel_scope(
    qb: &mut QueryBuilder<sqlx::Postgres>,
    q: &EventQuery,
    ids: &[Uuid],
) {
    qb.push(" AND (")
        .push(crate::channel_less_sql("channel_id"))
        .push(" OR channel_id IN (SELECT unnest(")
        .push_bind(ids.to_vec())
        .push("::uuid[]))");
    // The grants are terms of the same `OR`, on either side of the limit. A
    // page that unnests has no `#p` join, so its columns are unqualified.
    if let Some(channels) = group_metadata_channels(q) {
        qb.push(" OR ");
        push_metadata_grant(qb, "", channels.as_slice());
    }
    if let Some(grants) = member_list_grants(q) {
        qb.push(" OR ");
        push_list_grant(qb, "", grants);
    }
    if let Some((reads, reader)) = request_reads(q) {
        push_request_arms(qb, "", request_kinds_read(q), reads, reader, true);
    }
    qb.push(")");
}

/// The channels past [`EventQuery::channel_ids`] from which the query reads
/// requests and decisions (NIP-MA), with the reader: set when the query reads
/// one of those kinds and the reader has a channel for at least one of the
/// arms [`push_request_arms`] would push.
fn request_reads(
    q: &EventQuery,
) -> Option<(&crate::membership_authority_requests::RequestReads, &[u8])> {
    let reader = q.reader.as_deref()?;
    let (requests, decisions) = request_kinds_read(q);
    let reads = &q.request_reads;
    ((requests && !reads.is_empty()) || (decisions && !reads.is_empty())).then_some((reads, reader))
}

/// Whether `q` reads a request kind, and whether it reads kind:9023.
pub(crate) fn request_kinds_read(q: &EventQuery) -> (bool, bool) {
    let kinds = q.kinds.as_deref().unwrap_or_default();
    let reads = |wanted: fn(u32) -> bool| {
        kinds
            .iter()
            .any(|kind| u32::try_from(*kind).is_ok_and(wanted))
    };
    (
        reads(buzz_core::membership_authority::decision::is_request_kind),
        reads(|kind| kind == buzz_core::kind::KIND_NIP29_REQUEST_DECISION),
    )
}

// scope-lint: manual: pushes row tests and two key probes on the caller's row; the caller binds community_id
/// OR the rows of [`EventQuery::request_reads`] into the channel scope. Each
/// arm names its kinds and its channels, so nothing else of those channels is
/// read, and an arm that its kinds cannot reach is not pushed:
///
/// - a request the reader wrote, in a channel it is `involved_in`;
/// - a request still pending (it has a row with no decision) in a channel the
///   reader is the authority of;
/// - a decision that names the reader, or that settled a request it wrote,
///   in a channel it is `involved_in`;
/// - a decision the reader signed, in a channel it is the authority of.
///
/// `kinds_read` is whether the query reads a request kind, and whether it reads
/// kind:9023 ([`request_kinds_read`]). The live fan-out judges one event by
/// these same arms (`Db::request_event_readers`), so what a reader is sent
/// live is what it reads back.
///
/// `lead_or` is whether an earlier arm already opened the group.
pub(crate) fn push_request_arms(
    qb: &mut QueryBuilder<sqlx::Postgres>,
    col_prefix: &str,
    (reads_requests, reads_decisions): (bool, bool),
    reads: &crate::membership_authority_requests::RequestReads,
    reader: &[u8],
    mut lead_or: bool,
) {
    use buzz_core::membership_authority::decision::REQUEST_KINDS;
    // The subqueries below read `membership_authority_requests`, which has its
    // own `community_id` and `channel_id`: a bare column of the outer row would
    // resolve to the subquery's own and compare it with itself. Qualify the
    // outer event (`events` when the query has no alias).
    let outer = if col_prefix.is_empty() {
        "events."
    } else {
        col_prefix
    };
    let request_kinds: Vec<i32> = REQUEST_KINDS.iter().map(|kind| *kind as i32).collect();
    let decision_kind = buzz_core::kind::KIND_NIP29_REQUEST_DECISION;
    let mut arm = |qb: &mut QueryBuilder<sqlx::Postgres>| {
        if lead_or {
            qb.push(" OR ");
        }
        lead_or = true;
    };
    if reads_requests && !reads.involved_in.is_empty() {
        arm(qb);
        qb.push(format!("({col_prefix}kind = ANY("))
            .push_bind(request_kinds.clone())
            .push(format!(") AND {col_prefix}pubkey = "))
            .push_bind(reader.to_vec())
            .push(format!(" AND {col_prefix}channel_id = ANY("))
            .push_bind(reads.involved_in.clone())
            .push("))");
    }
    if reads_requests && !reads.authority_of.is_empty() {
        arm(qb);
        qb.push(format!("({col_prefix}kind = ANY("))
            .push_bind(request_kinds)
            .push(format!(") AND {col_prefix}channel_id = ANY("))
            .push_bind(reads.authority_of.clone())
            // The channel list repeats inside the subquery so that it reads
            // those channels' rows by key prefix, whichever plan runs it.
            .push(format!(
                ") AND EXISTS (SELECT 1 FROM membership_authority_requests pending \
                 WHERE pending.community_id = {outer}community_id \
                   AND pending.channel_id = {outer}channel_id \
                   AND pending.channel_id = ANY("
            ))
            .push_bind(reads.authority_of.clone())
            .push(format!(
                ") AND pending.request_id = {outer}id AND pending.decision_id IS NULL))"
            ));
    }
    // The decisions the reader signed, in the channels it is the authority of:
    // what a non-member authority reads back of what it decided.
    if reads_decisions && !reads.authority_of.is_empty() {
        arm(qb);
        qb.push(format!(
            "({col_prefix}kind = {decision_kind} AND {col_prefix}pubkey = "
        ))
        .push_bind(reader.to_vec())
        .push(format!(" AND {col_prefix}channel_id = ANY("))
        .push_bind(reads.authority_of.clone())
        .push("))");
    }
    if reads_decisions && !reads.involved_in.is_empty() {
        arm(qb);
        qb.push(format!(
            "({col_prefix}kind = {decision_kind} AND {col_prefix}channel_id = ANY("
        ))
        .push_bind(reads.involved_in.clone())
        .push(") AND (");
        push_exact_tag_match(qb, col_prefix, "p", &[hex::encode(reader)]);
        qb.push(format!(
            " OR EXISTS (SELECT 1 FROM membership_authority_requests settled \
             WHERE settled.community_id = {outer}community_id \
               AND settled.decision_id = {outer}id AND settled.pubkey = "
        ))
        .push_bind(reader.to_vec())
        .push(")))");
    }
}

/// The member-list grants a query reads past [`EventQuery::channel_ids`]: set
/// when the query reads kind:39002 and the reader may read some channel's list
/// without reading the channel (NIP-MA).
fn member_list_grants(q: &EventQuery) -> Option<&[crate::membership_authority::ListGrant]> {
    let reads_lists = q
        .kinds
        .as_ref()
        .is_some_and(|kinds| kinds.contains(&(KIND_MEMBER_LIST as i32)));
    Some(q.member_list_grants.as_slice()).filter(|grants| reads_lists && !grants.is_empty())
}

// scope-lint: manual: pushes kind and tag tests on the caller's row; reads no table
/// Return only membership notices whose channel type the query may see
/// (NIP-CL), as [`buzz_core::filter::notice_visible`] does in `filters_match`:
/// `AND (kind NOT IN (44100, 44101) OR <type tag in visible types>
/// [OR <no type tag>])`. An untagged notice is a legacy type, so it is kept
/// only when a legacy type is visible. Pushed before `LIMIT` so hidden rows
/// cannot take page slots. Skipped when the query's kinds cannot match a
/// notice.
fn push_notice_visibility(qb: &mut QueryBuilder<sqlx::Postgres>, col_prefix: &str, q: &EventQuery) {
    use buzz_core::channel::LEGACY_CHANNEL_TYPES;
    use buzz_core::filter::{MEMBERSHIP_NOTICE_KINDS, NOTICE_CHANNEL_TYPE_TAG};
    if let Some(kinds) = q.kinds.as_deref() {
        if !kinds
            .iter()
            .any(|kind| MEMBERSHIP_NOTICE_KINDS.contains(&(*kind as u32)))
        {
            return;
        }
    }
    let visible: Vec<String> = match &q.notice_channel_types {
        Some(types) => types.clone(),
        None => LEGACY_CHANNEL_TYPES
            .iter()
            .map(|t| (*t).to_owned())
            .collect(),
    };
    let untagged_visible = visible
        .iter()
        .any(|t| LEGACY_CHANNEL_TYPES.contains(&t.as_str()));
    let [added, removed] = MEMBERSHIP_NOTICE_KINDS;
    qb.push(format!(
        " AND ({col_prefix}kind NOT IN ({added}, {removed}) OR "
    ));
    if visible.is_empty() {
        qb.push("FALSE");
    } else {
        push_exact_tag_match(qb, col_prefix, NOTICE_CHANNEL_TYPE_TAG, &visible);
    }
    if untagged_visible {
        qb.push(format!(
            " OR NOT EXISTS (SELECT 1 FROM jsonb_array_elements({col_prefix}tags) AS tag \
             WHERE tag->>0 = "
        ))
        .push_bind(NOTICE_CHANNEL_TYPE_TAG.to_owned())
        .push(")");
    }
    qb.push(")");
}

/// The `artifact_heads` keys of a read that names current artifact revisions:
/// only that kind, by `#d`, with no explicit ids (which also read earlier
/// revisions) and no `#p` join. `None` for any other read.
///
/// A head's key is its revision's one `d` tag
/// ([`buzz_core::artifact::validate`]), so the keys select every match. A
/// value that is not a canonical UUID names no artifact.
fn artifact_head_keys(q: &EventQuery) -> Option<Vec<Uuid>> {
    let values = q.d_tag_values.as_deref().filter(|v| !v.is_empty())?;
    let [revision, _] = ARTIFACT_KINDS;
    let by_key =
        q.kinds.as_deref() == Some(&[revision]) && q.ids.is_none() && q.p_tag_hex.is_none();
    by_key.then(|| {
        values
            .iter()
            .filter_map(|value| buzz_core::artifact::canonical_uuid(value).ok())
            .collect()
    })
}

// scope-lint: manual: the lookup binds ah.community_id and joins events on it; callers bind events.community_id
/// Push the `FROM` of a read without a `#p` join. The caller's predicates
/// name the row `events` either way.
///
/// An artifact lookup ([`artifact_head_keys`]) reads each named head by
/// primary key, then its event by id. Matching the `d` tag instead reads every
/// revision the other predicates select. The inner `LIMIT` keeps those
/// predicates out of the events scan: with a reader's channel list beside the
/// id, a cached generic plan still walks the channel indexes.
///
/// So the lookup repeats two of them. The channel tests on the head, which
/// has its event's channel, skip the event of an artifact outside the read's
/// channels. The literal bounds of `range`, which a recent `since` sets
/// ([`recent_pass_split`]), prune the event's partitions.
fn push_events_source(qb: &mut QueryBuilder<sqlx::Postgres>, q: &EventQuery, range: Range) {
    let Some(keys) = artifact_head_keys(q) else {
        qb.push(" FROM events");
        return;
    };
    qb.push(
        " FROM (SELECT e.* FROM artifact_heads ah CROSS JOIN LATERAL (SELECT * FROM events \
         WHERE community_id = ah.community_id AND id = ah.event_id",
    )
    .push(range.predicate("created_at").unwrap_or_default())
    .push(" LIMIT 1) e WHERE ah.community_id = ")
    .push_bind(q.community_id.as_uuid())
    .push(" AND ah.artifact_id = ANY(")
    .push_bind(keys)
    .push(")");
    push_channel_test(qb, "ah.", q);
    push_channel_scope(qb, "ah.", q);
    qb.push(") events");
}

// scope-lint: manual: pushes kind and tag tests on the caller's row; reads no table
/// Match `#d` on artifact rows before `LIMIT` while leaving other kinds to the
/// caller's post-filter: `(kind NOT IN (artifact kinds) OR <exact d match>)`.
/// Skipped for an artifact lookup, whose keys already are the `d` tags: the
/// match compares every row with every value.
fn push_artifact_d_tag_predicate(
    qb: &mut QueryBuilder<sqlx::Postgres>,
    col_prefix: &str,
    q: &EventQuery,
) {
    let Some(values) = q.d_tag_values.as_deref().filter(|v| !v.is_empty()) else {
        return;
    };
    if artifact_head_keys(q).is_some() {
        return;
    }
    let [revision, removal] = ARTIFACT_KINDS;
    qb.push(format!(
        " AND ({col_prefix}kind NOT IN ({revision}, {removal}) OR "
    ));
    push_exact_tag_match(qb, col_prefix, "d", values);
    qb.push(")");
}

pub(crate) fn row_to_stored_event(row: sqlx::postgres::PgRow) -> Result<Option<StoredEvent>> {
    let id_bytes: Vec<u8> = row.try_get("id")?;
    let pubkey_bytes: Vec<u8> = row.try_get("pubkey")?;
    // Bulk erasure retains an unsigned, hidden structural row. Never reconstruct
    // or expose it as a signed event, even through including-deleted lookups.
    if pubkey_bytes.is_empty() {
        return Ok(None);
    }
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let kind_i32: i32 = row.try_get("kind")?;
    let tags_json: serde_json::Value = row.try_get("tags")?;
    let content: String = row.try_get("content")?;
    let sig_bytes: Vec<u8> = row.try_get("sig")?;
    let received_at: DateTime<Utc> = row.try_get("received_at")?;

    let channel_id = crate::channel_from_db(row.try_get("channel_id")?);

    // kind is stored as i32 (Postgres INT) but Nostr uses u16. Values > 65535 are corrupt.
    let kind_u16 = u16::try_from(kind_i32)
        .map_err(|_| DbError::InvalidData(format!("kind out of u16 range: {kind_i32}")))?;

    let event_json = serde_json::json!({
        "id": hex::encode(&id_bytes),
        "pubkey": hex::encode(&pubkey_bytes),
        "created_at": created_at.timestamp(),
        "kind": kind_u16,
        "tags": tags_json,
        "content": content,
        "sig": hex::encode(&sig_bytes),
    });

    // Avoid the Value → String → parse round-trip: deserialize directly from the Value.
    let event: nostr::Event = match serde_json::from_value(event_json) {
        Ok(e) => e,
        Err(e) => {
            // serde messages can quote the offending value; keep only its class.
            tracing::warn!(category = ?e.classify(), "failed to reconstruct event from DB row");
            return Ok(None);
        }
    };

    Ok(Some(StoredEvent::with_received_at(
        event,
        received_at,
        channel_id,
        true,
    )))
}

/// Count events matching the given query parameters (NIP-45 COUNT support).
///
/// Uses the same filter logic as `query_events` but returns only the count.
pub async fn count_events(pool: &PgPool, q: &EventQuery) -> Result<i64> {
    let mut conn = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await?;
    count_events_on(&mut conn, q, ReadDeadline::PerRead).await
}

/// [`count_events`] on a specific session — the replica-routing path runs
/// the count on the exact reader connection whose heartbeat observation
/// proved its predicate.
pub(crate) async fn count_events_on(
    conn: &mut sqlx::PgConnection,
    q: &EventQuery,
    deadline: ReadDeadline,
) -> Result<i64> {
    Ok(count_events_with_probe(conn, q, deadline, false).await?.0)
}

// For kindless replica COUNT, detect Git candidates in the same statement and
// snapshot as the count. The caller discards the count if any candidate exists.
async fn count_events_with_probe(
    conn: &mut sqlx::PgConnection,
    q: &EventQuery,
    deadline: ReadDeadline,
    probe_git: bool,
) -> Result<(i64, bool)> {
    // Empty list means "match nothing" — return 0 immediately.
    if q.kinds.as_deref().is_some_and(|k| k.is_empty()) {
        return Ok((0, false));
    }
    if q.authors.as_deref().is_some_and(|a| a.is_empty()) {
        return Ok((0, false));
    }
    if q.ids.as_deref().is_some_and(|i| i.is_empty()) {
        return Ok((0, false));
    }
    if q.e_tags.as_deref().is_some_and(|e| e.is_empty()) {
        return Ok((0, false));
    }
    if q.a_tags.as_deref().is_some_and(|a| a.is_empty()) {
        return Ok((0, false));
    }

    let mut qb = count_events_sql(q, probe_git);
    // Same transaction-local deadline as `query_events_on`, so a COUNT cannot
    // stall indefinitely either.
    let row = fetch_with_read_deadline(
        conn,
        qb.build().persistent(!plans_with_bound_values(q)),
        deadline,
    )
    .await?
    .into_iter()
    .next()
    .ok_or_else(|| DbError::InvalidData("COUNT returned no rows".to_string()))?;
    let cnt: i64 = row.try_get("cnt")?;

    let has_git = probe_git && row.try_get::<bool, _>("has_git")?;
    Ok((cnt, has_git))
}

/// SQL for [`count_events_on`], after its match-nothing early returns.
pub(super) fn count_events_sql(q: &EventQuery, probe_git: bool) -> QueryBuilder<sqlx::Postgres> {
    // scope-lint: manual: both FROM branches bind events.community_id; mention join binds it too
    let mut qb = QueryBuilder::new("SELECT COUNT(*) as cnt");
    if probe_git {
        let kind = if q.p_tag_hex.is_some() {
            "e.kind"
        } else {
            "kind"
        };
        qb.push(format!(", COALESCE(bool_or({kind} = ANY("))
            .push_bind(crate::git_visibility::KINDS.to_vec())
            .push(")), FALSE) AS has_git");
    }
    // A `since` at or above the recent-pass floor already excludes every row
    // below it, so the recent pass's literal range drops no row. The literal
    // lets Postgres prune `events` partitions while it plans; a bound `since`
    // prunes only at execution, after a cached generic plan has locked every
    // partition. A `#p` count repeats it on `e`, as the page read does.
    let pruning =
        crate::store::recent_pass::split_for(Utc::now(), q.kinds.as_deref(), q.since, q.until)
            .filter(|split| !split.older)
            .map_or(Range::All, Range::Recent);
    if let Some(ref p_hex) = q.p_tag_hex {
        qb.push(" FROM events e INNER JOIN event_mentions m ON ");
        push_mention_join(&mut qb, q, p_hex);
    } else {
        push_events_source(&mut qb, q, pruning);
        qb.push(" WHERE community_id = ")
            .push_bind(q.community_id.as_uuid())
            .push(" AND deleted_at IS NULL");
    }

    let col_prefix = if q.p_tag_hex.is_some() { "e." } else { "" };
    // Generic reads return only current artifact revisions, including delete
    // tombstones; explicit revision IDs also read earlier revisions.
    if q.ids.is_none() {
        let table = if q.p_tag_hex.is_some() { "e" } else { "events" };
        qb.push(format!(" AND NOT ({table}.kind = 45010 AND NOT EXISTS (SELECT 1 FROM artifact_heads ah WHERE ah.community_id={table}.community_id AND ah.event_id={table}.id))"));
    }
    push_notice_visibility(&mut qb, col_prefix, q);

    push_channel_test(&mut qb, col_prefix, q);
    push_channel_scope(&mut qb, col_prefix, q);

    if let Some(ks) = q.kinds.as_deref().filter(|k| !k.is_empty()) {
        qb.push(format!(" AND {col_prefix}kind IN ("));
        let mut sep = qb.separated(", ");
        for k in ks {
            sep.push_bind(*k);
        }
        qb.push(")");
    }

    push_pubkey_filter(&mut qb, col_prefix, q);

    if let Some(ref authors) = q.authors {
        if !authors.is_empty() {
            qb.push(format!(" AND {col_prefix}pubkey IN ("));
            let mut sep = qb.separated(", ");
            for a in authors {
                sep.push_bind(a.clone());
            }
            qb.push(")");
        }
    }

    if let Some(ref ids) = q.ids {
        if !ids.is_empty() {
            qb.push(format!(" AND {col_prefix}id IN ("));
            let mut sep = qb.separated(", ");
            for id in ids {
                sep.push_bind(id.clone());
            }
            qb.push(")");
        }
    }

    if let Some(ref e_tags) = q.e_tags {
        if !e_tags.is_empty() {
            qb.push(" AND ");
            push_exact_tag_match(&mut qb, col_prefix, "e", e_tags);
        }
    }

    if let Some(ref a_tags) = q.a_tags {
        if !a_tags.is_empty() {
            qb.push(" AND ");
            push_exact_tag_match(&mut qb, col_prefix, "a", a_tags);
        }
    }

    push_artifact_d_tag_predicate(&mut qb, col_prefix, q);

    if let Some((ref name, ref value)) = q.custom_tag {
        qb.push(" AND ");
        push_exact_tag_match(&mut qb, col_prefix, name, std::slice::from_ref(value));
    }

    push_tag_value_filters(&mut qb, col_prefix, &q.tag_values);

    // A `#p` count bounds time on the mention row only (see `push_mention_join`).
    let created = if q.p_tag_hex.is_some() {
        "m.event_created_at"
    } else {
        "created_at"
    };
    if let Some(s) = q.since {
        qb.push(format!(" AND {created} >= ")).push_bind(s);
    }
    if let Some(u) = q.until {
        qb.push(format!(" AND {created} <= ")).push_bind(u);
    }
    let columns: &[&str] = if q.p_tag_hex.is_some() {
        &["m.event_created_at", "e.created_at"]
    } else {
        &["created_at"]
    };
    for column in columns {
        qb.push(pruning.predicate(column).unwrap_or_default());
    }

    push_d_tag_filter(&mut qb, col_prefix, q);
    push_author_only_visibility(&mut qb, col_prefix, q);
    push_authority_pending_only(&mut qb, col_prefix, q);
    push_current_list_only(&mut qb, col_prefix, q);
    if let Some(reader) = q.git_reader.as_ref() {
        let table = col_prefix.strip_suffix('.').unwrap_or("events");
        crate::git_visibility::push_filter(&mut qb, table, reader);
    }

    qb
}

// Preserve the public event-store deletion API after the focused extraction.
pub(crate) use super::event_deletion::{
    is_nip_rs_event, remove_coordinate_versions_in_tx, soft_delete_event_and_update_thread_in_tx,
    CoordinateRemoval,
};
pub use super::event_deletion::{
    soft_delete_by_coordinate, soft_delete_event_and_update_thread, DeletionTarget,
};

/// Returns the `created_at` timestamp of the most recent non-deleted event in a channel.
pub async fn get_last_message_at(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: uuid::Uuid,
) -> Result<Option<DateTime<Utc>>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await?;
    let row = sqlx::query(
        "SELECT created_at FROM events \
         WHERE community_id = $1 AND channel_id = $2 AND deleted_at IS NULL \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(&mut *connection)
    .await?;

    match row {
        Some(r) => Ok(Some(r.try_get("created_at")?)),
        None => Ok(None),
    }
}

/// Bulk-fetch the most recent `created_at` for a set of channel IDs.
///
/// Returns a map of `channel_id → last_message_at`. Channels with no events are omitted.
/// Single query regardless of input size.
pub async fn get_last_message_at_bulk(
    pool: &PgPool,
    community_id: CommunityId,
    channel_ids: &[uuid::Uuid],
) -> Result<std::collections::HashMap<uuid::Uuid, DateTime<Utc>>> {
    // scope-lint: manual: events WHERE community_id = bind
    if channel_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await?;

    let mut qb: QueryBuilder<sqlx::Postgres> = QueryBuilder::new(
        "SELECT channel_id, MAX(created_at) as last_at FROM events \
         WHERE community_id = ",
    );
    qb.push_bind(community_id.as_uuid());
    qb.push(" AND deleted_at IS NULL AND channel_id IN (");
    let mut sep = qb.separated(", ");
    for id in channel_ids {
        sep.push_bind(*id);
    }
    qb.push(") GROUP BY channel_id");

    let rows = qb.build().fetch_all(&mut *connection).await?;

    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.try_get("channel_id")?;
        let last_at: DateTime<Utc> = row.try_get("last_at")?;
        map.insert(id, last_at);
    }
    Ok(map)
}

/// Fetches a single non-deleted event by its raw 32-byte ID.
///
/// Returns `None` if the event does not exist or has been soft-deleted.
/// Use [`get_event_by_id_including_deleted`] when you need to inspect
/// tombstoned rows (e.g. audit, undelete).
pub async fn get_event_by_id(
    pool: &PgPool,
    community_id: CommunityId,
    id_bytes: &[u8],
) -> Result<Option<StoredEvent>> {
    get_event_by_id_with_operation(
        pool,
        community_id,
        id_bytes,
        crate::observability::WriterOperation::Authorization,
    )
    .await
}

pub(crate) async fn get_event_by_id_with_operation(
    pool: &PgPool,
    community_id: CommunityId,
    id_bytes: &[u8],
    operation: crate::observability::WriterOperation,
) -> Result<Option<StoredEvent>> {
    let mut connection = crate::observability::acquire_writer(pool, operation).await?;
    let row = sqlx::query(
        "SELECT id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id \
         FROM events WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL ORDER BY created_at DESC LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(id_bytes)
    .fetch_optional(&mut *connection)
    .await?;

    match row {
        Some(r) => row_to_stored_event(r),
        None => Ok(None),
    }
}

/// Partition-pruned event lookup by `(community_id, created_at, id)` on the
/// writer pool. Avoids scanning every monthly `events` partition when the
/// caller already knows the row's `created_at` timestamp (e.g., NIP-SL release).
pub(crate) async fn get_event_by_id_and_created_at_with_operation(
    pool: &PgPool,
    community_id: CommunityId,
    id_bytes: &[u8],
    created_at_secs: i64,
    operation: crate::observability::WriterOperation,
) -> Result<Option<StoredEvent>> {
    let created_at = chrono::DateTime::from_timestamp(created_at_secs, 0)
        .ok_or(DbError::InvalidTimestamp(created_at_secs))?;
    let mut connection = crate::observability::acquire_writer(pool, operation).await?;
    let row = sqlx::query(
        "SELECT id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id \
         FROM events WHERE community_id = $1 AND created_at = $2 AND id = $3 AND deleted_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(created_at)
    .bind(id_bytes)
    .fetch_optional(&mut *connection)
    .await?;

    match row {
        Some(r) => row_to_stored_event(r),
        None => Ok(None),
    }
}

/// Whether `event`'s stored key (community, signed timestamp, id) is taken,
/// deleted rows included: a row a soft delete left still conflicts on insert,
/// so its event was stored and delivered.
async fn event_key_stored(
    conn: &mut sqlx::PgConnection,
    community_id: CommunityId,
    event: &Event,
) -> Result<bool> {
    let seconds = i64::try_from(event.created_at.as_secs())
        .map_err(|_| DbError::InvalidTimestamp(i64::MAX))?;
    let created_at =
        DateTime::<Utc>::from_timestamp(seconds, 0).ok_or(DbError::InvalidTimestamp(seconds))?;
    // Plan with the signed timestamp so Postgres prunes partitions first.
    let row = sqlx::query(
        "SELECT 1 FROM events WHERE community_id = $1 AND id = $2 AND created_at = $3 LIMIT 1",
    )
    .persistent(false)
    .bind(community_id.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .bind(created_at)
    .fetch_optional(conn)
    .await?;
    Ok(row.is_some())
}

/// [`event_key_stored`] inside `tx`, which decides it under the same
/// snapshot and locks as the rest of the transaction.
pub async fn event_key_stored_in_transaction(tx: &mut CommunityTx, event: &Event) -> Result<bool> {
    let community = tx.community();
    event_key_stored(tx.conn(), community, event).await
}

pub(crate) async fn live_event_exists(
    conn: &mut sqlx::PgConnection,
    community_id: CommunityId,
    event: &Event,
) -> Result<bool> {
    let seconds = i64::try_from(event.created_at.as_secs())
        .map_err(|_| DbError::InvalidTimestamp(i64::MAX))?;
    let created_at =
        DateTime::<Utc>::from_timestamp(seconds, 0).ok_or(DbError::InvalidTimestamp(seconds))?;
    // Plan with the signed timestamp so Postgres can prune partitions before
    // taking locks. A generic prepared plan would lock all partitions on PG16.
    let row = sqlx::query(
        "SELECT 1 FROM events WHERE community_id = $1 AND id = $2 AND created_at = $3 AND deleted_at IS NULL LIMIT 1",
    )
    .persistent(false)
    .bind(community_id.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .bind(created_at)
    .fetch_optional(conn)
    .await?;
    Ok(row.is_some())
}

/// Fetches the latest global (channel-less) replaceable event
/// for a (kind, pubkey) pair.
///
/// Uses canonical NIP-16 ordering: `created_at DESC, id ASC LIMIT 1`.
/// This matches the write path's tie-breaking logic and handles historical
/// duplicate survivors where multiple live rows share the same timestamp.
pub async fn get_latest_global_replaceable(
    pool: &PgPool,
    community_id: CommunityId,
    kind: i32,
    pubkey_bytes: &[u8],
) -> Result<Option<StoredEvent>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let row = sqlx::query(
        "SELECT id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id \
         FROM events \
         WHERE community_id = $1 AND kind = $2 AND pubkey = $3 \
           AND (channel_id IS NULL OR channel_id = '00000000-0000-0000-0000-000000000000'::uuid) \
           AND deleted_at IS NULL \
         ORDER BY created_at DESC, id ASC \
         LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(kind)
    .bind(pubkey_bytes)
    .fetch_optional(&mut *connection)
    .await?;

    match row {
        Some(r) => row_to_stored_event(r),
        None => Ok(None),
    }
}

/// Fetches a single event by its raw 32-byte ID, **including soft-deleted rows**.
///
/// Most callers should use [`get_event_by_id`] instead. This variant is needed
/// when the caller must distinguish "never existed" from "was deleted" (e.g.
/// audit trails, compliance queries).
pub async fn get_event_by_id_including_deleted(
    pool: &PgPool,
    community_id: CommunityId,
    id_bytes: &[u8],
) -> Result<Option<StoredEvent>> {
    get_event_by_id_including_deleted_with_operation(
        pool,
        community_id,
        id_bytes,
        crate::observability::WriterOperation::Authorization,
    )
    .await
}

pub(crate) async fn get_event_by_id_including_deleted_with_operation(
    pool: &PgPool,
    community_id: CommunityId,
    id_bytes: &[u8],
    operation: crate::observability::WriterOperation,
) -> Result<Option<StoredEvent>> {
    let mut connection = crate::observability::acquire_writer(pool, operation).await?;
    let row = sqlx::query(
        "SELECT id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id \
         FROM events WHERE community_id = $1 AND id = $2 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(id_bytes)
    .fetch_optional(&mut *connection)
    .await?;

    match row {
        Some(r) => row_to_stored_event(r),
        None => Ok(None),
    }
}

/// Batch-fetch non-deleted events by their raw 32-byte IDs.
///
/// Returns events in arbitrary order — callers reorder as needed.
/// Uses a single `WHERE id IN (...)` query regardless of input size.
pub async fn get_events_by_ids(
    pool: &PgPool,
    community_id: CommunityId,
    ids: &[&[u8]],
) -> Result<Vec<StoredEvent>> {
    get_events_by_ids_with_operation(
        pool,
        community_id,
        ids,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await
}

pub(crate) async fn get_events_by_ids_with_operation(
    pool: &PgPool,
    community_id: CommunityId,
    ids: &[&[u8]],
    operation: crate::observability::WriterOperation,
) -> Result<Vec<StoredEvent>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let mut conn = crate::observability::acquire_writer(pool, operation).await?;
    get_events_by_ids_on(&mut conn, community_id, ids).await
}

/// [`get_events_by_ids`] on a specific session.
pub(crate) async fn get_events_by_ids_on(
    conn: &mut sqlx::PgConnection,
    community_id: CommunityId,
    ids: &[&[u8]],
) -> Result<Vec<StoredEvent>> {
    // scope-lint: manual: events WHERE community_id = bind
    if ids.is_empty() {
        return Ok(vec![]);
    }
    debug_assert!(ids.len() <= 500, "batch fetch should be bounded by caller");

    let mut qb: QueryBuilder<sqlx::Postgres> = QueryBuilder::new(
        "SELECT id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id \
         FROM events WHERE community_id = ",
    );
    qb.push_bind(community_id.as_uuid());
    qb.push(" AND deleted_at IS NULL AND id IN (");
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(id.to_vec());
    }
    qb.push(")");

    let rows = qb.build().fetch_all(&mut *conn).await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(ev) = row_to_stored_event(row)? {
            out.push(ev);
        }
    }
    Ok(out)
}

/// Parameters for [`insert_event_with_thread_metadata`].
#[derive(Debug)]
pub struct ThreadMetadataParams<'a> {
    /// The Nostr event ID of this message.
    pub event_id: &'a [u8],
    /// When the event was created.
    pub event_created_at: DateTime<Utc>,
    /// The channel this event belongs to.
    pub channel_id: Uuid,
    /// Event ID of the direct parent, if this is a reply.
    pub parent_event_id: Option<&'a [u8]>,
    /// When the parent event was created.
    pub parent_event_created_at: Option<DateTime<Utc>>,
    /// Event ID of the thread root, if this is a nested reply.
    pub root_event_id: Option<&'a [u8]>,
    /// When the root event was created.
    pub root_event_created_at: Option<DateTime<Utc>>,
    /// Nesting depth (root = 0).
    pub depth: i32,
    /// Whether this reply is broadcast to the channel timeline.
    pub broadcast: bool,
}

pub(crate) async fn insert_event_with_thread_metadata_tx(
    tx: &mut CommunityTx,
    event: &Event,
    channel_id: Option<Uuid>,
    thread_meta: Option<ThreadMetadataParams<'_>>,
) -> Result<(StoredEvent, bool)> {
    let community_id = tx.community();
    let kind_u16 = event.kind.as_u16();
    let kind_u32 = u32::from(kind_u16);

    if kind_u32 == KIND_AUTH {
        return Err(DbError::AuthEventRejected);
    }
    if is_ephemeral(kind_u32) {
        return Err(DbError::EphemeralEventRejected(kind_u16));
    }

    let id_bytes = event.id.as_bytes();
    let pubkey_bytes = event.pubkey.to_bytes();
    let sig_bytes = event.sig.serialize();
    let tags_json = serde_json::to_value(&event.tags)?;
    let kind_i32 = event_kind_i32(event);
    let created_at_secs = event.created_at.as_secs() as i64;
    let created_at = DateTime::from_timestamp(created_at_secs, 0)
        .ok_or(DbError::InvalidTimestamp(created_at_secs))?;
    let received_at = Utc::now();
    let d_tag = extract_d_tag(event);
    let not_before = extract_not_before(event);

    crate::channel_members::guard_channel_roster_event(tx, kind_i32, channel_id, &tags_json)
        .await?;

    let result = sqlx::query(
        r#"
        INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id, d_tag, not_before)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
        ON CONFLICT DO NOTHING
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(id_bytes.as_slice())
    .bind(pubkey_bytes.as_slice())
    .bind(created_at)
    .bind(kind_i32)
    .bind(&tags_json)
    .bind(&event.content)
    .bind(sig_bytes.as_slice())
    .bind(received_at)
    .bind(crate::channel_to_db(channel_id))
    .bind(d_tag.as_deref())
    .bind(not_before)
    .execute(tx.conn())
    .await?;

    // The relay resolves ancestry before opening this transaction. A bulk
    // deletion may commit while that write waits for community admission, so
    // the resolved parent is checked again here, and locked `FOR KEY SHARE`
    // until commit. The lock is what a foreign key would take, and it
    // conflicts with the `FOR UPDATE` that user-deletion content batches take
    // on the rows they erase: a batch either waits for this reply and then
    // sees it, or runs first and this check fails. It runs after the child
    // write, like a foreign key's check, and before the thread metadata
    // writes: batches lock events before thread metadata too.
    if let Some(meta) = &thread_meta {
        if let (Some(parent), Some(created)) = (meta.parent_event_id, meta.parent_event_created_at)
        {
            let exists = crate::store::reference_check::lock_event(
                tx.conn(),
                community_id,
                parent,
                created,
                false,
            )
            .await?;
            if !exists {
                return Err(DbError::InvalidData(
                    "reply parent disappeared before persistence".into(),
                ));
            }
        }
    }

    let was_inserted = result.rows_affected() > 0;

    if was_inserted {
        crate::replica_fence::guard_event_created_at_floor(tx, created_at, channel_id).await?;
        crate::store::event_follow_up::after_admitted_insert(
            tx,
            id_bytes.as_slice(),
            created_at,
            kind_i32,
            channel_id,
        )
        .await?;
        crate::store::activity::stage(
            tx,
            event,
            created_at,
            received_at,
            channel_id,
            thread_meta.as_ref(),
        );

        if let Some(ref meta) = thread_meta {
            // The metadata rows below (the reply's and the parent and root
            // stubs) all name this channel. The check runs first, so a missing
            // channel fails the whole transaction, event insert included.
            crate::store::reference_check::require_channel(
                tx.conn(),
                community_id,
                meta.channel_id,
            )
            .await?;
            let broadcast_val: bool = meta.broadcast;

            let tm_result = sqlx::query(
                r#"
                INSERT INTO thread_metadata
                    (community_id, event_created_at, event_id, channel_id,
                     parent_event_id, parent_event_created_at,
                     root_event_id, root_event_created_at,
                     depth, broadcast)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
                ON CONFLICT DO NOTHING
                "#,
            )
            .bind(community_id.as_uuid())
            .bind(meta.event_created_at)
            .bind(meta.event_id)
            .bind(meta.channel_id)
            .bind(meta.parent_event_id)
            .bind(meta.parent_event_created_at)
            .bind(meta.root_event_id)
            .bind(meta.root_event_created_at)
            .bind(meta.depth)
            .bind(broadcast_val)
            .execute(tx.conn())
            .await?;

            // Only bump reply counts if the metadata row was actually inserted.
            if tm_result.rows_affected() > 0 {
                if let Some(pid) = meta.parent_event_id {
                    // Ensure the parent has a thread_metadata row so the UPDATE
                    // below has something to hit. Root (depth=0) messages don't
                    // get a row on first insert, so we create a stub here.
                    let parent_ts = meta
                        .parent_event_created_at
                        .unwrap_or(meta.event_created_at);
                    sqlx::query(
                        r#"
                        INSERT INTO thread_metadata
                            (community_id, event_created_at, event_id, channel_id,
                             parent_event_id, parent_event_created_at,
                             root_event_id, root_event_created_at,
                             depth, broadcast)
                        VALUES ($1, $2, $3, $4, NULL, NULL, NULL, NULL, 0, false)
                        ON CONFLICT DO NOTHING
                        "#,
                    )
                    .bind(community_id.as_uuid())
                    .bind(parent_ts)
                    .bind(pid)
                    .bind(meta.channel_id)
                    .execute(tx.conn())
                    .await?;

                    // Ensure the root also has a row (may differ from parent for nested replies).
                    if let Some(root_id) = meta.root_event_id {
                        if root_id != pid {
                            let root_ts =
                                meta.root_event_created_at.unwrap_or(meta.event_created_at);
                            sqlx::query(
                                r#"
                                INSERT INTO thread_metadata
                                    (community_id, event_created_at, event_id, channel_id,
                                     parent_event_id, parent_event_created_at,
                                     root_event_id, root_event_created_at,
                                     depth, broadcast)
                                VALUES ($1, $2, $3, $4, NULL, NULL, NULL, NULL, 0, false)
                                ON CONFLICT DO NOTHING
                                "#,
                            )
                            .bind(community_id.as_uuid())
                            .bind(root_ts)
                            .bind(root_id)
                            .bind(meta.channel_id)
                            .execute(tx.conn())
                            .await?;
                        }
                    }

                    sqlx::query(
                        r#"
                        UPDATE thread_metadata
                        SET reply_count = reply_count + 1, last_reply_at = NOW()
                        WHERE community_id = $1 AND event_id = $2
                        "#,
                    )
                    .bind(community_id.as_uuid())
                    .bind(pid)
                    .execute(tx.conn())
                    .await?;

                    if let Some(root_id) = meta.root_event_id {
                        sqlx::query(
                            r#"
                            UPDATE thread_metadata
                            SET descendant_count = descendant_count + 1
                            WHERE community_id = $1 AND event_id = $2
                            "#,
                        )
                        .bind(community_id.as_uuid())
                        .bind(root_id)
                        .execute(tx.conn())
                        .await?;
                    }
                }
            }
        }

        crate::operator_listener::enqueue_mentions_in_transaction(tx, event).await?;
    }

    Ok((
        StoredEvent::with_received_at(event.clone(), received_at, channel_id, true),
        was_inserted,
    ))
}

pub(crate) async fn acquire_canvas_event_write_lock_if_needed(
    tx: &mut CommunityTx,
    event: &Event,
    channel_id: Option<Uuid>,
) -> Result<()> {
    if event_kind_i32(event) != KIND_CANVAS as i32 {
        return Ok(());
    }

    let Some(channel_id) = channel_id else {
        return Ok(());
    };

    acquire_canvas_coordinate_lock(tx, channel_id).await
}

/// Take the per-`(community, canvas kind, channel)` advisory lock that
/// serializes canvas writes on one channel head, author excluded.
async fn acquire_canvas_coordinate_lock(tx: &mut CommunityTx, channel_id: Uuid) -> Result<()> {
    let community_id = tx.community();
    use crate::store::replaceable::event_replacement_lock_key;

    let lock_key = event_replacement_lock_key(
        community_id,
        KIND_CANVAS as i32,
        &[],
        Some(channel_id.as_bytes().as_slice()),
    );
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(lock_key)
        .execute(tx.conn())
        .await?;
    Ok(())
}

/// Atomically insert an event and its optional thread metadata.
///
/// `insert_event` and `insert_thread_metadata` calls could leave reply counters
/// inconsistent if one succeeded and the other failed. Keep this as one
/// transaction so reply metadata and counters commit together with the event.
///
/// For kind-40100 (canvas) events with a `channel_id`, acquires the same
/// `(community, kind, channel)` advisory lock used by
/// [`insert_canvas_head_checked`] so that untagged unconditional canvas appends
/// serialize against concurrent tagged writes on the same coordinate. Untagged
/// writes remain unconditional — they never conflict — but must not race the
/// head read inside a concurrent tagged transaction.
///
/// Returns `(StoredEvent, was_inserted)`.
pub async fn insert_event_with_thread_metadata(
    pool: &PgPool,
    community_id: CommunityId,
    event: &Event,
    channel_id: Option<Uuid>,
    thread_meta: Option<ThreadMetadataParams<'_>>,
) -> Result<(StoredEvent, bool)> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::channel_or_home(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    acquire_canvas_event_write_lock_if_needed(&mut tx, event, channel_id).await?;
    let result =
        insert_event_with_thread_metadata_tx(&mut tx, event, channel_id, thread_meta).await?;
    tx.commit().await?;
    Ok(result)
}

/// The body of [`Db::insert_event_with_thread_metadata`] on a caller-owned
/// transaction, for callers that commit related writes with the event. The
/// caller owns commit or rollback.
pub async fn insert_event_with_thread_metadata_in_transaction(
    tx: &mut CommunityTx,
    event: &Event,
    channel_id: Option<Uuid>,
    thread_meta: Option<ThreadMetadataParams<'_>>,
) -> Result<(StoredEvent, bool)> {
    acquire_canvas_event_write_lock_if_needed(tx, event, channel_id).await?;
    let result = insert_event_with_thread_metadata_tx(tx, event, channel_id, thread_meta).await?;
    if result.1 {
        crate::insert_mentions_in_transaction(tx, event, channel_id).await?;
    }
    Ok(result)
}

/// The body of [`Db::insert_event_with_serving_write_guard`] on a caller-owned
/// transaction, for a serving write that commits the event with related
/// changes (a Git land and its kind:30618). The caller owns commit or rollback.
///
/// Mentions are indexed in the event's own transaction so a concurrent
/// deletion cannot strand an orphan row. A savepoint keeps the best-effort
/// contract: an indexing failure never rejects an otherwise valid event.
pub async fn insert_event_in_serving_transaction(
    tx: &mut CommunityTx,
    event: &Event,
    channel_id: Option<Uuid>,
) -> Result<(StoredEvent, bool)> {
    acquire_canvas_event_write_lock_if_needed(tx, event, channel_id).await?;
    let result = insert_event_with_thread_metadata_tx(tx, event, channel_id, None).await?;
    if result.1 {
        sqlx::query("SAVEPOINT serving_write_mentions")
            .execute(tx.conn())
            .await?;
        match crate::insert_mentions_in_transaction(tx, event, channel_id).await {
            Ok(()) => {
                sqlx::query("RELEASE SAVEPOINT serving_write_mentions")
                    .execute(tx.conn())
                    .await?;
            }
            Err(e) => {
                sqlx::query("ROLLBACK TO SAVEPOINT serving_write_mentions")
                    .execute(tx.conn())
                    .await?;
                tracing::warn!(event_id = %event.id, error_kind = %e.kind(), "Failed to insert mentions");
            }
        }
    }
    Ok(result)
}

/// Outcome of a channel-head conditional canvas write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelHeadWriteStatus {
    /// The event was appended as the new channel head.
    Inserted,
    /// The exact event already existed (idempotent replay of the current head).
    Duplicate,
    /// `ExpectedHead` was supplied but no live head exists for the channel.
    RevisionMissing,
    /// The live head id did not match `ExpectedHead`, or `ExpectNoHead` was
    /// required but a head already exists.
    RevisionMismatch,
    /// Precondition matched but the candidate does not sort ahead of the head
    /// under `created_at DESC, id ASC`; accepting it would not change the
    /// visible canvas.
    SupersedeFailed,
}

/// Optimistic-concurrency precondition for [`insert_canvas_head_checked`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelHeadPrecondition<'a> {
    /// Require that no live head exists yet (first creation of the canvas).
    ExpectNoHead,
    /// Require the live head to match this validated 32-byte event ID.
    ExpectedHead(&'a [u8]),
}

/// Returns `true` iff a candidate canvas event sorts strictly ahead of the
/// current head under `created_at DESC, id ASC`.
fn candidate_supersedes_head(
    candidate: &Event,
    candidate_id: &[u8; 32],
    head_created_at: DateTime<Utc>,
    head_id: &[u8],
) -> bool {
    let candidate_secs = candidate.created_at.as_secs() as i64;
    let head_secs = head_created_at.timestamp();
    match candidate_secs.cmp(&head_secs) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => candidate_id.as_slice() < head_id,
    }
}

/// Conditionally append a canvas event (kind 40100) as its channel's head
/// under an optimistic-concurrency precondition.
///
/// Any other kind is rejected with [`DbError::InvalidData`] before a
/// transaction opens: the head read and the coordinate lock below are only
/// meaningful for canvas, so the contract is enforced rather than assumed.
///
/// Acquires a per-`(community, kind, channel)` advisory lock (author excluded
/// so cross-author concurrent edits serialize on the same head), reads the head
/// under `created_at DESC, id ASC`, evaluates the precondition, and on success
/// inserts the event and its mentions in the same transaction. Failures are
/// pure reads — nothing is mutated.
///
/// A matching `ExpectedHead` precondition also requires the candidate to sort
/// strictly ahead of the head; if not, returns `SupersedeFailed`. Re-submitting
/// the byte-identical live head short-circuits to `Duplicate` without evaluating
/// the precondition (safe transport-retry semantics).
pub async fn insert_canvas_head_checked(
    pool: &PgPool,
    community_id: CommunityId,
    event: &Event,
    channel_id: Uuid,
    precondition: ChannelHeadPrecondition<'_>,
) -> Result<(StoredEvent, ChannelHeadWriteStatus)> {
    let kind_i32 = buzz_core::kind::event_kind_i32(event);
    if kind_i32 != KIND_CANVAS as i32 {
        return Err(DbError::InvalidData(format!(
            "insert_canvas_head_checked requires kind {KIND_CANVAS}, got {kind_i32}"
        )));
    }
    let received_at = Utc::now();
    let incoming_id = event.id.as_bytes();

    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::Channel(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    acquire_canvas_coordinate_lock(&mut tx, channel_id).await?;

    let head: Option<(Vec<u8>, DateTime<Utc>)> = sqlx::query_as(
        "SELECT id, created_at FROM events \
         WHERE community_id = $1 AND kind = $2 AND channel_id = $3 AND deleted_at IS NULL \
         ORDER BY created_at DESC, id ASC LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(kind_i32)
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?;

    // Idempotent replay: the incoming event is already the live head.
    if head
        .as_ref()
        .is_some_and(|(id, _)| id.as_slice() == incoming_id.as_slice())
    {
        tx.rollback().await?;
        return Ok((
            StoredEvent::with_received_at(event.clone(), received_at, Some(channel_id), true),
            ChannelHeadWriteStatus::Duplicate,
        ));
    }

    let status = match (precondition, head.as_ref()) {
        (ChannelHeadPrecondition::ExpectNoHead, None) => None,
        (ChannelHeadPrecondition::ExpectNoHead, Some(_)) => {
            Some(ChannelHeadWriteStatus::RevisionMismatch)
        }
        (ChannelHeadPrecondition::ExpectedHead(_), None) => {
            Some(ChannelHeadWriteStatus::RevisionMissing)
        }
        (ChannelHeadPrecondition::ExpectedHead(expected), Some((id, head_created_at))) => {
            if id.as_slice() != expected {
                Some(ChannelHeadWriteStatus::RevisionMismatch)
            } else if !candidate_supersedes_head(event, incoming_id, *head_created_at, id) {
                Some(ChannelHeadWriteStatus::SupersedeFailed)
            } else {
                None
            }
        }
    };
    if let Some(status) = status {
        tx.rollback().await?;
        return Ok((
            StoredEvent::with_received_at(event.clone(), received_at, Some(channel_id), false),
            status,
        ));
    }

    let (stored, was_inserted) =
        insert_event_with_thread_metadata_tx(&mut tx, event, Some(channel_id), None).await?;
    if !was_inserted {
        // The primary-key row already exists. The idempotent-replay branch above
        // already returned `Duplicate` for the case where the incoming event is
        // the canonical live head. Reaching here means the row exists but is NOT
        // the live head (e.g. soft-deleted). Because every kind-40100 mutator
        // serializes on this advisory key, no concurrent writer can have changed
        // the live head since our read above, so the truthful result is
        // `RevisionMismatch` — a false `Duplicate` would acknowledge a write
        // that did not become live.
        tx.rollback().await?;
        return Ok((stored, ChannelHeadWriteStatus::RevisionMismatch));
    }
    crate::insert_mentions_in_transaction(&mut tx, event, Some(channel_id)).await?;
    tx.commit().await?;

    Ok((stored, ChannelHeadWriteStatus::Inserted))
}

/// Reject a query whose scope is not [`EventQuery::scope`], so the scope a
/// router reads names the same keys the query's `WHERE` clause filters.
fn check_query_scope(scope: &Scope, q: &EventQuery) -> Result<()> {
    let expected = q.scope();
    if *scope != expected {
        return Err(DbError::InvalidData(format!(
            "query reads {expected:?}, but its scope is {scope:?}"
        )));
    }
    Ok(())
}

/// Returns `true` when `q` names NIP-SL schedule instructions (`kind:30360`)
/// or statuses (`kind:30361`) and therefore must read from the writer rather
/// than a lagging read replica (NIP-SL complete-read guarantee).
pub(crate) fn requires_writer_for_schedule_kinds(q: &EventQuery) -> bool {
    q.kinds.as_ref().is_some_and(|kinds| {
        kinds.iter().any(|&k| {
            k == buzz_core::kind::KIND_SCHEDULE_INSTRUCTION as i32
                || k == buzz_core::kind::KIND_SCHEDULE_STATUS as i32
        })
    })
}

/// The replica may identify whether authorization is needed. It never
/// decides Git visibility: discard any affected page or COUNT entirely.
fn git_replica_probe(query: &EventQuery) -> Option<EventQuery> {
    query.git_reader.as_ref()?;
    let mut probe = query.clone();
    probe.git_reader = None;
    Some(probe)
}

impl Db {
    /// Inserts an event. Returns `(StoredEvent, was_inserted)` — `false` on duplicate.
    ///
    /// Scope: [`Scope::Channel`] for a channel event, [`Scope::Home`] for an
    /// event with no channel. A cross-scope write: it also writes one
    /// mention row per p-tagged user ([`Scope::User`]).
    #[datastore_span(name = "insert_event", system = "postgresql")]
    pub async fn insert_event(
        &self,
        scope: Scope,
        event: &nostr::Event,
    ) -> Result<(StoredEvent, bool)> {
        let (community, channel_id) = scope.channel_or_home_key()?;
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            crate::WriteScope::channel_or_home(community, channel_id),
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        tx.set_push_enqueue(self.push_enqueue.clone());
        let result = crate::event::insert_event_in_transaction(&mut tx, event, channel_id).await?;
        if result.1 {
            crate::insert_mentions_in_transaction(&mut tx, event, channel_id).await?;
        }
        tx.commit().await?;
        Ok(result)
    }

    /// Queries events matching the given filter parameters.
    ///
    /// Always reads from the WRITER pool. If the result influences a write
    /// or a permission decision, this is the method to call. Display-path
    /// callers that tolerate bounded staleness should use
    /// [`Db::query_events_routed`] instead — converting a caller is an
    /// explicit, per-callsite decision, never a change to this method.
    ///
    /// Scope: [`EventQuery::scope`]. Any other scope is rejected, so the
    /// scope names the same channels the query filters on.
    #[datastore_span(name = "query_events", system = "postgresql")]
    pub async fn query_events(&self, scope: Scope, q: &EventQuery) -> Result<Vec<StoredEvent>> {
        check_query_scope(&scope, q)?;
        crate::event::query_events_with_operation(
            &self.pool,
            q,
            crate::observability::WriterOperation::Authorization,
        )
        .await
    }

    /// [`Db::query_events`] for a client read pinned to the writer, such as a
    /// relay HTTP read carrying `"consistency": "strong"`.
    ///
    /// Each call holds a [`Db::strong_read_gate`] permit for its query, so a
    /// fleet-wide burst of these reads, however many filters each request
    /// carries, cannot crowd out the authentication, membership and
    /// moderation reads only the writer serves. The permit is held until the
    /// statement ends, even if the caller goes away first, because a dropped
    /// sqlx future leaves its statement running on the writer. A read that
    /// waits a second without a permit is rejected with the retryable
    /// [`sqlx::Error::PoolTimedOut`] and never runs. A query that matches
    /// nothing by construction (such as `limit: 0`) is answered without a
    /// permit. Recorded on
    /// `buzz_db_route_decision{path}` as `decision="writer", reason="strong"`
    /// or `decision="rejected", reason="strong_read_cap"`.
    pub async fn query_events_strong(
        &self,
        path: &'static str,
        scope: Scope,
        q: &EventQuery,
    ) -> Result<Vec<StoredEvent>> {
        check_query_scope(&scope, q)?;
        if let Some(answer) = crate::event::answer_without_db(q) {
            return answer;
        }
        let permit = self
            .strong_reads
            .admit(crate::runtime::STRONG_READ_PERMIT_WAIT)
            .await;
        let (decision, reason) = match permit {
            Some(_) => ("writer", "strong"),
            None => ("rejected", "strong_read_cap"),
        };
        metrics::counter!(
            "buzz_db_route_decision",
            "path" => path,
            "decision" => decision,
            "reason" => reason,
        )
        .increment(1);
        let Some(permit) = permit else {
            return Err(sqlx::Error::PoolTimedOut.into());
        };
        let (db, q) = (self.clone(), q.clone());
        let read = tokio::spawn(
            async move {
                let rows = db.query_events(scope, &q).await;
                drop(permit);
                rows
            }
            .in_current_span(),
        );
        match read.await {
            Ok(rows) => rows,
            Err(e) => std::panic::resume_unwind(e.into_panic()),
        }
    }

    /// Query authoritative event state that directly controls a durable event
    /// mutation or its post-commit side effects.
    ///
    /// Scope: as [`Db::query_events`].
    #[datastore_span(name = "query_events_for_event_write", system = "postgresql")]
    pub async fn query_events_for_event_write(
        &self,
        scope: Scope,
        q: &EventQuery,
    ) -> Result<Vec<StoredEvent>> {
        check_query_scope(&scope, q)?;
        crate::event::query_events_with_operation(
            &self.pool,
            q,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
    }

    /// Query authoritative event state for background reconciliation or repair.
    ///
    /// Scope: as [`Db::query_events`].
    #[datastore_span(name = "query_events_for_maintenance", system = "postgresql")]
    pub async fn query_events_for_maintenance(
        &self,
        scope: Scope,
        q: &EventQuery,
    ) -> Result<Vec<StoredEvent>> {
        check_query_scope(&scope, q)?;
        crate::event::query_events_with_operation(
            &self.pool,
            q,
            crate::observability::WriterOperation::Maintenance,
        )
        .await
    }

    // An explicit Git filter always uses current visibility on the primary.
    // A kindless page with no offset can use the replica if no Git row makes
    // its candidate page. An offset could hide Git candidates in earlier pages.
    fn git_read_needs_primary(&self, query: &EventQuery) -> bool {
        query.git_reader.is_some()
            && (query.kinds.is_some() || query.offset.is_some_and(|offset| offset > 0))
            && self.read_pool.is_some()
            && self.replica_read_max_age.is_some()
    }

    /// [`Db::query_events`] with replica routing — the opt-in fast path for
    /// display reads.
    ///
    /// Rule of thumb: **if the result influences a write or a permission,
    /// it reads from the writer** — do not convert such a caller to this
    /// method. Every new caller must be added to the caller-classification
    /// table in `PLANS/REPLICA_FULL_READ_ROUTING_DESIGN.md`.
    ///
    /// Routing derives the strongest sound predicate from the query shape
    /// ([`crate::RoutePredicate::for_query`]): a channel-pinned query with an
    /// `until` upper bound may be served covered (provably complete below
    /// the fence wall); anything else is bounded-staleness only. The whole
    /// seam is gated on `BUZZ_REPLICA_READ_MAX_AGE_MS` (default off): when
    /// unset, even covered-eligible queries stay on the writer, so merging
    /// this seam is a true no-op until the budget is configured. Every
    /// failure fails closed to the writer, except a statement-timeout cancel
    /// (57014), which is surfaced rather than re-run, and a busy reader,
    /// which rejects the read as retryable (see [`Db::route_read`]).
    ///
    /// Scope: as [`Db::query_events`].
    #[datastore_span(name = "query_events_routed", system = "postgresql")]
    pub async fn query_events_routed(
        &self,
        scope: Scope,
        path: &'static str,
        q: &EventQuery,
    ) -> Result<Vec<StoredEvent>> {
        let predicate = crate::RoutePredicate::for_query(q, self.replica_read_max_age.is_some());
        self.query_events_with_route(scope, path, q, predicate)
            .await
    }

    /// A subscription history read that must include every event committed
    /// before the live interest it overlaps was confirmed at `live_since`.
    ///
    /// A replica may lag, and a read that misses an event committed before
    /// the confirm would be followed by an EOSE that tells the client its
    /// history is complete, and by no live copy: the event was published
    /// before anything here listened. So the read is served only by a reader
    /// session proved to have replayed a heartbeat sent after `live_since`
    /// (see [`Db::route_live_history`]). With replica routing configured it
    /// never falls back to the writer: when no such session is available in
    /// time, or the replica page fails, it returns
    /// [`crate::DbError::LiveHistoryUnavailable`] (or the replica's statement
    /// cancel). Same caller-classification table as
    /// [`Db::query_events_routed`].
    ///
    /// Scope: as [`Db::query_events`].
    #[datastore_span(name = "query_events_live_history", system = "postgresql")]
    pub async fn query_events_live_history(
        &self,
        scope: Scope,
        path: &'static str,
        q: &EventQuery,
        live_since: std::time::Instant,
    ) -> Result<Vec<StoredEvent>> {
        check_query_scope(&scope, q)?;
        if let Some(answer) = crate::event::answer_without_db(q) {
            return answer;
        }
        if crate::event::requires_writer_for_schedule_kinds(q) || self.git_read_needs_primary(q) {
            Self::record_route(path, "writer", "kind_requires_writer");
            return self.query_events(scope, q).await;
        }
        match self.route_live_history(path, live_since).await? {
            crate::LiveHistoryRoute::Writer => {
                crate::event::query_events_with_operation(
                    &self.pool,
                    q,
                    crate::observability::WriterOperation::SubscriptionHistory,
                )
                .await
            }
            crate::LiveHistoryRoute::Replica(mut tx) => {
                match crate::event::query_events_on(&mut tx, q, crate::event::ReadDeadline::Session)
                    .await
                {
                    Ok(events) => {
                        Self::record_route(path, "replica", "sent_since");
                        Ok(events)
                    }
                    Err(e) if e.is_statement_cancelled() => {
                        Self::record_route(path, "replica", "statement_cancelled");
                        Err(e)
                    }
                    Err(e) => {
                        tracing::warn!(path, error_kind = %e.kind(), "live history replica read failed");
                        Self::record_route(path, "rejected", "replica_error");
                        Err(crate::DbError::LiveHistoryUnavailable("replica_error"))
                    }
                }
            }
        }
    }

    /// [`Db::query_events_routed`] restricted to the BOUNDED arm — for
    /// reads whose result feeds a COUNT rather than a displayed page.
    ///
    /// The covered arm bounds insert-completeness only; stale deletions can
    /// briefly inflate the result set (see [`crate::RoutePredicate::Covered`]). A
    /// display page absorbs that per-row; a number derived from the rows
    /// does not. Same classification-table requirement as
    /// [`Db::query_events_routed`].
    ///
    /// Scope: as [`Db::query_events`].
    #[datastore_span(name = "query_events_routed_bounded", system = "postgresql")]
    pub async fn query_events_routed_bounded(
        &self,
        scope: Scope,
        path: &'static str,
        q: &EventQuery,
    ) -> Result<Vec<StoredEvent>> {
        self.query_events_with_route(scope, path, q, crate::RoutePredicate::Bounded)
            .await
    }

    async fn query_events_with_route(
        &self,
        scope: Scope,
        path: &'static str,
        q: &EventQuery,
        predicate: crate::RoutePredicate,
    ) -> Result<Vec<StoredEvent>> {
        check_query_scope(&scope, q)?;
        if let Some(answer) = crate::event::answer_without_db(q) {
            return answer;
        }
        if crate::event::requires_writer_for_schedule_kinds(q) {
            return crate::event::query_events_with_operation(
                &self.pool,
                q,
                crate::observability::WriterOperation::SubscriptionHistory,
            )
            .await;
        }
        if self.git_read_needs_primary(q) {
            Self::record_route(path, "writer", "git_visibility");
            return self.query_events(scope, q).await;
        }
        match self
            .route_read(
                path,
                predicate,
                crate::observability::ReaderOperation::SubscriptionHistory,
            )
            .await?
        {
            crate::RouteDecision::Replica(mut tx, _entry, reason) => {
                let probe = git_replica_probe(q);
                match crate::event::query_events_on(
                    &mut tx,
                    probe.as_ref().unwrap_or(q),
                    crate::event::ReadDeadline::Session,
                )
                .await
                {
                    Ok(events)
                        if probe.is_some()
                            && events.iter().any(|event| {
                                crate::git_visibility::KINDS
                                    .contains(&i32::from(event.event.kind.as_u16()))
                            }) =>
                    {
                        // None of the replica's Git candidates can cross the
                        // authorization boundary. Re-run the full page so
                        // visibility is applied before the limit on primary.
                        drop(tx);
                        Self::record_route(path, "writer", "git_visibility");
                        self.query_events(scope, q).await
                    }
                    Ok(events) => {
                        Self::record_route(path, "replica", reason);
                        Ok(events)
                    }
                    // Surface a cancel instead of re-running it on the writer; see
                    // `DbError::is_statement_cancelled` for the trade-off.
                    Err(e) if e.is_statement_cancelled() => {
                        Self::record_route(path, "replica", "statement_cancelled");
                        Err(e)
                    }
                    Err(e) => {
                        // Mid-query replica failure: fail closed to the
                        // writer rather than surfacing a routed error.
                        tracing::warn!(path, error_kind = %e.kind(), "replica read failed; re-running on writer");
                        Self::record_route(path, "writer", "replica_error");
                        // Release the reader and its history permit before the
                        // writer re-run, so a replica-error burst can't fill the cap.
                        drop(tx);
                        crate::event::query_events_with_operation(
                            &self.pool,
                            q,
                            crate::observability::WriterOperation::SubscriptionHistory,
                        )
                        .await
                    }
                }
            }
            crate::RouteDecision::Writer => {
                crate::event::query_events_with_operation(
                    &self.pool,
                    q,
                    crate::observability::WriterOperation::SubscriptionHistory,
                )
                .await
            }
        }
    }

    /// Count events matching the given query (NIP-45 COUNT support).
    ///
    /// Always reads from the WRITER pool — see [`Db::query_events`] for the
    /// writer-vs-routed rule.
    ///
    /// Scope: as [`Db::query_events`].
    #[datastore_span(name = "count_events", system = "postgresql")]
    pub async fn count_events(&self, scope: Scope, q: &EventQuery) -> Result<i64> {
        check_query_scope(&scope, q)?;
        crate::event::count_events(&self.pool, q).await
    }

    /// [`Db::count_events`] with replica routing — same contract, rules,
    /// and classification-table requirement as [`Db::query_events_routed`].
    ///
    /// Counts route on the BOUNDED arm only, never covered: the covered
    /// arm bounds insert-completeness but not deletion visibility (soft
    /// deletes are UPDATEs outside the floor check), and a count has no
    /// downstream per-row re-filter to absorb extra rows — a silently
    /// inflated number for up to `FENCE_STALENESS` is a different product
    /// statement than a page briefly showing a deleted row. `Bounded` ties
    /// the error to the accepted budget `B`.
    ///
    /// Scope: as [`Db::query_events`].
    #[datastore_span(name = "count_events_routed", system = "postgresql")]
    pub async fn count_events_routed(
        &self,
        scope: Scope,
        path: &'static str,
        q: &EventQuery,
    ) -> Result<i64> {
        check_query_scope(&scope, q)?;
        if crate::event::requires_writer_for_schedule_kinds(q) {
            return crate::event::count_events(&self.pool, q).await;
        }
        if self.git_read_needs_primary(q) {
            Self::record_route(path, "writer", "git_visibility");
            return self.count_events(scope, q).await;
        }
        match self
            .route_read(
                path,
                crate::RoutePredicate::Bounded,
                crate::observability::ReaderOperation::SubscriptionHistory,
            )
            .await?
        {
            crate::RouteDecision::Replica(mut tx, _entry, reason) => {
                let probe = git_replica_probe(q);
                match count_events_with_probe(
                    &mut tx,
                    probe.as_ref().unwrap_or(q),
                    crate::event::ReadDeadline::Session,
                    probe.is_some(),
                )
                .await
                {
                    Ok((_, true)) => {
                        drop(tx);
                        Self::record_route(path, "writer", "git_visibility");
                        self.count_events(scope, q).await
                    }
                    Ok((count, false)) => {
                        Self::record_route(path, "replica", reason);
                        Ok(count)
                    }
                    // Surface a cancel instead of re-running it on the writer; see
                    // `DbError::is_statement_cancelled` for the trade-off.
                    Err(e) if e.is_statement_cancelled() => {
                        Self::record_route(path, "replica", "statement_cancelled");
                        Err(e)
                    }
                    Err(e) => {
                        tracing::warn!(path, error_kind = %e.kind(), "replica count failed; re-running on writer");
                        Self::record_route(path, "writer", "replica_error");
                        // Release the reader and its history permit before the
                        // writer re-run, so a replica-error burst can't fill the cap.
                        drop(tx);
                        crate::event::count_events(&self.pool, q).await
                    }
                }
            }
            crate::RouteDecision::Writer => crate::event::count_events(&self.pool, q).await,
        }
    }

    /// Resolve creator-signed huddle-start links for bounded parent/session sets.
    ///
    /// Scope: [`Scope::Channels`] listing the parent channels.
    #[datastore_span(name = "huddle_started_links", system = "postgresql")]
    pub async fn huddle_started_links(
        &self,
        scope: Scope,
        ephemeral_channel_ids: &[Uuid],
    ) -> Result<Vec<(Uuid, Uuid, Vec<u8>)>> {
        let (community_id, parent_channel_ids) = scope.channels_key()?;
        crate::event::huddle_started_links(
            &self.pool,
            community_id,
            parent_channel_ids,
            ephemeral_channel_ids,
        )
        .await
    }

    /// Return whether a creator-signed huddle-start event links a parent
    /// channel to the requested ephemeral huddle channel.
    ///
    /// Scope: [`Scope::Channel`] of the parent channel.
    #[datastore_span(name = "huddle_started_link_exists", system = "postgresql")]
    pub async fn huddle_started_link_exists(
        &self,
        scope: Scope,
        ephemeral_channel_id: Uuid,
        creator_pubkey: &[u8],
    ) -> Result<bool> {
        let (community_id, parent_channel_id) = scope.channel_key()?;
        crate::event::huddle_started_link_exists(
            &self.pool,
            community_id,
            parent_channel_id,
            ephemeral_channel_id,
            creator_pubkey,
        )
        .await
    }

    /// Validate a huddle link while admitting a huddle event for persistence.
    ///
    /// Scope: [`Scope::Channel`] of the parent channel.
    #[datastore_span(
        name = "huddle_started_link_exists_for_event_write",
        system = "postgresql"
    )]
    pub async fn huddle_started_link_exists_for_event_write(
        &self,
        scope: Scope,
        ephemeral_channel_id: Uuid,
        creator_pubkey: &[u8],
    ) -> Result<bool> {
        let (community_id, parent_channel_id) = scope.channel_key()?;
        crate::event::huddle_started_link_exists_with_operation(
            &self.pool,
            community_id,
            parent_channel_id,
            ephemeral_channel_id,
            creator_pubkey,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
    }

    /// Fetch the latest replaceable event for a (kind, pubkey) pair.
    ///
    /// Uses canonical NIP-16 ordering: `created_at DESC, id ASC`.
    /// This matches the write path in [`replace_addressable_event`] and handles
    /// historical duplicate survivors correctly.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "get_latest_global_replaceable", system = "postgresql")]
    pub async fn get_latest_global_replaceable(
        &self,
        scope: Scope,
        kind: i32,
        pubkey_bytes: &[u8],
    ) -> Result<Option<StoredEvent>> {
        let community_id = scope.home_key()?;
        crate::event::get_latest_global_replaceable(&self.pool, community_id, kind, pubkey_bytes)
            .await
    }

    /// Fetches a single non-deleted event by its raw ID bytes.
    ///
    /// Returns `None` if the event does not exist or has been soft-deleted.
    ///
    /// Scope: any community scope (lookup by event id). The caller passes the
    /// most specific scope it knows; this is a remaining cross-scope query.
    #[datastore_span(name = "get_event_by_id", system = "postgresql")]
    pub async fn get_event_by_id(
        &self,
        scope: Scope,
        id_bytes: &[u8],
    ) -> Result<Option<StoredEvent>> {
        let community_id = scope.community_key()?;
        crate::event::get_event_by_id(&self.pool, community_id, id_bytes).await
    }

    /// Fetch an event as a prerequisite of an event write or durable
    /// post-write side effect.
    ///
    /// Scope: as [`Db::get_event_by_id`].
    #[datastore_span(name = "get_event_by_id_for_event_write", system = "postgresql")]
    pub async fn get_event_by_id_for_event_write(
        &self,
        scope: Scope,
        id_bytes: &[u8],
    ) -> Result<Option<StoredEvent>> {
        let community_id = scope.community_key()?;
        crate::event::get_event_by_id_with_operation(
            &self.pool,
            community_id,
            id_bytes,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
    }

    /// Partition-pruned fetch of a single event by `(community_id, created_at, id)`
    /// as a prerequisite of an event write or scheduled-send release.
    #[datastore_span(
        name = "get_event_by_id_and_created_at_for_event_write",
        system = "postgresql"
    )]
    pub async fn get_event_by_id_and_created_at_for_event_write(
        &self,
        community_id: CommunityId,
        id_bytes: &[u8],
        created_at_secs: i64,
    ) -> Result<Option<StoredEvent>> {
        crate::event::get_event_by_id_and_created_at_with_operation(
            &self.pool,
            community_id,
            id_bytes,
            created_at_secs,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
    }

    /// Checks the writer for `event`'s stored key (community, signed
    /// timestamp, id), soft-deleted rows included: such a row still
    /// conflicts on insert, so the event was stored.
    #[datastore_span(name = "event_key_stored_for_event_write", system = "postgresql")]
    pub async fn event_key_stored_for_event_write(
        &self,
        community_id: CommunityId,
        event: &Event,
    ) -> Result<bool> {
        let mut conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        event_key_stored(&mut conn, community_id, event).await
    }

    /// Checks the writer for a live event by its signed ID and timestamp.
    #[datastore_span(name = "live_event_exists_for_event_write", system = "postgresql")]
    pub async fn live_event_exists_for_event_write(
        &self,
        community_id: CommunityId,
        event: &Event,
    ) -> Result<bool> {
        let mut conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        live_event_exists(&mut conn, community_id, event).await
    }

    /// Fetches a single event by its raw ID bytes, **including soft-deleted rows**.
    ///
    /// Scope: as [`Db::get_event_by_id`].
    #[datastore_span(name = "get_event_by_id_including_deleted", system = "postgresql")]
    pub async fn get_event_by_id_including_deleted(
        &self,
        scope: Scope,
        id_bytes: &[u8],
    ) -> Result<Option<StoredEvent>> {
        let community_id = scope.community_key()?;
        crate::event::get_event_by_id_including_deleted(&self.pool, community_id, id_bytes).await
    }

    /// Fetch an event including tombstones as a prerequisite of an event
    /// write or durable post-write side effect.
    ///
    /// Scope: as [`Db::get_event_by_id`].
    #[datastore_span(
        name = "get_event_by_id_including_deleted_for_event_write",
        system = "postgresql"
    )]
    pub async fn get_event_by_id_including_deleted_for_event_write(
        &self,
        scope: Scope,
        id_bytes: &[u8],
    ) -> Result<Option<StoredEvent>> {
        let community_id = scope.community_key()?;
        crate::event::get_event_by_id_including_deleted_with_operation(
            &self.pool,
            community_id,
            id_bytes,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
    }

    /// Soft-delete the live row for an addressable coordinate `(kind, pubkey, d_tag)`
    /// when it is not newer than the deletion request.
    /// Used by NIP-09 a-tag deletion for parameterized-replaceable kinds;
    /// `deletion_created_at_secs` is the deletion event's `created_at`.
    ///
    /// Scope: any community scope (delete by coordinate). The caller passes the
    /// most specific scope it knows; this is a remaining cross-scope query.
    #[datastore_span(name = "soft_delete_by_coordinate", system = "postgresql")]
    pub async fn soft_delete_by_coordinate(
        &self,
        scope: Scope,
        kind: i32,
        pubkey: &[u8],
        d_tag: &str,
        deletion_created_at_secs: i64,
    ) -> Result<bool> {
        let community_id = scope.community_key()?;
        crate::event::soft_delete_by_coordinate(
            &self.pool,
            community_id,
            kind,
            pubkey,
            d_tag,
            deletion_created_at_secs,
        )
        .await
    }

    /// Atomically soft-delete an event and decrement thread reply counters.
    ///
    /// Scope: any community scope (delete by event id). The caller passes the
    /// most specific scope it knows; this is a remaining cross-scope query.
    #[datastore_span(name = "soft_delete_event_and_update_thread", system = "postgresql")]
    pub async fn soft_delete_event_and_update_thread(
        &self,
        scope: Scope,
        event_id: &[u8],
        parent_event_id: Option<&[u8]>,
        root_event_id: Option<&[u8]>,
    ) -> Result<bool> {
        let community_id = scope.community_key()?;
        crate::event::soft_delete_event_and_update_thread(
            &self.pool,
            community_id,
            event_id,
            parent_event_id,
            root_event_id,
        )
        .await
    }

    /// Returns the most recent `created_at` for a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "get_last_message_at", system = "postgresql")]
    pub async fn get_last_message_at(&self, scope: Scope) -> Result<Option<DateTime<Utc>>> {
        let (community_id, channel_id) = scope.channel_key()?;
        crate::event::get_last_message_at(&self.pool, community_id, channel_id).await
    }

    /// Bulk-fetch the most recent `created_at` for a set of channel IDs.
    ///
    /// Scope: [`Scope::Channels`] listing the channels to read.
    #[datastore_span(name = "get_last_message_at_bulk", system = "postgresql")]
    pub async fn get_last_message_at_bulk(
        &self,
        scope: Scope,
    ) -> Result<std::collections::HashMap<Uuid, DateTime<Utc>>> {
        let (community_id, channel_ids) = scope.channels_key()?;
        crate::event::get_last_message_at_bulk(&self.pool, community_id, channel_ids).await
    }

    /// Batch-fetch non-deleted events by their raw IDs.
    ///
    /// Scope: as [`Db::get_event_by_id`].
    #[datastore_span(name = "get_events_by_ids", system = "postgresql")]
    pub async fn get_events_by_ids(&self, scope: Scope, ids: &[&[u8]]) -> Result<Vec<StoredEvent>> {
        let community_id = scope.community_key()?;
        crate::event::get_events_by_ids_with_operation(
            &self.pool,
            community_id,
            ids,
            crate::observability::WriterOperation::Authorization,
        )
        .await
    }

    /// Atomically insert an event AND its thread metadata in a single transaction.
    ///
    /// Scope: [`Scope::Channel`] for a channel event, [`Scope::Home`] for an
    /// event with no channel. A cross-scope write: it also writes one
    /// mention row per p-tagged user ([`Scope::User`]).
    #[datastore_span(name = "insert_event_with_thread_metadata", system = "postgresql")]
    pub async fn insert_event_with_thread_metadata(
        &self,
        scope: Scope,
        event: &nostr::Event,
        thread_meta: Option<crate::event::ThreadMetadataParams<'_>>,
    ) -> Result<(StoredEvent, bool)> {
        let (community, channel_id) = scope.channel_or_home_key()?;
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            crate::WriteScope::channel_or_home(community, channel_id),
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        tx.set_push_enqueue(self.push_enqueue.clone());
        let result = crate::event::insert_event_with_thread_metadata_in_transaction(
            &mut tx,
            event,
            channel_id,
            thread_meta,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// Store a kind 5 / 9005 deletion and soft-delete its `targets` in one
    /// transaction, so an accepted deletion never leaves its target live.
    ///
    /// The targets are soft-deleted even when the deletion is a duplicate, so
    /// resending a deletion repairs a target an earlier write left live. Ingest
    /// accepts the resend only within its timestamp window, so this does not
    /// repair older rows.
    ///
    /// A target that is pinned leaves its channel's NIP-PM pin list in the
    /// same transaction; the list is re-signed with `relay_signer`.
    ///
    /// Returns `(StoredEvent, was_inserted, deleted, pin_lists)`, where
    /// `deleted[i]` tells whether `targets[i]` was soft-deleted by this call
    /// and `pin_lists` holds each pin list this call rewrote.
    ///
    /// Scope: [`Scope::Channel`] for a deletion event in a channel,
    /// [`Scope::Home`] for one with no channel. The targets may live in other
    /// channels of the community, so this is a remaining cross-scope write.
    #[datastore_span(name = "insert_deletion_event", system = "postgresql")]
    pub async fn insert_deletion_event(
        &self,
        scope: Scope,
        event: &nostr::Event,
        thread_meta: Option<crate::event::ThreadMetadataParams<'_>>,
        targets: &[crate::event::DeletionTarget<'_>],
        relay_signer: &nostr::Keys,
    ) -> Result<(StoredEvent, bool, Vec<bool>, Vec<StoredEvent>)> {
        let (community, channel_id) = scope.channel_or_home_key()?;
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            crate::WriteScope::channel_or_home(community, channel_id),
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        tx.set_push_enqueue(self.push_enqueue.clone());
        let (stored, inserted) = crate::event::insert_event_with_thread_metadata_tx(
            &mut tx,
            event,
            channel_id,
            thread_meta,
        )
        .await?;
        if inserted {
            crate::insert_mentions_in_transaction(&mut tx, event, channel_id).await?;
        }
        let mut deleted = Vec::with_capacity(targets.len());
        let mut messages = Vec::new();
        for target in targets {
            let (was_deleted, channel_id) =
                crate::event::soft_delete_event_and_update_thread_in_tx(
                    &mut tx,
                    target.event_id,
                    Some(target.created_at),
                    target.parent_event_id,
                    target.root_event_id,
                    crate::store::membership_authority_requests::Removal::Member,
                )
                .await?;
            deleted.push(was_deleted);
            messages.extend(channel_id.map(|channel_id| (channel_id, target.event_id)));
        }
        let pin_lists =
            crate::pins::unpin_deleted_messages(&mut tx, &messages, relay_signer).await?;
        tx.commit().await?;
        Ok((stored, inserted, deleted, pin_lists))
    }

    /// Soft-delete NIP-29 discovery events for a channel created by a specific relay pubkey,
    /// and every member list the channel holds whoever signed it (NIP-MA: its
    /// authority's, and the handoff list of each key that handed the channel on),
    /// so a deleted channel's lists are no longer served.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "soft_delete_discovery_events", system = "postgresql")]
    pub async fn soft_delete_discovery_events(
        &self,
        scope: Scope,
        relay_pubkey: &[u8],
    ) -> Result<u64> {
        let (community_id, channel_id) = scope.channel_key()?;
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            crate::WriteScope::Channel(community_id, channel_id),
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        let result = sqlx::query(
            "UPDATE events SET deleted_at = NOW() \
             WHERE community_id = $1 AND channel_id = $2 AND deleted_at IS NULL AND kind IN (39000, 39001, 39002) \
               AND (pubkey = $3 OR kind = 39002)",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(relay_pubkey)
        .execute(tx.conn())
        .await?;

        tx.commit().await?;

        Ok(result.rows_affected())
    }

    /// Conditionally append a canvas write (kind 40100) under an optimistic-concurrency
    /// precondition, rejecting any other kind. Delegates to
    /// [`insert_canvas_head_checked`].
    ///
    /// Always uses the writer pool — the precondition check and the insert must
    /// be serialized on the writer to prevent TOCTOU races.
    ///
    /// Scope: [`Scope::Channel`]. A cross-scope write: it also writes one
    /// mention row per p-tagged user ([`Scope::User`]).
    #[datastore_span(name = "insert_canvas_head_checked", system = "postgresql")]
    pub async fn insert_canvas_head_checked(
        &self,
        scope: Scope,
        event: &nostr::Event,
        precondition: ChannelHeadPrecondition<'_>,
    ) -> Result<(StoredEvent, ChannelHeadWriteStatus)> {
        let (community_id, channel_id) = scope.channel_key()?;
        insert_canvas_head_checked(&self.pool, community_id, event, channel_id, precondition).await
    }
}

#[cfg(test)]
mod e_tag_filter_shape_tests {
    use super::*;

    /// A query that reads kind:39000 for a reader admits metadata outside its
    /// channel set, which the per-channel candidate read cannot return: it
    /// keeps the plain read. Other kinds keep the candidate read.
    #[test]
    fn a_group_metadata_read_is_not_a_per_channel_read() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let mut q = EventQuery::for_community(community);
        q.channel_ids = Some(vec![Uuid::new_v4()]);
        q.channel_ids_include_global = false;
        q.kinds = Some(vec![39000]);
        q.limit = Some(10);
        assert!(per_channel_scope(&q).is_some(), "without channels it is");
        assert!(!q.outside_scope().admits(39000));
        q.group_metadata_channels = Some(std::sync::Arc::new(crate::GrantSet::from_ids([
            Uuid::new_v4(),
        ])));
        assert!(q.outside_scope().admits(39000));
        assert!(per_channel_scope(&q).is_none());
        q.kinds = Some(vec![9]);
        assert!(!q.outside_scope().admits(39000));
        assert!(per_channel_scope(&q).is_some(), "other kinds keep it");
    }

    /// The scope that routes a read names every channel its SQL reads: the
    /// channels of the metadata grant join a kind:39000 query's channel list,
    /// and no other kind's.
    /// Mutation: drop the metadata channels from `EventQuery::scope` → RED.
    #[test]
    fn the_scope_names_the_channels_the_metadata_arm_reads() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let (named, granted) = (Uuid::new_v4(), Uuid::new_v4());
        let mut q = EventQuery::for_community(community);
        q.channel_ids = Some(vec![named]);
        q.channel_ids_include_global = false;
        q.kinds = Some(vec![39000]);
        q.group_metadata_channels = Some(std::sync::Arc::new(crate::GrantSet::from_ids([
            granted, named,
        ])));
        match q.scope() {
            Scope::Channels(_, keys) => {
                assert!(keys.contains(&named) && keys.contains(&granted), "{keys:?}");
                assert_eq!(keys.len(), 2, "no duplicate: {keys:?}");
            }
            other => panic!("{other:?}"),
        }
        q.kinds = Some(vec![9]);
        match q.scope() {
            Scope::Channels(_, keys) => assert_eq!(keys, vec![named]),
            other => panic!("{other:?}"),
        }
    }

    /// A query admits request and decision rows from outside its scope only
    /// when it reads those kinds, has a reader, and the reader has a channel
    /// for an arm those kinds can reach; and then only those kinds.
    #[test]
    fn request_rows_are_admitted_only_for_request_kinds_and_a_reader_with_channels() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let mut q = EventQuery::for_community(community);
        q.channel_ids = Some(Vec::new());
        q.channel_ids_include_global = false;
        q.reader = Some(vec![7; 32]);
        q.kinds = Some(vec![9021, 9]);
        assert!(!q.outside_scope().admits(9021), "no channels, nothing");
        q.request_reads.authority_of = vec![Uuid::new_v4()];
        assert!(q.outside_scope().admits(9021));
        assert!(!q.outside_scope().admits(9), "only the request kinds");
        assert!(!q.outside_scope().admits(39002));
        assert!(per_channel_scope(&q).is_none());
        q.kinds = Some(vec![9023]);
        // The authority of a channel reads the decisions it signed there (its
        // arm names its own key), and a person a decision names or whose
        // request it settled reads it through the channels it is involved in.
        assert!(q.outside_scope().admits(9023));
        q.request_reads.authority_of = Vec::new();
        assert!(
            !q.outside_scope().admits(9023),
            "a decision is read through the channels the reader is involved in"
        );
        q.request_reads.involved_in = vec![Uuid::new_v4()];
        assert!(q.outside_scope().admits(9023));
        q.kinds = Some(vec![9]);
        assert!(!q.outside_scope().admits(9023), "kind not read");
        q.kinds = Some(vec![9021]);
        q.reader = None;
        assert!(!q.outside_scope().admits(9021), "no reader");
    }

    /// A query that reads kind:39002 for a reader admits member lists outside
    /// its channel set, which the per-channel candidate read cannot return:
    /// it keeps the plain read.
    #[test]
    fn a_member_list_read_is_not_a_per_channel_read() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let mut q = EventQuery::for_community(community);
        q.channel_ids = Some(vec![Uuid::new_v4()]);
        q.channel_ids_include_global = false;
        q.kinds = Some(vec![39002]);
        q.limit = Some(10);
        assert!(
            per_channel_scope(&q).is_some(),
            "without list channels it is"
        );
        assert!(!q.admits_member_lists());
        q.reader = Some(vec![7; 32]);
        assert!(
            !q.admits_member_lists(),
            "a reader with no list channel gains nothing"
        );
        assert!(per_channel_scope(&q).is_some());
        q.member_list_grants = vec![crate::membership_authority::ListGrant {
            channel: Uuid::new_v4(),
            list_id: vec![1; 32],
            as_authority: true,
        }];
        assert!(q.admits_member_lists());
        assert!(per_channel_scope(&q).is_none());
        q.kinds = Some(vec![9]);
        assert!(!q.admits_member_lists());
        assert!(per_channel_scope(&q).is_some(), "other kinds keep it");
    }

    #[test]
    fn schedule_kinds_pin_routed_reads_to_writer() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let mut q = EventQuery::for_community(community);
        assert!(
            !requires_writer_for_schedule_kinds(&q),
            "kindless queries stay on normal routing"
        );
        q.kinds = Some(vec![buzz_core::kind::KIND_SCHEDULE_INSTRUCTION as i32]);
        assert!(requires_writer_for_schedule_kinds(&q));
        q.kinds = Some(vec![buzz_core::kind::KIND_SCHEDULE_STATUS as i32]);
        assert!(requires_writer_for_schedule_kinds(&q));
        q.kinds = Some(vec![9, buzz_core::kind::KIND_SCHEDULE_INSTRUCTION as i32]);
        assert!(requires_writer_for_schedule_kinds(&q));
        q.kinds = Some(vec![9, 0]);
        assert!(
            !requires_writer_for_schedule_kinds(&q),
            "ordinary message/profile reads remain replica-eligible"
        );
    }

    /// The aux closure sends one e-tag per reply. The id set must be one
    /// array-bound predicate (never an N-way `OR`), and it must be filtered
    /// inside a MATERIALIZED CTE with ORDER BY/LIMIT outside: in the same
    /// scope the planner flips to a backward pkey walk over the whole
    /// community (the long-thread timeout).
    #[test]
    fn e_tag_query_filters_in_materialized_fence_before_order_limit() {
        let mut q = EventQuery::for_community(CommunityId::from_uuid(uuid::Uuid::nil()));
        q.kinds = Some(vec![7]);
        q.e_tags = Some((0..188).map(|i| format!("{i:064x}")).collect());
        let qb = build_query_events_sql(&q, Range::All, page_limit(&q));
        let sql = qb.sql().as_str().to_owned();

        assert!(sql.starts_with("WITH m AS MATERIALIZED (SELECT "));
        assert_eq!(sql.matches("tags @> ANY(").count(), 1);
        assert!(!sql.contains(" OR "));
        let fence_end = sql.find(") SELECT * FROM m ").expect("fence closes");
        assert!(sql.contains("::jsonb[])"));
        assert!(!sql[..fence_end].contains("ORDER BY"));
        assert!(!sql[..fence_end].contains("LIMIT"));
        assert!(sql[fence_end..].contains("ORDER BY created_at DESC, id ASC LIMIT "));
    }

    /// Only a one-channel, one-root read of channel-message kinds without a
    /// `#p` join takes the thread route; everything else stays generic.
    #[test]
    fn thread_reply_route_admits_only_single_root_message_reads() {
        let root = "ab".repeat(32);
        let routed = || {
            let mut q = EventQuery::for_community(CommunityId::from_uuid(uuid::Uuid::nil()));
            q.channel_id = Some(uuid::Uuid::nil());
            q.kinds = Some(vec![9, 40002]);
            q.e_tags = Some(vec![root.clone()]);
            q
        };
        let q = routed();
        let sql = build_thread_reply_sql(&q, thread_reply_root(&q).unwrap())
            .sql()
            .as_str()
            .to_owned();
        assert!(sql.contains("FROM thread_metadata tm"));
        assert!(!sql.contains("MATERIALIZED"));
        assert!(sql.contains("tags @> ANY("), "the #e match still applies");
        assert!(sql.contains("ORDER BY tm.event_created_at DESC, tm.event_id ASC LIMIT "));
        let mut cursor = routed();
        cursor.until = Some(Utc::now());
        cursor.before_id = Some(vec![7; 32]);
        let sql = build_thread_reply_sql(&cursor, thread_reply_root(&cursor).unwrap())
            .sql()
            .as_str()
            .to_owned();
        assert!(
            sql.contains(" OR (tm.event_created_at = $") && sql.contains(" AND tm.event_id > $"),
            "the keyset cursor binds on tm: {sql}"
        );

        type Change = fn(&mut EventQuery);
        let generic: [(&str, Change); 10] = [
            ("two roots", |q| {
                q.e_tags = Some(vec!["ab".repeat(32), "cd".repeat(32)])
            }),
            ("reaction kind", |q| q.kinds = Some(vec![9, 7])),
            ("no kinds", |q| q.kinds = None),
            ("no channel", |q| q.channel_id = None),
            ("uppercase root", |q| q.e_tags = Some(vec!["AB".repeat(32)])),
            ("p join", |q| q.p_tag_hex = Some("cd".repeat(32))),
            ("exact match", |q| q.exact_match = true),
            ("authors", |q| q.authors = Some(vec![vec![0xcd; 32]])),
            ("pubkey", |q| q.pubkey = Some(vec![0xcd; 32])),
            ("ids", |q| q.ids = Some(vec![vec![0xcd; 32]])),
        ];
        for (label, change) in generic {
            let mut q = routed();
            change(&mut q);
            assert!(thread_reply_root(&q).is_none(), "{label}");
            let sql = build_query_events_sql(&q, Range::All, page_limit(&q))
                .sql()
                .as_str()
                .to_owned();
            assert!(!sql.contains("thread_metadata"), "{label}");
        }
    }

    /// An `#a` read is a reference lookup like `#e`, so it is fenced the same
    /// way; COUNT applies the same match.
    #[test]
    fn a_tag_query_filters_in_materialized_fence() {
        let mut q = EventQuery::for_community(CommunityId::from_uuid(uuid::Uuid::nil()));
        q.kinds = Some(vec![7]);
        q.a_tags = Some(vec![format!("30175:{}:persona", "ab".repeat(32))]);
        let sql = build_query_events_sql(&q, Range::All, page_limit(&q))
            .sql()
            .as_str()
            .to_owned();

        assert!(sql.starts_with("WITH m AS MATERIALIZED (SELECT "));
        assert_eq!(sql.matches("tags @> ANY(").count(), 1);
        let fence_end = sql.find(") SELECT * FROM m ").expect("fence closes");
        assert!(!sql[..fence_end].contains("LIMIT"));
        assert!(count_events_sql(&q, false)
            .sql()
            .as_str()
            .contains("tags @> ANY("));
    }

    #[test]
    fn non_e_tag_query_is_not_fenced() {
        let q = EventQuery::for_community(CommunityId::from_uuid(uuid::Uuid::nil()));
        let qb = build_query_events_sql(&q, Range::All, page_limit(&q));
        assert!(!qb.sql().as_str().contains("MATERIALIZED"));
    }

    /// Each pass bounds `created_at` with literals so Postgres prunes
    /// partitions while planning: the recent pass on both sides, the older
    /// pass below the floor. A `#p` read bounds both sides, so `events`
    /// partitions are pruned at plan time too, while its `since`, `until`
    /// and cursor binds stay on the mention row. An unsplit read carries no
    /// literal bound.
    #[test]
    fn split_passes_bound_created_at_with_a_literal() {
        let at = |m| chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, m, 1, 0, 0, 0).unwrap();
        let split = crate::store::recent_pass::Split {
            floor: at(10),
            ceiling: Some(at(12)),
            older: true,
        };
        let floor = "'2026-10-01T00:00:00Z'::timestamptz";
        let ceiling = "'2026-12-01T00:00:00Z'::timestamptz";
        let sql = |q: &EventQuery, range| {
            build_query_events_sql(q, range, 7)
                .sql()
                .as_str()
                .to_owned()
        };
        let mut q = EventQuery::for_community(CommunityId::from_uuid(uuid::Uuid::nil()));
        q.kinds = Some(vec![9]);
        let recent = sql(&q, Range::Recent(split));
        for bound in [
            format!(" AND created_at >= {floor}"),
            format!(" AND created_at < {ceiling}"),
        ] {
            assert!(recent.contains(&bound), "{recent}");
        }
        let older = sql(&q, Range::Older(split.floor));
        assert!(
            older.contains(&format!(" AND created_at < {floor}")),
            "{older}"
        );
        assert!(!older.contains(ceiling), "{older}");
        let whole = sql(&q, Range::All);
        assert!(!whole.contains("::timestamptz"), "{whole}");

        q.p_tag_hex = Some("ab".repeat(32));
        q.since = Some(at(11));
        q.until = Some(at(11));
        q.before_id = Some(vec![7; 32]);
        let bounds = [
            (Range::Recent(split), vec![(">=", floor), ("<", ceiling)]),
            (Range::Older(split.floor), vec![("<", floor)]),
        ];
        for (range, ops) in bounds {
            let mention = sql(&q, range);
            for column in ["e.created_at", "m.event_created_at"] {
                for &(op, lit) in &ops {
                    let bound = format!(" AND {column} {op} {lit}");
                    assert!(mention.contains(&bound), "{mention}");
                }
            }
            for bind in [
                "AND m.event_created_at >= $",
                "AND m.event_created_at <= $",
                " AND m.event_id > $",
            ] {
                assert!(mention.contains(bind), "{bind}: {mention}");
            }
            assert_no_bound_events_time(&mention);
        }
    }

    /// A COUNT whose `since` is at or above the recent-pass floor adds the
    /// recent pass's literal range, so Postgres prunes `events` partitions
    /// while it plans. A `#p` count adds it on both sides of the join and
    /// keeps its binds on the mention row. A COUNT with an older `since`, or
    /// none, reads every partition and carries no literal.
    #[test]
    fn recent_since_count_bounds_created_at_with_a_literal() {
        let now = Utc::now();
        let lit = |at: chrono::DateTime<Utc>| {
            format!("'{}'::timestamptz", at.format("%Y-%m-%dT%H:%M:%SZ"))
        };
        let floor = lit(crate::store::recent_pass::floor_at(now));
        let ceiling = lit(crate::store::recent_pass::ceiling_at(now));
        let mut q = EventQuery::for_community(CommunityId::from_uuid(uuid::Uuid::nil()));
        q.kinds = Some(vec![9]);
        for (p_tag, columns) in [
            (false, vec!["created_at"]),
            (true, vec!["e.created_at", "m.event_created_at"]),
        ] {
            q.p_tag_hex = p_tag.then(|| "ab".repeat(32));
            q.since = Some(now - chrono::Duration::minutes(5));
            let count = count_events_sql(&q, false).sql().as_str().to_owned();
            for column in &columns {
                for bound in [
                    format!(" AND {column} >= {floor}"),
                    format!(" AND {column} < {ceiling}"),
                ] {
                    assert!(count.contains(&bound), "{bound}: {count}");
                }
            }
            if p_tag {
                assert!(count.contains("AND m.event_created_at >= $"), "{count}");
                assert_no_bound_events_time(&count);
            }
            for since in [None, Some(now - chrono::Duration::days(400))] {
                q.since = since;
                let count = count_events_sql(&q, false).sql().as_str().to_owned();
                assert!(!count.contains("::timestamptz"), "{since:?}: {count}");
            }
        }
    }

    /// Which reads are split: page reads are; offset reads, lookups that
    /// match a fixed row set and fetch-everything reads are not. An artifact
    /// lookup with a recent `since` gets the recent pass, as its whole read.
    #[test]
    fn recent_pass_skips_lookups() {
        let now = Utc::now();
        let base = || {
            let mut q = EventQuery::for_community(CommunityId::from_uuid(uuid::Uuid::nil()));
            q.kinds = Some(vec![9]);
            q
        };
        assert!(recent_pass_split(&base(), now).is_some(), "page read");
        let mut first_page = base();
        first_page.offset = Some(0);
        assert!(recent_pass_split(&first_page, now).is_some(), "offset 0");
        type Narrow = fn(&mut EventQuery);
        let lookups: [(&str, Narrow); 8] = [
            ("offset", |q| q.offset = Some(1)),
            ("ids", |q| q.ids = Some(vec![vec![0; 32]])),
            ("e tags", |q| q.e_tags = Some(vec!["00".repeat(32)])),
            ("a tags", |q| q.a_tags = Some(vec!["30175:00:x".into()])),
            ("d tag", |q| q.d_tag = Some("x".into())),
            ("d tags", |q| q.d_tags = Some(vec!["x".into()])),
            ("artifact d tags", |q| {
                q.d_tag_values = Some(vec!["x".into()])
            }),
            ("max limit", |q| q.max_limit = Some(10_000)),
        ];
        for (label, set) in lookups {
            let mut q = base();
            set(&mut q);
            assert!(recent_pass_split(&q, now).is_none(), "{label}");
            q.since = Some(now);
            assert!(recent_pass_split(&q, now).is_none(), "recent {label}");
        }

        let mut artifact = base();
        artifact.kinds = Some(vec![45010]);
        artifact.d_tag_values = Some(vec![uuid::Uuid::from_u128(1).to_string()]);
        for (since, recent) in [
            (None, false),
            (Some(now - chrono::Duration::days(400)), false),
            (Some(now), true),
        ] {
            artifact.since = since;
            let split = recent_pass_split(&artifact, now);
            assert_eq!(split.map(|s| s.older), recent.then_some(false), "{since:?}");
        }
    }

    /// A `#p` read's SQL compares `e.created_at` to the mention key and to
    /// the recent pass's literals, never to a bind. A `since`, `until` or
    /// cursor bind on it as well lets the planner range-scan the community's
    /// events in a short window once per mention row, instead of probing each
    /// joined row by its key.
    fn assert_no_bound_events_time(sql: &str) {
        assert!(
            sql.contains("AND e.created_at = m.event_created_at"),
            "{sql}"
        );
        for op in [">=", "<=", "<", ">", "="] {
            let test = format!("e.created_at {op} $");
            assert!(!sql.contains(&test), "{test}: {sql}");
        }
        assert!(!sql.contains("(e.created_at"), "{sql}");
    }

    /// `#p` reads bind time bounds on the mention side only (runaway REQ):
    /// the join carries the event's `created_at`, and `since` and `until`
    /// bound `m.event_created_at` for both the page SELECT and the COUNT.
    /// The SELECT also binds the keyset cursor on `m.event_id`; COUNT ignores
    /// `before_id`, as on main. No bind bounds `e.created_at`.
    #[test]
    fn p_tag_query_bounds_mention_side_by_time() {
        let mut q = EventQuery::for_community(CommunityId::from_uuid(uuid::Uuid::nil()));
        q.p_tag_hex = Some("ab".repeat(32));
        q.channel_id = Some(uuid::Uuid::nil());
        q.since = Some(Utc::now());
        q.until = Some(Utc::now());
        q.before_id = Some(vec![7; 32]);
        q.kinds = Some(vec![9]);
        let select = build_query_events_sql(&q, Range::All, page_limit(&q))
            .sql()
            .as_str()
            .to_owned();
        let count = count_events_sql(&q, false).sql().as_str().to_owned();
        for (label, sql) in [("select", &select), ("count", &count)] {
            assert!(
                sql.contains("AND e.created_at = m.event_created_at"),
                "{label}: {sql}"
            );
            assert!(
                sql.contains("AND m.event_created_at >= $"),
                "{label}: {sql}"
            );
            assert!(
                sql.contains("AND m.event_created_at <= $"),
                "{label}: {sql}"
            );
            assert!(sql.contains("AND m.event_kind IN ($"), "{label}: {sql}");
            assert_no_bound_events_time(sql);
        }
        assert!(
            select.contains(" OR (m.event_created_at = $")
                && select.contains(" AND m.event_id > $"),
            "{select}"
        );
        assert!(
            !count.contains("m.event_id > $"),
            "COUNT has no cursor: {count}"
        );

        q.since = None;
        q.before_id = None;
        q.until = None;
        q.kinds = None;
        let unbounded = build_query_events_sql(&q, Range::All, page_limit(&q))
            .sql()
            .as_str()
            .to_owned();
        assert!(!unbounded.contains("m.event_created_at >="));
        assert!(!unbounded.contains("m.event_created_at <="));
        assert!(!unbounded.contains("m.event_kind"));
    }

    /// A multi-value `#d` read binds its values as one array, so the number of
    /// values does not change the SQL text, in both the page SELECT and the
    /// COUNT. One `IN ($n, …)` bind per value made a new statement (and a new
    /// `pg_stat_statements` entry) for every arity.
    #[test]
    fn d_tag_sql_does_not_depend_on_value_count() {
        let sql = |n: usize| {
            let mut q = EventQuery::for_community(CommunityId::from_uuid(uuid::Uuid::nil()));
            q.kinds = Some(vec![39000]);
            q.pubkey = Some(vec![7; 32]);
            q.d_tags = Some((0..n).map(|i| format!("d{i}")).collect());
            (
                build_query_events_sql(&q, Range::All, page_limit(&q))
                    .sql()
                    .as_str()
                    .to_owned(),
                count_events_sql(&q, false).sql().as_str().to_owned(),
            )
        };
        let two = sql(2);
        assert_eq!(two, sql(128));
        for text in [&two.0, &two.1] {
            assert!(text.contains("d_tag = ANY($"), "{text}");
            assert!(!text.contains("d_tag IN ("), "{text}");
        }
    }

    /// The channel scope is one array bind: a viewer's channel count must not
    /// change the SQL text, or each count is its own statement that is planned
    /// again on every call. Holds for the `#p` join and plain reads, for
    /// access scope and explicit `#h`, in both the page SELECT and the COUNT.
    /// The one exception is a large access-scoped page, which has its own text
    /// (see `only_a_large_access_scoped_page_unnests_its_channels`).
    /// A plain explicit `#h` page within the candidate budget unnests the
    /// bind and reads each channel; over it, the page is the set read.
    #[test]
    fn channel_scope_sql_does_not_depend_on_channel_count() {
        let sql = |p_tag: bool, include_global: bool, n: usize| {
            let mut q = EventQuery::for_community(CommunityId::from_uuid(uuid::Uuid::nil()));
            q.p_tag_hex = p_tag.then(|| "ab".repeat(32));
            q.kinds = Some(vec![9]);
            q.channel_ids = Some((0..n).map(|_| uuid::Uuid::new_v4()).collect());
            q.channel_ids_include_global = include_global;
            (
                build_query_events_sql(&q, Range::All, page_limit(&q))
                    .sql()
                    .as_str()
                    .to_owned(),
                count_events_sql(&q, false).sql().as_str().to_owned(),
            )
        };
        for p_tag in [true, false] {
            for include_global in [true, false] {
                let one = sql(p_tag, include_global, 1);
                assert_eq!(one, sql(p_tag, include_global, 40));
                let per_channel = !p_tag && !include_global;
                assert_eq!(
                    one.0.contains("unnest($") && one.0.contains("channel_id = c.ch"),
                    per_channel,
                    "{}",
                    one.0
                );
                let set_reads = if per_channel {
                    vec![&one.1]
                } else {
                    vec![&one.0, &one.1]
                };
                for text in set_reads {
                    assert!(text.contains("channel_id = ANY($"), "{text}");
                    assert!(!text.contains("channel_id IN ("), "{text}");
                    assert_eq!(
                        text.contains("channel_id IS NULL OR "),
                        include_global,
                        "{text}"
                    );
                }
            }
        }
    }

    /// Only a page with a large access scope hides the set from the planner,
    /// for plain and `#e` reads. An explicit `#h` set never does (the subquery
    /// would become a join), nor does a `#p` page (its plan can get slower) or
    /// `count_events_sql`, and every size on one side of the limit shares one
    /// SQL text. The sizes are literals: moving the limit needs new timings.
    /// Mutation: drop any test in `unnested_channel_scope`, or its branch in
    /// `build_query_events_sql` → RED.
    #[test]
    fn only_a_large_access_scoped_page_unnests_its_channels() {
        type Shape = fn(&mut EventQuery);
        let shapes: [(bool, Shape); 3] = [
            (true, |_| ()),
            (false, |q| q.p_tag_hex = Some("ab".repeat(32))),
            (true, |q| q.e_tags = Some(vec!["cd".repeat(32)])),
        ];
        for (eligible, shape) in shapes {
            for include_global in [true, false] {
                let unnests = eligible && include_global;
                let sql = |n: usize| {
                    let mut q = EventQuery::for_community(CommunityId::from_uuid(Uuid::nil()));
                    shape(&mut q);
                    q.channel_ids = Some((0..n as u128).map(Uuid::from_u128).collect());
                    q.channel_ids_include_global = include_global;
                    (
                        build_query_events_sql(&q, Range::All, page_limit(&q))
                            .sql()
                            .as_str()
                            .to_owned(),
                        count_events_sql(&q, false).sql().as_str().to_owned(),
                    )
                };
                let unnested = "channel_id IN (SELECT unnest($";
                let (small, _) = sql(5_999);
                assert!(!small.contains(unnested), "{small}");
                let (large, count) = sql(6_000);
                assert_eq!(large.contains(unnested), unnests, "{large}");
                assert_eq!(large.contains("channel_id = ANY($"), !unnests, "{large}");
                assert!(!count.contains("unnest("), "{count}");
                assert_eq!(large, sql(6_001).0);
            }
        }
    }

    /// Only a plain explicit `#h` page within the candidate budget reads
    /// channel by channel: global events, a `#p` join, a reference-tag fence, an
    /// offset, an empty set or a set × limit over the budget keep their own
    /// SQL.
    #[test]
    fn per_channel_scope_eligibility() {
        let base = || EventQuery {
            channel_ids: Some(vec![uuid::Uuid::new_v4(), uuid::Uuid::new_v4()]),
            channel_ids_include_global: false,
            ..EventQuery::for_community(CommunityId::from_uuid(uuid::Uuid::nil()))
        };
        assert!(per_channel_scope(&base()).is_some());
        let mut offset_zero = base();
        offset_zero.offset = Some(0);
        assert!(per_channel_scope(&offset_zero).is_some());
        let at_budget = |channels: usize, limit: i64| EventQuery {
            channel_ids: Some((0..channels).map(|_| uuid::Uuid::new_v4()).collect()),
            limit: Some(limit),
            ..base()
        };
        assert!(per_channel_scope(&at_budget(16, 512)).is_some());
        assert!(per_channel_scope(&at_budget(17, 512)).is_none());
        assert!(per_channel_scope(&at_budget(128, 500)).is_none());
        // The clamped page limit counts, not the requested one.
        assert!(per_channel_scope(&at_budget(8, 5_000)).is_some());
        type Edit = fn(&mut EventQuery);
        let others: [(&str, Edit); 6] = [
            ("global", |q| q.channel_ids_include_global = true),
            ("#p", |q| q.p_tag_hex = Some("ab".repeat(32))),
            ("#e", |q| q.e_tags = Some(vec!["cd".repeat(32)])),
            ("#a", |q| q.a_tags = Some(vec!["30175:cd:x".into()])),
            ("offset", |q| q.offset = Some(1)),
            ("empty", |q| q.channel_ids = Some(Vec::new())),
        ];
        for (label, set) in others {
            let mut q = base();
            set(&mut q);
            assert!(per_channel_scope(&q).is_none(), "{label}");
        }
    }
}

#[cfg(test)]
mod scope_rejection_tests {
    use super::*;

    /// A closed pool: a call that gets past its scope check fails with a pool
    /// error instead of reaching a later check.
    async fn closed_db() -> Db {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy(&crate::test_support::database_url())
            .expect("construct lazy pool");
        pool.close().await;
        Db::from_pool(pool)
    }

    /// A scope of the wrong kind or community is refused before any statement
    /// runs, so no database is needed to pin it.
    #[tokio::test]
    async fn event_reads_reject_a_scope_that_does_not_fit() {
        let db = closed_db().await;
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let other = CommunityId::from_uuid(Uuid::new_v4());
        let query = EventQuery::for_community(community);

        let err = db
            .query_events(Scope::Community(other), &query)
            .await
            .expect_err("community mismatch");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");

        let err = db
            .count_events(Scope::Fleet, &query)
            .await
            .expect_err("fleet scope has no community");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");

        // The scope must name the keys the query filters on, not just its
        // community: a router would read the wrong channels otherwise.
        let mut pinned = EventQuery::for_community(community);
        pinned.channel_id = Some(Uuid::new_v4());
        for scope in [
            Scope::Community(community),
            Scope::Home(community),
            Scope::Channel(community, Uuid::new_v4()),
        ] {
            let err = db
                .query_events(scope.clone(), &pinned)
                .await
                .expect_err("channel mismatch");
            assert!(matches!(err, DbError::InvalidData(_)), "{scope:?}: {err:?}");
        }
        let err = db
            .count_events(Scope::Home(community), &query)
            .await
            .expect_err("an unpinned query reads the whole community");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");

        let err = db
            .get_event_by_id(Scope::Fleet, &[0u8; 32])
            .await
            .expect_err("fleet scope has no community");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");
    }

    #[test]
    fn event_query_scope_names_the_keys_the_query_filters() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let channel = Uuid::new_v4();
        let base = EventQuery::for_community(community);
        assert_eq!(base.scope(), Scope::Community(community));

        let mut q = base.clone();
        q.channel_id = Some(channel);
        assert_eq!(q.scope(), Scope::Channel(community, channel));

        let mut q = base.clone();
        q.global_only = true;
        assert_eq!(q.scope(), Scope::Home(community));

        let mut q = base.clone();
        q.channel_ids = Some(vec![channel]);
        assert_eq!(
            q.scope(),
            Scope::Channels(community, vec![channel, crate::HOME_CHANNEL_ID])
        );
        q.channel_ids_include_global = false;
        assert_eq!(q.scope(), Scope::Channels(community, vec![channel]));

        // A list that already names the home channel does not repeat it.
        let mut q = base.clone();
        q.channel_ids = Some(vec![crate::HOME_CHANNEL_ID, channel]);
        assert_eq!(
            q.scope(),
            Scope::Channels(community, vec![crate::HOME_CHANNEL_ID, channel])
        );
    }

    /// The scope of a query that also reads thousands of metadata grants is
    /// built in linear time: 50,000 channels and 50,000 grants (half of them
    /// repeats) finish in a bound that a scan of the list per grant (2.5
    /// billion comparisons) cannot meet, with each channel named once and in
    /// order.
    /// Mutation: test each grant with `keys.contains` again → the bound is
    /// exceeded (RED).
    #[test]
    fn scope_of_a_query_with_many_metadata_grants_is_linear() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let many = 50_000;
        let channels: Vec<Uuid> = (0..many).map(|_| Uuid::new_v4()).collect();
        let grants: Vec<Uuid> = (0..many).map(|_| Uuid::new_v4()).collect();
        let mut q = EventQuery::for_community(community);
        q.kinds = Some(vec![KIND_GROUP_METADATA as i32]);
        q.channel_ids = Some(channels.clone());
        q.channel_ids_include_global = false;
        q.group_metadata_channels = Some(std::sync::Arc::new(
            grants
                .iter()
                .chain(grants.iter().take(many / 2))
                .copied()
                .collect(),
        ));
        let started = std::time::Instant::now();
        let Scope::Channels(_, keys) = q.scope() else {
            panic!("a channel list");
        };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(keys.len(), 2 * many);
        assert_eq!(keys[..many], channels[..]);
        assert_eq!(keys[many..], grants[..]);
    }

    /// Writes refuse a scope that cannot own a row before they wait for a
    /// connection.
    #[tokio::test]
    async fn event_writes_reject_a_scope_that_does_not_fit() {
        let db = closed_db().await;
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let keys = nostr::Keys::generate();

        let event = nostr::EventBuilder::new(nostr::Kind::Custom(30023), "")
            .sign_with_keys(&keys)
            .expect("sign");
        let err = db
            .replace_parameterized_event(Scope::User(community, keys.public_key()), &event, "d")
            .await
            .expect_err("a user scope cannot own a replaceable event");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");

        let err = crate::runtime::insert_mentions(
            db.pool(),
            Scope::User(community, keys.public_key()),
            &event,
        )
        .await
        .expect_err("mention rows live in a channel or Home");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");
    }

    /// An artifact is accepted in its own home channel only. A scope for any
    /// other channel is refused before a transaction opens.
    #[tokio::test]
    async fn artifact_acceptance_rejects_a_scope_that_is_not_the_home() {
        let db = closed_db().await;
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let keys = nostr::Keys::generate();
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(30023), "")
            .sign_with_keys(&keys)
            .expect("sign");
        let env = buzz_core::artifact::ArtifactEnvelope {
            id: Uuid::new_v4(),
            home: Uuid::new_v4(),
            artifact_type: "test".to_owned(),
            op: buzz_core::artifact::ArtifactOp::Create,
            prev: None,
            root: None,
        };

        let err = db
            .accept_artifact(
                Scope::Channel(community, Uuid::new_v4()),
                &event,
                &env,
                None,
                &keys,
            )
            .await
            .expect_err("a scope for another channel is not the artifact home");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");
    }

    /// A thread window is read in the request's channel only. A scope for any
    /// other channel is refused before a statement runs.
    #[tokio::test]
    async fn thread_window_rejects_a_scope_for_another_channel() {
        let db = closed_db().await;
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let request = buzz_core::thread_window::Request {
            channel: Uuid::new_v4(),
            root: "00".repeat(32),
            limit: 10,
            depth: 1,
            kinds: vec![9],
            cursor: None,
            include_aux: false,
        };
        let mut budget = crate::thread_window::ScanBudget::default();

        let result = db
            .get_thread_window_with_session(
                Scope::Channel(community, Uuid::new_v4()),
                &request,
                &mut budget,
            )
            .await;
        let Err(err) = result else {
            panic!("a scope for another channel is not the request channel");
        };
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::test_support::ScratchDb;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1

    async fn setup_pool() -> PgPool {
        let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| TEST_DB_URL.to_owned());

        PgPool::connect(&database_url)
            .await
            .expect("connect to test DB")
    }

    async fn make_test_community(pool: &PgPool) -> Uuid {
        let id = Uuid::new_v4();
        let host = format!("event-test-{}.example", id.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(host)
            .execute(pool)
            .await
            .expect("insert test community");
        id
    }

    async fn make_test_channel(
        pool: &PgPool,
        community_id: Uuid,
        ttl_seconds: Option<i32>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels \
             (id, community_id, name, created_by, ttl_seconds, ttl_deadline) \
             VALUES ($1, $2, $3, $4, $5, \
                     CASE WHEN $5 IS NULL THEN NULL \
                          ELSE clock_timestamp() + make_interval(secs => $5) END)",
        )
        .bind(id)
        .bind(community_id)
        .bind(format!("event-ttl-test-{}", id.simple()))
        .bind(vec![7_u8; 32])
        .bind(ttl_seconds)
        .execute(pool)
        .await
        .expect("insert test channel");
        id
    }

    /// Statements on `conn` that Postgres holds as prepared, matching `like`.
    async fn prepared_like(conn: &mut sqlx::PgConnection, like: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM pg_prepared_statements WHERE statement LIKE $1")
            .bind(like)
            .fetch_one(&mut *conn)
            .await
            .expect("read prepared statements")
    }

    /// Label/creator matches and multi-value `#d` reads must keep
    /// parameter-aware planning. A cached generic plan ignores the values: a
    /// label match scans every group-state row in the community instead of
    /// using the `tags` GIN index, and a `#d` read walks the author's
    /// `created_at` index and reads every stored version of the kind. The `#d`
    /// read still returns and counts exactly the requested addresses.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn value_matched_queries_are_not_cached_as_prepared_statements() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let keys = Keys::generate();
        let mut addressed = Vec::new();
        for d in ["a", "b", "c"] {
            let event = EventBuilder::new(Kind::Custom(30023), "")
                .tags([Tag::parse(["d", d]).unwrap()])
                .sign_with_keys(&keys)
                .unwrap();
            insert_event(&pool, community, &event, None)
                .await
                .expect("insert addressable event");
            addressed.push((d, event.id));
        }
        let mut conn = pool.acquire().await.expect("acquire");
        // Clear SQLx's statement cache and Postgres's prepared statements
        // together; a raw `DEALLOCATE ALL` would leave the client cache
        // pointing at statements the server no longer has.
        sqlx::Connection::clear_cached_statements(&mut *conn)
            .await
            .expect("clear prepared statements");

        let mut label = EventQuery::for_community(community);
        label.kinds = Some(vec![39000]);
        label.tag_values = vec![("t".to_owned(), vec!["for-you".to_owned()])];
        let mut d_tags = EventQuery::for_community(community);
        d_tags.kinds = Some(vec![30023]);
        d_tags.pubkey = Some(keys.public_key().to_bytes().to_vec());
        d_tags.d_tags = Some(vec!["a".to_owned(), "c".to_owned()]);
        for (q, statement) in [(&label, "%tags @> ANY(%"), (&d_tags, "%d_tag = ANY(%")] {
            for _ in 0..6 {
                query_events_on(&mut conn, q, ReadDeadline::PerRead)
                    .await
                    .expect("value-matched query");
                count_events_on(&mut conn, q, ReadDeadline::PerRead)
                    .await
                    .expect("value-matched count");
            }
            assert_eq!(prepared_like(&mut conn, statement).await, 0, "{statement}");
        }

        let mut page: Vec<_> = query_events_on(&mut conn, &d_tags, ReadDeadline::PerRead)
            .await
            .expect("d-tag page")
            .into_iter()
            .map(|stored| stored.event.id)
            .collect();
        page.sort();
        let mut expected: Vec<_> = addressed
            .iter()
            .filter(|(d, _)| *d != "b")
            .map(|(_, id)| *id)
            .collect();
        expected.sort();
        assert_eq!(page, expected, "exactly the requested addresses");
        assert_eq!(
            count_events_on(&mut conn, &d_tags, ReadDeadline::PerRead)
                .await
                .expect("d-tag count"),
            2
        );

        // Control: the same query without a value match stays a cached
        // statement, so the checks above can see one.
        label.tag_values.clear();
        query_events_on(&mut conn, &label, ReadDeadline::PerRead)
            .await
            .expect("plain query");
        assert!(prepared_like(&mut conn, "%FROM events%").await > 0);
    }

    /// Access-scoped `#p` reads for viewers with different channel counts
    /// share one cached statement on a connection, so Postgres can keep its
    /// plan instead of planning every read again. Every scope, empty included,
    /// still returns and counts exactly its own rows.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_scoped_mention_reads_share_one_prepared_statement() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let mut channels = Vec::new();
        for _ in 0..3 {
            channels.push(make_test_channel(&pool, community_uuid, None).await);
        }
        let mut conn = pool.acquire().await.expect("acquire");
        // Clear SQLx's statement cache and Postgres's prepared statements
        // together; a raw `DEALLOCATE ALL` would leave the client cache
        // pointing at statements the server no longer has.
        sqlx::Connection::clear_cached_statements(&mut *conn)
            .await
            .expect("clear prepared statements");
        for n in 1..=channels.len() {
            let q = EventQuery {
                kinds: Some(vec![9]),
                p_tag_hex: Some("ab".repeat(32)),
                channel_ids: Some(channels[..n].to_vec()),
                ..EventQuery::for_community(community)
            };
            query_events_on(&mut conn, &q, ReadDeadline::PerRead)
                .await
                .expect("mention read");
        }
        // Each read is a recent pass (empty here) and then the older pass: one
        // statement of each, shared by every channel count.
        assert_eq!(
            prepared_like(&mut conn, "%JOIN event_mentions%").await,
            2,
            "one recent and one older statement for every channel count"
        );
        drop(conn);

        // The array bind keeps each scope's rows: one mention of the target in
        // each scoped channel, one global, and one in a channel no scope names.
        let db = crate::Db::from_pool(pool.clone());
        let author = Keys::generate();
        let target = "ab".repeat(32);
        let mention = |content: String| {
            EventBuilder::new(Kind::Custom(9), content)
                .tags([Tag::parse(["p", target.as_str()]).expect("p tag")])
                .sign_with_keys(&author)
                .expect("sign mention")
        };
        let mut in_channel = Vec::new();
        for (i, channel) in channels.iter().enumerate() {
            let event = mention(format!("in channel {i}"));
            db.insert_event(Scope::Channel(community, *channel), &event)
                .await
                .expect("insert channel mention");
            in_channel.push(event.id);
        }
        let global = mention("global".into());
        db.insert_event(Scope::Home(community), &global)
            .await
            .expect("insert global mention");
        let outside_channel = make_test_channel(&pool, community_uuid, None).await;
        db.insert_event(
            Scope::Channel(community, outside_channel),
            &mention("outside".into()),
        )
        .await
        .expect("insert out-of-scope mention");

        for n in 0..=channels.len() {
            for include_global in [true, false] {
                let q = EventQuery {
                    kinds: Some(vec![9]),
                    p_tag_hex: Some(target.clone()),
                    channel_ids: Some(channels[..n].to_vec()),
                    channel_ids_include_global: include_global,
                    ..EventQuery::for_community(community)
                };
                let mut expected = in_channel[..n].to_vec();
                if include_global {
                    expected.push(global.id);
                }
                expected.sort();
                let mut page: Vec<_> = query_events(&pool, &q)
                    .await
                    .expect("mention page")
                    .into_iter()
                    .map(|stored| stored.event.id)
                    .collect();
                page.sort();
                assert_eq!(
                    page, expected,
                    "{n} channels, include_global={include_global}: page"
                );
                assert_eq!(
                    count_events(&pool, &q).await.expect("mention count"),
                    expected.len() as i64,
                    "{n} channels, include_global={include_global}: count"
                );
            }
        }
    }

    /// A page whose access scope is large enough to unnest returns exactly the
    /// rows in the reader's channels and the channel-less rows, newest first,
    /// for plain and `#e` reads, and never a row in another channel. The set
    /// stays a hashed filter: no join, and no scan of the set per row.
    /// Mutation: return `<channel-less>` alone or drop the scope in
    /// `push_unnested_channel_scope`, or push its subquery without the `OR` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn unnested_access_scope_returns_only_readable_rows() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let db = crate::Db::from_pool(pool.clone());
        let readable = make_test_channel(&pool, community_uuid, None).await;
        let hidden = make_test_channel(&pool, community_uuid, None).await;
        let author = Keys::generate();
        let root = "cd".repeat(32);
        let now = Utc::now().timestamp() as u64;
        let mut expected = Vec::new();
        for (age, scope, visible) in [
            (1, Scope::Channel(community, hidden), false),
            (2, Scope::Channel(community, readable), true),
            (3, Scope::Home(community), true),
            (4, Scope::Channel(community, hidden), false),
            (5, Scope::Channel(community, readable), true),
        ] {
            let event = EventBuilder::new(Kind::Custom(9), format!("{age} s old"))
                .tags([Tag::parse(["e", root.as_str()]).expect("e tag")])
                .custom_created_at(nostr::Timestamp::from(now - age))
                .sign_with_keys(&author)
                .expect("sign");
            db.insert_event(scope, &event).await.expect("insert");
            if visible {
                expected.push(event.id);
            }
        }
        // The readable channel is last, behind ids that match no row.
        let mut ids: Vec<Uuid> = (1..UNNESTED_CHANNEL_SCOPE_MIN)
            .map(|_| Uuid::new_v4())
            .collect();
        ids.push(readable);

        let mut conn = pool.acquire().await.expect("acquire");
        for shape in ["plain", "#e"] {
            let q = EventQuery {
                kinds: Some(vec![9]),
                e_tags: (shape == "#e").then(|| vec![root.clone()]),
                channel_ids: Some(ids.clone()),
                ..EventQuery::for_community(community)
            };
            let page: Vec<_> = query_events_on(&mut conn, &q, ReadDeadline::PerRead)
                .await
                .expect("page")
                .into_iter()
                .map(|stored| stored.event.id)
                .collect();
            assert_eq!(page, expected, "{shape}");

            let mut qb = build_query_events_sql(&q, Range::All, page_limit(&q));
            let explain = format!("EXPLAIN {}", qb.sql().as_str());
            let args = sqlx::Execute::take_arguments(&mut qb.build())
                .expect("bind")
                .expect("binds");
            let plan = sqlx::query_scalar_with::<_, String, _>(sqlx::AssertSqlSafe(explain), args)
                .fetch_all(&mut *conn)
                .await
                .expect("explain")
                .join("\n");
            assert!(plan.contains("hashed SubPlan"), "{shape}: {plan}");
            assert!(!plan.contains("Semi Join"), "{shape}: {plan}");
        }
    }

    /// A reader's metadata grants (NIP-MA) hold for a page large enough to
    /// unnest its access scope: it returns the granted channel's kind:39000,
    /// and nothing else from that channel, as a smaller scope does.
    /// Mutation: drop the grant term from `push_unnested_channel_scope` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn unnested_access_scope_keeps_the_metadata_grants() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let db = crate::Db::from_pool(pool.clone());
        let readable = make_test_channel(&pool, community_uuid, None).await;
        let granted = make_test_channel(&pool, community_uuid, None).await;
        let hidden = make_test_channel(&pool, community_uuid, None).await;
        let author = Keys::generate();
        let now = Utc::now().timestamp() as u64;
        let mut expected = Vec::new();
        for (age, kind, channel, visible) in [
            (1, 39000, hidden, false),
            (2, 39000, granted, true),
            (3, 9, granted, false),
            (4, 39000, readable, true),
            (5, 9, readable, true),
            (6, 9, hidden, false),
        ] {
            let event = EventBuilder::new(Kind::Custom(kind), format!("{age} s old"))
                .tags([Tag::parse(["d", &channel.to_string()]).expect("d tag")])
                .custom_created_at(nostr::Timestamp::from(now - age))
                .sign_with_keys(&author)
                .expect("sign");
            db.insert_event(Scope::Channel(community, channel), &event)
                .await
                .expect("insert");
            if visible {
                expected.push(event.id);
            }
        }

        let mut conn = pool.acquire().await.expect("acquire");
        for channels in [1, UNNESTED_CHANNEL_SCOPE_MIN] {
            // The readable channel is last, behind ids that match no row.
            let mut ids: Vec<Uuid> = (1..channels).map(|_| Uuid::new_v4()).collect();
            ids.push(readable);
            let mut q = EventQuery::for_community(community);
            q.kinds = Some(vec![9, 39000]);
            q.channel_ids = Some(ids);
            q.channel_ids_include_global = true;
            q.group_metadata_channels =
                Some(std::sync::Arc::new(crate::GrantSet::from_ids([granted])));
            assert_eq!(
                unnested_channel_scope(&q).is_some(),
                channels == UNNESTED_CHANNEL_SCOPE_MIN
            );
            let page: Vec<_> = query_events_on(&mut conn, &q, ReadDeadline::PerRead)
                .await
                .expect("page")
                .into_iter()
                .map(|stored| stored.event.id)
                .collect();
            assert_eq!(page, expected, "{channels} channels");
        }
    }

    /// A reader's member-list grants (NIP-MA) hold for a page large enough to
    /// unnest its access scope: it returns the two lists its grants name, one
    /// held as the channel's authority and one that removed the reader, and
    /// nothing else from either channel, as a smaller scope does.
    /// Mutation: drop the list-grant term from `push_unnested_channel_scope`
    /// → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn unnested_access_scope_keeps_the_member_list_grants() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let db = crate::Db::from_pool(pool.clone());
        let readable = make_test_channel(&pool, community_uuid, None).await;
        let governed = make_test_channel(&pool, community_uuid, None).await;
        let left = make_test_channel(&pool, community_uuid, None).await;
        let now = Utc::now().timestamp() as u64;
        let mut expected = Vec::new();
        let mut granted = Vec::new();
        for (age, kind, channel, visible) in [
            (1, 39002, left, false),
            (2, 39002, governed, true),
            (3, 9, governed, false),
            (4, 39002, left, true),
            (5, 9, left, false),
            (6, 9, readable, true),
        ] {
            let event = EventBuilder::new(Kind::Custom(kind), format!("{age} s old"))
                .tags([Tag::parse(["d", &channel.to_string()]).expect("d tag")])
                .custom_created_at(nostr::Timestamp::from(now - age))
                .sign_with_keys(&Keys::generate())
                .expect("sign");
            db.insert_event(Scope::Channel(community, channel), &event)
                .await
                .expect("insert");
            if visible {
                expected.push(event.id);
                if kind == 39002 {
                    granted.push(crate::membership_authority::ListGrant {
                        channel,
                        list_id: event.id.as_bytes().to_vec(),
                        as_authority: channel == governed,
                    });
                }
            }
        }

        let mut conn = pool.acquire().await.expect("acquire");
        for channels in [1, UNNESTED_CHANNEL_SCOPE_MIN] {
            // The readable channel is last, behind ids that match no row.
            let mut ids: Vec<Uuid> = (1..channels).map(|_| Uuid::new_v4()).collect();
            ids.push(readable);
            let mut q = EventQuery::for_community(community);
            q.kinds = Some(vec![9, 39002]);
            q.channel_ids = Some(ids);
            q.channel_ids_include_global = true;
            q.member_list_grants = granted.clone();
            assert_eq!(
                unnested_channel_scope(&q).is_some(),
                channels == UNNESTED_CHANNEL_SCOPE_MIN
            );
            let page: Vec<_> = query_events_on(&mut conn, &q, ReadDeadline::PerRead)
                .await
                .expect("page")
                .into_iter()
                .map(|stored| stored.event.id)
                .collect();
            assert_eq!(page, expected, "{channels} channels");
        }
    }

    /// A reader's request and decision reads (NIP-MA) hold for a page large
    /// enough to unnest its access scope: it returns the requests pending in
    /// the channel the reader is the authority of, its own request, and the
    /// decisions that name it or settled its request, and nothing else from
    /// those channels, as a smaller scope does.
    /// Mutation: drop the request arms from `push_unnested_channel_scope` →
    /// RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn unnested_access_scope_keeps_the_request_reads() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let db = crate::Db::from_pool(pool.clone());
        let readable = make_test_channel(&pool, community_uuid, None).await;
        let governed = make_test_channel(&pool, community_uuid, None).await;
        let involved = make_test_channel(&pool, community_uuid, None).await;
        let reader = Keys::generate();
        let other = Keys::generate();
        let now = Utc::now().timestamp() as u64;
        let mut expected = Vec::new();
        // (age, kind, channel, signed by the reader, names the reader,
        //  request row: Some(decided), settled for the reader, visible)
        for (age, kind, channel, own, named, row, settles, visible) in [
            (1, 9021, governed, false, false, Some(false), false, true),
            (2, 9021, governed, false, false, Some(true), false, false),
            (3, 9, governed, false, false, None, false, false),
            (4, 9022, involved, true, false, Some(true), false, true),
            (5, 9021, involved, false, false, Some(false), false, false),
            (6, 9023, involved, false, true, None, false, true),
            (7, 9023, involved, false, false, None, true, true),
            (8, 9023, involved, false, false, None, false, false),
            (9, 9, involved, true, false, None, false, false),
            (10, 9, readable, false, false, None, false, true),
        ] {
            let signer = if own { &reader } else { &other };
            let mut tags = vec![Tag::parse(["h", &channel.to_string()]).expect("h tag")];
            if named {
                tags.push(Tag::public_key(reader.public_key()));
            }
            let event = EventBuilder::new(Kind::Custom(kind), format!("{age} s old"))
                .tags(tags)
                .custom_created_at(nostr::Timestamp::from(now - age))
                .sign_with_keys(signer)
                .expect("sign");
            db.insert_event(Scope::Channel(community, channel), &event)
                .await
                .expect("insert");
            // A request has its own row; a settled decision is named by the
            // row of the reader's request it settled.
            let row = match (row, settles) {
                (Some(decided), _) => Some((
                    event.id.as_bytes().to_vec(),
                    signer.public_key(),
                    decided.then(|| vec![1u8; 32]),
                )),
                (None, true) => Some((
                    vec![2u8; 32],
                    reader.public_key(),
                    Some(event.id.as_bytes().to_vec()),
                )),
                (None, false) => None,
            };
            if let Some((request_id, pubkey, decision_id)) = row {
                sqlx::query(
                    "INSERT INTO membership_authority_requests \
                     (community_id, channel_id, request_id, pubkey, after_seq, decision_id) \
                     VALUES ($1, $2, $3, $4, 0, $5)",
                )
                .bind(community_uuid)
                .bind(channel)
                .bind(request_id)
                .bind(pubkey.to_bytes().to_vec())
                .bind(decision_id)
                .execute(&pool)
                .await
                .expect("request row");
            }
            if visible {
                expected.push(event.id);
            }
        }

        let mut conn = pool.acquire().await.expect("acquire");
        for channels in [1, UNNESTED_CHANNEL_SCOPE_MIN] {
            // The readable channel is last, behind ids that match no row.
            let mut ids: Vec<Uuid> = (1..channels).map(|_| Uuid::new_v4()).collect();
            ids.push(readable);
            let mut q = EventQuery::for_community(community);
            q.kinds = Some(vec![9, 9021, 9022, 9023]);
            q.channel_ids = Some(ids);
            q.channel_ids_include_global = true;
            q.reader = Some(reader.public_key().to_bytes().to_vec());
            q.request_reads = crate::membership_authority_requests::RequestReads {
                authority_of: vec![governed],
                involved_in: vec![involved],
            };
            assert_eq!(
                unnested_channel_scope(&q).is_some(),
                channels == UNNESTED_CHANNEL_SCOPE_MIN
            );
            let page: Vec<_> = query_events_on(&mut conn, &q, ReadDeadline::PerRead)
                .await
                .expect("page")
                .into_iter()
                .map(|stored| stored.event.id)
                .collect();
            assert_eq!(page, expected, "{channels} channels");
        }
    }

    /// An explicit channel set is read one channel at a time and returns the
    /// set read's page: newest first across channels with id ties broken
    /// ascending, one channel holding the whole page, other kinds and other
    /// channels taking no slot, a repeated id read once, keyset cursors and
    /// `since`, and older rows the recent pass leaves missing.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn per_channel_reads_match_the_set_read() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let mut channels = Vec::new();
        for _ in 0..4 {
            channels.push(make_test_channel(&pool, community_uuid, None).await);
        }
        let (busy, quiet, empty, outside) = (channels[0], channels[1], channels[2], channels[3]);
        let author = Keys::generate();
        let now = Utc::now().timestamp() as u64;
        let floor = crate::store::recent_pass::floor_at(Utc::now()).timestamp() as u64;
        let mut matching = Vec::new();
        let mut insert = |channel: Uuid, kind: u16, at: u64, matches: bool| {
            let event =
                EventBuilder::new(Kind::Custom(kind), format!("{kind} at {at} in {channel}"))
                    .custom_created_at(nostr::Timestamp::from(at))
                    .sign_with_keys(&author)
                    .expect("sign");
            if matches {
                matching.push((at, event.id));
            }
            (channel, event)
        };
        let mut events = Vec::new();
        // The busy channel alone holds the newest five rows.
        for i in 0..5 {
            events.push(insert(busy, 9, now - 10 - i, true));
        }
        // Newer rows of another kind or another channel take no slot.
        events.push(insert(busy, 7, now - 1, false));
        events.push(insert(outside, 9, now - 2, false));
        // A tie across channels, then older rows on both sides of the floor.
        events.push(insert(busy, 9, now - 100, true));
        events.push(insert(quiet, 9, now - 100, true));
        events.push(insert(quiet, 9, now - 200, true));
        events.push(insert(busy, 9, floor - 86_400, true));
        events.push(insert(quiet, 9, floor - 2 * 86_400, true));
        for (channel, event) in &events {
            // Rows already in storage: the floor rejects the aged ones.
            crate::test_support::insert_historical_event(&pool, community, event, *channel).await;
        }
        matching.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.as_bytes().cmp(b.1.as_bytes()))
        });
        let expected: Vec<_> = matching.iter().map(|(_, id)| *id).collect();

        let mut conn = pool.acquire().await.expect("acquire");
        sqlx::Connection::clear_cached_statements(&mut *conn)
            .await
            .expect("clear prepared statements");
        let read = |limit: i64| EventQuery {
            kinds: Some(vec![9]),
            channel_ids: Some(vec![busy, quiet, empty, busy]),
            channel_ids_include_global: false,
            limit: Some(limit),
            ..EventQuery::for_community(community)
        };
        let ids = |rows: Vec<StoredEvent>| rows.into_iter().map(|r| r.event.id).collect::<Vec<_>>();

        for limit in 1..=expected.len() as i64 + 1 {
            let page = query_events_on(&mut conn, &read(limit), ReadDeadline::PerRead)
                .await
                .expect("page");
            let want = &expected[..expected.len().min(limit as usize)];
            assert_eq!(ids(page), want, "limit {limit}");
        }
        assert!(
            prepared_like(&mut conn, "%CROSS JOIN LATERAL%channel_id = c.ch%").await >= 1,
            "the set was read per channel"
        );
        assert_eq!(
            prepared_like(&mut conn, "%channel_id = ANY(%").await,
            0,
            "no set read ran"
        );

        // Keyset pages walk the same order, across the tie and the floor.
        let first = query_events_on(&mut conn, &read(6), ReadDeadline::PerRead)
            .await
            .expect("first page");
        let last = first.last().expect("full first page").clone();
        let mut next = read(6);
        next.until = Some(
            DateTime::from_timestamp(last.event.created_at.as_secs() as i64, 0).expect("until"),
        );
        next.before_id = Some(last.event.id.as_bytes().to_vec());
        let page = query_events_on(&mut conn, &next, ReadDeadline::PerRead)
            .await
            .expect("next page");
        assert_eq!(ids(first), expected[..6]);
        assert_eq!(ids(page), expected[6..]);

        let mut since = read(10);
        since.since = Some(DateTime::from_timestamp((now - 100) as i64, 0).expect("since"));
        let page = query_events_on(&mut conn, &since, ReadDeadline::PerRead)
            .await
            .expect("since page");
        assert_eq!(ids(page), expected[..7]);
    }

    /// The `events` partitions one pass of `q` over `range` locks, run in a
    /// transaction of its own on `conn`, after checking that it returns
    /// `rows` rows. Run it under `plan_cache_mode = force_generic_plan` to see
    /// what a cached generic plan locks.
    async fn locked_partitions(
        conn: &mut sqlx::PgConnection,
        q: &EventQuery,
        range: Range,
        rows: usize,
    ) -> std::collections::BTreeSet<String> {
        let mut tx = sqlx::Connection::begin(conn).await.expect("begin");
        let mut qb = build_query_events_sql(q, range, 10);
        let read = qb
            .build()
            .persistent(true)
            .fetch_all(&mut *tx)
            .await
            .expect("pass");
        assert_eq!(read.len(), rows, "the pass reads every row: {range:?}");
        let locked: Vec<String> = sqlx::query_scalar(
            "SELECT c.relname::text FROM pg_locks l \
             JOIN pg_class c ON c.oid = l.relation \
             JOIN pg_inherits i ON i.inhrelid = c.oid \
             WHERE l.pid = pg_backend_pid() \
               AND i.inhparent = 'events'::regclass",
        )
        .fetch_all(&mut *tx)
        .await
        .expect("locked partitions");
        tx.rollback().await.expect("rollback");
        locked.into_iter().collect()
    }

    /// The recent pass of a regular-kind read locks only the partitions
    /// between its floor and ceiling, even as a cached generic plan. Without
    /// the ceiling (a read that may match latest-state kinds) it also locks
    /// the monthlies made ahead of time and the open-ended last partition.
    /// Mutation: drop the ceiling from `Range::predicate`, or set it for
    /// every split read → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn recent_pass_locks_only_the_partitions_below_its_ceiling() {
        use crate::store::recent_pass::{ceiling_at, split_for};
        let pool = setup_pool().await;
        let db = crate::Db::from_pool(pool.clone());
        // The layout a running relay keeps: dated monthlies through the
        // months ahead, then an open-ended catch-all.
        db.maintain_partitions(
            crate::partition::PARTITION_MANAGER_MONTHS_AHEAD,
            crate::partition::PartitionMaintenancePolicy {
                create_enabled: true,
                advance_enabled: true,
            },
        )
        .await
        .expect("maintain partitions");
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid, None).await;

        let now = Utc::now();
        let ceiled = split_for(now, Some(&[9]), None, None).expect("split");
        let open = split_for(now, Some(&[9, 39002]), None, None).expect("split");
        assert_eq!(ceiled.ceiling, Some(ceiling_at(now)));
        assert_eq!(open.ceiling, None);

        // One row at each edge of the ceiled range names its partitions.
        let author = Keys::generate();
        let mut expected = std::collections::BTreeSet::new();
        let last = ceiling_at(now) - chrono::Duration::seconds(1);
        for at in [ceiled.floor, now, last] {
            let event = EventBuilder::new(Kind::Custom(9), format!("at {at}"))
                .custom_created_at(nostr::Timestamp::from(at.timestamp() as u64))
                .sign_with_keys(&author)
                .expect("sign");
            crate::test_support::insert_historical_event(&pool, community, &event, channel).await;
            let partition: String =
                sqlx::query_scalar("SELECT tableoid::regclass::text FROM events WHERE id = $1")
                    .bind(event.id.as_bytes().to_vec())
                    .fetch_one(&pool)
                    .await
                    .expect("partition");
            expected.insert(partition);
        }

        let mut conn = pool.acquire().await.expect("acquire");
        sqlx::query("SET plan_cache_mode = force_generic_plan")
            .execute(&mut *conn)
            .await
            .expect("force generic plans");
        let q = EventQuery {
            kinds: Some(vec![9]),
            channel_id: Some(channel),
            ..EventQuery::for_community(community)
        };
        let ceiled_locks = locked_partitions(&mut conn, &q, Range::Recent(ceiled), 3).await;
        assert_eq!(ceiled_locks, expected, "partitions below the ceiling");
        let open_locks = locked_partitions(&mut conn, &q, Range::Recent(open), 3).await;
        assert!(
            open_locks.is_superset(&ceiled_locks) && open_locks.len() > ceiled_locks.len(),
            "without the ceiling the pass also locks the later partitions: {open_locks:?}"
        );
    }

    /// A read whose own `since` is at or above the floor, such as a `#p`
    /// mention REQ from an agent reconnecting, is one recent pass: it returns
    /// every matching row and runs no older pass. As a cached generic plan,
    /// its literal floor and ceiling lock only the partitions between them,
    /// where the `since` bind alone (the read whole) locks every partition.
    /// Its COUNT locks only the same partitions.
    /// Mutation: drop the `since` case from `split_for`, run the older pass
    /// after it, or drop the literal range from `count_events_sql` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn since_bounded_mention_read_locks_only_recent_partitions() {
        use crate::store::recent_pass::{ceiling_at, floor_at, next};
        let pool = setup_pool().await;
        let db = crate::Db::from_pool(pool.clone());
        db.maintain_partitions(
            crate::partition::PARTITION_MANAGER_MONTHS_AHEAD,
            crate::partition::PartitionMaintenancePolicy {
                create_enabled: true,
                advance_enabled: true,
            },
        )
        .await
        .expect("maintain partitions");
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid, None).await;

        // Mentions of the target at the floor, now and a second below the
        // ceiling, newest first, and one the day before the floor.
        let now = Utc::now();
        let floor = floor_at(now);
        let author = Keys::generate();
        let target = "ab".repeat(32);
        let mut recent = Vec::new();
        let mut expected = std::collections::BTreeSet::new();
        let last = ceiling_at(now) - chrono::Duration::seconds(1);
        for at in [last, now, floor, floor - chrono::Duration::days(1)] {
            let event = EventBuilder::new(Kind::Custom(9), format!("at {at}"))
                .tags([Tag::parse(["p", target.as_str()]).expect("p tag")])
                .custom_created_at(nostr::Timestamp::from(at.timestamp() as u64))
                .sign_with_keys(&author)
                .expect("sign");
            crate::test_support::insert_historical_event(&pool, community, &event, channel).await;
            if at >= floor {
                recent.push(event.id);
                let partition: String =
                    sqlx::query_scalar("SELECT tableoid::regclass::text FROM events WHERE id = $1")
                        .bind(event.id.as_bytes().to_vec())
                        .fetch_one(&pool)
                        .await
                        .expect("partition");
                expected.insert(partition);
            }
        }

        let q = EventQuery {
            kinds: Some(vec![9]),
            p_tag_hex: Some(target.clone()),
            since: Some(floor),
            limit: Some(10),
            ..EventQuery::for_community(community)
        };
        let split = recent_pass_split(&q, now).expect("a since-bounded read has a recent pass");
        assert!(!split.older, "rows below `since` cannot match");
        assert_eq!(next(Range::Recent(split), recent.len(), 10), None);

        // The production read: every matching row, from exactly the recent
        // pass's statement, so the lock checks below bind what it prepared.
        let mut conn = pool.acquire().await.expect("acquire");
        sqlx::Connection::clear_cached_statements(&mut *conn)
            .await
            .expect("clear prepared statements");
        let page = query_events_on(&mut conn, &q, ReadDeadline::PerRead)
            .await
            .expect("mention page");
        let ids: Vec<_> = page.into_iter().map(|r| r.event.id).collect();
        assert_eq!(ids, recent);
        let prepared: Vec<String> = sqlx::query_scalar(
            "SELECT statement FROM pg_prepared_statements WHERE statement LIKE $1",
        )
        .bind("%JOIN event_mentions%")
        .fetch_all(&mut *conn)
        .await
        .expect("read prepared statements");
        let recent_pass = build_query_events_sql(&q, Range::Recent(split), 10)
            .sql()
            .as_str()
            .to_owned();
        assert_eq!(prepared, [recent_pass], "one pass, bounded by literals");

        sqlx::query("SET plan_cache_mode = force_generic_plan")
            .execute(&mut *conn)
            .await
            .expect("force generic plans");
        let bounded = locked_partitions(&mut conn, &q, Range::Recent(split), recent.len()).await;
        assert_eq!(
            bounded, expected,
            "partitions between the floor and ceiling"
        );
        let bind_only = locked_partitions(&mut conn, &q, Range::All, recent.len()).await;
        let every: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_inherits WHERE inhparent = 'events'::regclass",
        )
        .fetch_one(&mut *conn)
        .await
        .expect("partitions");
        assert_eq!(
            bind_only.len() as i64,
            every,
            "the `since` bind alone locks every partition: {bind_only:?}"
        );

        // The COUNT of the same read counts every matching row and, as a
        // cached generic plan, locks only the same partitions.
        let mut tx = sqlx::Connection::begin(&mut *conn).await.expect("begin");
        let count: i64 = count_events_sql(&q, false)
            .build()
            .persistent(true)
            .fetch_one(&mut *tx)
            .await
            .expect("count")
            .try_get("cnt")
            .expect("cnt");
        assert_eq!(count, recent.len() as i64, "the count reads every row");
        let counted: std::collections::BTreeSet<String> = sqlx::query_scalar(
            "SELECT c.relname::text FROM pg_locks l \
             JOIN pg_class c ON c.oid = l.relation \
             JOIN pg_inherits i ON i.inhrelid = c.oid \
             WHERE l.pid = pg_backend_pid() \
               AND i.inhparent = 'events'::regclass",
        )
        .fetch_all(&mut *tx)
        .await
        .expect("locked partitions")
        .into_iter()
        .collect();
        tx.rollback().await.expect("rollback");
        assert_eq!(counted, expected, "the count's partitions");
    }

    /// A newest-first page read split at the floor returns the rows the
    /// unsplit read returns: the recent pass alone when it fills the page,
    /// otherwise followed by the older pass for just the missing rows.
    /// Prepared statements show which passes ran.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn split_page_reads_match_the_unsplit_read() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid, None).await;
        let author = Keys::generate();
        let now = Utc::now().timestamp() as u64;
        let floor = crate::store::recent_pass::floor_at(Utc::now()).timestamp() as u64;
        // Three rows inside the recent window, two before it, newest first.
        let mut newest_first = Vec::new();
        for at in [
            now - 10,
            now - 20,
            now - 30,
            floor - 86_400,
            floor - 2 * 86_400,
        ] {
            let event = EventBuilder::new(Kind::Custom(9), format!("at {at}"))
                .custom_created_at(nostr::Timestamp::from(at))
                .sign_with_keys(&author)
                .expect("sign");
            crate::test_support::insert_historical_event(&pool, community, &event, channel).await;
            newest_first.push(event.id);
        }

        let mut conn = pool.acquire().await.expect("acquire");
        sqlx::Connection::clear_cached_statements(&mut *conn)
            .await
            .expect("clear prepared statements");
        let read = |limit: i64, offset: i64| EventQuery {
            kinds: Some(vec![9]),
            channel_id: Some(channel),
            limit: Some(limit),
            offset: Some(offset),
            ..EventQuery::for_community(community)
        };
        let ids = |rows: Vec<StoredEvent>| rows.into_iter().map(|r| r.event.id).collect::<Vec<_>>();
        // The recent pass of this kind:9 read also stops at the ceiling, so
        // the older pass is told apart by its `<` bound at the floor.
        let floor_lit =
            crate::store::recent_pass::floor_at(Utc::now()).format("%Y-%m-%dT%H:%M:%SZ");
        let ceiling_lit =
            crate::store::recent_pass::ceiling_at(Utc::now()).format("%Y-%m-%dT%H:%M:%SZ");
        let recent = &format!(
            "%FROM events WHERE%created_at >= '{floor_lit}'::timestamptz \
             AND created_at < '{ceiling_lit}'::timestamptz%"
        );
        let older = &format!("%FROM events WHERE%created_at < '{floor_lit}'::timestamptz%");
        let all = "%FROM events WHERE%";

        // Full recent page: answered by the recent pass alone.
        let page = query_events_on(&mut conn, &read(3, 0), ReadDeadline::PerRead)
            .await
            .expect("recent page");
        assert_eq!(ids(page), newest_first[..3]);
        assert_eq!(prepared_like(&mut conn, recent).await, 1, "recent pass ran");
        assert_eq!(prepared_like(&mut conn, all).await, 1, "nothing else ran");

        // Short recent pages: the older pass adds only the missing rows.
        for limit in [4, 5, 6] {
            let page = query_events_on(&mut conn, &read(limit, 0), ReadDeadline::PerRead)
                .await
                .expect("split page");
            let expected = &newest_first[..newest_first.len().min(limit as usize)];
            assert_eq!(ids(page), expected, "limit {limit}");
        }
        assert_eq!(prepared_like(&mut conn, older).await, 1, "older pass ran");
        assert_eq!(prepared_like(&mut conn, all).await, 2, "no unsplit read");

        // An offset spans the floor, so the read is not split.
        let page = query_events_on(&mut conn, &read(2, 1), ReadDeadline::PerRead)
            .await
            .expect("offset page");
        assert_eq!(ids(page), newest_first[1..3]);
        let page = query_events_on(&mut conn, &read(3, 2), ReadDeadline::PerRead)
            .await
            .expect("offset page across the floor");
        assert_eq!(ids(page), newest_first[2..5]);
        assert_eq!(prepared_like(&mut conn, all).await, 3, "unsplit read ran");

        // A cursor below the floor is not split either: still exact.
        let mut below = read(5, 0);
        below.until = Some(DateTime::from_timestamp((floor - 1) as i64, 0).expect("until"));
        let page = query_events_on(&mut conn, &below, ReadDeadline::PerRead)
            .await
            .expect("cursor page");
        assert_eq!(ids(page), newest_first[3..]);

        // A failed older pass fails the read; it never passes the recent rows
        // off as a short page. Another session locks the partition of a row
        // from before every dated monthly, which only the older pass plans
        // (the recent rows' partition can hold rows below the floor too).
        let ancient = EventBuilder::new(Kind::Custom(9), "ancient")
            .custom_created_at(nostr::Timestamp::from(1_748_736_000)) // 2025-06-01
            .sign_with_keys(&author)
            .expect("sign");
        crate::test_support::insert_historical_event(&pool, community, &ancient, channel).await;
        let partition_of = |id: nostr::EventId| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(
                    "SELECT tableoid::regclass::text FROM events WHERE id = $1",
                )
                .bind(id.as_bytes().to_vec())
                .fetch_one(&pool)
                .await
                .expect("partition")
            }
        };
        let old_partition = partition_of(ancient.id).await;
        assert_ne!(old_partition, partition_of(newest_first[0]).await);
        let mut locker = pool.begin().await.expect("begin locker");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "LOCK TABLE {old_partition} IN ACCESS EXCLUSIVE MODE"
        )))
        .execute(&mut *locker)
        .await
        .expect("lock old partition");
        sqlx::query("SET lock_timeout = '200ms'")
            .execute(&mut *conn)
            .await
            .expect("set lock_timeout");
        let page = query_events_on(&mut conn, &read(3, 0), ReadDeadline::PerRead)
            .await
            .expect("a full recent page never touches the old partition");
        assert_eq!(ids(page), newest_first[..3]);
        let failed = query_events_on(&mut conn, &read(5, 0), ReadDeadline::PerRead).await;
        assert!(
            failed.is_err(),
            "a failed older pass must fail the read, got {:?} rows",
            failed.map(|rows| rows.len())
        );
        locker.rollback().await.expect("release lock");
        sqlx::query("RESET lock_timeout")
            .execute(&mut *conn)
            .await
            .expect("reset lock_timeout");
    }

    /// The passes of a split read share one snapshot: a replacement that
    /// commits between them neither drops the row it replaces nor shows the
    /// row it adds. Both deadline modes open the read the same way.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn split_read_passes_share_one_snapshot() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        for deadline in [ReadDeadline::PerRead, ReadDeadline::Session] {
            let channel = make_test_channel(&pool, community_uuid, None).await;
            let q = EventQuery {
                kinds: Some(vec![9]),
                channel_id: Some(channel),
                limit: Some(10),
                ..EventQuery::for_community(community)
            };
            let (page, expected) = crate::test_support::replace_between_passes(
                &pool,
                community,
                channel,
                move |mut conn| async move {
                    query_events_on(&mut conn, &q, deadline)
                        .await
                        .expect("split read")
                        .into_iter()
                        .map(|stored| stored.event.id)
                        .collect::<Vec<_>>()
                },
            )
            .await;
            assert_eq!(page, expected, "{deadline:?}");
        }
    }

    /// The statements of one read share its deadline: each after the first
    /// runs under what the earlier ones left, and ending the read restores
    /// the connection's own.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_statements_share_one_deadline() {
        use sqlx::Connection as _;
        let pool = setup_pool().await;
        let timeout_ms = || {
            sqlx::query(
                "SELECT (EXTRACT(EPOCH FROM current_setting('statement_timeout')::interval) \
                 * 1000)::float8",
            )
        };
        let full = READ_DEADLINE.as_millis() as f64;
        for case in ["per read", "session", "inside a transaction"] {
            let mut conn = pool.acquire().await.expect("acquire").detach();
            let deadline = match case {
                "session" => {
                    tighten_session_read_statement_timeout(&mut conn)
                        .await
                        .expect("session deadline");
                    ReadDeadline::Session
                }
                _ => ReadDeadline::PerRead,
            };
            let mut outer = None;
            let conn: &mut sqlx::PgConnection = if case == "inside a transaction" {
                outer = Some(conn.begin().await.expect("begin outer"));
                outer.as_mut().expect("outer")
            } else {
                &mut conn
            };
            let before: String = sqlx::query_scalar("SHOW statement_timeout")
                .fetch_one(&mut *conn)
                .await
                .expect("show timeout");
            let mut read = ReadTransaction::begin(&mut *conn, deadline)
                .await
                .expect("begin read");
            let first: f64 = read.fetch(timeout_ms()).await.expect("first")[0].get(0);
            let second: f64 = read.fetch(timeout_ms()).await.expect("second")[0].get(0);
            read.finish().await.expect("finish");
            assert_eq!(
                first, full,
                "{case}: the first statement gets the whole deadline"
            );
            assert!(
                (1.0..full).contains(&second),
                "{case}: the second gets what is left, got {second} ms"
            );
            let after: String = sqlx::query_scalar("SHOW statement_timeout")
                .fetch_one(&mut *conn)
                .await
                .expect("show timeout");
            assert_eq!(after, before, "{case}: restored");
            drop(outer);
        }
    }

    /// Effective `statement_timeout` observed *inside* the read deadline, and
    /// the value restored on `conn` afterwards.
    async fn deadline_inside_and_after(conn: &mut sqlx::PgConnection) -> (String, String) {
        let mut qb = QueryBuilder::new("SELECT current_setting('statement_timeout')");
        let rows =
            fetch_with_read_deadline(conn, qb.build().persistent(true), ReadDeadline::PerRead)
                .await
                .expect("deadline read");
        let inside: String = rows[0].get(0);
        let after: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&mut *conn)
            .await
            .expect("show timeout");
        (inside, after)
    }

    /// Every pushed-down tag filter matches by position: a newer decoy whose
    /// tag holds the wanted name and value in the wrong slots must not take a
    /// `limit: 1` page or be counted.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn pushed_down_tag_filters_reject_positional_decoys() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let keys = Keys::generate();
        let now = nostr::Timestamp::now().as_secs();
        let target = "ab".repeat(32);
        let address = format!("30175:{target}:persona");
        let insert = |kind: u16, tag: Vec<&str>, at: u64| {
            let event = EventBuilder::new(Kind::Custom(kind), "")
                .tags([Tag::parse(tag).unwrap()])
                .custom_created_at(nostr::Timestamp::from(at))
                .sign_with_keys(&keys)
                .unwrap();
            let pool = pool.clone();
            async move {
                insert_event(&pool, community, &event, None).await.unwrap();
                event.id.as_bytes().to_vec()
            }
        };
        // Removals: revisions also need an `artifact_heads` row to be read.
        let [_, artifact_kind] = ARTIFACT_KINDS;
        let artifact_kind = artifact_kind as u16;

        struct Case<'a> {
            label: &'a str,
            kind: u16,
            real: Vec<&'a str>,
            /// Inserted after `real`, so it wins a `limit: 1` read if matched.
            decoy: Vec<&'a str>,
            query: EventQuery,
        }
        let cases = [
            Case {
                label: "custom tag value in name slot",
                kind: 1,
                real: vec!["t", "t"],
                decoy: vec!["t", "other"],
                query: {
                    let mut q = EventQuery::for_community(community);
                    q.custom_tag = Some(("t".into(), "t".into()));
                    q
                },
            },
            Case {
                label: "custom tag shifted right",
                kind: 1,
                real: vec!["t", "v"],
                decoy: vec!["meta", "t", "v"],
                query: {
                    let mut q = EventQuery::for_community(community);
                    q.custom_tag = Some(("t".into(), "v".into()));
                    q
                },
            },
            Case {
                label: "e tag shifted right",
                kind: 7,
                real: vec!["e", &target],
                decoy: vec!["x", "e", &target],
                query: {
                    let mut q = EventQuery::for_community(community);
                    q.e_tags = Some(vec![target.clone()]);
                    q
                },
            },
            Case {
                label: "a tag shifted right",
                kind: 7,
                real: vec!["a", &address],
                decoy: vec!["x", "a", &address],
                query: {
                    let mut q = EventQuery::for_community(community);
                    q.a_tags = Some(vec![address.clone()]);
                    q
                },
            },
            Case {
                label: "artifact d tag shifted right",
                kind: artifact_kind,
                real: vec!["d", "a1"],
                decoy: vec!["x", "d", "a1"],
                query: {
                    let mut q = EventQuery::for_community(community);
                    q.d_tag_values = Some(vec!["a1".into()]);
                    q
                },
            },
        ];
        for (offset, case) in (0u64..).step_by(10).zip(cases) {
            let Case {
                label,
                kind,
                real,
                decoy,
                query: mut q,
            } = case;
            let real_id = insert(kind, real, now - 1000 + offset).await;
            insert(kind, decoy, now - 995 + offset).await;
            q.kinds = Some(vec![i32::from(kind)]);
            q.pubkey = Some(keys.public_key().to_bytes().to_vec());
            q.since = Some(DateTime::from_timestamp((now - 1000 + offset) as i64, 0).unwrap());
            q.until = Some(DateTime::from_timestamp((now - 995 + offset) as i64, 0).unwrap());
            q.limit = Some(1);
            let rows = query_events(&pool, &q).await.unwrap();
            assert_eq!(rows.len(), 1, "{label}");
            assert_eq!(rows[0].event.id.as_bytes().to_vec(), real_id, "{label}");
            assert_eq!(count_events(&pool, &q).await.unwrap(), 1, "{label} count");
        }
    }

    /// A single-root `#e` read for channel messages is served from
    /// `thread_metadata`: newest first, nested replies and both message kinds
    /// included, deleted replies excluded, keyset pages exact, never a cached
    /// statement. A message naming the root in a bare `e` tag has no thread
    /// row, so it is omitted, while any read the route does not take (here,
    /// one that also asks for reactions) still returns it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn thread_reply_reads_use_thread_metadata() {
        let pool = setup_pool().await;
        let db = Db::from_pool(pool.clone());
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid, None).await;
        let keys = Keys::generate();
        // Inside the `created_at` floor (960 s) even with the later offsets.
        let now = nostr::Timestamp::now().as_secs() - 600;
        let h = channel.to_string();
        let message = |kind: u16, tags: Vec<Vec<String>>, at: u64| {
            EventBuilder::new(Kind::Custom(kind), "")
                .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
                .custom_created_at(nostr::Timestamp::from(at))
                .sign_with_keys(&keys)
                .unwrap()
        };
        let ts = |ev: &nostr::Event| {
            DateTime::from_timestamp(ev.created_at.as_secs() as i64, 0).unwrap()
        };

        let root = message(9, vec![vec!["h".into(), h.clone()]], now);
        insert_event(&pool, community, &root, Some(channel))
            .await
            .unwrap();
        let root_hex = root.id.to_hex();
        let root_id = root.id.as_bytes();

        // A reply as ingest records one: `reply` names the parent (the root
        // for a direct reply), and a nested reply also names the root.
        let reply = |kind: u16, parent: Option<&nostr::Event>, at: u64| {
            let mut tags = vec![vec!["h".into(), h.clone()]];
            if parent.is_some() {
                tags.push(vec![
                    "e".into(),
                    root_hex.clone(),
                    String::new(),
                    "root".into(),
                ]);
            }
            tags.push(vec![
                "e".into(),
                parent.map_or(root_hex.clone(), |p| p.id.to_hex()),
                String::new(),
                "reply".into(),
            ]);
            message(kind, tags, at)
        };
        let mut expected = Vec::new();
        let mut first = None;
        for (i, kind) in [9, 40002, 9, 9, 9].into_iter().enumerate() {
            let ev = reply(kind, None, now + 1 + i as u64);
            db.insert_event_with_thread_metadata(
                Scope::Channel(community, channel),
                &ev,
                Some(ThreadMetadataParams {
                    event_id: ev.id.as_bytes(),
                    event_created_at: ts(&ev),
                    channel_id: channel,
                    parent_event_id: Some(root_id),
                    parent_event_created_at: Some(ts(&root)),
                    root_event_id: Some(root_id),
                    root_event_created_at: Some(ts(&root)),
                    depth: 1,
                    broadcast: false,
                }),
            )
            .await
            .unwrap();
            expected.push(ev.id);
            first.get_or_insert(ev);
        }
        let first = first.unwrap();
        let nested = reply(9, Some(&first), now + 10);
        db.insert_event_with_thread_metadata(
            Scope::Channel(community, channel),
            &nested,
            Some(ThreadMetadataParams {
                event_id: nested.id.as_bytes(),
                event_created_at: ts(&nested),
                channel_id: channel,
                parent_event_id: Some(first.id.as_bytes()),
                parent_event_created_at: Some(ts(&first)),
                root_event_id: Some(root_id),
                root_event_created_at: Some(ts(&root)),
                depth: 2,
                broadcast: false,
            }),
        )
        .await
        .unwrap();
        expected.push(nested.id);
        let deleted = reply(9, None, now + 11);
        db.insert_event_with_thread_metadata(
            Scope::Channel(community, channel),
            &deleted,
            Some(ThreadMetadataParams {
                event_id: deleted.id.as_bytes(),
                event_created_at: ts(&deleted),
                channel_id: channel,
                parent_event_id: Some(root_id),
                parent_event_created_at: Some(ts(&root)),
                root_event_id: Some(root_id),
                root_event_created_at: Some(ts(&root)),
                depth: 1,
                broadcast: false,
            }),
        )
        .await
        .unwrap();
        soft_delete_event_and_update_thread(
            &pool,
            community,
            deleted.id.as_bytes(),
            Some(root_id),
            Some(root_id),
        )
        .await
        .unwrap();
        // Ingest records no thread row for a bare or a lone `root` e tag.
        let mut unrecorded = Vec::new();
        for (i, marker) in [None, Some("root")].into_iter().enumerate() {
            let mut e = vec!["e".to_string(), root_hex.clone()];
            if let Some(m) = marker {
                e.extend([String::new(), m.into()]);
            }
            let ev = message(9, vec![vec!["h".into(), h.clone()], e], now + 12 + i as u64);
            insert_event(&pool, community, &ev, Some(channel))
                .await
                .unwrap();
            unrecorded.insert(0, ev.id);
        }
        expected.reverse();

        let ids = |rows: Vec<StoredEvent>| rows.into_iter().map(|r| r.event.id).collect::<Vec<_>>();
        let mut q = EventQuery::for_community(community);
        q.channel_id = Some(channel);
        q.kinds = Some(vec![9, 40002]);
        q.e_tags = Some(vec![root_hex.clone()]);
        q.limit = Some(100);
        assert!(thread_reply_root(&q).is_some());
        assert_eq!(ids(query_events(&pool, &q).await.unwrap()), expected);

        let mut generic = q.clone();
        generic.kinds = Some(vec![9, 40002, 7]);
        assert!(thread_reply_root(&generic).is_none());
        let with_unrecorded = [unrecorded, expected.clone()].concat();
        assert_eq!(
            ids(query_events(&pool, &generic).await.unwrap()),
            with_unrecorded
        );
        // A COUNT fallback must see the same set as the SQL COUNT path.
        let mut exact = q.clone();
        exact.exact_match = true;
        assert_eq!(
            ids(query_events(&pool, &exact).await.unwrap()),
            with_unrecorded
        );

        // The root has its depth-0 stub row yet is not a reply; P is.
        let mut conn = pool.acquire().await.expect("acquire");
        let stub: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM thread_metadata WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community.as_uuid())
        .bind(root_id.to_vec())
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert_eq!(stub, 1, "ingest leaves a stub row for the root");
        for (id, reply) in [(root_id, false), (first.id.as_bytes(), true)] {
            let got = is_recorded_reply(&mut conn, &q, id, ReadDeadline::PerRead).await;
            assert_eq!(got.unwrap(), reply);
        }

        // A nested parent's replies are recorded under the root, so reading
        // them falls back to the generic path and still finds them.
        let mut nested_parent = q.clone();
        nested_parent.e_tags = Some(vec![first.id.to_hex()]);
        assert!(thread_reply_root(&nested_parent).is_some());
        assert_eq!(
            ids(query_events(&pool, &nested_parent).await.unwrap()),
            vec![nested.id]
        );

        // A legacy reply L, stored without its own thread row, gains a rootless
        // stub when D replies to it. Its markers still make it a reply, so a
        // read of L's replies falls back and finds D.
        let legacy = message(
            9,
            vec![
                vec!["h".into(), h.clone()],
                vec!["e".into(), root_hex.clone(), String::new(), "reply".into()],
            ],
            now + 14,
        );
        insert_event(&pool, community, &legacy, Some(channel))
            .await
            .unwrap();
        let d = reply(9, Some(&legacy), now + 15);
        db.insert_event_with_thread_metadata(
            Scope::Channel(community, channel),
            &d,
            Some(ThreadMetadataParams {
                event_id: d.id.as_bytes(),
                event_created_at: ts(&d),
                channel_id: channel,
                parent_event_id: Some(legacy.id.as_bytes()),
                parent_event_created_at: Some(ts(&legacy)),
                root_event_id: Some(root_id),
                root_event_created_at: Some(ts(&root)),
                depth: 2,
                broadcast: false,
            }),
        )
        .await
        .unwrap();
        expected.insert(0, d.id);
        let got = is_recorded_reply(&mut conn, &q, legacy.id.as_bytes(), ReadDeadline::PerRead);
        assert!(
            got.await.unwrap(),
            "a stubbed legacy reply is still a reply"
        );
        let mut legacy_parent = q.clone();
        legacy_parent.e_tags = Some(vec![legacy.id.to_hex()]);
        assert_eq!(
            ids(query_events(&pool, &legacy_parent).await.unwrap()),
            vec![d.id]
        );

        // Keyset pages of two cover the same order. The bound turns a lost
        // cursor (the last row returned again) into a failure, not a hang.
        let mut paged = Vec::new();
        let mut page = q.clone();
        page.limit = Some(2);
        for _ in 0..expected.len() {
            let rows = query_events(&pool, &page).await.unwrap();
            let Some(last) = rows.last() else { break };
            page.until =
                Some(DateTime::from_timestamp(last.event.created_at.as_secs() as i64, 0).unwrap());
            page.before_id = Some(last.event.id.as_bytes().to_vec());
            paged.extend(ids(rows));
        }
        assert_eq!(paged, expected);

        // Two replies in the same second, paged one at a time: the cursor's
        // `id >` tiebreak moves the second page to the larger id.
        let mut same_second = Vec::new();
        for content in ["a", "b"] {
            // Distinct content: same signer, tags and second would hash to
            // one id, and the second insert would be a no-op.
            let ev = EventBuilder::new(Kind::Custom(9), content)
                .tags(reply(9, None, now + 20).tags.to_vec())
                .custom_created_at(nostr::Timestamp::from(now + 20))
                .sign_with_keys(&keys)
                .unwrap();
            let (_, inserted) = db
                .insert_event_with_thread_metadata(
                    Scope::Channel(community, channel),
                    &ev,
                    Some(ThreadMetadataParams {
                        event_id: ev.id.as_bytes(),
                        event_created_at: ts(&ev),
                        channel_id: channel,
                        parent_event_id: Some(root_id),
                        parent_event_created_at: Some(ts(&root)),
                        root_event_id: Some(root_id),
                        root_event_created_at: Some(ts(&root)),
                        depth: 1,
                        broadcast: false,
                    }),
                )
                .await
                .unwrap();
            assert!(inserted, "each same-second reply is a new row");
            same_second.push(ev);
        }
        assert_ne!(same_second[0].id, same_second[1].id);
        same_second.sort_by(|a, b| a.id.as_bytes().cmp(b.id.as_bytes()));
        let mut page = q.clone();
        page.limit = Some(1);
        let first_page = ids(query_events(&pool, &page).await.unwrap());
        assert_eq!(first_page, vec![same_second[0].id]);
        page.until = Some(ts(&same_second[0]));
        page.before_id = Some(same_second[0].id.as_bytes().to_vec());
        assert!(thread_reply_root(&page).is_some());
        assert_eq!(
            ids(query_events(&pool, &page).await.unwrap()),
            vec![same_second[1].id]
        );

        sqlx::Connection::clear_cached_statements(&mut *conn)
            .await
            .expect("clear prepared statements");
        for _ in 0..6 {
            query_events_on(&mut conn, &q, ReadDeadline::PerRead)
                .await
                .expect("thread read");
        }
        // The routed read is unnamed; the fixed-shape reply probe may be cached.
        assert_eq!(prepared_like(&mut conn, "%tm.root_event_id = %").await, 0);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn shared_gate_rejects_positional_decoy() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let (author, reader) = (Keys::generate(), Keys::generate());
        let kind = SHARED_GATED_KINDS[0];
        let now = nostr::Timestamp::now().as_secs();
        let mut ids = Vec::new();
        // Real shared event, then a newer private one whose shared marker is
        // shifted right, so it would win a `limit: 1` read if admitted.
        for (tag, at) in [
            (["shared", "true"].as_slice(), now - 10),
            (&["x", "shared", "true"], now),
        ] {
            let event = EventBuilder::new(Kind::Custom(kind as u16), "")
                .tags([
                    Tag::parse(["d", &Uuid::new_v4().to_string()]).unwrap(),
                    Tag::parse(tag.iter().copied()).unwrap(),
                ])
                .custom_created_at(nostr::Timestamp::from(at))
                .sign_with_keys(&author)
                .unwrap();
            insert_event(&pool, community, &event, None).await.unwrap();
            ids.push(event.id.as_bytes().to_vec());
        }
        let mut q = EventQuery::for_community(community);
        q.kinds = Some(vec![kind as i32]);
        q.pubkey = Some(author.public_key().to_bytes().to_vec());
        q.reader = Some(reader.public_key().to_bytes().to_vec());
        q.limit = Some(1);
        let rows = query_events(&pool, &q).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].event.id.as_bytes().to_vec(), ids[0]);
    }

    /// A reader's `limit: 1` mixed-kind read must return the victim's older
    /// visible event, not an empty page from a newer author-only row (a
    /// reminder, or a deletion whose `k` tag names one), with or without a
    /// reader, while the author still reads and counts their own hidden row.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn author_only_rows_filtered_before_limit() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let (victim, reader) = (Keys::generate(), Keys::generate());
        let now = nostr::Timestamp::now().as_secs();
        let profile = EventBuilder::new(Kind::Metadata, "{}")
            .custom_created_at(nostr::Timestamp::from(now - 10))
            .sign_with_keys(&victim)
            .unwrap();
        insert_event(&pool, community, &profile, None)
            .await
            .unwrap();
        let (target, reminder_k) = ("ab".repeat(32), KIND_EVENT_REMINDER.to_string());
        let hidden = [
            (KIND_EVENT_REMINDER, vec![vec!["d", "r1"]]),
            (
                KIND_DELETION,
                vec![vec!["e", target.as_str()], vec!["k", reminder_k.as_str()]],
            ),
        ];
        for (i, (kind, tags)) in hidden.into_iter().enumerate() {
            let event = EventBuilder::new(Kind::Custom(kind as u16), "")
                .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
                .custom_created_at(nostr::Timestamp::from(now - i as u64))
                .sign_with_keys(&victim)
                .unwrap();
            insert_event(&pool, community, &event, None).await.unwrap();
            let readers = [
                (Some(&reader), profile.id),
                (None, profile.id),
                (Some(&victim), event.id),
            ];
            // Kindless filters must apply the clause too.
            let kind_sets = [Some(vec![0, kind as i32]), None];
            for ((as_reader, expected), kinds) in readers
                .into_iter()
                .flat_map(|r| kind_sets.clone().map(|ks| (r, ks)))
            {
                let mut q = EventQuery::for_community(community);
                q.kinds = kinds;
                q.pubkey = Some(victim.public_key().to_bytes().to_vec());
                q.until = DateTime::from_timestamp((now - i as u64) as i64, 0);
                q.reader = as_reader.map(|k| k.public_key().to_bytes().to_vec());
                q.limit = Some(1);
                let rows = query_events(&pool, &q).await.unwrap();
                assert_eq!(rows.len(), 1, "kind {kind}");
                assert_eq!(rows[0].event.id, expected, "kind {kind}");
                q.limit = None;
                let visible = if expected == profile.id { 1 } else { 2 };
                assert_eq!(
                    count_events(&pool, &q).await.unwrap(),
                    visible,
                    "kind {kind}"
                );
            }
        }
        // A `k` value out of position names no author-only kind, so it stays visible.
        let decoy = EventBuilder::new(Kind::Custom(KIND_DELETION as u16), "")
            .tags([Tag::parse(["meta", "k", reminder_k.as_str()]).unwrap()])
            .custom_created_at(nostr::Timestamp::from(now + 1))
            .sign_with_keys(&victim)
            .unwrap();
        insert_event(&pool, community, &decoy, None).await.unwrap();
        let mut q = EventQuery::for_community(community);
        q.kinds = Some(vec![0, KIND_DELETION as i32]);
        q.pubkey = Some(victim.public_key().to_bytes().to_vec());
        q.reader = Some(reader.public_key().to_bytes().to_vec());
        q.limit = Some(1);
        let rows = query_events(&pool, &q).await.unwrap();
        assert_eq!(rows[0].event.id, decoy.id);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_deadline_only_tightens_and_restores_timeout() {
        let pool = setup_pool().await;
        // (operator setting, expected effective value inside the read)
        let cases = [("0", "20s"), ("5s", "5s"), ("1min", "20s")];
        for (setting, expected) in cases {
            // Autocommit connection (writer path).
            let mut conn = pool.acquire().await.expect("acquire");
            sqlx::query("SELECT set_config('statement_timeout', $1, false)")
                .bind(setting)
                .execute(&mut *conn)
                .await
                .expect("set session timeout");
            let restored: String = sqlx::query_scalar("SHOW statement_timeout")
                .fetch_one(&mut *conn)
                .await
                .expect("show timeout");
            let (inside, after) = deadline_inside_and_after(&mut conn).await;
            assert_eq!(inside, expected, "autocommit, operator {setting}");
            assert_eq!(after, restored, "autocommit restore, operator {setting}");

            // Nested in an outer read transaction (replica path -> savepoint).
            let mut tx = sqlx::Connection::begin(&mut *conn).await.expect("begin");
            let (inside, after) = deadline_inside_and_after(&mut tx).await;
            assert_eq!(inside, expected, "savepoint, operator {setting}");
            assert_eq!(after, restored, "savepoint restore, operator {setting}");
            tx.rollback().await.expect("rollback outer");

            sqlx::query("RESET statement_timeout")
                .execute(&mut *conn)
                .await
                .expect("reset");
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_deadline_restores_timeout_after_error() {
        let pool = setup_pool().await;
        let mut conn = pool.acquire().await.expect("acquire");
        sqlx::query("SET statement_timeout = '1min'")
            .execute(&mut *conn)
            .await
            .expect("set session timeout");
        // Autocommit connection (writer path).
        let mut qb = QueryBuilder::new("SELECT 1/0");
        let err = fetch_with_read_deadline(
            &mut conn,
            qb.build().persistent(true),
            ReadDeadline::PerRead,
        )
        .await;
        assert!(err.is_err(), "division by zero must fail");
        let after: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&mut *conn)
            .await
            .expect("connection usable after error");
        assert_eq!(after, "1min", "autocommit restore");

        // Nested in an outer read transaction (replica path -> savepoint):
        // the failed savepoint must roll back and leave the outer tx usable.
        let mut tx = sqlx::Connection::begin(&mut *conn).await.expect("begin");
        let mut qb = QueryBuilder::new("SELECT 1/0");
        let err =
            fetch_with_read_deadline(&mut tx, qb.build().persistent(true), ReadDeadline::PerRead)
                .await;
        assert!(err.is_err(), "division by zero must fail");
        let after: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&mut *tx)
            .await
            .expect("outer transaction usable after savepoint error");
        assert_eq!(after, "1min", "savepoint restore");
        tx.rollback().await.expect("rollback outer");
        sqlx::query("RESET statement_timeout")
            .execute(&mut *conn)
            .await
            .expect("reset");
    }

    /// Inside a replica read session's transaction, `ReadDeadline::Session`
    /// skips the tighten (the reader pool installs the deadline at connect)
    /// but still reads under a savepoint, so the read's locks end with it and
    /// a later DDL on the replica is not blocked by an idle session.
    /// `PerRead` in the same transaction still tightens.
    /// Mutation: tighten for `Session`, or drop its savepoint → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn session_deadline_reads_skip_the_tighten_and_release_locks() {
        let pool = setup_pool().await;
        let mut tx = pool.begin().await.expect("begin session");
        sqlx::query("SET LOCAL statement_timeout = '1min'")
            .execute(&mut *tx)
            .await
            .expect("set session timeout");
        let mut qb = QueryBuilder::new(
            "SELECT current_setting('statement_timeout'), (SELECT count(*) FROM events)",
        );
        let rows =
            fetch_with_read_deadline(&mut tx, qb.build().persistent(true), ReadDeadline::Session)
                .await
                .expect("session read");
        let inside: String = rows[0].get(0);
        assert_eq!(inside, "1min", "Session must not tighten");
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks \
             WHERE pid = pg_backend_pid() AND relation = 'events'::regclass",
        )
        .fetch_one(&mut *tx)
        .await
        .expect("count locks");
        assert_eq!(held, 0, "a Session read must release its locks");

        let mut qb = QueryBuilder::new("SELECT current_setting('statement_timeout')");
        let rows =
            fetch_with_read_deadline(&mut tx, qb.build().persistent(true), ReadDeadline::PerRead)
                .await
                .expect("per-read read");
        let inside: String = rows[0].get(0);
        assert_eq!(inside, READ_STATEMENT_TIMEOUT, "PerRead tightens");
        tx.rollback().await.expect("rollback");
    }

    /// Pins the dispatch: a plain (non-`#e`) read — the agent `#p` + `#h` +
    /// `since` REQ shape that ran away on bb-public — through the production
    /// `query_events_on` is cancelled at the 20 s deadline even with the
    /// session timeout disabled, while `events` is locked. (Slow by design.)
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn plain_read_is_cancelled_at_deadline_when_timeout_disabled() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let mut locker = pool.begin().await.expect("begin locker");
        sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locker)
            .await
            .expect("lock events");

        let mut conn = pool.acquire().await.expect("acquire");
        sqlx::query("SET statement_timeout = 0")
            .execute(&mut *conn)
            .await
            .expect("disable timeout");
        let mut q = EventQuery::for_community(community);
        q.p_tag_hex = Some("ab".repeat(32));
        q.channel_id = Some(Uuid::new_v4());
        q.kinds = Some(vec![9]);
        q.since = Some(Utc::now() - chrono::Duration::days(30));
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(40),
            query_events_on(&mut conn, &q, ReadDeadline::PerRead),
        )
        .await
        .expect("deadline must fire before the 40 s guard");
        let err = result.expect_err("locked read must be cancelled");
        assert!(err.is_statement_cancelled(), "want 57014, got {err}");
        assert!(started.elapsed() >= std::time::Duration::from_secs(19));

        locker.rollback().await.expect("unlock");
        sqlx::query("RESET statement_timeout")
            .execute(&mut *conn)
            .await
            .expect("reset");
    }

    /// Pins the dispatch: a plain (non-`#e`) COUNT through the production
    /// `count_events_on` is cancelled at the 20 s deadline even with the
    /// session timeout disabled, while `events` is locked. Connection and
    /// setting are restored afterwards. (Slow by design.)
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn count_events_cancels_at_read_deadline_when_timeout_disabled() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let mut locker = pool.begin().await.expect("begin locker");
        sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locker)
            .await
            .expect("lock events");

        let mut conn = pool.acquire().await.expect("acquire");
        sqlx::query("SET statement_timeout = 0")
            .execute(&mut *conn)
            .await
            .expect("disable timeout");
        let mut q = EventQuery::for_community(community);
        q.kinds = Some(vec![9]);
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(40),
            count_events_on(&mut conn, &q, ReadDeadline::PerRead),
        )
        .await
        .expect("deadline must fire before the 40 s guard");
        let err = result.expect_err("locked COUNT must be cancelled");
        assert!(err.is_statement_cancelled(), "want 57014, got {err}");
        assert!(started.elapsed() >= std::time::Duration::from_secs(19));

        // Connection and session timeout are restored after the error.
        let after: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&mut *conn)
            .await
            .expect("connection usable after cancellation");
        assert_eq!(after, "0", "timeout must be restored to disabled");

        locker.rollback().await.expect("unlock");
        sqlx::query("RESET statement_timeout")
            .execute(&mut *conn)
            .await
            .expect("reset");
    }

    /// The time-bounded `#p` join returns exactly the mentioned events in
    /// the window, through the production mention insert, for both the page
    /// and the COUNT, including the keyset cursor (`until` + `before_id`).
    ///
    /// Every bound sits exactly on a mentioned row's second, so an
    /// off-by-one on the mention side (`>=`→`>` or `<=`→`<` in
    /// `push_time_bounds`) drops a row and fails an assertion. The cursor
    /// page includes a second mentioned event in the cursor's own second
    /// whose id sorts after the cursor id, so the `(created_at, id)` cursor
    /// on `m` must keep the same tiebreak as on `e`.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn p_tag_read_with_mention_bounds_keeps_results() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid, None).await;
        let author = Keys::generate();
        let mentioned = Keys::generate().public_key().to_hex();
        let now = nostr::Timestamp::now().as_secs();
        let at = |secs: u64| DateTime::from_timestamp(secs as i64, 0).unwrap();
        let mut events = Vec::new();
        for (i, created) in [now - 300, now - 200, now - 100, now - 100]
            .into_iter()
            .enumerate()
        {
            let event = EventBuilder::new(Kind::Custom(9), format!("mention {i}"))
                .tags([Tag::parse(["p", &mentioned]).unwrap()])
                .custom_created_at(nostr::Timestamp::from(created))
                .sign_with_keys(&author)
                .unwrap();
            insert_event(&pool, community, &event, Some(channel))
                .await
                .unwrap();
            crate::runtime::insert_mentions(
                &pool,
                crate::Scope::Channel(community, channel),
                &event,
            )
            .await
            .unwrap();
            events.push((created, event.id.as_bytes().to_vec()));
        }
        // Production order: created_at DESC, id ASC. `newest` is the
        // same-second pair at now-100; `newest[0]` becomes the cursor.
        events.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let ids: Vec<Vec<u8>> = events.into_iter().map(|(_, id)| id).collect();
        let (newest, mid, oldest) = (&ids[..2], &ids[2], &ids[3]);
        let unmentioned = EventBuilder::new(Kind::Custom(9), "no mention")
            .custom_created_at(nostr::Timestamp::from(now - 150))
            .sign_with_keys(&author)
            .unwrap();
        insert_event(&pool, community, &unmentioned, Some(channel))
            .await
            .unwrap();

        let read = |q: EventQuery| {
            let pool = pool.clone();
            async move {
                let rows = query_events(&pool, &q).await.unwrap();
                let count = count_events(&pool, &q).await.unwrap();
                let ids: Vec<Vec<u8>> = rows
                    .iter()
                    .map(|row| row.event.id.as_bytes().to_vec())
                    .collect();
                (ids, count)
            }
        };
        let mut q = EventQuery::for_community(community);
        q.p_tag_hex = Some(mentioned.to_ascii_uppercase());
        q.channel_id = Some(channel);
        q.kinds = Some(vec![9]);

        assert_eq!(read(q.clone()).await, (ids.clone(), 4), "unbounded");

        // `since` exactly on `mid`'s second keeps it (inclusive).
        q.since = Some(at(now - 200));
        assert_eq!(
            read(q.clone()).await,
            (vec![newest[0].clone(), newest[1].clone(), mid.clone()], 3),
            "since on a row's second"
        );

        // `since` == `until` on `mid`'s second keeps exactly `mid`.
        q.until = Some(at(now - 200));
        assert_eq!(
            read(q.clone()).await,
            (vec![mid.clone()], 1),
            "window collapsed onto one row's second"
        );

        // Keyset cursor at the newest second: the same-second sibling after
        // the cursor id must survive the mention-side `until` bound.
        q.since = None;
        q.until = Some(at(now - 100));
        q.before_id = Some(newest[0].clone());
        q.limit = Some(10);
        let rows = query_events(&pool, &q).await.unwrap();
        let page: Vec<Vec<u8>> = rows
            .iter()
            .map(|row| row.event.id.as_bytes().to_vec())
            .collect();
        assert_eq!(
            page,
            vec![newest[1].clone(), mid.clone(), oldest.clone()],
            "cursor page keeps the same-second sibling"
        );
    }

    /// A deep keyset page reads from the cursor, not from the channel head,
    /// on both production history paths: `query_events_on` (`until` +
    /// `before_id`) and the channel window. Paging the whole channel still
    /// returns every row once, in order, across same-second ties.
    ///
    /// Without the redundant `created_at <= until` bound beside the keyset
    /// `OR`, PostgreSQL walks the channel index from the newest row and
    /// filters every row newer than the cursor, so the deep page reads about
    /// as many rows as its depth.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn deep_keyset_pages_read_from_the_cursor() {
        const ROWS: usize = 1_000;
        const LIMIT: usize = 50;
        const DEPTH: usize = 900;
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid, None).await;
        let author = Keys::generate();
        // Two rows per second, so pages break inside same-second ties.
        let start = Utc::now().timestamp() as u64 - 3_600;
        let mut expected = Vec::with_capacity(ROWS);
        for i in 0..ROWS {
            let event = EventBuilder::new(Kind::Custom(9), format!("history {i}"))
                .custom_created_at(nostr::Timestamp::from(start + (i / 2) as u64))
                .sign_with_keys(&author)
                .expect("sign");
            crate::test_support::insert_historical_event(&pool, community, &event, channel).await;
            expected.push(event);
        }
        expected.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.as_bytes().cmp(b.id.as_bytes()))
        });
        let expected: Vec<_> = expected.into_iter().map(|e| (e.created_at, e.id)).collect();
        let all: Vec<_> = expected.iter().map(|(_, id)| *id).collect();
        sqlx::query("ANALYZE events")
            .execute(&pool)
            .await
            .expect("analyze");
        let at = |ts: nostr::Timestamp| {
            DateTime::from_timestamp(ts.as_secs() as i64, 0).expect("timestamp")
        };
        let query = |cursor: Option<&(nostr::Timestamp, nostr::EventId)>| EventQuery {
            channel_id: Some(channel),
            kinds: Some(vec![9]),
            limit: Some(LIMIT as i64),
            until: cursor.map(|(ts, _)| at(*ts)),
            before_id: cursor.map(|(_, id)| id.as_bytes().to_vec()),
            ..EventQuery::for_community(community)
        };
        let ids = |rows: Vec<StoredEvent>| rows.into_iter().map(|r| r.event.id).collect::<Vec<_>>();
        let want = &all[DEPTH..DEPTH + LIMIT];
        let cursor = expected[DEPTH - 1];
        let window_cursor = Some((at(cursor.0), cursor.1.as_bytes().to_vec()));

        // Rows the `events` partitions served to this session's scans since
        // the last call, flushed so the counters include the last statement.
        async fn rows_read(conn: &mut sqlx::PgConnection) -> i64 {
            sqlx::query("SELECT pg_stat_force_next_flush()")
                .execute(&mut *conn)
                .await
                .expect("flush statistics");
            sqlx::query("SELECT pg_stat_clear_snapshot()")
                .execute(&mut *conn)
                .await
                .expect("clear statistics snapshot");
            sqlx::query_scalar(
                "SELECT COALESCE(sum(s.seq_tup_read + COALESCE(s.idx_tup_fetch, 0)), 0)::bigint \
                 FROM pg_stat_user_tables s JOIN pg_inherits i ON i.inhrelid = s.relid \
                 WHERE i.inhparent = 'events'::regclass",
            )
            .fetch_one(&mut *conn)
            .await
            .expect("events scan statistics")
        }

        // The deep page on a fresh session, so it runs with a custom plan.
        // Sequential and bitmap scans are off so the planner takes the
        // ordered index walk a large channel's LIMIT page uses; a small
        // fixture otherwise reads the whole partition or a bitmap OR, which
        // hides the missing range start.
        let mut conn = pool.acquire().await.expect("acquire");
        sqlx::Connection::clear_cached_statements(&mut *conn)
            .await
            .expect("clear prepared statements");
        sqlx::raw_sql("SET enable_seqscan = off; SET enable_bitmapscan = off")
            .execute(&mut *conn)
            .await
            .expect("pin the ordered index walk");
        let before = rows_read(&mut conn).await;
        let page = query_events_on(&mut conn, &query(Some(&cursor)), ReadDeadline::PerRead)
            .await
            .expect("deep events page");
        let events_read = rows_read(&mut conn).await - before;
        assert_eq!(ids(page), want, "deep events page");
        let window = crate::thread::get_channel_window_on(
            &mut conn,
            community,
            channel,
            LIMIT as u32,
            window_cursor,
            Some(&[9]),
            ReadDeadline::PerRead,
        )
        .await
        .expect("deep window page");
        let window_read = rows_read(&mut conn).await - before - events_read;
        assert_eq!(
            window
                .rows
                .into_iter()
                .map(|r| r.stored_event.event.id)
                .collect::<Vec<_>>(),
            want,
            "deep window page"
        );
        for (path, read) in [("events", events_read), ("window", window_read)] {
            assert!(
                read <= (3 * LIMIT) as i64,
                "{path} page at depth {DEPTH} read {read} rows for {LIMIT}"
            );
        }
        sqlx::raw_sql("RESET enable_seqscan; RESET enable_bitmapscan")
            .execute(&mut *conn)
            .await
            .expect("reset planner settings");
        drop(conn);

        // Paging the whole channel returns every row once, in order.
        let mut paged = Vec::new();
        let mut cursor = None;
        loop {
            let rows = query_events(&pool, &query(cursor.as_ref()))
                .await
                .expect("events page");
            let Some(last) = rows.last() else { break };
            cursor = Some((last.event.created_at, last.event.id));
            paged.extend(ids(rows));
        }
        assert_eq!(paged, all, "every row once, in order");
        let mut paged = Vec::new();
        let mut cursor = None;
        loop {
            let window = crate::thread::get_channel_window(
                &pool,
                community,
                channel,
                LIMIT as u32,
                cursor,
                Some(&[9]),
            )
            .await
            .expect("window page");
            paged.extend(window.rows.into_iter().map(|r| r.stored_event.event.id));
            let Some(next) = window.next_cursor else {
                break;
            };
            cursor = Some(next);
        }
        assert_eq!(paged, all, "every row once, in order");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn event_insert_in_existing_transaction_rolls_back_with_caller() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let event = make_text_event("caller-owned transaction");

        let mut tx = crate::begin_community_event_write_transaction(
            &pool,
            crate::WriteScope::Community(community),
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("begin event insert transaction");
        let (_, was_inserted) = insert_event_in_transaction(&mut tx, &event, None)
            .await
            .expect("insert event in caller transaction");
        assert!(was_inserted);
        tx.rollback().await.expect("roll back event insert");

        let persisted: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND id = $2")
                .bind(community_uuid)
                .bind(event.id.as_bytes().as_slice())
                .fetch_one(&pool)
                .await
                .expect("count rolled-back event");
        assert_eq!(persisted, 0);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn event_insert_ttl_refresh_handles_permanent_ephemeral_duplicate_and_activation_race() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);

        let permanent = make_test_channel(&pool, community_uuid, None).await;
        let permanent_event = make_text_event("permanent channel event");
        assert!(
            insert_event(&pool, community, &permanent_event, Some(permanent))
                .await
                .expect("insert permanent event")
                .1
        );
        let permanent_deadline: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT ttl_deadline FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(community_uuid)
        .bind(permanent)
        .fetch_one(&pool)
        .await
        .expect("read permanent deadline");
        assert_eq!(permanent_deadline, None);

        let ephemeral = make_test_channel(&pool, community_uuid, Some(60)).await;
        let initial_deadline: DateTime<Utc> = sqlx::query_scalar(
            "SELECT ttl_deadline FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(community_uuid)
        .bind(ephemeral)
        .fetch_one(&pool)
        .await
        .expect("read initial ephemeral deadline");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let ephemeral_event = make_text_event("ephemeral channel event");
        assert!(
            insert_event(&pool, community, &ephemeral_event, Some(ephemeral))
                .await
                .expect("insert ephemeral event")
                .1
        );
        let bumped_deadline: DateTime<Utc> = sqlx::query_scalar(
            "SELECT ttl_deadline FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(community_uuid)
        .bind(ephemeral)
        .fetch_one(&pool)
        .await
        .expect("read bumped ephemeral deadline");
        assert!(bumped_deadline > initial_deadline);
        assert!(
            !insert_event(&pool, community, &ephemeral_event, Some(ephemeral))
                .await
                .expect("insert duplicate event")
                .1
        );
        let duplicate_deadline: DateTime<Utc> = sqlx::query_scalar(
            "SELECT ttl_deadline FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(community_uuid)
        .bind(ephemeral)
        .fetch_one(&pool)
        .await
        .expect("read deadline after duplicate");
        assert_eq!(duplicate_deadline, bumped_deadline);

        // Reproduce the blocked stale-prefetch ordering: ingest has already
        // observed a permanent channel, then TTL activation locks/updates the
        // row before the event INSERT reaches its pre-commit TTL refresh. The
        // refresh must wait, then use the later event once activation commits.
        let racing = make_test_channel(&pool, community_uuid, None).await;
        let stale_ttl: Option<i32> = sqlx::query_scalar(
            "SELECT ttl_seconds FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(community_uuid)
        .bind(racing)
        .fetch_one(&pool)
        .await
        .expect("prefetch permanent channel");
        assert_eq!(stale_ttl, None);

        let mut activation = pool.begin().await.expect("begin TTL activation");
        // Model the repaired update_channel protocol (migration 0024): the
        // TTL transition holds the per-channel advisory key EXCLUSIVE, which
        // is what the event TTL refresh's shared acquisition waits on.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("buzz_channel_ttl:{community_uuid}:{racing}"))
            .execute(&mut *activation)
            .await
            .expect("acquire exclusive channel TTL key");
        let activation_deadline: DateTime<Utc> = sqlx::query_scalar(
            "UPDATE channels \
             SET ttl_seconds = 60, ttl_deadline = clock_timestamp() + interval '60 seconds' \
             WHERE community_id = $1 AND id = $2 RETURNING ttl_deadline",
        )
        .bind(community_uuid)
        .bind(racing)
        .fetch_one(&mut *activation)
        .await
        .expect("activate TTL while holding channel row lock");

        let race_pool = pool.clone();
        let racing_event = make_text_event("event after stale permanent prefetch");
        let insert = tokio::spawn(async move {
            insert_event(&race_pool, community, &racing_event, Some(racing)).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !insert.is_finished(),
            "event TTL refresh must wait on TTL activation"
        );
        activation.commit().await.expect("commit TTL activation");
        assert!(
            insert
                .await
                .expect("join racing insert")
                .expect("racing insert")
                .1
        );

        let final_deadline: DateTime<Utc> = sqlx::query_scalar(
            "SELECT ttl_deadline FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(community_uuid)
        .bind(racing)
        .fetch_one(&pool)
        .await
        .expect("read deadline after racing event");
        assert!(
            final_deadline > activation_deadline + chrono::Duration::milliseconds(50),
            "later event must extend TTL beyond activation deadline: activation={activation_deadline}, final={final_deadline}"
        );
    }

    /// T1a repair regression test (migration 0024, now app-side): commits of
    /// permanent-channel events must not lock the channel row. The 0022
    /// trigger took `FOR UPDATE` on the channel tuple before testing
    /// `ttl_seconds`, so concurrent commits into one hot permanent channel
    /// queued at commit time, which no single-connection test can see. The
    /// refresh now runs in [`CommunityTx::commit`] as the last statement before
    /// COMMIT.
    ///
    /// This inserts N events through the production admitted-transaction
    /// path and holds every transaction at a barrier past its INSERT. It then
    /// proves three things:
    /// - (a) while all N are uncommitted, no transaction holds a row-level
    ///   lock on the channel tuple;
    /// - (b) while an external transaction holds `FOR SHARE` on the channel
    ///   row, all N commits, and therefore their TTL refreshes, finish
    ///   without blocking and without a counted refresh failure;
    /// - (c) the permanent channel's deadline stays NULL.
    ///
    /// Mutation oracle: if the refresh takes `FOR UPDATE` on the channel row,
    /// the commits queue behind the `FOR SHARE` holder. The join times out,
    /// or a `lock_timeout` is counted as a refresh failure.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn permanent_channel_event_commits_do_not_lock_the_channel_row() {
        const N: usize = 8;
        // setup_pool's default cap (10) covers N held transactions, the
        // FOR SHARE holder, and the pg_locks inspector connection.
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid, None).await;

        // Open N admitted transactions, run the production event insert in
        // each (the TTL refresh runs in `commit`), and park them at a barrier.
        let mut txs = Vec::new();
        for i in 0..N {
            let mut tx = crate::begin_community_event_write_transaction(
                &pool,
                crate::WriteScope::Community(community),
                crate::observability::WriterOperation::EventWrite,
            )
            .await
            .expect("begin admitted insert txn");
            let event = make_text_event(&format!("hot channel event {i}"));
            let (_, inserted) = insert_event_in_transaction(&mut tx, &event, Some(channel))
                .await
                .expect("insert event inside held txn");
            assert!(inserted, "held txn {i} must insert its event");
            txs.push(tx);
        }

        // With all N transactions holding completed INSERTs, none may hold a
        // row-level lock on the channels tuple.
        let tuple_locks: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l \
             JOIN pg_class c ON c.oid = l.relation \
             WHERE c.relname = 'channels' AND l.locktype = 'tuple'",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect pg_locks");
        assert_eq!(tuple_locks, 0, "no channel tuple locks while txns are held");

        // An external FOR SHARE holder conflicts with any FOR UPDATE / UPDATE
        // row lock on the channel, so a refresh that locks the permanent row
        // cannot complete while it is held.
        let mut holder = pool.begin().await.expect("begin FOR SHARE holder");
        sqlx::query("SELECT 1 FROM channels WHERE community_id = $1 AND id = $2 FOR SHARE")
            .bind(community_uuid)
            .bind(channel)
            .execute(&mut *holder)
            .await
            .expect("holder takes FOR SHARE on the channel row");

        // Release all commits concurrently while the holder is open. Join with
        // a timeout so a regression fails fast instead of hanging the suite.
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        {
            let _guard = metrics::set_default_local_recorder(&recorder);
            let commits = futures_util::future::join_all(txs.into_iter().map(CommunityTx::commit));
            for result in tokio::time::timeout(std::time::Duration::from_secs(10), commits)
                .await
                .expect("permanent-channel commits must not wait on the channel row")
            {
                result.expect("commit succeeds");
            }
        }
        holder.rollback().await.expect("release FOR SHARE holder");

        let refresh_failures: Vec<_> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == "buzz_db_channel_ttl_refresh_failures_total")
            .collect();
        assert!(
            refresh_failures.is_empty(),
            "permanent-channel refreshes must not fail: {refresh_failures:?}"
        );

        let deadline: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT ttl_deadline FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(community_uuid)
        .bind(channel)
        .fetch_one(&pool)
        .await
        .expect("read deadline after commits");
        assert_eq!(deadline, None, "permanent channel must remain untouched");
        let stored: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE community_id = $1 AND channel_id = $2",
        )
        .bind(community_uuid)
        .bind(channel)
        .fetch_one(&pool)
        .await
        .expect("count stored events");
        assert_eq!(stored as usize, N);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn get_event_by_id_is_scoped_when_event_id_collides_across_communities() {
        let pool = setup_pool().await;
        let community_a = CommunityId::from_uuid(make_test_community(&pool).await);
        let community_b = CommunityId::from_uuid(make_test_community(&pool).await);
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Custom(9), "same signed event")
            .sign_with_keys(&keys)
            .expect("sign event");

        insert_event(&pool, community_a, &event, None)
            .await
            .expect("insert in community A");
        insert_event(&pool, community_b, &event, None)
            .await
            .expect("insert same event in community B");

        sqlx::query("UPDATE events SET content = $1 WHERE community_id = $2 AND id = $3")
            .bind("community-a-copy")
            .bind(community_a.as_uuid())
            .bind(event.id.as_bytes())
            .execute(&pool)
            .await
            .expect("mark community A row");
        sqlx::query("UPDATE events SET content = $1 WHERE community_id = $2 AND id = $3")
            .bind("community-b-copy")
            .bind(community_b.as_uuid())
            .bind(event.id.as_bytes())
            .execute(&pool)
            .await
            .expect("mark community B row");

        let a = get_event_by_id(&pool, community_a, event.id.as_bytes())
            .await
            .expect("lookup community A")
            .expect("community A row exists");
        let b = get_event_by_id(&pool, community_b, event.id.as_bytes())
            .await
            .expect("lookup community B")
            .expect("community B row exists");

        assert_eq!(a.event.content, "community-a-copy");
        assert_eq!(b.event.content, "community-b-copy");
    }

    fn make_event_with_kind_and_tags(kind: u16, tags: Vec<Tag>) -> nostr::Event {
        let keys = Keys::generate();
        EventBuilder::new(Kind::Custom(kind), "test")
            .tags(tags)
            .sign_with_keys(&keys)
            .expect("sign")
    }

    fn make_event_at(kind: u16, content: &str, created_at: u64) -> nostr::Event {
        EventBuilder::new(Kind::Custom(kind), content)
            .custom_created_at(nostr::Timestamp::from(created_at))
            .sign_with_keys(&Keys::generate())
            .expect("sign timestamped event")
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn explicit_multi_channel_scope_is_applied_before_historical_page_limit() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel_a = make_test_channel(&pool, community_uuid, None).await;
        let channel_b = make_test_channel(&pool, community_uuid, None).await;
        let unrelated_c = make_test_channel(&pool, community_uuid, None).await;
        let base = 1_800_000_000;

        let older_a = make_event_at(39_000, "older requested A", base + 1);
        insert_event(&pool, community, &older_a, Some(channel_a))
            .await
            .expect("insert requested A candidate");
        let requested_b = make_event_at(39_000, "requested B", base + 2);
        insert_event(&pool, community, &requested_b, Some(channel_b))
            .await
            .expect("insert requested B candidate");
        let newer_c = make_event_at(39_000, "newer unrelated C", base + 3);
        insert_event(&pool, community, &newer_c, Some(unrelated_c))
            .await
            .expect("insert unrelated C candidate");
        let global = make_event_at(39_000, "global candidate", base + 4);
        insert_event(&pool, community, &global, None)
            .await
            .expect("insert global candidate");

        let events = query_events(
            &pool,
            &EventQuery {
                kinds: Some(vec![39_000]),
                channel_ids: Some(vec![channel_a, channel_b]),
                channel_ids_include_global: false,
                limit: Some(1),
                ..EventQuery::for_community(community)
            },
        )
        .await
        .expect("query explicit multi-channel page");

        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].event.id, requested_b.id,
            "newer unrelated channel C must not consume the requested A/B limit"
        );

        let partial_authorization_count = count_events(
            &pool,
            &EventQuery {
                kinds: Some(vec![39_000]),
                channel_ids: Some(vec![channel_a]),
                channel_ids_include_global: false,
                ..EventQuery::for_community(community)
            },
        )
        .await
        .expect("count one authorized channel from a multi-channel request");
        assert_eq!(
            partial_authorization_count, 1,
            "partial authorization must exclude requested B, unrelated C, and global rows"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn access_scope_is_applied_before_historical_page_limit() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let accessible = make_test_channel(&pool, community_uuid, None).await;
        let inaccessible = make_test_channel(&pool, community_uuid, None).await;
        let base = 1_800_000_000;

        // This is the bridge underfetch shape: newer inaccessible candidates
        // outnumber the requested page, while the visible match is older.
        for offset in 10..13 {
            let event = make_event_at(39_000, "newer inaccessible", base + offset);
            insert_event(&pool, community, &event, Some(inaccessible))
                .await
                .expect("insert inaccessible candidate");
        }
        let global = make_event_at(39_000, "newer global", base + 2);
        insert_event(&pool, community, &global, None)
            .await
            .expect("insert global candidate");
        let older_accessible = make_event_at(39_000, "older accessible", base + 1);
        insert_event(&pool, community, &older_accessible, Some(accessible))
            .await
            .expect("insert accessible candidate");

        let events = query_events(
            &pool,
            &EventQuery {
                kinds: Some(vec![39_000]),
                channel_ids: Some(vec![accessible]),
                limit: Some(2),
                ..EventQuery::for_community(community)
            },
        )
        .await
        .expect("query access-scoped page");

        assert_eq!(events.len(), 2, "visible page must be filled before EOF");
        assert_eq!(events[0].event.id, global.id, "global rows remain visible");
        assert_eq!(
            events[1].event.id, older_accessible.id,
            "older accessible row must not be hidden behind newer inaccessible rows"
        );
    }

    fn make_text_event(content: &str) -> nostr::Event {
        let keys = Keys::generate();
        EventBuilder::new(Kind::Custom(9), content)
            .sign_with_keys(&keys)
            .expect("sign text event")
    }

    #[test]
    fn extract_d_tag_from_nip33_event() {
        let event = make_event_with_kind_and_tags(
            30023,
            vec![Tag::parse(["d", "my-article-slug"]).unwrap()],
        );
        assert_eq!(extract_d_tag(&event), Some("my-article-slug".to_string()));
    }

    #[test]
    fn extract_d_tag_first_d_wins() {
        let event = make_event_with_kind_and_tags(
            30023,
            vec![
                Tag::parse(["d", "first"]).unwrap(),
                Tag::parse(["d", "second"]).unwrap(),
            ],
        );
        assert_eq!(extract_d_tag(&event), Some("first".to_string()));
    }

    #[test]
    fn extract_d_tag_missing_becomes_empty_string() {
        // NIP-33: "if there is no d tag, the d tag is considered to be ''"
        let event =
            make_event_with_kind_and_tags(30023, vec![Tag::parse(["p", "abc123"]).unwrap()]);
        assert_eq!(extract_d_tag(&event), Some(String::new()));
    }

    #[test]
    fn extract_d_tag_empty_value_preserved() {
        let event = make_event_with_kind_and_tags(30023, vec![Tag::parse(["d", ""]).unwrap()]);
        assert_eq!(extract_d_tag(&event), Some(String::new()));
    }

    #[test]
    fn extract_d_tag_non_nip33_returns_none() {
        // kind:1 (text note) — not parameterized replaceable
        let event =
            make_event_with_kind_and_tags(1, vec![Tag::parse(["d", "should-be-ignored"]).unwrap()]);
        assert_eq!(extract_d_tag(&event), None);
    }

    #[test]
    fn extract_d_tag_nip29_group_metadata() {
        // kind:39000 is in the 30000–39999 range — d_tag should be extracted
        let event =
            make_event_with_kind_and_tags(39000, vec![Tag::parse(["d", "group-id"]).unwrap()]);
        assert_eq!(extract_d_tag(&event), Some("group-id".to_string()));
    }

    #[test]
    fn extract_d_tag_boundary_kinds() {
        // kind:29999 — just below range
        let below = make_event_with_kind_and_tags(29999, vec![Tag::parse(["d", "val"]).unwrap()]);
        assert_eq!(extract_d_tag(&below), None);

        // kind:30000 — lower bound
        let lower = make_event_with_kind_and_tags(30000, vec![Tag::parse(["d", "val"]).unwrap()]);
        assert_eq!(extract_d_tag(&lower), Some("val".to_string()));

        // kind:39999 — upper bound
        let upper = make_event_with_kind_and_tags(39999, vec![Tag::parse(["d", "val"]).unwrap()]);
        assert_eq!(extract_d_tag(&upper), Some("val".to_string()));

        // kind:40000 — just above range
        let above = make_event_with_kind_and_tags(40000, vec![Tag::parse(["d", "val"]).unwrap()]);
        assert_eq!(extract_d_tag(&above), None);
    }

    #[test]
    fn extract_d_tag_single_element_d_tag_ignored() {
        // A d tag with only one element (no value) should not match — parts.len() < 2
        let event = make_event_with_kind_and_tags(30023, vec![Tag::parse(["d"]).unwrap()]);
        // No d tag with a value → empty string per NIP-33
        assert_eq!(extract_d_tag(&event), Some(String::new()));
    }

    #[test]
    fn extract_d_tag_preserves_full_value() {
        // extract_d_tag returns the full value — length enforcement is at the ingest layer.
        let long_val = "x".repeat(2048);
        let event =
            make_event_with_kind_and_tags(30023, vec![Tag::parse(["d", &long_val]).unwrap()]);
        let result = extract_d_tag(&event).unwrap();
        assert_eq!(result.len(), 2048);
        assert_eq!(result, long_val);
    }

    #[test]
    fn extract_not_before_from_reminder() {
        let event = make_event_with_kind_and_tags(
            KIND_EVENT_REMINDER as u16,
            vec![Tag::parse(["not_before", "1717000000"]).unwrap()],
        );
        assert_eq!(extract_not_before(&event), Some(1_717_000_000));
    }

    #[test]
    fn extract_not_before_absent_returns_none() {
        // A bookmark/terminal reminder carries no `not_before` tag.
        let event = make_event_with_kind_and_tags(
            KIND_EVENT_REMINDER as u16,
            vec![Tag::parse(["d", "abc"]).unwrap()],
        );
        assert_eq!(extract_not_before(&event), None);
    }

    #[test]
    fn extract_not_before_non_reminder_returns_none() {
        // Only kind:30300 materializes `not_before`; other kinds stay NULL.
        let event = make_event_with_kind_and_tags(
            30023,
            vec![Tag::parse(["not_before", "1717000000"]).unwrap()],
        );
        assert_eq!(extract_not_before(&event), None);
    }

    #[test]
    fn extract_not_before_non_numeric_returns_none() {
        // Malformed values are rejected by ingest; materialization just skips them.
        let event = make_event_with_kind_and_tags(
            KIND_EVENT_REMINDER as u16,
            vec![Tag::parse(["not_before", "not-a-number"]).unwrap()],
        );
        assert_eq!(extract_not_before(&event), None);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn coordinate_delete_spares_head_newer_than_the_deletion() {
        use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

        let db = Db::from_pool(setup_pool().await);
        let community = CommunityId::from_uuid(make_test_community(&db.pool).await);
        let keys = Keys::generate();
        let kind = buzz_core::kind::KIND_PROJECT as i32;
        let d_tag = "stale-tombstone-project";
        let pubkey = keys.public_key().to_bytes().to_vec();
        let base = Timestamp::now().as_secs();

        let version = |content: &str, offset: u64| {
            EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_PROJECT as u16), content)
                .tags(vec![Tag::parse(["d", d_tag]).expect("d tag")])
                .custom_created_at(Timestamp::from(base + offset))
                .sign_with_keys(&keys)
                .expect("sign project version")
        };

        for (content, offset) in [("v1", 0), ("v2", 100)] {
            assert!(
                db.replace_parameterized_event(
                    Scope::Home(community),
                    &version(content, offset),
                    d_tag
                )
                .await
                .expect("store project version")
                .1
            );
        }

        // Tombstone timestamped between V1 and V2: it authorizes deleting V1,
        // never the newer head that replaced it.
        let stale_deleted = db
            .soft_delete_by_coordinate(
                Scope::Community(community),
                kind,
                &pubkey,
                d_tag,
                (base + 50) as i64,
            )
            .await
            .expect("stale coordinate delete");
        assert!(
            !stale_deleted,
            "a tombstone older than the live head must delete nothing"
        );

        let live_content: Option<String> = sqlx::query_scalar(
            "SELECT content FROM events \
             WHERE community_id=$1 AND kind=$2 AND pubkey=$3 AND d_tag=$4 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(kind)
        .bind(&pubkey)
        .bind(d_tag)
        .fetch_optional(&db.pool)
        .await
        .expect("read live head");
        assert_eq!(
            live_content.as_deref(),
            Some("v2"),
            "the newer head must survive a stale tombstone"
        );

        // A tombstone at or after the head's own timestamp still deletes it.
        let current_deleted = db
            .soft_delete_by_coordinate(
                Scope::Community(community),
                kind,
                &pubkey,
                d_tag,
                (base + 100) as i64,
            )
            .await
            .expect("current coordinate delete");
        assert!(
            current_deleted,
            "a tombstone at the head's timestamp must delete it (NIP-09 is at-or-before)"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn huddle_started_links_batches_valid_creator_links_and_ignores_malformed_content() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let parent = make_test_channel(&pool, community_uuid, None).await;
        let session = make_test_channel(&pool, community_uuid, Some(60)).await;
        let creator = vec![7_u8; 32];

        for (index, content) in [
            "not-json".to_owned(),
            serde_json::json!({ "ephemeral_channel_id": session }).to_string(),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query(
                "INSERT INTO events \
                 (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id) \
                 VALUES ($1, $2, $3, NOW() + make_interval(secs => $4), $5, '[]', $6, $7, $8)",
            )
            .bind(community_uuid)
            .bind(vec![(index + 1) as u8; 32])
            .bind(&creator)
            .bind(index as f64)
            .bind(KIND_HUDDLE_STARTED as i32)
            .bind(content)
            .bind(vec![0_u8; 64])
            .bind(parent)
            .execute(&pool)
            .await
            .expect("insert huddle-start candidate");
        }

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let db = Db::from_pool(pool);
        let links = {
            let _guard = metrics::set_default_local_recorder(&recorder);
            db.huddle_started_links(Scope::Channels(community, vec![parent]), &[session])
                .await
        }
        .expect("batch huddle links");
        assert_eq!(links, vec![(session, parent, creator)]);

        let counters = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(key, _, _, value)| {
                let labels = key
                    .key()
                    .labels()
                    .map(|label| (label.key().to_owned(), label.value().to_owned()))
                    .collect::<std::collections::BTreeMap<_, _>>();
                if labels.get("pool_role").map(String::as_str) != Some("writer")
                    || labels.get("operation").map(String::as_str) != Some("subscription_history")
                {
                    return None;
                }
                let metrics_util::debugging::DebugValue::Counter(value) = value else {
                    return None;
                };
                Some((
                    (key.key().name().to_owned(), labels.get("outcome").cloned()),
                    value,
                ))
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            counters,
            [
                (
                    ("buzz_db_pool_acquire_started_total".to_owned(), None),
                    1,
                ),
                (
                    (
                        "buzz_db_pool_acquire_attempts_total".to_owned(),
                        Some("success".to_owned()),
                    ),
                    1,
                ),
            ]
            .into_iter()
            .collect(),
            "the production huddle lookup must emit one writer/subscription_history start and success terminal"
        );
    }

    // I4 deletion-race witness:
    // `huddle_started_link_exists_in_transaction` acquires FOR SHARE on the
    // matching row. A concurrent `soft_delete_event` (UPDATE events SET
    // deleted_at = NOW() WHERE ...) must BLOCK until the join transaction
    // commits or rolls back — it cannot race past the re-read and commit
    // deletion before the join completes.
    //
    // Test protocol:
    //   1. Insert a huddle_started event row.
    //   2. Open a transaction and call `huddle_started_link_exists_in_transaction`
    //      (acquires FOR SHARE).
    //   3. Concurrently try `soft_delete_event` from a second connection —
    //      the UPDATE blocks because FOR SHARE conflicts with UPDATE.
    //   4. Commit the first transaction.
    //   5. The concurrent delete now completes — confirm it succeeds.
    //
    // Mutation evidence:
    //   Remove `FOR SHARE` from the SELECT in `huddle_started_link_exists_in_transaction` →
    //   the concurrent delete completes before the join tx commits →
    //   `link_gone_before_commit` becomes true before the tx commits →
    //   assertion panics ("FOR SHARE must make delete block").
    #[tokio::test]
    #[ignore = "requires Postgres — link deletion contends with join transaction via FOR SHARE"]
    async fn i4_huddle_link_deletion_blocked_by_join_transaction_for_share() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use tokio::sync::Notify;

        let pool = setup_pool().await;
        let community = make_test_community(&pool).await;
        let community_id = buzz_core::CommunityId::from_uuid(community);
        let parent = make_test_channel(&pool, community, None).await;
        let session = make_test_channel(&pool, community, None).await;
        let creator = vec![0xAAu8; 32];
        let event_id = vec![0xBBu8; 32];

        // Insert the huddle_started event row.
        let content = serde_json::json!({"ephemeral_channel_id": session.to_string()}).to_string();
        sqlx::query(
            "INSERT INTO events \
             (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id) \
             VALUES ($1, $2, $3, NOW(), $4, '[]', $5, $6, $7)",
        )
        .bind(community)
        .bind(&event_id)
        .bind(&creator)
        .bind(KIND_HUDDLE_STARTED as i32)
        .bind(&content)
        .bind(vec![0u8; 64])
        .bind(parent)
        .execute(&pool)
        .await
        .expect("insert huddle_started event");

        // Signal: join transaction has acquired FOR SHARE, delete may attempt.
        let delete_may_start = Arc::new(Notify::new());
        // Signal: delete completed (or timed out).
        let delete_completed = Arc::new(AtomicBool::new(false));
        let link_gone_before_commit = Arc::new(AtomicBool::new(false));

        let delete_may_start2 = delete_may_start.clone();
        let delete_completed2 = delete_completed.clone();
        let link_gone2 = link_gone_before_commit.clone();
        let pool2 = pool.clone();
        let event_id2 = event_id.clone();
        let community2 = community_id;

        // Spawn the deleter: waits for the join tx to hold FOR SHARE, then tries
        // to delete. It should block until the join tx commits.
        let delete_handle = tokio::spawn(async move {
            delete_may_start2.notified().await;
            // Record whether the link row is still live at delete time.
            // Under FOR SHARE this call will block until the join tx commits.
            let result =
                soft_delete_event_and_update_thread(&pool2, community2, &event_id2, None, None)
                    .await
                    .expect("soft_delete_event_and_update_thread should not error");
            // Mark whether the link was deleted (not already gone).
            link_gone2.store(result, Ordering::Relaxed);
            delete_completed2.store(true, Ordering::Relaxed);
        });

        // Open the join transaction and acquire FOR SHARE.
        let mut tx = crate::begin_community_event_write_transaction(
            &pool,
            crate::WriteScope::Community(community_id),
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("begin join tx");
        let exists = huddle_started_link_exists_in_transaction(&mut tx, parent, session, &creator)
            .await
            .expect("huddle_started_link_exists_in_transaction");
        assert!(exists, "I4: link must exist before commit");

        // Signal the deleter to attempt its UPDATE now.
        delete_may_start.notify_one();

        // Give the deleter a brief window to attempt the DELETE. Under correct
        // FOR SHARE locking, it blocks here and `delete_completed` stays false.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        assert!(
            !delete_completed.load(Ordering::Relaxed),
            "I4: FOR SHARE must make soft_delete_event block — \
             delete completed before the join transaction committed, \
             which proves deletion can race past the re-read. \
             Remove FOR SHARE from the SELECT in \
             huddle_started_link_exists_in_transaction to reproduce."
        );

        // Commit the join transaction — delete should unblock.
        tx.commit().await.expect("commit join tx");

        tokio::time::timeout(std::time::Duration::from_secs(5), delete_handle)
            .await
            .expect("I4: delete must complete within 5s after join tx commit")
            .expect("delete_handle must not panic");

        // After the join tx commits, the delete should have succeeded.
        assert!(
            link_gone_before_commit.load(Ordering::Relaxed),
            "I4: soft_delete_event must succeed once the join tx releases FOR SHARE"
        );
        assert!(
            delete_completed.load(Ordering::Relaxed),
            "I4: delete must complete after join tx commit"
        );
    }

    #[test]
    fn huddle_started_content_requires_matching_ephemeral_field() {
        let channel_id = Uuid::new_v4();
        let matching = serde_json::json!({
            "ephemeral_channel_id": channel_id.to_string(),
        })
        .to_string();
        assert!(huddle_started_content_links(&matching, channel_id));

        let wrong_field = serde_json::json!({
            "other": channel_id.to_string(),
        })
        .to_string();
        assert!(!huddle_started_content_links(&wrong_field, channel_id));
        assert!(!huddle_started_content_links("not-json", channel_id));
    }

    // ─── canvas CAS tests ─────────────────────────────────────────────────────

    fn make_canvas_event_at(base: u64, content: &str, created_at: u64) -> nostr::Event {
        // Each test owns its fresh base; logical seconds and ties stay explicit.
        make_event_at(
            buzz_core::kind::KIND_CANVAS as u16,
            content,
            base + created_at,
        )
    }

    /// Build two canvas events sharing `created_at`, returned `(lower, higher)`
    /// by event id. Regenerates until the ids differ (always, since keys differ)
    /// so tests can assert deterministic head ordering on the id tiebreak.
    fn same_second_ordered_pair(base: u64, created_at: u64) -> (nostr::Event, nostr::Event) {
        let a = make_canvas_event_at(base, "# A", created_at);
        let b = make_canvas_event_at(base, "# B", created_at);
        if a.id.as_bytes() <= b.id.as_bytes() {
            (a, b)
        } else {
            (b, a)
        }
    }

    #[test]
    fn canvas_fixture_base_is_owned_by_each_test() {
        let first_base = 1_700_000_000;
        let second_base = first_base + crate::replica_fence::CREATED_AT_FLOOR_SECS as u64 * 2;
        let first = make_canvas_event_at(first_base, "first test", 1000);
        let second = make_canvas_event_at(second_base, "later test", 1000);
        assert_eq!(first.created_at.as_secs(), first_base + 1000);
        assert_eq!(second.created_at.as_secs(), second_base + 1000);
        let (lower, higher) = same_second_ordered_pair(second_base, 1000);
        assert_eq!(lower.created_at, higher.created_at);
        assert_eq!(lower.created_at.as_secs(), second_base + 1000);
        assert!(lower.id.as_bytes() < higher.id.as_bytes());
    }

    #[tokio::test]
    async fn canvas_head_checked_rejects_non_canvas_kinds_before_opening_a_transaction() {
        // A lazy pool that is never connected: the kind check must reject
        // before any writer acquisition, so no database is needed.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .expect("lazy pool");
        let event = make_event_at(9, "not a canvas", 1000);

        let error = insert_canvas_head_checked(
            &pool,
            CommunityId::from_uuid(Uuid::new_v4()),
            &event,
            Uuid::new_v4(),
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect_err("non-canvas kinds must be rejected");
        assert!(
            matches!(&error, DbError::InvalidData(message) if message.contains("requires kind")),
            "expected a kind rejection, got: {error:#}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_expect_no_head_creates_first_canvas() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;
        let event = make_canvas_event_at(canvas_base, "# First", 1000);

        let (_, status) = insert_canvas_head_checked(
            &pool,
            community,
            &event,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("first canvas");
        assert_eq!(status, ChannelHeadWriteStatus::Inserted);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_expect_no_head_rejects_when_head_exists() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;
        let first = make_canvas_event_at(canvas_base, "# First", 1000);
        insert_canvas_head_checked(
            &pool,
            community,
            &first,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("first canvas");

        let second = make_canvas_event_at(canvas_base, "# Racing create", 1001);
        let (_, status) = insert_canvas_head_checked(
            &pool,
            community,
            &second,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("second create attempt");
        assert_eq!(status, ChannelHeadWriteStatus::RevisionMismatch);

        // The losing create must not have been persisted.
        let persisted: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND id = $2")
                .bind(community.as_uuid())
                .bind(second.id.as_bytes().as_slice())
                .fetch_one(&pool)
                .await
                .expect("count losing create");
        assert_eq!(persisted, 0);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_expected_head_matches_and_advances() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;
        let first = make_canvas_event_at(canvas_base, "# First", 1000);
        insert_canvas_head_checked(
            &pool,
            community,
            &first,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("first canvas");

        let second = make_canvas_event_at(canvas_base, "# Second", 1001);
        let head = first.id.as_bytes();
        let (_, status) = insert_canvas_head_checked(
            &pool,
            community,
            &second,
            channel,
            ChannelHeadPrecondition::ExpectedHead(head.as_slice()),
        )
        .await
        .expect("edit against head");
        assert_eq!(status, ChannelHeadWriteStatus::Inserted);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_expected_head_mismatch_rejects() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;
        let first = make_canvas_event_at(canvas_base, "# First", 1000);
        insert_canvas_head_checked(
            &pool,
            community,
            &first,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("first canvas");

        let stale = make_canvas_event_at(canvas_base, "# Stale edit", 1002);
        let wrong_head = [0u8; 32];
        let (_, status) = insert_canvas_head_checked(
            &pool,
            community,
            &stale,
            channel,
            ChannelHeadPrecondition::ExpectedHead(&wrong_head),
        )
        .await
        .expect("stale edit attempt");
        assert_eq!(status, ChannelHeadWriteStatus::RevisionMismatch);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_expected_head_missing_rejects() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;
        let event = make_canvas_event_at(canvas_base, "# Edit with no head", 1000);
        let some_head = [1u8; 32];

        let (_, status) = insert_canvas_head_checked(
            &pool,
            community,
            &event,
            channel,
            ChannelHeadPrecondition::ExpectedHead(&some_head),
        )
        .await
        .expect("edit with no head");
        assert_eq!(status, ChannelHeadWriteStatus::RevisionMissing);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_replay_of_head_is_duplicate() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;
        let event = make_canvas_event_at(canvas_base, "# First", 1000);
        insert_canvas_head_checked(
            &pool,
            community,
            &event,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("first canvas");

        // Replaying the exact head under ExpectedHead(head) is idempotent.
        let head = event.id.as_bytes();
        let (_, status) = insert_canvas_head_checked(
            &pool,
            community,
            &event,
            channel,
            ChannelHeadPrecondition::ExpectedHead(head.as_slice()),
        )
        .await
        .expect("replay head");
        assert_eq!(status, ChannelHeadWriteStatus::Duplicate);
    }

    /// Idempotent-replay exception: replaying the byte-identical head succeeds
    /// as a no-op even when the supplied precondition would otherwise conflict.
    /// Precondition is not evaluated for a duplicate, so safe transport retry
    /// never becomes a false conflict.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_replay_skips_stale_precondition() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;
        let event = make_canvas_event_at(canvas_base, "# First", 1000);
        insert_canvas_head_checked(
            &pool,
            community,
            &event,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("first canvas");

        // Replay the same bytes with a now-stale `ExpectNoHead` tag: a head
        // exists, so the precondition would reject — but replay short-circuits.
        let (_, status) = insert_canvas_head_checked(
            &pool,
            community,
            &event,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("replay with stale none tag");
        assert_eq!(status, ChannelHeadWriteStatus::Duplicate);
    }

    /// Head-advancement guarantee: a candidate whose `created_at` equals the
    /// head's but whose id is HIGHER cannot become the head under
    /// `created_at DESC, id ASC`, so it rejects even though the precondition
    /// matches. Accepting it would leave the visible canvas unchanged.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_rejects_same_second_higher_id() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;

        let (lower, higher) = same_second_ordered_pair(canvas_base, 1000);
        insert_canvas_head_checked(
            &pool,
            community,
            &lower,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("first canvas is lower-id head");

        // Candidate has the same created_at but a higher id → cannot supersede.
        let (_, status) = insert_canvas_head_checked(
            &pool,
            community,
            &higher,
            channel,
            ChannelHeadPrecondition::ExpectedHead(lower.id.as_bytes().as_slice()),
        )
        .await
        .expect("same-second higher-id edit");
        assert_eq!(status, ChannelHeadWriteStatus::SupersedeFailed);

        // The rejected write must not have been persisted.
        let persisted: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND id = $2")
                .bind(community.as_uuid())
                .bind(higher.id.as_bytes().as_slice())
                .fetch_one(&pool)
                .await
                .expect("count rejected write");
        assert_eq!(persisted, 0);
    }

    /// Head-advancement guarantee: a candidate at the same second with a LOWER
    /// id does sort strictly ahead of the head, so it advances.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_accepts_same_second_lower_id() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;

        let (lower, higher) = same_second_ordered_pair(canvas_base, 1000);
        // Seed the higher-id event as the head first.
        insert_canvas_head_checked(
            &pool,
            community,
            &higher,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("first canvas is higher-id head");

        // Lower id at the same second sorts strictly ahead → advances.
        let (_, status) = insert_canvas_head_checked(
            &pool,
            community,
            &lower,
            channel,
            ChannelHeadPrecondition::ExpectedHead(higher.id.as_bytes().as_slice()),
        )
        .await
        .expect("same-second lower-id edit");
        assert_eq!(status, ChannelHeadWriteStatus::Inserted);
    }

    /// Head-advancement guarantee: a behind-clock writer whose `created_at`
    /// predates the head cannot supersede it, even with a matching precondition.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_rejects_behind_clock_writer() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;
        let head = make_canvas_event_at(canvas_base, "# Head", 2000);
        insert_canvas_head_checked(
            &pool,
            community,
            &head,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("head at t=2000");

        // Writer's clock is behind — created_at earlier than head.
        let behind = make_canvas_event_at(canvas_base, "# Behind clock", 1100);
        let (_, status) = insert_canvas_head_checked(
            &pool,
            community,
            &behind,
            channel,
            ChannelHeadPrecondition::ExpectedHead(head.id.as_bytes().as_slice()),
        )
        .await
        .expect("behind-clock edit");
        assert_eq!(status, ChannelHeadWriteStatus::SupersedeFailed);
    }
    /// Derives the advisory-lock key for a canvas coordinate, matching the key
    /// computed inside `insert_canvas_head_checked` and
    /// `soft_delete_event_and_update_thread`.
    fn canvas_lock_key(community: CommunityId, channel: Uuid) -> i64 {
        crate::store::replaceable::event_replacement_lock_key(
            community,
            buzz_core::kind::KIND_CANVAS as i32,
            &[],
            Some(channel.as_bytes().as_slice()),
        )
    }

    /// Polls `pg_locks` until at least `min_waiters` sessions are queued as
    /// ungranted waiters on the given `int8` advisory lock key, or until
    /// `timeout` elapses.
    ///
    /// Returns `Ok(())` once the condition is met. Panics if the timeout
    /// expires before the required number of waiters appear, or if any waiter
    /// task completes (exits the lock wait) before the condition is met.
    ///
    /// Postgres stores `pg_advisory_xact_lock(int8)` rows in `pg_locks` as
    /// `(locktype='advisory', classid=(key>>32)::oid, objid=(key & 0xffffffff)::oid)`.
    /// The `classid`/`objid` columns are of type `oid` (unsigned 32-bit integer).
    async fn wait_for_advisory_waiters(
        pool: &PgPool,
        lock_key: i64,
        min_waiters: i64,
        timeout: std::time::Duration,
    ) {
        let deadline = std::time::Instant::now() + timeout;
        // Split the int8 key into its two oid halves exactly as Postgres does.
        // Cast each half to int8 first (no overflow), then let sqlx bind them
        // as bigint; Postgres compares oid columns via implicit cast.
        let classid = ((lock_key as u64) >> 32) as i64;
        let objid = ((lock_key as u64) & 0xffff_ffff) as i64;
        loop {
            let waiters: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks \
                 WHERE locktype = 'advisory' \
                   AND classid = $1::oid \
                   AND objid = $2::oid \
                   AND NOT granted",
            )
            .bind(classid)
            .bind(objid)
            .fetch_one(pool)
            .await
            .expect("pg_locks waiter query");

            if waiters >= min_waiters {
                return;
            }

            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {min_waiters} advisory waiters on key {lock_key:#x}; \
                 only {waiters} appeared — the production lock was likely removed"
            );

            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// Tombstone regression: H → A → soft-delete A → replay A-on-H must return
    /// `RevisionMismatch`. A must remain deleted and H must remain the live head.
    ///
    /// Mutation oracle: the post-insert conflict branch returning `Duplicate`
    /// unconditionally makes this test fail with status `Duplicate` instead of
    /// `RevisionMismatch`.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_deleted_replay_returns_revision_mismatch() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;

        // H: seed the initial head.
        let head = make_canvas_event_at(canvas_base, "# Head", 1000);
        insert_canvas_head_checked(
            &pool,
            community,
            &head,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("seed head H");
        let head_id = head.id.to_bytes().to_vec();

        // A: insert a second revision.
        let a = make_canvas_event_at(canvas_base, "# A", 1001);
        insert_canvas_head_checked(
            &pool,
            community,
            &a,
            channel,
            ChannelHeadPrecondition::ExpectedHead(&head_id),
        )
        .await
        .expect("insert A");
        let a_id = a.id.to_bytes().to_vec();

        // Soft-delete A so H becomes the live head again.
        soft_delete_event_and_update_thread(&pool, community, &a_id, None, None)
            .await
            .expect("soft-delete A");

        // Verify A is deleted and H is the live head before replay.
        let a_deleted: Option<bool> = sqlx::query_scalar(
            "SELECT deleted_at IS NOT NULL FROM events \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(&a_id)
        .fetch_optional(&pool)
        .await
        .expect("check A deleted");
        assert_eq!(
            a_deleted,
            Some(true),
            "A must be soft-deleted before replay"
        );

        // Replay byte-identical A against live head H — must not return Duplicate.
        let (_, status) = insert_canvas_head_checked(
            &pool,
            community,
            &a,
            channel,
            ChannelHeadPrecondition::ExpectedHead(&head_id),
        )
        .await
        .expect("replay A");
        assert_eq!(
            status,
            ChannelHeadWriteStatus::RevisionMismatch,
            "replay of a deleted event must return RevisionMismatch, not Duplicate"
        );

        // A must still be deleted after the replay attempt.
        let a_still_deleted: Option<bool> = sqlx::query_scalar(
            "SELECT deleted_at IS NOT NULL FROM events \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(&a_id)
        .fetch_optional(&pool)
        .await
        .expect("check A still deleted");
        assert_eq!(
            a_still_deleted,
            Some(true),
            "A must remain deleted after replay"
        );

        // H must remain the canonical live head.
        let live_head: Vec<u8> = sqlx::query_scalar(
            "SELECT id FROM events \
             WHERE community_id = $1 AND kind = $2 AND channel_id = $3 \
             AND deleted_at IS NULL \
             ORDER BY created_at DESC, id ASC LIMIT 1",
        )
        .bind(community.as_uuid())
        .bind(buzz_core::kind::KIND_CANVAS as i32)
        .bind(channel)
        .fetch_one(&pool)
        .await
        .expect("read live head");
        assert_eq!(
            live_head, head_id,
            "H must remain the live head after failed replay"
        );
    }

    /// Race soundness: two concurrent authors both assert the same live head and
    /// both sign strictly-advancing writes. The per-(community, channel) advisory
    /// lock must serialize check+insert so exactly one wins (`Inserted`) and the
    /// other observes the moved head (`RevisionMismatch`). Exactly one write may
    /// become the visible head; the loser must not appear as a live row.
    ///
    /// Causal oracle: an external connection holds the exact advisory key before
    /// either writer starts. Both writers are spawned and `pg_locks` is polled
    /// until both appear as ungranted waiters on this exact key. Only then is
    /// the blocker released. This is a causal proof: both sessions have opened
    /// their transactions and reached `pg_advisory_xact_lock` before the
    /// interleaving begins — the outcome is deterministic rather than
    /// scheduler-dependent.
    ///
    /// Mutation oracle: removing `pg_advisory_xact_lock` from
    /// `insert_canvas_head_checked` means neither writer queues as a waiter;
    /// `wait_for_advisory_waiters` times out, or both writers read the same head,
    /// both insert, and `head_count` becomes 3 instead of 2.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_concurrent_authors_only_one_advances() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;

        let base = make_canvas_event_at(canvas_base, "# Base", 1000);
        insert_canvas_head_checked(
            &pool,
            community,
            &base,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("seed base head");
        let base_id = base.id.to_bytes().to_vec();

        // Acquire the exact advisory key from an external connection so both
        // writers block immediately at pg_advisory_xact_lock.
        let lock_key = canvas_lock_key(community, channel);
        let mut blocker = pool.begin().await.expect("blocker tx");
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(&mut *blocker)
            .await
            .expect("blocker acquires key");

        // Both edits assert `base` as their head and are timestamped strictly
        // ahead of it (writer discipline), so neither trips SupersedeFailed —
        // only the advisory-lock serialization decides the winner.
        let a = make_canvas_event_at(canvas_base, "# Author A", 1001);
        let b = make_canvas_event_at(canvas_base, "# Author B", 1002);

        let (pool_a, pool_b) = (pool.clone(), pool.clone());
        let (id_a, id_b) = (base_id.clone(), base_id.clone());
        let ta = tokio::spawn(async move {
            insert_canvas_head_checked(
                &pool_a,
                community,
                &a,
                channel,
                ChannelHeadPrecondition::ExpectedHead(&id_a),
            )
            .await
            .map(|(stored, status)| (stored.event.id.to_bytes().to_vec(), status))
        });
        let tb = tokio::spawn(async move {
            insert_canvas_head_checked(
                &pool_b,
                community,
                &b,
                channel,
                ChannelHeadPrecondition::ExpectedHead(&id_b),
            )
            .await
            .map(|(stored, status)| (stored.event.id.to_bytes().to_vec(), status))
        });

        // Wait until both writers are observed as ungranted advisory-lock
        // waiters in pg_locks. This is a causal proof that both sessions have
        // opened their transactions and are blocked at pg_advisory_xact_lock
        // before we release the blocker.
        wait_for_advisory_waiters(&pool, lock_key, 2, std::time::Duration::from_secs(5)).await;

        // Release — both writers unblock and race for the advisory lock.
        blocker.rollback().await.expect("release blocker");

        let (id_a, status_a) = ta.await.expect("join A").expect("call A");
        let (id_b, status_b) = tb.await.expect("join B").expect("call B");

        let (winner_id, loser_id) = if status_a == ChannelHeadWriteStatus::Inserted {
            assert_eq!(status_b, ChannelHeadWriteStatus::RevisionMismatch);
            (id_a, id_b)
        } else {
            assert_eq!(status_a, ChannelHeadWriteStatus::RevisionMismatch);
            assert_eq!(status_b, ChannelHeadWriteStatus::Inserted);
            (id_b, id_a)
        };

        // Exactly one new canvas row (beyond the base) was committed.
        let head_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events \
             WHERE community_id = $1 AND kind = $2 AND channel_id = $3 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(buzz_core::kind::KIND_CANVAS as i32)
        .bind(channel)
        .fetch_one(&pool)
        .await
        .expect("count committed canvas rows");
        assert_eq!(head_count, 2, "base plus exactly one winning edit");

        // The canonical live head must be the winner's event.
        let live_head: Vec<u8> = sqlx::query_scalar(
            "SELECT id FROM events \
             WHERE community_id = $1 AND kind = $2 AND channel_id = $3 AND deleted_at IS NULL \
             ORDER BY created_at DESC, id ASC LIMIT 1",
        )
        .bind(community.as_uuid())
        .bind(buzz_core::kind::KIND_CANVAS as i32)
        .bind(channel)
        .fetch_one(&pool)
        .await
        .expect("read live head");
        assert_eq!(
            live_head, winner_id,
            "live head must be the Inserted writer's event"
        );

        // The losing writer's event must not be present as a live row.
        let loser_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events \
             WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(&loser_id)
        .fetch_one(&pool)
        .await
        .expect("check loser absent");
        assert_eq!(
            loser_count, 0,
            "the losing writer's event must not be a live row"
        );
    }

    /// Race soundness for first-create: two writers both assert `ExpectNoHead`
    /// simultaneously. Exactly one must be `Inserted`; the other gets
    /// `RevisionMismatch`. The loser must not be persisted.
    ///
    /// Causal oracle: an external connection holds the exact advisory key before
    /// either writer starts. Both writers are spawned and `pg_locks` is polled
    /// until both appear as ungranted waiters on this exact key, proving both
    /// transactions have opened and reached `pg_advisory_xact_lock`. Only then
    /// is the blocker released.
    ///
    /// Mutation oracle: removing `pg_advisory_xact_lock` from
    /// `insert_canvas_head_checked` means neither writer queues as a waiter;
    /// `wait_for_advisory_waiters` times out, or both writers read `None` for
    /// the head, both pass `ExpectNoHead`, both insert, and `head_count` becomes 2.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_checked_concurrent_first_create_only_one_wins() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;

        // Acquire the exact advisory key before either writer starts.
        let lock_key = canvas_lock_key(community, channel);
        let mut blocker = pool.begin().await.expect("blocker tx");
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(&mut *blocker)
            .await
            .expect("blocker acquires key");

        let a = make_canvas_event_at(canvas_base, "# First A", 1000);
        let b = make_canvas_event_at(canvas_base, "# First B", 1001);

        let (pool_a, pool_b) = (pool.clone(), pool.clone());
        let ta = tokio::spawn(async move {
            insert_canvas_head_checked(
                &pool_a,
                community,
                &a,
                channel,
                ChannelHeadPrecondition::ExpectNoHead,
            )
            .await
            .map(|(stored, status)| (stored.event.id.to_bytes().to_vec(), status))
        });
        let tb = tokio::spawn(async move {
            insert_canvas_head_checked(
                &pool_b,
                community,
                &b,
                channel,
                ChannelHeadPrecondition::ExpectNoHead,
            )
            .await
            .map(|(stored, status)| (stored.event.id.to_bytes().to_vec(), status))
        });

        // Wait until both writers are observed as ungranted advisory-lock
        // waiters in pg_locks. This is a causal proof that both sessions have
        // opened their transactions and are blocked at pg_advisory_xact_lock
        // before we release the blocker.
        wait_for_advisory_waiters(&pool, lock_key, 2, std::time::Duration::from_secs(5)).await;

        // Release — both race for the advisory lock.
        blocker.rollback().await.expect("release blocker");

        let (id_a, status_a) = ta.await.expect("join A").expect("call A");
        let (id_b, status_b) = tb.await.expect("join B").expect("call B");

        let (winner_id, loser_id) = if status_a == ChannelHeadWriteStatus::Inserted {
            assert_eq!(status_b, ChannelHeadWriteStatus::RevisionMismatch);
            (id_a, id_b)
        } else {
            assert_eq!(status_a, ChannelHeadWriteStatus::RevisionMismatch);
            assert_eq!(status_b, ChannelHeadWriteStatus::Inserted);
            (id_b, id_a)
        };

        // Exactly one canvas row exists.
        let head_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events \
             WHERE community_id = $1 AND kind = $2 AND channel_id = $3 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(buzz_core::kind::KIND_CANVAS as i32)
        .bind(channel)
        .fetch_one(&pool)
        .await
        .expect("count canvas rows");
        assert_eq!(head_count, 1, "exactly one first-create winner");

        // The stored head is the winner.
        let head_id: Vec<u8> = sqlx::query_scalar(
            "SELECT id FROM events \
             WHERE community_id = $1 AND kind = $2 AND channel_id = $3 AND deleted_at IS NULL \
             ORDER BY created_at DESC, id ASC LIMIT 1",
        )
        .bind(community.as_uuid())
        .bind(buzz_core::kind::KIND_CANVAS as i32)
        .bind(channel)
        .fetch_one(&pool)
        .await
        .expect("read head");
        assert_eq!(head_id, winner_id, "stored head must be the winner");

        // The loser must not appear as a live row.
        let loser_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events \
             WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(&loser_id)
        .fetch_one(&pool)
        .await
        .expect("check loser absent");
        assert_eq!(
            loser_count, 0,
            "the losing first-create writer must not be a live row"
        );
    }

    /// Serialization coverage: the relay-facing
    /// `Db::insert_event_with_thread_metadata` path for an untagged
    /// kind-40100 append must acquire the same `(community, kind, channel)`
    /// advisory key as tagged writes so the two cannot interleave on the head
    /// read.
    ///
    /// Proof: an external connection holds the advisory key; the `Db` write
    /// task is spawned. Since the production `Db` method acquires the same
    /// key, a waiter appears in `pg_locks` while the holder still owns it.
    /// After the holder releases, the task completes and the row is committed.
    ///
    /// Mutation oracle: removing the centralized canvas-lock acquisition from
    /// the admitted transaction path leaves no waiter on this key, so
    /// `wait_for_advisory_waiters` times out and the test fails.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn db_untagged_canvas_append_serializes_on_advisory_key() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let db = crate::Db::from_pool(pool.clone());
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;
        let lock_key = canvas_lock_key(community, channel);

        let mut holder = pool.begin().await.expect("holder tx");
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(&mut *holder)
            .await
            .expect("holder acquires key");

        let event = make_canvas_event_at(canvas_base, "# Untagged", 1000);
        let write_task = tokio::spawn(async move {
            db.insert_event_with_thread_metadata(Scope::Channel(community, channel), &event, None)
                .await
        });

        wait_for_advisory_waiters(&pool, lock_key, 1, std::time::Duration::from_secs(5)).await;
        holder.rollback().await.expect("release holder");

        let (stored, was_inserted) = write_task
            .await
            .expect("join write task")
            .expect("untagged canvas insert");
        assert!(
            was_inserted,
            "untagged canvas write must be inserted after holder releases"
        );
        let row_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND id = $2")
                .bind(community.as_uuid())
                .bind(stored.event.id.as_bytes().as_slice())
                .fetch_one(&pool)
                .await
                .expect("count untagged row");
        assert_eq!(row_count, 1, "untagged canvas row must be committed");
    }

    /// Serialization coverage: `soft_delete_event_and_update_thread` for a
    /// kind-40100 event must acquire the same advisory key as tagged writes.
    ///
    /// Proof: an external connection holds the advisory key; the delete task
    /// is spawned and blocks while the holder has it — `is_finished()` returns
    /// false. After the holder releases, the task completes and the row is
    /// soft-deleted.
    ///
    /// Mutation oracle: removing the advisory-lock branch from
    /// `soft_delete_event_and_update_thread` lets the delete bypass the key.
    /// The task finishes immediately while the holder still holds the key —
    /// `assert!(!delete_task.is_finished())` fails.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_head_canvas_deletion_serializes_on_advisory_key() {
        let canvas_base = nostr::Timestamp::now().as_secs() - 1000;
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = make_test_channel(&pool, community.as_uuid().to_owned(), None).await;
        let lock_key = canvas_lock_key(community, channel);

        // Insert a canvas event to delete.
        let event = make_canvas_event_at(canvas_base, "# To delete", 1000);
        insert_canvas_head_checked(
            &pool,
            community,
            &event,
            channel,
            ChannelHeadPrecondition::ExpectNoHead,
        )
        .await
        .expect("seed canvas for deletion test");
        let event_id = event.id.to_bytes().to_vec();

        // Hold the exact advisory key on a dedicated connection.
        let mut holder = pool.begin().await.expect("holder tx");
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(&mut *holder)
            .await
            .expect("holder acquires key");

        // Spawn the delete task — it should block at pg_advisory_xact_lock.
        let pool_del = pool.clone();
        let eid = event_id.clone();
        let delete_task = tokio::spawn(async move {
            soft_delete_event_and_update_thread(&pool_del, community, &eid, None, None).await
        });

        // Give the delete task time to open its transaction and reach the lock.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // The delete task must NOT have finished while the holder has the key.
        assert!(
            !delete_task.is_finished(),
            "canvas soft-delete must block on the advisory key while holder has it; \
             the task finished immediately, meaning the lock was not acquired"
        );

        // Release the holder — the blocked delete can now acquire the key.
        holder.rollback().await.expect("release holder");

        // The delete must now complete successfully.
        let deleted = delete_task
            .await
            .expect("join delete task")
            .expect("canvas soft-delete");
        assert!(
            deleted,
            "canvas event must be deleted after holder releases"
        );

        let is_deleted: bool = sqlx::query_scalar(
            "SELECT deleted_at IS NOT NULL FROM events \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(&event_id)
        .fetch_one(&pool)
        .await
        .expect("check deleted_at");
        assert!(
            is_deleted,
            "canvas event must have deleted_at set after soft-delete"
        );
    }

    fn make_mentioning_event(mentioned_hex: &str) -> nostr::Event {
        EventBuilder::new(Kind::Custom(9), "mentions someone")
            .tags(vec![Tag::parse(["p", mentioned_hex]).expect("p tag")])
            .sign_with_keys(&Keys::generate())
            .expect("sign mentioning event")
    }

    async fn install_mention_failure_injection(pool: &PgPool) {
        sqlx::query(
            "CREATE FUNCTION reject_test_mention() RETURNS trigger AS $$ \
             BEGIN RAISE EXCEPTION 'injected mention failure'; END; \
             $$ LANGUAGE plpgsql",
        )
        .execute(pool)
        .await
        .expect("create failure function");
        sqlx::query(
            "CREATE TRIGGER reject_test_mention BEFORE INSERT ON event_mentions \
             FOR EACH ROW EXECUTE FUNCTION reject_test_mention()",
        )
        .execute(pool)
        .await
        .expect("install failure injection");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn insert_event_mention_failure_rolls_back_the_event_insert() {
        let (scratch_pool, _scratch) = ScratchDb::migrated(
            &crate::test_support::database_url(),
            "event_mention_rollback",
        )
        .await;
        install_mention_failure_injection(&scratch_pool).await;

        let db = Db::from_pool(scratch_pool.clone());
        let community = CommunityId::from_uuid(make_test_community(&scratch_pool).await);
        let mentioned = Keys::generate();
        let event = make_mentioning_event(&mentioned.public_key().to_hex());

        let error = db
            .insert_event(Scope::Home(community), &event)
            .await
            .expect_err("mention-indexing failure must fail the whole event insert");
        assert!(
            error.to_string().contains("injected mention failure"),
            "unexpected error: {error}"
        );

        let persisted: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND id = $2")
                .bind(community.as_uuid())
                .bind(event.id.as_bytes().as_slice())
                .fetch_one(&scratch_pool)
                .await
                .expect("count event rows");
        assert_eq!(
            persisted, 0,
            "event must not persist when mention indexing fails atomically"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn insert_event_mention_success_commits_atomically_with_event() {
        let pool = setup_pool().await;
        let db = Db::from_pool(pool.clone());
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let mentioned = Keys::generate();
        let event = make_mentioning_event(&mentioned.public_key().to_hex());

        let (stored, was_inserted) = db
            .insert_event(Scope::Home(community), &event)
            .await
            .expect("insert event with mention");
        assert!(was_inserted);
        assert_eq!(stored.event.id, event.id);

        let mention_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM event_mentions WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(&pool)
        .await
        .expect("count mention rows");
        assert_eq!(
            mention_count, 1,
            "mention row must be committed atomically alongside the event"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn insert_event_with_thread_metadata_mention_failure_rolls_back_the_event_insert() {
        let (scratch_pool, _scratch) = ScratchDb::migrated(
            &crate::test_support::database_url(),
            "event_thread_mention_rollback",
        )
        .await;
        install_mention_failure_injection(&scratch_pool).await;

        let db = Db::from_pool(scratch_pool.clone());
        let community_uuid = make_test_community(&scratch_pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&scratch_pool, community_uuid, None).await;

        let mentioned = Keys::generate();
        let event = make_mentioning_event(&mentioned.public_key().to_hex());
        let event_ts = DateTime::from_timestamp(event.created_at.as_secs() as i64, 0)
            .expect("valid timestamp");

        let error = db
            .insert_event_with_thread_metadata(
                Scope::Channel(community, channel),
                &event,
                Some(ThreadMetadataParams {
                    event_id: event.id.as_bytes(),
                    event_created_at: event_ts,
                    channel_id: channel,
                    parent_event_id: None,
                    parent_event_created_at: None,
                    root_event_id: None,
                    root_event_created_at: None,
                    depth: 0,
                    broadcast: true,
                }),
            )
            .await
            .expect_err("mention-indexing failure must fail the whole event insert");
        assert!(
            error.to_string().contains("injected mention failure"),
            "unexpected error: {error}"
        );

        let persisted: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND id = $2")
                .bind(community_uuid)
                .bind(event.id.as_bytes().as_slice())
                .fetch_one(&scratch_pool)
                .await
                .expect("count event rows");
        assert_eq!(
            persisted, 0,
            "event must not persist when mention indexing fails atomically"
        );

        let thread_meta_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM thread_metadata WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community_uuid)
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(&scratch_pool)
        .await
        .expect("count thread metadata rows");
        assert_eq!(
            thread_meta_count, 0,
            "thread metadata must not persist when mention indexing fails atomically"
        );
    }

    async fn target_deleted_at(pool: &PgPool, community: Uuid, id: &[u8]) -> Option<DateTime<Utc>> {
        sqlx::query_scalar("SELECT deleted_at FROM events WHERE community_id = $1 AND id = $2")
            .bind(community)
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read target deleted_at")
    }

    async fn event_count(pool: &PgPool, community: Uuid, id: &[u8]) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND id = $2")
            .bind(community)
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("count event rows")
    }

    fn deletion_of(target: &nostr::Event) -> nostr::Event {
        EventBuilder::new(Kind::Custom(5), "")
            .tags(vec![Tag::parse(["e", &target.id.to_hex()]).expect("e tag")])
            .sign_with_keys(&Keys::generate())
            .expect("sign deletion")
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn insert_deletion_event_target_failure_stores_nothing_and_resend_applies() {
        let (pool, _scratch) = ScratchDb::migrated(
            &crate::test_support::database_url(),
            "deletion_target_rollback",
        )
        .await;
        let db = Db::from_pool(pool.clone());
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid, None).await;

        let reaction = make_event_with_kind_and_tags(7, vec![]);
        db.insert_event(Scope::Channel(community, channel), &reaction)
            .await
            .expect("insert reaction");
        let deletion = deletion_of(&reaction);
        let targets = [DeletionTarget {
            event_id: reaction.id.as_bytes(),
            created_at: DateTime::from_timestamp(reaction.created_at.as_secs() as i64, 0)
                .expect("target timestamp"),
            parent_event_id: None,
            root_event_id: None,
        }];

        sqlx::query(
            "CREATE FUNCTION reject_test_soft_delete() RETURNS trigger AS $$ \
             BEGIN RAISE EXCEPTION 'injected soft-delete failure'; END; \
             $$ LANGUAGE plpgsql",
        )
        .execute(&pool)
        .await
        .expect("create failure function");
        sqlx::query(
            "CREATE TRIGGER reject_test_soft_delete BEFORE UPDATE ON events \
             FOR EACH ROW WHEN (OLD.deleted_at IS NULL AND NEW.deleted_at IS NOT NULL) \
             EXECUTE FUNCTION reject_test_soft_delete()",
        )
        .execute(&pool)
        .await
        .expect("install failure injection");

        let error = db
            .insert_deletion_event(
                Scope::Channel(community, channel),
                &deletion,
                None,
                &targets,
                &nostr::Keys::generate(),
            )
            .await
            .expect_err("a failed target soft-delete must fail the deletion");
        assert!(
            error.to_string().contains("injected soft-delete failure"),
            "unexpected error: {error}"
        );
        assert_eq!(
            event_count(&pool, community_uuid, deletion.id.as_bytes()).await,
            0,
            "the deletion must not be stored while its target stays live"
        );
        assert!(
            target_deleted_at(&pool, community_uuid, reaction.id.as_bytes())
                .await
                .is_none(),
            "the failed transaction must leave the target as it was"
        );

        sqlx::query("DROP TRIGGER reject_test_soft_delete ON events")
            .execute(&pool)
            .await
            .expect("remove failure injection");
        let (_, inserted, deleted, _) = db
            .insert_deletion_event(
                Scope::Channel(community, channel),
                &deletion,
                None,
                &targets,
                &nostr::Keys::generate(),
            )
            .await
            .expect("resend after the failure clears");
        assert!(inserted, "the resend stores the deletion");
        assert_eq!(deleted, vec![true]);
        assert!(
            target_deleted_at(&pool, community_uuid, reaction.id.as_bytes())
                .await
                .is_some()
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn insert_deletion_event_resend_repairs_a_live_target() {
        let pool = setup_pool().await;
        let db = Db::from_pool(pool.clone());
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid, None).await;

        let reaction = make_event_with_kind_and_tags(7, vec![]);
        db.insert_event(Scope::Channel(community, channel), &reaction)
            .await
            .expect("insert reaction");
        // A deletion stored by a write that never soft-deleted its target.
        let deletion = deletion_of(&reaction);
        db.insert_event(Scope::Channel(community, channel), &deletion)
            .await
            .expect("insert torn deletion");
        let targets = [DeletionTarget {
            event_id: reaction.id.as_bytes(),
            created_at: DateTime::from_timestamp(reaction.created_at.as_secs() as i64, 0)
                .expect("target timestamp"),
            parent_event_id: None,
            root_event_id: None,
        }];

        let (_, inserted, deleted, _) = db
            .insert_deletion_event(
                Scope::Channel(community, channel),
                &deletion,
                None,
                &targets,
                &nostr::Keys::generate(),
            )
            .await
            .expect("resend the deletion");
        assert!(!inserted, "the deletion was already stored");
        assert_eq!(
            deleted,
            vec![true],
            "the resend soft-deletes the live target"
        );
        assert!(
            target_deleted_at(&pool, community_uuid, reaction.id.as_bytes())
                .await
                .is_some()
        );

        let (_, inserted, deleted, _) = db
            .insert_deletion_event(
                Scope::Channel(community, channel),
                &deletion,
                None,
                &targets,
                &nostr::Keys::generate(),
            )
            .await
            .expect("resend again");
        assert!(!inserted);
        assert_eq!(deleted, vec![false], "an applied deletion changes nothing");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn insert_event_with_thread_metadata_mention_success_commits_atomically() {
        let pool = setup_pool().await;
        let db = Db::from_pool(pool.clone());
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let channel = make_test_channel(&pool, community_uuid, None).await;

        let mentioned = Keys::generate();
        let event = make_mentioning_event(&mentioned.public_key().to_hex());
        let event_ts = DateTime::from_timestamp(event.created_at.as_secs() as i64, 0)
            .expect("valid timestamp");

        let (stored, was_inserted) = db
            .insert_event_with_thread_metadata(
                Scope::Channel(community, channel),
                &event,
                Some(ThreadMetadataParams {
                    event_id: event.id.as_bytes(),
                    event_created_at: event_ts,
                    channel_id: channel,
                    parent_event_id: None,
                    parent_event_created_at: None,
                    root_event_id: None,
                    root_event_created_at: None,
                    depth: 0,
                    broadcast: true,
                }),
            )
            .await
            .expect("insert thread event with mention");
        assert!(was_inserted);
        assert_eq!(stored.event.id, event.id);

        let mention_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM event_mentions WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community_uuid)
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(&pool)
        .await
        .expect("count mention rows");
        assert_eq!(
            mention_count, 1,
            "mention row must be committed atomically alongside the thread event"
        );
    }
}
