//! Feed-specific DB queries for the Home Feed feature.
//!
//! Aggregates three categories of data:
//! - **Mentions**: Events where the user's pubkey appears in a `p` tag.
//! - **Needs Action**: Approval requests (kind 46010) and reminders (kind 40007) tagged to the user.
//! - **Activity**: Recent events from channels the user can access.
//!
//! ## Performance characteristics
//!
//! `query_mentions` and `query_needs_action` join against the `event_mentions` table,
//! which carries community-leading composite indexes on
//! `(community_id, pubkey_hex, event_created_at DESC)` and
//! `(community_id, pubkey_hex, event_kind, event_created_at DESC)`.  This replaces the Phase 1
//! full-table scan with an indexed lookup, keeping feed queries
//! sub-millisecond at scale (>100k events).
//!
//! **Phase 2 implemented**: event writes populate the `event_mentions` table
//! inside their own transaction (`insert_mentions_in_transaction`). Huddle
//! mention events (kind 48101) index after commit through
//! [`crate::Db::insert_mentions`].  `query_mentions` and
//! `query_needs_action` now use `INNER JOIN event_mentions` instead of
//! scanning tags JSON.
//!
//! All feed queries enforce a hard `LIMIT` cap of `FEED_MAX_LIMIT` rows to bound
//! the result-set size and prevent runaway memory usage.

/// Hard upper bound on rows returned by any feed query.
///
/// Callers may request fewer rows, but never more.  Enforced in every feed function
/// before the query is issued so the SQL `LIMIT` clause always reflects this cap.
pub const FEED_MAX_LIMIT: i64 = 100;

use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::PgPool;
use uuid::Uuid;

use buzz_core::kind::{
    KIND_FORUM_COMMENT, KIND_FORUM_POST, KIND_GIT_ISSUE, KIND_GIT_PR_UPDATE, KIND_GIT_PULL_REQUEST,
    KIND_GIT_STATUS_CLOSED, KIND_GIT_STATUS_DRAFT, KIND_GIT_STATUS_MERGED, KIND_GIT_STATUS_OPEN,
    KIND_JOB_PROGRESS, KIND_JOB_REQUEST, KIND_JOB_RESULT, KIND_STREAM_MESSAGE,
    KIND_STREAM_MESSAGE_V2, KIND_STREAM_REMINDER, KIND_TEXT_NOTE, KIND_WORKFLOW_APPROVAL_REQUESTED,
};
use buzz_core::{CommunityId, StoredEvent};

use crate::event::row_to_stored_event;
use crate::{error::Result, Db, RouteDecision, RoutePredicate, Scope};

/// Kinds the mentions feed returns. Bound as `kind = ANY($3)`.
const MENTION_KINDS: [u32; 12] = [
    KIND_STREAM_MESSAGE,
    KIND_STREAM_MESSAGE_V2,
    KIND_TEXT_NOTE,
    KIND_FORUM_POST,
    KIND_FORUM_COMMENT,
    KIND_GIT_PULL_REQUEST,
    KIND_GIT_PR_UPDATE,
    KIND_GIT_ISSUE,
    KIND_GIT_STATUS_OPEN,
    KIND_GIT_STATUS_MERGED,
    KIND_GIT_STATUS_CLOSED,
    KIND_GIT_STATUS_DRAFT,
];

/// Kinds that need the person's action. Bound as `kind = ANY($3)`.
const NEEDS_ACTION_KINDS: [u32; 2] = [KIND_WORKFLOW_APPROVAL_REQUESTED, KIND_STREAM_REMINDER];

/// Kinds the activity feed returns. Bound as `kind = ANY($2)`.
const ACTIVITY_KINDS: [u32; 6] = [
    KIND_STREAM_MESSAGE,
    KIND_STREAM_MESSAGE_V2,
    KIND_FORUM_POST,
    KIND_JOB_REQUEST,
    KIND_JOB_PROGRESS,
    KIND_JOB_RESULT,
];

fn kinds_param(kinds: &[u32]) -> Vec<i32> {
    kinds.iter().map(|kind| *kind as i32).collect()
}

/// Events that tag the person, from `event_mentions`: [`MENTION_KINDS`] for the
/// mentions feed, [`NEEDS_ACTION_KINDS`] for the needs-action feed.
///
/// A feed read may include channel-less community-global events, plus events
/// in channels the caller can access. An empty accessible-channel list
/// therefore means "global only", never "all channels": `channel_id =
/// ANY('{}')` matches nothing. The channel-less predicate spells out
/// [`crate::channel_less_sql`]; a unit test pins it. Static text, so the scope
/// lint reads it in full.
///
/// The floor is `>= COALESCE($5, '-infinity')`, not `$5 IS NULL OR ...`: a
/// non-null comparison lets a generic plan prune and stop early on the sorted
/// index, which the `OR` form blocks. The column is `NOT NULL`.
const TAGGED_EVENTS_SQL: &str = "SELECT e.id, e.pubkey, e.created_at, e.kind, e.tags, e.content, \
         e.sig, e.received_at, e.channel_id \
     FROM events e \
     INNER JOIN event_mentions m ON e.community_id = m.community_id AND e.id = m.event_id \
         AND e.created_at = m.event_created_at \
     WHERE e.community_id = $1 AND m.community_id = $1 AND m.pubkey_hex = $2 \
         AND e.deleted_at IS NULL AND e.kind = ANY($3) \
         AND ((e.channel_id IS NULL OR e.channel_id = '00000000-0000-0000-0000-000000000000'::uuid) \
              OR e.channel_id = ANY($4)) \
         AND m.event_created_at >= COALESCE($5::timestamptz, '-infinity'::timestamptz) \
     ORDER BY m.event_created_at DESC LIMIT $6";

/// Recent events of [`ACTIVITY_KINDS`] across the accessible channels, with the
/// same channel visibility as [`TAGGED_EVENTS_SQL`].
const ACTIVITY_SQL: &str = "SELECT id, pubkey, created_at, kind, tags, content, sig, received_at, \
         channel_id \
     FROM events \
     WHERE community_id = $1 AND deleted_at IS NULL AND kind = ANY($2) \
         AND ((channel_id IS NULL OR channel_id = '00000000-0000-0000-0000-000000000000'::uuid) \
              OR channel_id = ANY($3)) \
         AND created_at >= COALESCE($4::timestamptz, '-infinity'::timestamptz) \
     ORDER BY created_at DESC LIMIT $5";

/// Convert fetched rows into `Vec<StoredEvent>`, skipping any that fail conversion.
fn collect_stored_events(rows: Vec<PgRow>) -> Result<Vec<StoredEvent>> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(ev) = row_to_stored_event(row)? {
            out.push(ev);
        }
    }
    Ok(out)
}

async fn tagged_events(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    pubkey_bytes: &[u8],
    kinds: &[u32],
    accessible_channel_ids: &[Uuid],
    since: Option<DateTime<Utc>>,
    limit: i64,
) -> Result<Vec<PgRow>> {
    Ok(sqlx::query(TAGGED_EVENTS_SQL)
        .bind(community.as_uuid())
        .bind(hex::encode(pubkey_bytes))
        .bind(kinds_param(kinds))
        .bind(accessible_channel_ids)
        .bind(since)
        .bind(limit.min(FEED_MAX_LIMIT))
        .fetch_all(&mut *conn)
        .await?)
}

/// Find events that @mention the given pubkey (have `["p", pubkey_hex]` in tags).
///
/// Joins against the `event_mentions` table -- Phase 2 implementation.
/// **Performance**: community-leading indexed lookup on
/// `(community_id, pubkey_hex, event_created_at DESC)`.
///
/// Only returns community-global events and events from `accessible_channel_ids`.
/// `limit` is capped at [`FEED_MAX_LIMIT`] regardless of the value passed by the caller.
pub async fn query_mentions(
    pool: &PgPool,
    community: CommunityId,
    pubkey_bytes: &[u8],
    accessible_channel_ids: &[Uuid],
    since: Option<DateTime<Utc>>,
    limit: i64,
) -> Result<Vec<StoredEvent>> {
    let mut conn = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await?;
    query_mentions_on(
        &mut conn,
        community,
        pubkey_bytes,
        accessible_channel_ids,
        since,
        limit,
    )
    .await
}

/// [`query_mentions`] on a specific session — the replica-routing path runs
/// the query on the exact reader connection whose heartbeat observation
/// proved its predicate.
pub(crate) async fn query_mentions_on(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    pubkey_bytes: &[u8],
    accessible_channel_ids: &[Uuid],
    since: Option<DateTime<Utc>>,
    limit: i64,
) -> Result<Vec<StoredEvent>> {
    let rows = tagged_events(
        conn,
        community,
        pubkey_bytes,
        &MENTION_KINDS,
        accessible_channel_ids,
        since,
        limit,
    )
    .await?;
    collect_stored_events(rows)
}

/// Find events that require action from the given pubkey:
/// - [`KIND_WORKFLOW_APPROVAL_REQUESTED`] (workflow approval requested, tagged with user pubkey)
/// - [`KIND_STREAM_REMINDER`] (reminder, tagged with user pubkey)
///
/// Only returns community-global events and events from channels the user has access to
/// (`accessible_channel_ids`). This prevents surfacing approval requests from channels
/// the user was removed from.
/// **Performance**: community-leading indexed lookup via `event_mentions` join on
/// `(community_id, pubkey_hex, event_kind, event_created_at DESC)`.
/// `limit` is capped at [`FEED_MAX_LIMIT`] regardless of the value passed by the caller.
pub async fn query_needs_action(
    pool: &PgPool,
    community: CommunityId,
    pubkey_bytes: &[u8],
    accessible_channel_ids: &[Uuid],
    since: Option<DateTime<Utc>>,
    limit: i64,
) -> Result<Vec<StoredEvent>> {
    let mut conn = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await?;
    query_needs_action_on(
        &mut conn,
        community,
        pubkey_bytes,
        accessible_channel_ids,
        since,
        limit,
    )
    .await
}

/// [`query_needs_action`] on a specific session — see [`query_mentions_on`].
pub(crate) async fn query_needs_action_on(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    pubkey_bytes: &[u8],
    accessible_channel_ids: &[Uuid],
    since: Option<DateTime<Utc>>,
    limit: i64,
) -> Result<Vec<StoredEvent>> {
    let rows = tagged_events(
        conn,
        community,
        pubkey_bytes,
        &NEEDS_ACTION_KINDS,
        accessible_channel_ids,
        since,
        limit,
    )
    .await?;
    collect_stored_events(rows)
}

/// Find recent activity across accessible channels (for watched topics / agent activity).
///
/// Returns stream messages, forum posts, and agent job events.
/// Workflow execution kinds (46001-46012) are intentionally excluded to avoid noise.
/// **Performance**: uses indexed `kind` + `channel_id` columns -- no JSON scan.
/// `limit` is capped at [`FEED_MAX_LIMIT`] regardless of the value passed by the caller.
pub async fn query_activity(
    pool: &PgPool,
    community: CommunityId,
    accessible_channel_ids: &[Uuid],
    since: Option<DateTime<Utc>>,
    limit: i64,
) -> Result<Vec<StoredEvent>> {
    let mut conn = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await?;
    query_activity_on(&mut conn, community, accessible_channel_ids, since, limit).await
}

/// [`query_activity`] on a specific session — see [`query_mentions_on`].
pub(crate) async fn query_activity_on(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    accessible_channel_ids: &[Uuid],
    since: Option<DateTime<Utc>>,
    limit: i64,
) -> Result<Vec<StoredEvent>> {
    let rows = sqlx::query(ACTIVITY_SQL)
        .bind(community.as_uuid())
        .bind(kinds_param(&ACTIVITY_KINDS))
        .bind(accessible_channel_ids)
        .bind(since)
        .bind(limit.min(FEED_MAX_LIMIT))
        .fetch_all(&mut *conn)
        .await?;
    collect_stored_events(rows)
}

// -- Db API -------------------------------------------------------------------

impl Db {
    /// Find events that @mention the given pubkey.
    ///
    /// Scope: [`Scope::User`] of the pubkey whose mentions are read;
    /// `accessible_channel_ids` bounds the channels, and channel-less rows are
    /// included. This is a remaining cross-scope read.
    #[datastore_span(name = "query_feed_mentions", system = "postgresql")]
    pub async fn query_feed_mentions(
        &self,
        scope: Scope,
        accessible_channel_ids: &[Uuid],
        since: Option<DateTime<Utc>>,
        limit: i64,
    ) -> Result<Vec<StoredEvent>> {
        let (community, pubkey) = scope.user_key()?;
        let pubkey_bytes = pubkey.to_bytes();
        let pubkey_bytes = pubkey_bytes.as_slice();
        crate::feed::query_mentions(
            &self.pool,
            community,
            pubkey_bytes,
            accessible_channel_ids,
            since,
            limit,
        )
        .await
    }

    /// [`Db::query_feed_mentions`] with replica routing — same contract and
    /// classification-table requirement as [`Db::query_events_routed`].
    ///
    /// Scope: as [`Db::query_feed_mentions`].
    ///
    /// Feed queries route on the BOUNDED arm only: the `accessible_channel_ids`
    /// parameter admits community-global rows alongside channel rows, so no
    /// single channel's fence floor can prove completeness — the covered arm
    /// is structurally unavailable, not merely unchosen.
    #[datastore_span(name = "query_feed_mentions_routed", system = "postgresql")]
    pub async fn query_feed_mentions_routed(
        &self,
        scope: Scope,
        path: &'static str,
        accessible_channel_ids: &[Uuid],
        since: Option<DateTime<Utc>>,
        limit: i64,
    ) -> Result<Vec<StoredEvent>> {
        let (community, pubkey) = scope.user_key()?;
        let pubkey_bytes = pubkey.to_bytes();
        let pubkey_bytes = pubkey_bytes.as_slice();
        match self
            .route_read(
                path,
                RoutePredicate::Bounded,
                crate::observability::ReaderOperation::SubscriptionHistory,
            )
            .await?
        {
            RouteDecision::Replica(mut tx, _entry, reason) => match crate::feed::query_mentions_on(
                &mut tx,
                community,
                pubkey_bytes,
                accessible_channel_ids,
                since,
                limit,
            )
            .await
            {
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
                    tracing::warn!(path, error_kind = %e.kind(), "replica read failed; re-running on writer");
                    Self::record_route(path, "writer", "replica_error");
                    // Release the reader and its history permit before the
                    // writer re-run, so a replica-error burst can't fill the cap.
                    drop(tx);
                    crate::feed::query_mentions(
                        &self.pool,
                        community,
                        pubkey_bytes,
                        accessible_channel_ids,
                        since,
                        limit,
                    )
                    .await
                }
            },
            RouteDecision::Writer => {
                crate::feed::query_mentions(
                    &self.pool,
                    community,
                    pubkey_bytes,
                    accessible_channel_ids,
                    since,
                    limit,
                )
                .await
            }
        }
    }

    /// Find events that require action from the given pubkey.
    ///
    /// Scope: [`Scope::User`] of the pubkey whose needs-action events are read;
    /// `accessible_channel_ids` bounds the channels, and channel-less rows are
    /// included. This is a remaining cross-scope read.
    #[datastore_span(name = "query_feed_needs_action", system = "postgresql")]
    pub async fn query_feed_needs_action(
        &self,
        scope: Scope,
        accessible_channel_ids: &[Uuid],
        since: Option<DateTime<Utc>>,
        limit: i64,
    ) -> Result<Vec<StoredEvent>> {
        let (community, pubkey) = scope.user_key()?;
        let pubkey_bytes = pubkey.to_bytes();
        let pubkey_bytes = pubkey_bytes.as_slice();
        crate::feed::query_needs_action(
            &self.pool,
            community,
            pubkey_bytes,
            accessible_channel_ids,
            since,
            limit,
        )
        .await
    }

    /// [`Db::query_feed_needs_action`] with replica routing — BOUNDED arm
    /// only; see [`Db::query_feed_mentions_routed`] for why the covered arm
    /// is structurally unavailable to feed queries.
    ///
    /// Scope: as [`Db::query_feed_needs_action`].
    #[datastore_span(name = "query_feed_needs_action_routed", system = "postgresql")]
    pub async fn query_feed_needs_action_routed(
        &self,
        scope: Scope,
        path: &'static str,
        accessible_channel_ids: &[Uuid],
        since: Option<DateTime<Utc>>,
        limit: i64,
    ) -> Result<Vec<StoredEvent>> {
        let (community, pubkey) = scope.user_key()?;
        let pubkey_bytes = pubkey.to_bytes();
        let pubkey_bytes = pubkey_bytes.as_slice();
        match self
            .route_read(
                path,
                RoutePredicate::Bounded,
                crate::observability::ReaderOperation::SubscriptionHistory,
            )
            .await?
        {
            RouteDecision::Replica(mut tx, _entry, reason) => {
                match crate::feed::query_needs_action_on(
                    &mut tx,
                    community,
                    pubkey_bytes,
                    accessible_channel_ids,
                    since,
                    limit,
                )
                .await
                {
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
                        tracing::warn!(path, error_kind = %e.kind(), "replica read failed; re-running on writer");
                        Self::record_route(path, "writer", "replica_error");
                        // Release the reader and its history permit before the
                        // writer re-run, so a replica-error burst can't fill the cap.
                        drop(tx);
                        crate::feed::query_needs_action(
                            &self.pool,
                            community,
                            pubkey_bytes,
                            accessible_channel_ids,
                            since,
                            limit,
                        )
                        .await
                    }
                }
            }
            RouteDecision::Writer => {
                crate::feed::query_needs_action(
                    &self.pool,
                    community,
                    pubkey_bytes,
                    accessible_channel_ids,
                    since,
                    limit,
                )
                .await
            }
        }
    }

    /// Find recent activity across accessible channels.
    ///
    /// Scope: [`Scope::Channels`] listing the accessible channels; channel-less
    /// rows are included. This is a remaining cross-scope read.
    #[datastore_span(name = "query_feed_activity", system = "postgresql")]
    pub async fn query_feed_activity(
        &self,
        scope: Scope,
        since: Option<DateTime<Utc>>,
        limit: i64,
    ) -> Result<Vec<StoredEvent>> {
        let (community, accessible_channel_ids) = scope.channels_key()?;
        crate::feed::query_activity(&self.pool, community, accessible_channel_ids, since, limit)
            .await
    }

    /// [`Db::query_feed_activity`] with replica routing — BOUNDED arm only;
    /// see [`Db::query_feed_mentions_routed`] for why the covered arm is
    /// structurally unavailable to feed queries.
    ///
    /// Scope: as [`Db::query_feed_activity`].
    #[datastore_span(name = "query_feed_activity_routed", system = "postgresql")]
    pub async fn query_feed_activity_routed(
        &self,
        scope: Scope,
        path: &'static str,
        since: Option<DateTime<Utc>>,
        limit: i64,
    ) -> Result<Vec<StoredEvent>> {
        let (community, accessible_channel_ids) = scope.channels_key()?;
        match self
            .route_read(
                path,
                RoutePredicate::Bounded,
                crate::observability::ReaderOperation::SubscriptionHistory,
            )
            .await?
        {
            RouteDecision::Replica(mut tx, _entry, reason) => match crate::feed::query_activity_on(
                &mut tx,
                community,
                accessible_channel_ids,
                since,
                limit,
            )
            .await
            {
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
                    tracing::warn!(path, error_kind = %e.kind(), "replica read failed; re-running on writer");
                    Self::record_route(path, "writer", "replica_error");
                    // Release the reader and its history permit before the
                    // writer re-run, so a replica-error burst can't fill the cap.
                    drop(tx);
                    crate::feed::query_activity(
                        &self.pool,
                        community,
                        accessible_channel_ids,
                        since,
                        limit,
                    )
                    .await
                }
            },
            RouteDecision::Writer => {
                crate::feed::query_activity(
                    &self.pool,
                    community,
                    accessible_channel_ids,
                    since,
                    limit,
                )
                .await
            }
        }
    }
}

// -- Tests --------------------------------------------------------------------

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use uuid::Uuid;

    const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1 -- local test-only credentials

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
        let host = format!("feed-test-{}.example", id.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(host)
            .execute(pool)
            .await
            .expect("insert test community");
        id
    }

    async fn insert_test_channel(pool: &PgPool, community: CommunityId) -> Uuid {
        let id = Uuid::new_v4();
        let creator = [0x11u8; 32];
        sqlx::query(
            "INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by) \
             VALUES ($1, $2, $3, 'stream'::channel_type, 'open'::channel_visibility, $4)",
        )
        .bind(id)
        .bind(community.as_uuid())
        .bind(format!("feed-test-channel-{}", id.simple()))
        .bind(creator.as_slice())
        .execute(pool)
        .await
        .expect("insert test channel");
        id
    }

    async fn store_feed_event(
        pool: &PgPool,
        community: CommunityId,
        kind: u32,
        content: &str,
        channel_id: Option<Uuid>,
        tags: Vec<Tag>,
    ) -> nostr::Event {
        store_feed_event_at(pool, community, kind, content, channel_id, tags, None).await
    }

    async fn store_feed_event_at(
        pool: &PgPool,
        community: CommunityId,
        kind: u32,
        content: &str,
        channel_id: Option<Uuid>,
        tags: Vec<Tag>,
        created_at: Option<u64>,
    ) -> nostr::Event {
        let keys = Keys::generate();
        let mut builder = EventBuilder::new(Kind::Custom(kind as u16), content).tags(tags);
        if let Some(created_at) = created_at {
            builder = builder.custom_created_at(nostr::Timestamp::from_secs(created_at));
        }
        let event = builder.sign_with_keys(&keys).expect("sign event");
        crate::event::insert_event(pool, community, &event, channel_id)
            .await
            .expect("insert feed event");
        crate::runtime::insert_mentions(
            pool,
            crate::Scope::channel_or_home(community, channel_id),
            &event,
        )
        .await
        .expect("insert mentions");
        event
    }

    // -- Postgres tenant-scope regressions ------------------------------------

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn query_mentions_is_scoped_across_communities() {
        let pool = setup_pool().await;
        let community_a = CommunityId::from_uuid(make_test_community(&pool).await);
        let community_b = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel_a = insert_test_channel(&pool, community_a).await;
        let channel_b = insert_test_channel(&pool, community_b).await;
        let mentioned_pubkey = "02".repeat(32);
        let mentioned_bytes = hex::decode(&mentioned_pubkey).expect("hex pubkey");

        let event_a = store_feed_event(
            &pool,
            community_a,
            KIND_STREAM_MESSAGE,
            "community-a mention",
            Some(channel_a),
            vec![Tag::parse(["p", mentioned_pubkey.as_str()]).unwrap()],
        )
        .await;
        let event_b = store_feed_event(
            &pool,
            community_b,
            KIND_STREAM_MESSAGE,
            "community-b mention",
            Some(channel_b),
            vec![Tag::parse(["p", mentioned_pubkey.as_str()]).unwrap()],
        )
        .await;

        let rows = query_mentions(
            &pool,
            community_a,
            &mentioned_bytes,
            &[channel_a, channel_b],
            None,
            10,
        )
        .await
        .expect("query mentions");

        assert!(rows.iter().any(|row| row.event.id == event_a.id));
        assert!(
            rows.iter().all(|row| row.event.id != event_b.id),
            "community B mention must not appear in community A feed"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn query_needs_action_is_scoped_across_communities() {
        let pool = setup_pool().await;
        let community_a = CommunityId::from_uuid(make_test_community(&pool).await);
        let community_b = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel_a = insert_test_channel(&pool, community_a).await;
        let channel_b = insert_test_channel(&pool, community_b).await;
        let actor_pubkey = "03".repeat(32);
        let actor_bytes = hex::decode(&actor_pubkey).expect("hex pubkey");

        let event_a = store_feed_event(
            &pool,
            community_a,
            KIND_WORKFLOW_APPROVAL_REQUESTED,
            "community-a approval",
            Some(channel_a),
            vec![Tag::parse(["p", actor_pubkey.as_str()]).unwrap()],
        )
        .await;
        let event_b = store_feed_event(
            &pool,
            community_b,
            KIND_WORKFLOW_APPROVAL_REQUESTED,
            "community-b approval",
            Some(channel_b),
            vec![Tag::parse(["p", actor_pubkey.as_str()]).unwrap()],
        )
        .await;

        let rows = query_needs_action(
            &pool,
            community_a,
            &actor_bytes,
            &[channel_a, channel_b],
            None,
            10,
        )
        .await
        .expect("query needs_action");

        assert!(rows.iter().any(|row| row.event.id == event_a.id));
        assert!(
            rows.iter().all(|row| row.event.id != event_b.id),
            "community B needs_action item must not appear in community A feed"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn query_activity_is_scoped_and_empty_channels_are_global_only() {
        let pool = setup_pool().await;
        let community_a = CommunityId::from_uuid(make_test_community(&pool).await);
        let community_b = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel_a = insert_test_channel(&pool, community_a).await;
        let channel_b = insert_test_channel(&pool, community_b).await;

        let a_global = store_feed_event(
            &pool,
            community_a,
            KIND_STREAM_MESSAGE,
            "community-a global",
            None,
            vec![],
        )
        .await;
        let a_channel = store_feed_event(
            &pool,
            community_a,
            KIND_STREAM_MESSAGE,
            "community-a channel",
            Some(channel_a),
            vec![],
        )
        .await;
        let b_global = store_feed_event(
            &pool,
            community_b,
            KIND_STREAM_MESSAGE,
            "community-b global",
            None,
            vec![],
        )
        .await;
        let b_channel = store_feed_event(
            &pool,
            community_b,
            KIND_STREAM_MESSAGE,
            "community-b channel",
            Some(channel_b),
            vec![],
        )
        .await;

        let global_only = query_activity(&pool, community_a, &[], None, 10)
            .await
            .expect("query activity global only");
        assert!(global_only.iter().any(|row| row.event.id == a_global.id));
        assert!(
            global_only.iter().all(|row| row.event.id != a_channel.id),
            "empty accessible channels must not mean all tenant channels"
        );
        assert!(global_only.iter().all(|row| row.event.id != b_global.id));
        assert!(global_only.iter().all(|row| row.event.id != b_channel.id));

        let visible = query_activity(&pool, community_a, &[channel_a, channel_b], None, 10)
            .await
            .expect("query visible activity");
        assert!(visible.iter().any(|row| row.event.id == a_global.id));
        assert!(visible.iter().any(|row| row.event.id == a_channel.id));
        assert!(
            visible
                .iter()
                .all(|row| row.event.id != b_global.id && row.event.id != b_channel.id),
            "community B activity must not appear in community A feed"
        );
    }

    /// Every arm of the feed statements: the `since` floor, the accessible
    /// channel list (empty means global only), the kind list per feed, and the
    /// row cap. Events are placed on both sides of the floor in an accessible
    /// channel, an inaccessible one and no channel.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn feed_statements_apply_every_optional_filter() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let open = insert_test_channel(&pool, community).await;
        let other = insert_test_channel(&pool, community).await;
        let person = "04".repeat(32);
        let person_bytes = hex::decode(&person).expect("hex pubkey");
        let tag = || vec![Tag::parse(["p", person.as_str()]).unwrap()];
        let now = chrono::Utc::now().timestamp() as u64;
        // Channel events may not be older than the app's created_at floor.
        let (old, new) = (now - 600, now - 60);
        let floor = DateTime::from_timestamp((now - 300) as i64, 0).expect("floor");

        let mut ids = std::collections::HashMap::new();
        for (name, kind, channel, at) in [
            ("old_global", KIND_STREAM_MESSAGE, None, old),
            ("new_global", KIND_STREAM_MESSAGE, None, new),
            ("old_open", KIND_STREAM_MESSAGE, Some(open), old),
            ("new_open", KIND_STREAM_MESSAGE, Some(open), new),
            ("new_other", KIND_STREAM_MESSAGE, Some(other), new),
            ("new_reminder", KIND_STREAM_REMINDER, Some(open), new),
            (
                "old_approval",
                KIND_WORKFLOW_APPROVAL_REQUESTED,
                Some(open),
                old,
            ),
            ("new_job", KIND_JOB_REQUEST, Some(open), new),
        ] {
            let event =
                store_feed_event_at(&pool, community, kind, name, channel, tag(), Some(at)).await;
            ids.insert(name, event.id);
        }
        let names = |rows: &[StoredEvent]| {
            let mut names: Vec<&str> = rows
                .iter()
                .map(|row| {
                    *ids.iter()
                        .find(|(_, id)| **id == row.event.id)
                        .map(|(name, _)| name)
                        .expect("known event")
                })
                .collect();
            names.sort_unstable();
            names
        };

        // No floor, channel list: global rows and the accessible channel only.
        let rows = query_mentions(&pool, community, &person_bytes, &[open], None, 50)
            .await
            .expect("mentions");
        assert_eq!(
            names(&rows),
            ["new_global", "new_open", "old_global", "old_open"],
            "mentions: the other channel and the reminder, approval and job kinds stay out"
        );
        // A floor drops the older rows.
        let rows = query_mentions(&pool, community, &person_bytes, &[open], Some(floor), 50)
            .await
            .expect("mentions since");
        assert_eq!(names(&rows), ["new_global", "new_open"]);
        // An empty list means global only, not every channel.
        let rows = query_mentions(&pool, community, &person_bytes, &[], None, 50)
            .await
            .expect("mentions, no channels");
        assert_eq!(names(&rows), ["new_global", "old_global"]);
        // The caller's limit caps the page, newest first.
        let rows = query_mentions(&pool, community, &person_bytes, &[open], None, 1)
            .await
            .expect("mentions limit");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].event.created_at.as_secs(), new);

        let rows = query_needs_action(&pool, community, &person_bytes, &[open], None, 50)
            .await
            .expect("needs action");
        assert_eq!(names(&rows), ["new_reminder", "old_approval"]);
        let rows = query_needs_action(&pool, community, &person_bytes, &[open], Some(floor), 50)
            .await
            .expect("needs action since");
        assert_eq!(names(&rows), ["new_reminder"]);
        let rows = query_needs_action(&pool, community, &person_bytes, &[], None, 50)
            .await
            .expect("needs action, no channels");
        assert!(rows.is_empty(), "every tagged row is in a channel");

        let rows = query_activity(&pool, community, &[open], None, 50)
            .await
            .expect("activity");
        assert_eq!(
            names(&rows),
            [
                "new_global",
                "new_job",
                "new_open",
                "old_global",
                "old_open"
            ]
        );
        let rows = query_activity(&pool, community, &[open], Some(floor), 50)
            .await
            .expect("activity since");
        assert_eq!(names(&rows), ["new_global", "new_job", "new_open"]);
        let rows = query_activity(&pool, community, &[], Some(floor), 50)
            .await
            .expect("activity, no channels");
        assert_eq!(names(&rows), ["new_global"]);
    }

    /// An empty accessible-channel list must return both encodings of "no channel" (NULL and the nil UUID),
    /// never an event of a channel the caller cannot read, and apply the floor.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn empty_channel_list_reads_both_global_encodings_only() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let hidden = insert_test_channel(&pool, community).await;
        let person = "05".repeat(32);
        let person_bytes = hex::decode(&person).expect("hex pubkey");
        let tag = || vec![Tag::parse(["p", person.as_str()]).unwrap()];
        let now = chrono::Utc::now().timestamp() as u64;
        let (old, new) = (now - 600, now - 60);
        let floor = DateTime::from_timestamp((now - 300) as i64, 0).expect("floor");

        for (name, channel, at) in [
            ("old_null", None, old),
            ("new_null", None, new),
            ("old_nil", Some(Uuid::nil()), old),
            ("new_nil", Some(Uuid::nil()), new),
            ("new_hidden", Some(hidden), new),
        ] {
            let event = store_feed_event_at(
                &pool,
                community,
                KIND_STREAM_MESSAGE,
                name,
                channel,
                tag(),
                Some(at),
            )
            .await;
            if channel.is_none() {
                // The insert path stores "no channel" as the nil UUID. Make
                // these two rows the SQL NULL encoding, so the test reads both.
                for sql in [
                    "UPDATE events SET channel_id = NULL \
                     WHERE community_id = $1 AND id = $2",
                    "UPDATE event_mentions SET channel_id = NULL \
                     WHERE community_id = $1 AND event_id = $2",
                ] {
                    let updated = sqlx::query(sql)
                        .bind(community.as_uuid())
                        .bind(event.id.as_bytes().as_slice())
                        .execute(&pool)
                        .await
                        .expect("store the channel as SQL NULL")
                        .rows_affected();
                    assert_eq!(updated, 1, "{name}: {sql}");
                }
            }
        }
        let null_rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE community_id = $1 AND channel_id IS NULL",
        )
        .bind(community.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("count NULL-channel events");
        assert_eq!(null_rows, 2, "the fixture must hold both encodings");
        let contents = |rows: Vec<StoredEvent>| {
            let mut contents: Vec<String> = rows.into_iter().map(|row| row.event.content).collect();
            contents.sort_unstable();
            contents
        };

        let rows = query_mentions(&pool, community, &person_bytes, &[], None, 50)
            .await
            .expect("mentions, no channels");
        assert_eq!(
            contents(rows),
            ["new_nil", "new_null", "old_nil", "old_null"]
        );
        let rows = query_mentions(&pool, community, &person_bytes, &[], Some(floor), 50)
            .await
            .expect("mentions, no channels, floor");
        assert_eq!(contents(rows), ["new_nil", "new_null"]);
        let rows = query_mentions(&pool, community, &person_bytes, &[], None, 1)
            .await
            .expect("mentions, no channels, limit");
        assert_eq!(rows.len(), 1);
        // The channel-list statement agrees once the hidden channel is listed.
        let rows = query_mentions(&pool, community, &person_bytes, &[hidden], Some(floor), 50)
            .await
            .expect("mentions with a channel");
        assert_eq!(contents(rows), ["new_hidden", "new_nil", "new_null"]);

        // The activity feed reads the same two encodings.
        let rows = query_activity(&pool, community, &[], None, 50)
            .await
            .expect("activity, no channels");
        assert_eq!(
            contents(rows),
            ["new_nil", "new_null", "old_nil", "old_null"]
        );
        let rows = query_activity(&pool, community, &[], Some(floor), 50)
            .await
            .expect("activity, no channels, floor");
        assert_eq!(contents(rows), ["new_nil", "new_null"]);
    }

    /// A NULL floor must read old rows through the `COALESCE` form, and a set
    /// floor must exclude them, for both feeds that take one.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_null_floor_reads_old_rows_and_a_set_floor_drops_them() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let person = "06".repeat(32);
        let person_bytes = hex::decode(&person).expect("hex pubkey");
        let tag = vec![Tag::parse(["p", person.as_str()]).unwrap()];
        let now = chrono::Utc::now().timestamp() as u64;
        let floor = DateTime::from_timestamp((now - 300) as i64, 0).expect("floor");
        for (name, at) in [("old", now - 600), ("new", now - 60)] {
            store_feed_event_at(
                &pool,
                community,
                KIND_STREAM_MESSAGE,
                name,
                None,
                tag.clone(),
                Some(at),
            )
            .await;
        }
        let activity = |floor| query_activity(&pool, community, &[], floor, 50);
        assert_eq!(activity(None).await.expect("activity").len(), 2);
        assert_eq!(activity(Some(floor)).await.expect("activity").len(), 1);
        let mentions = |floor| query_mentions(&pool, community, &person_bytes, &[], floor, 50);
        assert_eq!(mentions(None).await.expect("mentions").len(), 2);
        assert_eq!(mentions(Some(floor)).await.expect("mentions").len(), 1);
    }

    #[test]
    fn feed_statements_spell_the_channel_less_predicate() {
        assert!(TAGGED_EVENTS_SQL.contains(&crate::channel_less_sql("e.channel_id")));
        assert!(ACTIVITY_SQL.contains(&crate::channel_less_sql("channel_id")));
    }

    #[test]
    fn floors_are_non_null_comparisons_so_partitions_prune_under_a_generic_plan() {
        for sql in [TAGGED_EVENTS_SQL, ACTIVITY_SQL] {
            assert!(
                sql.contains("COALESCE($"),
                "floor must be a COALESCE: {sql}"
            );
            assert!(!sql.contains("IS NULL OR m.event_created_at"));
            assert!(!sql.contains("IS NULL OR created_at"));
        }
    }

    // -- Hex encoding of pubkey -----------------------------------------------

    #[test]
    fn pubkey_hex_encoding_is_lowercase() {
        let pubkey_bytes = vec![0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45];
        let hex = hex::encode(&pubkey_bytes);
        assert_eq!(hex, "abcdef012345");
        assert_eq!(hex, hex.to_lowercase());
    }

    #[test]
    fn pubkey_hex_encoding_32_byte_key() {
        let pubkey_bytes: Vec<u8> = (0u8..32).collect();
        let hex = hex::encode(&pubkey_bytes);
        assert_eq!(hex.len(), 64);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(hex, hex.to_lowercase());
    }

    #[test]
    fn pubkey_hex_encoding_all_zeros() {
        let pubkey_bytes = vec![0u8; 32];
        let hex = hex::encode(&pubkey_bytes);
        assert_eq!(hex, "0".repeat(64));
    }

    #[test]
    fn pubkey_hex_encoding_all_ff() {
        let pubkey_bytes = vec![0xFFu8; 32];
        let hex = hex::encode(&pubkey_bytes);
        assert_eq!(hex, "f".repeat(64));
    }

    // -- JSON tag format for tag matching -------------------------------------

    #[test]
    fn json_tag_format_for_p_tag_mention() {
        let pubkey_hex = "abc123def456".to_owned();
        let tag_json = serde_json::json!([["p", pubkey_hex]]).to_string();
        assert_eq!(tag_json, r#"[["p","abc123def456"]]"#);
    }

    #[test]
    fn json_tag_format_is_compact_not_pretty() {
        let pubkey_hex = "deadbeef".to_owned();
        let tag_json = serde_json::json!([["p", pubkey_hex]]).to_string();
        assert!(
            !tag_json.contains(' '),
            "tag JSON must be compact, got: {tag_json}"
        );
    }

    #[test]
    fn json_tag_format_p_tag_is_first_element() {
        let pubkey_hex = "aabbccdd".to_owned();
        let tag_json = serde_json::json!([["p", pubkey_hex]]).to_string();
        assert!(tag_json.starts_with(r#"[["p","#), "got: {tag_json}");
    }

    #[test]
    fn json_tag_format_round_trips_through_serde() {
        let pubkey_hex = "cafebabe00112233".to_owned();
        let tag_json = serde_json::json!([["p", pubkey_hex.clone()]]).to_string();
        let parsed: serde_json::Value = serde_json::from_str(&tag_json).unwrap();
        let outer = parsed.as_array().unwrap();
        assert_eq!(outer.len(), 1, "outer array must have exactly one element");
        let inner = outer[0].as_array().unwrap();
        assert_eq!(inner.len(), 2);
        assert_eq!(inner[0].as_str().unwrap(), "p");
        assert_eq!(inner[1].as_str().unwrap(), pubkey_hex);
    }

    // -- Kind number sets -----------------------------------------------------

    #[test]
    fn mentions_query_includes_stream_message_kind() {
        use buzz_core::kind::{
            KIND_FORUM_COMMENT, KIND_FORUM_POST, KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_V2,
        };
        let mention_kinds: &[u32] = &[
            KIND_STREAM_MESSAGE,
            KIND_STREAM_MESSAGE_V2,
            KIND_FORUM_POST,
            KIND_FORUM_COMMENT,
        ];

        assert!(
            mention_kinds.contains(&KIND_STREAM_MESSAGE),
            "stream message kind must be in mentions"
        );
        assert!(
            mention_kinds.contains(&KIND_STREAM_MESSAGE_V2),
            "stream message v2 kind must be in mentions"
        );
        assert!(
            mention_kinds.contains(&KIND_FORUM_POST),
            "forum post kind must be in mentions"
        );
        assert!(
            mention_kinds.contains(&KIND_FORUM_COMMENT),
            "forum comment kind must be in mentions"
        );
    }

    #[test]
    fn needs_action_query_includes_approval_and_reminder_kinds() {
        use buzz_core::kind::{KIND_STREAM_REMINDER, KIND_WORKFLOW_APPROVAL_REQUESTED};
        let needs_action_kinds: &[u32] = &[KIND_WORKFLOW_APPROVAL_REQUESTED, KIND_STREAM_REMINDER];

        assert!(
            needs_action_kinds.contains(&KIND_WORKFLOW_APPROVAL_REQUESTED),
            "approval request kind must be in needs_action"
        );
        assert!(
            needs_action_kinds.contains(&KIND_STREAM_REMINDER),
            "reminder kind must be in needs_action"
        );
    }

    #[test]
    fn activity_query_includes_agent_job_kinds() {
        use buzz_core::kind::{
            KIND_FORUM_POST, KIND_JOB_PROGRESS, KIND_JOB_REQUEST, KIND_JOB_RESULT,
            KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_V2,
        };
        let activity_kinds: &[u32] = &[
            KIND_STREAM_MESSAGE,
            KIND_STREAM_MESSAGE_V2,
            KIND_FORUM_POST,
            KIND_JOB_REQUEST,
            KIND_JOB_PROGRESS,
            KIND_JOB_RESULT,
        ];

        assert!(
            activity_kinds.contains(&KIND_JOB_REQUEST),
            "job request kind must be in activity"
        );
        assert!(
            activity_kinds.contains(&KIND_JOB_PROGRESS),
            "job progress kind must be in activity"
        );
        assert!(
            activity_kinds.contains(&KIND_JOB_RESULT),
            "job result kind must be in activity"
        );
        assert!(
            activity_kinds.contains(&KIND_STREAM_MESSAGE),
            "stream message kind must be in activity"
        );
        assert!(
            activity_kinds.contains(&KIND_FORUM_POST),
            "forum post kind must be in activity"
        );
    }

    #[test]
    fn activity_query_excludes_workflow_execution_kinds() {
        use buzz_core::kind::{
            KIND_FORUM_POST, KIND_JOB_PROGRESS, KIND_JOB_REQUEST, KIND_JOB_RESULT,
            KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_V2,
        };
        let activity_kinds: &[u32] = &[
            KIND_STREAM_MESSAGE,
            KIND_STREAM_MESSAGE_V2,
            KIND_FORUM_POST,
            KIND_JOB_REQUEST,
            KIND_JOB_PROGRESS,
            KIND_JOB_RESULT,
        ];

        use buzz_core::kind::{KIND_WORKFLOW_APPROVAL_DENIED, KIND_WORKFLOW_TRIGGERED};
        for kind in KIND_WORKFLOW_TRIGGERED..=KIND_WORKFLOW_APPROVAL_DENIED {
            assert!(
                !activity_kinds.contains(&kind),
                "workflow execution kind {kind} must NOT be in activity"
            );
        }
    }

    #[test]
    fn needs_action_kinds_do_not_overlap_with_activity_kinds() {
        use buzz_core::kind::{
            KIND_FORUM_POST, KIND_JOB_PROGRESS, KIND_JOB_REQUEST, KIND_JOB_RESULT,
            KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_V2, KIND_STREAM_REMINDER,
            KIND_WORKFLOW_APPROVAL_REQUESTED,
        };
        let needs_action_kinds: &[u32] = &[KIND_WORKFLOW_APPROVAL_REQUESTED, KIND_STREAM_REMINDER];
        let activity_kinds: &[u32] = &[
            KIND_STREAM_MESSAGE,
            KIND_STREAM_MESSAGE_V2,
            KIND_FORUM_POST,
            KIND_JOB_REQUEST,
            KIND_JOB_PROGRESS,
            KIND_JOB_RESULT,
        ];

        for kind in needs_action_kinds {
            assert!(
                !activity_kinds.contains(kind),
                "kind {kind} appears in both needs_action and activity -- check intent"
            );
        }
    }

    // -- Channel ID filtering logic -------------------------------------------

    #[test]
    fn channel_id_bytes_encoding_is_correct() {
        let channel_id = Uuid::parse_str("9a1657ac-f7aa-5db0-b632-d8bbeb6dfb50").unwrap();
        let bytes = channel_id.as_bytes().to_vec();
        assert_eq!(bytes.len(), 16);

        let recovered = Uuid::from_slice(&bytes).unwrap();
        assert_eq!(channel_id, recovered);
    }

    #[test]
    fn multiple_channel_ids_produce_distinct_byte_sequences() {
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();

        let bytes1 = id1.as_bytes().to_vec();
        let bytes2 = id2.as_bytes().to_vec();

        assert_ne!(bytes1, bytes2);
    }

    #[test]
    fn nil_uuid_channel_id_bytes_are_all_zeros() {
        let nil_id = Uuid::nil();
        let bytes = nil_id.as_bytes().to_vec();
        assert_eq!(bytes, vec![0u8; 16]);
    }

    #[test]
    fn activity_statement_scopes_the_tenant_and_keeps_global_events() {
        let sql = ACTIVITY_SQL;
        assert!(
            sql.contains("WHERE community_id = $1"),
            "activity feed must bind the tenant community: {sql}"
        );
        assert!(
            sql.contains(&format!(
                "({} OR channel_id = ANY($3))",
                crate::channel_less_sql("channel_id")
            )),
            "an empty accessible-channel list must mean global-only, never every tenant channel: {sql}"
        );
        assert!(
            !sql.contains("channel_id IN"),
            "the accessible-channel filter is one array bind, not an IN list: {sql}"
        );
    }

    #[test]
    fn tagged_events_statement_is_tenant_scoped_and_joins_mentions_by_composite_key() {
        let sql = TAGGED_EVENTS_SQL;
        assert!(
            sql.contains("INNER JOIN event_mentions m ON e.community_id = m.community_id AND e.id = m.event_id"),
            "mentions must join event_mentions on the composite tenant/event key: {sql}"
        );
        assert!(
            sql.contains("AND e.id = m.event_id AND e.created_at = m.event_created_at"),
            "mentions must carry the mention's created_at so each probe prunes to one events partition: {sql}"
        );
        assert!(
            sql.contains("WHERE e.community_id = $1"),
            "feed must scope events to the tenant community: {sql}"
        );
        assert!(
            sql.contains("AND m.community_id = $1"),
            "feed must also bind event_mentions.community_id: {sql}"
        );
    }

    #[test]
    fn feed_kind_lists_cover_git_roots_and_comments() {
        for kind in [KIND_GIT_PULL_REQUEST, KIND_GIT_ISSUE, KIND_TEXT_NOTE] {
            assert!(
                MENTION_KINDS.contains(&kind),
                "mentions feed must include kind {kind}"
            );
        }
    }

    #[test]
    fn channel_id_list_with_single_entry() {
        let channel_id = Uuid::new_v4();
        let accessible = [channel_id];
        assert_eq!(accessible.len(), 1);
        let bytes = accessible[0].as_bytes().to_vec();
        assert_eq!(bytes.len(), 16);
    }

    #[test]
    fn channel_id_list_with_multiple_entries_are_distinct() {
        let ids: Vec<Uuid> = (0..5).map(|_| Uuid::new_v4()).collect();
        assert_eq!(ids.len(), 5);

        let byte_seqs: Vec<Vec<u8>> = ids.iter().map(|id| id.as_bytes().to_vec()).collect();
        let unique: std::collections::HashSet<Vec<u8>> = byte_seqs.into_iter().collect();
        assert_eq!(unique.len(), 5, "all channel IDs must be distinct");
    }

    /// `insert_mentions` must index every p-tag even past Postgres's
    /// bind-parameter statement cap.
    ///
    /// A multi-row INSERT binds 6 parameters per p-tag, so a single statement
    /// tops out at ~10.9k rows against the 65,535-parameter limit.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn insert_mentions_indexes_p_tags_past_bind_parameter_cap() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = insert_test_channel(&pool, community).await;

        // 11,000 rows x 6 binds = 66,000 > 65,535: overflows a single statement.
        let mention_count = 11_000usize;
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             SELECT $1, $2, decode(lpad(to_hex(n), 64, '0'), 'hex'), 'member' \
             FROM generate_series(1, $3) n",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(mention_count as i64)
        .execute(&pool)
        .await
        .expect("insert canonical roster members");
        let tags: Vec<Tag> = (1..=mention_count)
            .map(|n| Tag::parse(["p", &format!("{n:064x}"), "", "member"]).expect("p tag"))
            .collect();
        let event = store_feed_event(
            &pool,
            community,
            KIND_STREAM_MESSAGE,
            "",
            Some(channel),
            tags,
        )
        .await;

        let indexed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM event_mentions WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(&pool)
        .await
        .expect("count indexed mentions");
        assert_eq!(
            indexed as usize, mention_count,
            "every p-tag must land in event_mentions"
        );
    }
}
