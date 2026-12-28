//! Repair on read: shared rows that are missing, behind the event log, or
//! name a deleted message are rebuilt from stored history before they are
//! returned. A first page and a `since` read check every row of the person's
//! list; a read of named rows checks those rows.

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Row as _};
use uuid::Uuid;

use super::{
    attention::{earns_attention_sql, is_person_sql},
    model::{COMMIT_SKEW_SECONDS, FILL_SCAN, HORIZON_SECONDS, LATE_ARRIVAL, PREVIEW_CHARS},
    writer::{channel_merge_sql, not_future, thread_merge_sql},
};
use crate::{
    observability,
    store::{channel::legacy_channel_type_sql, personal_read::ELIGIBLE_KINDS},
    Db, Result,
};

/// Rows rebuilt per transaction.
const FILL_BATCH: usize = 64;
/// Most channels, and most threads, one read finds wanting. A bound on the
/// query, far above what one person has; time is what limits the rebuild.
const MAX_WANTING: i64 = 4096;
/// How long one read spends rebuilding. A batch that starts within it
/// finishes; rows not reached are served as stored (a conversation without
/// its preview, placed by its creation time) and the next read continues.
const REBUILD_BUDGET: std::time::Duration = std::time::Duration::from_millis(2500);
/// Most of a person's live threads one read checks for a stale row, the ones
/// they follow and then the most recently engaged first. A missing row is
/// looked for in every listed thread: it is one key lookup, and without it
/// the thread is not listed at all, so a cap there would hide the same
/// threads on every read.
const MAX_THREAD_PROBES: i64 = 512;
/// Rebuilds running at once in one relay process, and how long a read waits
/// for a turn. Rebuilding takes writer connections that message writes need
/// more.
const REPAIRS_AT_ONCE: usize = 4;
const REPAIR_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

/// Channels and threads [`Db::warm_activity`] reads per step, and how often
/// it tries a batch that lost a row to a concurrent write.
const WARM_PAGE: i64 = 1024;
const WARM_ATTEMPTS: u8 = 4;
/// The span of history one step of the thread pass covers.
const WARM_WINDOW_HOURS: i64 = 24;

/// Freshness status of a channel row `h` of channel `c`:
/// - `1`: needs a full rebuild (missing, behind `seen_at`, a newer eligible
///   head/other or missed eligible person message in the last [`FILL_SCAN`]
///   events within [`LATE_ARRIVAL`], or names a deleted message/edit).
/// - `2`: current row whose `person_checked_at` watermark can advance directly
///   using the surviving `h.head_received_at` and [`COMMIT_SKEW_SECONDS`]
///   overlap without a locked rebuild.
/// - `0`: current and nothing to advance.
///
/// The fast path (cutover unset, human-led row, or already-checked agent row)
/// runs the same arrival probe as before without materializing CTEs or touching
/// `users`. On an unchecked agent-topped row with cutover set, a single
/// [`FILL_SCAN`] scan checks each distinct author in `users` once and checks
/// timeline/attention eligibility before requesting a rebuild, so agent-only
/// rows and non-eligible thread replies never trigger locked rebuilds and
/// advance `person_checked_at` after one pass.
fn channel_wanting_status(missing_other: &str, cutover: &str) -> String {
    let person_floor = format!(
        "GREATEST(COALESCE(h.person_received_at, '-infinity'), \
            COALESCE(h.person_checked_at, '-infinity'), {cutover})"
    );
    let not_thread_reply = "NOT EXISTS (SELECT 1 FROM thread_metadata tm \
        WHERE tm.community_id = c.community_id \
            AND tm.event_created_at = n.created_at AND tm.event_id = n.id \
            AND NOT (tm.depth = 0 OR (tm.depth = 1 AND tm.broadcast)) \
        OFFSET 0)";
    format!(
        "CASE
    WHEN h.channel_id IS NULL
        OR EXISTS (SELECT 1 FROM events n
            WHERE n.community_id = c.community_id AND n.channel_id = c.id
                AND n.created_at > COALESCE(h.seen_at, '-infinity')
                AND n.created_at <= clock_timestamp())
        OR (h.head_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM events e
            WHERE e.community_id = h.community_id AND e.created_at = h.head_created_at
                AND e.id = h.head_id AND e.deleted_at IS NULL))
        OR (h.head_edit_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM events e
            WHERE e.community_id = h.community_id AND e.created_at = h.head_edit_at
                AND e.id = h.head_edit_id AND e.deleted_at IS NULL))
        OR (h.other_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM events e
            WHERE e.community_id = h.community_id AND e.created_at = h.other_created_at
                AND e.id = h.other_id AND e.deleted_at IS NULL))
        OR ({cutover} IS NOT NULL
            AND h.person_id IS NOT NULL
            AND h.person_received_at > {cutover}
            AND h.person_id IS DISTINCT FROM h.head_id
            AND h.person_id IS DISTINCT FROM h.other_id
            AND NOT EXISTS (SELECT 1 FROM events e
            WHERE e.community_id = h.community_id AND e.created_at = h.person_created_at
                AND e.id = h.person_id AND e.deleted_at IS NULL))
    THEN 1
    WHEN {cutover} IS NOT NULL
        AND h.seen_at IS NOT NULL
        AND h.head_received_at > {person_floor}
    THEN (
        WITH live AS MATERIALIZED (
            SELECT id, created_at, received_at, pubkey, tags
            FROM (
                SELECT id, created_at, received_at, pubkey, kind, deleted_at, tags
                FROM events
                WHERE community_id = c.community_id AND channel_id = c.id
                    AND created_at > h.seen_at - {LATE_ARRIVAL}
                ORDER BY created_at DESC, id LIMIT {FILL_SCAN}
            ) n
            WHERE n.kind IN ({kinds}) AND n.deleted_at IS NULL
        ),
        person_candidates AS MATERIALIZED (
            SELECT id, created_at, received_at, pubkey, tags
            FROM live
            WHERE received_at > {person_floor} AND received_at <= h.head_received_at
        ),
        real_people AS MATERIALIZED (
            SELECT a.pubkey
            FROM (SELECT DISTINCT pubkey FROM person_candidates) a
            WHERE {is_person}
        )
        SELECT CASE
            WHEN EXISTS (
                SELECT 1 FROM (
                    SELECT n.id, n.created_at, n.tags FROM live n
                    WHERE n.received_at > COALESCE(h.head_received_at, '-infinity')
                        OR (n.pubkey <> h.head_pubkey
                            AND (n.received_at > h.other_received_at{missing_other}))
                    OFFSET 0
                ) n
                WHERE CASE WHEN {not_thread_reply} THEN {earns} ELSE false END
            ) THEN 1
            WHEN EXISTS (SELECT 1 FROM real_people)
                AND EXISTS (
                    SELECT 1 FROM (
                        SELECT n.id, n.created_at, n.tags
                        FROM real_people p
                        JOIN person_candidates n ON n.pubkey = p.pubkey
                        OFFSET 0
                    ) n
                    WHERE CASE WHEN {not_thread_reply} THEN {earns} ELSE false END
                ) THEN 1
            WHEN LEAST(h.head_received_at, statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds') > {person_floor}
                AND (h.head_received_at <= statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds'
                    OR EXISTS (
                        SELECT 1 FROM person_candidates n
                        WHERE n.received_at <= statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds'
                    ))
            THEN 2
            ELSE 0
        END
    )
    WHEN EXISTS (SELECT 1 FROM (
            SELECT id, created_at, received_at, pubkey, kind, deleted_at, tags FROM events
            WHERE community_id = c.community_id AND channel_id = c.id
                AND created_at > h.seen_at - {LATE_ARRIVAL}
            ORDER BY created_at DESC, id LIMIT {FILL_SCAN}
        ) n
        WHERE (n.received_at > COALESCE(h.head_received_at, '-infinity')
                OR (n.pubkey <> h.head_pubkey
                    AND (n.received_at > h.other_received_at{missing_other})))
            AND n.kind IN ({kinds}) AND n.deleted_at IS NULL
            AND CASE WHEN {not_thread_reply} THEN {earns} ELSE false END)
    THEN 1
    ELSE 0
END",
        kinds = eligible_sql(),
        earns = earns_attention_sql("n.tags"),
        is_person = is_person_sql("c.community_id", "a.pubkey"),
    )
}

/// Freshness status of a thread row `h` of thread `root` in `channel`
/// (community `$1`): the same `0`/`1`/`2` contract as
/// [`channel_wanting_status`], over the thread's newest [`FILL_SCAN`] replies.
fn thread_wanting_status(root: &str, channel: &str, missing_other: &str, cutover: &str) -> String {
    let person_floor = format!(
        "GREATEST(COALESCE(h.person_received_at, '-infinity'), \
            COALESCE(h.person_checked_at, '-infinity'), {cutover})"
    );
    format!(
        "CASE
    WHEN h.root_id IS NULL
        OR EXISTS (SELECT 1 FROM thread_metadata n
            WHERE n.community_id = $1 AND n.root_event_id = {root}
                AND n.event_created_at > COALESCE(h.seen_at, '-infinity')
                AND n.event_created_at <= clock_timestamp())
        OR (h.activity_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM events e
            WHERE e.community_id = $1 AND e.created_at = h.activity_created_at
                AND e.id = h.activity_id AND e.deleted_at IS NULL))
        OR (h.other_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM events e
            WHERE e.community_id = $1 AND e.created_at = h.other_created_at
                AND e.id = h.other_id AND e.deleted_at IS NULL AND {earns}))
        OR ({cutover} IS NOT NULL
            AND h.person_id IS NOT NULL
            AND h.person_received_at > {cutover}
            AND h.person_id IS DISTINCT FROM h.activity_id
            AND h.person_id IS DISTINCT FROM h.other_id
            AND NOT EXISTS (SELECT 1 FROM events e
            WHERE e.community_id = $1 AND e.created_at = h.person_created_at
                AND e.id = h.person_id AND e.deleted_at IS NULL))
    THEN 1
    WHEN {cutover} IS NOT NULL
        AND h.seen_at IS NOT NULL
        AND h.activity_at > {person_floor}
    THEN (
        WITH live AS MATERIALIZED (
            SELECT e.id, e.created_at, e.received_at, e.pubkey, e.tags
            FROM (
                SELECT event_id, event_created_at FROM thread_metadata
                WHERE community_id = $1 AND root_event_id = {root}
                    AND event_created_at > h.seen_at - {LATE_ARRIVAL}
                ORDER BY event_created_at DESC, event_id LIMIT {FILL_SCAN}
            ) n
            JOIN events e ON e.community_id = $1 AND e.created_at = n.event_created_at
                AND e.id = n.event_id
            WHERE e.kind IN ({kinds}) AND e.deleted_at IS NULL AND e.channel_id = {channel}
        ),
        person_candidates AS MATERIALIZED (
            SELECT id, created_at, received_at, pubkey, tags
            FROM live
            WHERE received_at > {person_floor} AND received_at <= h.activity_at
        ),
        real_people AS MATERIALIZED (
            SELECT a.pubkey
            FROM (SELECT DISTINCT pubkey FROM person_candidates) a
            WHERE {is_person}
        )
        SELECT CASE
            WHEN EXISTS (
                SELECT 1 FROM (
                    SELECT tags FROM live e
                    WHERE e.received_at > COALESCE(h.activity_at, '-infinity')
                        OR (e.pubkey <> h.activity_pubkey
                            AND (e.received_at > h.other_received_at{missing_other}))
                    OFFSET 0
                ) e
                WHERE {earns}
            ) THEN 1
            WHEN EXISTS (SELECT 1 FROM real_people)
                AND EXISTS (
                    SELECT 1 FROM (
                        SELECT e.tags
                        FROM real_people p
                        JOIN person_candidates e ON e.pubkey = p.pubkey
                        OFFSET 0
                    ) e
                    WHERE {earns}
                ) THEN 1
            WHEN LEAST(h.activity_at, statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds') > {person_floor}
                AND (h.activity_at <= statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds'
                    OR EXISTS (
                        SELECT 1 FROM person_candidates e
                        WHERE e.received_at <= statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds'
                    ))
            THEN 2
            ELSE 0
        END
    )
    WHEN EXISTS (SELECT 1 FROM (
            SELECT event_id, event_created_at FROM thread_metadata
            WHERE community_id = $1 AND root_event_id = {root}
                AND event_created_at > h.seen_at - {LATE_ARRIVAL}
            ORDER BY event_created_at DESC, event_id LIMIT {FILL_SCAN}
        ) n
        JOIN events e ON e.community_id = $1 AND e.created_at = n.event_created_at
            AND e.id = n.event_id
        WHERE (e.received_at > COALESCE(h.activity_at, '-infinity')
                OR (e.pubkey <> h.activity_pubkey
                    AND (e.received_at > h.other_received_at{missing_other})))
            AND e.kind IN ({kinds}) AND e.deleted_at IS NULL AND e.channel_id = {channel}
            AND {earns})
    THEN 1
    ELSE 0
END",
        kinds = eligible_sql(),
        earns = earns_attention_sql("e.tags"),
        is_person = is_person_sql("$1", "a.pubkey"),
    )
}

/// [`ELIGIBLE_KINDS`] as an SQL list. Constants, so safe to inline.
fn eligible_sql() -> String {
    ELIGIBLE_KINDS.map(|kind| kind.to_string()).join(", ")
}

/// What [`Db::warm_activity`] rebuilt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Warmed {
    /// Conversation rows rebuilt.
    pub channels: u64,
    /// Thread rows rebuilt.
    pub threads: u64,
    /// Rows left as they were because their batch kept failing. A read
    /// rebuilds them, and so does another run.
    pub skipped: u64,
}

/// A current channel row whose `person_checked_at` watermark can advance
/// without a full rebuild.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CheckedChannel {
    pub(super) channel_id: Uuid,
    pub(super) checked_at: DateTime<Utc>,
    pub(super) seen_at: DateTime<Utc>,
}

/// A current thread row whose `person_checked_at` watermark can advance
/// without a full rebuild.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CheckedThread {
    pub(super) root_id: Vec<u8>,
    pub(super) checked_at: DateTime<Utc>,
    pub(super) seen_at: DateTime<Utc>,
}

/// Result of probing a person's channels: those needing a full rebuild, and
/// current rows whose `person_checked_at` can advance directly.
#[derive(Debug, Default)]
pub(super) struct ChannelProbe {
    pub(super) rebuild: Vec<Uuid>,
    pub(super) checked: Vec<CheckedChannel>,
}

/// Result of probing a person's threads: those needing a full rebuild, and
/// current rows whose `person_checked_at` can advance directly.
#[derive(Debug, Default)]
pub(super) struct ThreadProbe {
    pub(super) rebuild: Vec<(Uuid, Vec<u8>)>,
    pub(super) checked: Vec<CheckedThread>,
}

/// Shared rows a read found wanting: either needing a full rebuild, or current
/// rows whose `person_checked_at` watermark can advance directly.
#[derive(Debug, Default)]
pub(super) struct Wanting {
    pub(super) channels: Vec<Uuid>,
    /// `(channel, thread root)`.
    pub(super) threads: Vec<(Uuid, Vec<u8>)>,
    pub(super) checked_channels: Vec<CheckedChannel>,
    pub(super) checked_threads: Vec<CheckedThread>,
}

impl Wanting {
    pub(super) fn is_empty(&self) -> bool {
        !self.has_rebuilds() && !self.has_checked()
    }

    pub(super) fn has_rebuilds(&self) -> bool {
        !self.channels.is_empty() || !self.threads.is_empty()
    }

    pub(super) fn has_checked(&self) -> bool {
        !self.checked_channels.is_empty() || !self.checked_threads.is_empty()
    }
}

/// Probe the person's joined channels for rows needing a full rebuild or a
/// lightweight `person_checked_at` watermark advance; `only` restricts the
/// check to those channels.
pub(super) async fn probe_channels(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8; 32],
    only: Option<&[Uuid]>,
    human_unread_since: Option<DateTime<Utc>>,
) -> Result<ChannelProbe> {
    // scope-lint: manual: cm, c, h, f, a on community_id = $1; channel_wanting_status() probes key on c.community_id
    let missing_other = " OR (h.other_received_at IS NULL AND h.head_pubkey = $2 \
        AND n.received_at > GREATEST(\
            COALESCE((SELECT f.through_timestamp FROM personal_read_frontiers f \
                WHERE f.community_id = $1 AND f.actor = $2 \
                    AND f.channel_id = c.id AND f.root_id = ''::bytea), '-infinity'), \
            COALESCE((SELECT a.started_at FROM personal_read_accounts a \
                WHERE a.community_id = $1 AND a.actor = $2), 'infinity')))";
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT c.id, probe.status,
                CASE WHEN probe.status = 2
                    THEN LEAST(h.head_received_at,
                        statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds')
                END AS checked_at,
                h.seen_at
            FROM channel_members cm
            JOIN channels c ON c.community_id = cm.community_id AND c.id = cm.channel_id
            LEFT JOIN channel_heads h ON h.community_id = c.community_id AND h.channel_id = c.id
            CROSS JOIN LATERAL (
                SELECT ({wanting})::smallint AS status OFFSET 0
            ) probe
            WHERE cm.community_id = $1 AND cm.pubkey = $2 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
                AND c.deleted_at IS NULL AND {legacy}
                AND ($3::uuid[] IS NULL OR c.id = ANY($3))
                AND probe.status > 0
            ORDER BY c.id LIMIT $4"#,
        wanting = channel_wanting_status(missing_other, "$5::timestamptz"),
        legacy = legacy_channel_type_sql("c.channel_type"),
    )))
    .bind(community.as_uuid())
    .bind(actor.as_slice())
    .bind(only)
    .bind(MAX_WANTING)
    .bind(human_unread_since)
    .fetch_all(&mut *conn)
    .await?;
    let mut result = ChannelProbe::default();
    for row in &rows {
        let id: Uuid = row.try_get("id")?;
        let status: i16 = row.try_get("status")?;
        if status == 1 {
            result.rebuild.push(id);
        } else if let (Some(checked_at), Some(seen_at)) = (
            row.try_get::<Option<DateTime<Utc>>, _>("checked_at")?,
            row.try_get::<Option<DateTime<Utc>>, _>("seen_at")?,
        ) {
            result.checked.push(CheckedChannel {
                channel_id: id,
                checked_at,
                seen_at,
            });
        }
    }
    Ok(result)
}

/// The person's joined channels whose shared row needs a full rebuild; `only`
/// restricts the check to those channels.
#[cfg(test)]
pub(super) async fn wanting_channels(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8; 32],
    only: Option<&[Uuid]>,
    human_unread_since: Option<DateTime<Utc>>,
) -> Result<Vec<Uuid>> {
    Ok(
        probe_channels(conn, community, actor, only, human_unread_since)
            .await?
            .rebuild,
    )
}

/// Probe the person's listed threads for rows needing a full rebuild or a
/// lightweight `person_checked_at` watermark advance; `only` restricts the
/// check to those roots.
pub(super) async fn probe_threads(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8; 32],
    only: Option<&[Vec<u8>]>,
    human_unread_since: Option<DateTime<Utc>>,
) -> Result<ThreadProbe> {
    // scope-lint: manual: f, cm, c, h, a on community_id = $1; thread_wanting_status() probes bind community_id = $1
    let missing_other = " OR (h.other_received_at IS NULL AND h.activity_pubkey = $2 \
        AND e.received_at > GREATEST(\
            COALESCE(f.through_timestamp, '-infinity'), \
            COALESCE((SELECT a.started_at FROM personal_read_accounts a \
                WHERE a.community_id = $1 AND a.actor = $2), 'infinity')))";
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT f.channel_id, f.root_id, probe.status,
                CASE WHEN probe.status = 2
                    THEN LEAST(h.activity_at,
                        statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds')
                END AS checked_at,
                h.seen_at
            FROM (
                SELECT f.channel_id, f.root_id, f.through_timestamp,
                    row_number() OVER (ORDER BY (f.state = 'followed') DESC,
                        f.engaged_at DESC NULLS LAST) AS probe_rank
                FROM personal_read_frontiers f
                -- Ranked only among threads the read lists, so a left or
                -- deleted channel's threads take no probe and are not rebuilt.
                JOIN channel_members cm ON cm.community_id = $1 AND cm.channel_id = f.channel_id
                    AND cm.pubkey = $2 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
                JOIN channels c ON c.community_id = $1 AND c.id = f.channel_id
                    AND c.deleted_at IS NULL AND {legacy}
                WHERE f.community_id = $1 AND f.actor = $2 AND f.root_id <> ''::bytea
                    AND (f.state <> 'default' OR f.marked_unread
                        OR f.engaged_at >= clock_timestamp() - make_interval(secs => $5))
                    AND ($3::bytea[] IS NULL OR f.root_id = ANY($3))
            ) f
            LEFT JOIN thread_heads h ON h.community_id = $1 AND h.root_id = f.root_id
            CROSS JOIN LATERAL (
                SELECT (CASE WHEN h.root_id IS NULL THEN 1
                    WHEN f.probe_rank <= $6 THEN {wanting}
                    ELSE 0 END)::smallint AS status OFFSET 0
            ) probe
            WHERE probe.status > 0
            ORDER BY f.channel_id, f.root_id LIMIT $4"#,
        wanting = thread_wanting_status(
            "f.root_id",
            "f.channel_id",
            missing_other,
            "$7::timestamptz"
        ),
        legacy = legacy_channel_type_sql("c.channel_type"),
    )))
    .bind(community.as_uuid())
    .bind(actor.as_slice())
    .bind(only)
    .bind(MAX_WANTING)
    .bind(HORIZON_SECONDS as f64)
    .bind(MAX_THREAD_PROBES)
    .bind(human_unread_since)
    .fetch_all(&mut *conn)
    .await?;
    let mut result = ThreadProbe::default();
    for row in &rows {
        let channel_id: Uuid = row.try_get("channel_id")?;
        let root_id: Vec<u8> = row.try_get("root_id")?;
        let status: i16 = row.try_get("status")?;
        if status == 1 {
            result.rebuild.push((channel_id, root_id));
        } else if let (Some(checked_at), Some(seen_at)) = (
            row.try_get::<Option<DateTime<Utc>>, _>("checked_at")?,
            row.try_get::<Option<DateTime<Utc>>, _>("seen_at")?,
        ) {
            result.checked.push(CheckedThread {
                root_id,
                checked_at,
                seen_at,
            });
        }
    }
    Ok(result)
}

/// The person's listed threads whose shared row needs a full rebuild; `only`
/// restricts the check to those roots.
#[cfg(test)]
pub(super) async fn wanting_threads(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8; 32],
    only: Option<&[Vec<u8>]>,
    human_unread_since: Option<DateTime<Utc>>,
) -> Result<Vec<(Uuid, Vec<u8>)>> {
    Ok(
        probe_threads(conn, community, actor, only, human_unread_since)
            .await?
            .rebuild,
    )
}

impl Db {
    /// Rebuild the rows a read found wanting, and advance `person_checked_at`
    /// on current rows whose freshness probe already verified no missed person
    /// message exists. Best effort and bounded: when it cannot run or fails,
    /// the read serves what is stored (a deleted message is never returned)
    /// and the next read tries again.
    pub(super) async fn repair_activity(&self, community: CommunityId, wanting: &Wanting) {
        static REPAIRS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(REPAIRS_AT_ONCE);
        let deadline = tokio::time::Instant::now() + REBUILD_BUDGET;
        if !wanting.has_rebuilds() {
            // Watermark-only advance: never wait on the repair semaphore or row
            // locks. If all repair slots are busy, skip silently and let a
            // later read advance `person_checked_at`.
            let Ok(_turn) = REPAIRS.try_acquire() else {
                return;
            };
            if let Ok(Err(error)) = tokio::time::timeout_at(
                deadline,
                self.advance_checked(community, wanting, deadline),
            )
            .await
            {
                tracing::debug!(error_kind = %error.kind(), %community, "activity person_checked_at not advanced");
            }
            return;
        }
        let repaired = match tokio::time::timeout(REPAIR_WAIT, REPAIRS.acquire()).await {
            // A batch still running at the deadline is abandoned and rolls
            // back, so a slow statement cannot outlast the budget.
            Ok(Ok(_turn)) => {
                match tokio::time::timeout_at(deadline, self.rebuild(community, wanting, deadline))
                    .await
                {
                    Ok(Ok(true)) => {
                        if wanting.has_checked() {
                            let _ = tokio::time::timeout_at(
                                deadline,
                                self.advance_checked(community, wanting, deadline),
                            )
                            .await;
                        }
                        Ok(true)
                    }
                    Ok(rebuilt) => rebuilt.map_err(|error| error.kind()),
                    Err(_) => Ok(false),
                }
            }
            _ => Err("no turn".to_owned()),
        };
        match repaired {
            Ok(true) => {}
            Ok(false) => {
                metrics::counter!("buzz_db_activity_repairs_unfinished_total").increment(1);
            }
            Err(kind) => {
                metrics::counter!("buzz_db_activity_repairs_skipped_total").increment(1);
                tracing::debug!(error_kind = %kind, %community, "activity rows not rebuilt");
            }
        }
    }

    /// Advance `person_checked_at` on current rows without a full rebuild.
    /// Locks in primary-key order with `SKIP LOCKED`, re-checks `seen_at` and
    /// `head_received_at`/`activity_at` under the lock so concurrent distrust
    /// or deletion cannot be overwritten, and never bumps `updated_at`.
    async fn advance_checked(
        &self,
        community: CommunityId,
        wanting: &Wanting,
        deadline: tokio::time::Instant,
    ) -> Result<()> {
        let mut channels = wanting.checked_channels.clone();
        channels.sort_by_key(|c| c.channel_id);
        for batch in channels.chunks(FILL_BATCH) {
            if tokio::time::Instant::now() >= deadline {
                return Ok(());
            }
            let ids: Vec<Uuid> = batch.iter().map(|c| c.channel_id).collect();
            let checked_ats: Vec<DateTime<Utc>> = batch.iter().map(|c| c.checked_at).collect();
            let seen_ats: Vec<DateTime<Utc>> = batch.iter().map(|c| c.seen_at).collect();
            let mut tx = self.begin_repair(community).await?;
            sqlx::query(
                "UPDATE channel_heads h \
                 SET person_checked_at = GREATEST(h.person_checked_at, locked.checked_at) \
                 FROM ( \
                     SELECT h.channel_id, t.checked_at \
                     FROM unnest($2::uuid[], $3::timestamptz[], $4::timestamptz[]) \
                         AS t(channel_id, checked_at, seen_at) \
                     JOIN channel_heads h \
                         ON h.community_id = $1 AND h.channel_id = t.channel_id \
                     WHERE h.seen_at IS NOT NULL \
                         AND h.seen_at >= t.seen_at \
                         AND h.head_received_at IS NOT NULL \
                         AND h.head_received_at >= t.checked_at \
                         AND (h.person_checked_at IS NULL OR h.person_checked_at < t.checked_at) \
                     ORDER BY h.channel_id \
                     FOR UPDATE OF h SKIP LOCKED \
                 ) locked \
                 WHERE h.community_id = $1 AND h.channel_id = locked.channel_id",
            )
            .bind(community.as_uuid())
            .bind(&ids)
            .bind(&checked_ats)
            .bind(&seen_ats)
            .execute(tx.conn())
            .await?;
            tx.commit().await?;
        }
        let mut threads = wanting.checked_threads.clone();
        threads.sort_by(|a, b| a.root_id.cmp(&b.root_id));
        for batch in threads.chunks(FILL_BATCH) {
            if tokio::time::Instant::now() >= deadline {
                return Ok(());
            }
            let roots: Vec<Vec<u8>> = batch.iter().map(|t| t.root_id.clone()).collect();
            let checked_ats: Vec<DateTime<Utc>> = batch.iter().map(|t| t.checked_at).collect();
            let seen_ats: Vec<DateTime<Utc>> = batch.iter().map(|t| t.seen_at).collect();
            let mut tx = self.begin_repair(community).await?;
            sqlx::query(
                "UPDATE thread_heads h \
                 SET person_checked_at = GREATEST(h.person_checked_at, locked.checked_at) \
                 FROM ( \
                     SELECT h.root_id, t.checked_at \
                     FROM unnest($2::bytea[], $3::timestamptz[], $4::timestamptz[]) \
                         AS t(root_id, checked_at, seen_at) \
                     JOIN thread_heads h \
                         ON h.community_id = $1 AND h.root_id = t.root_id \
                     WHERE h.seen_at IS NOT NULL \
                         AND h.seen_at >= t.seen_at \
                         AND h.activity_at IS NOT NULL \
                         AND h.activity_at >= t.checked_at \
                         AND (h.person_checked_at IS NULL OR h.person_checked_at < t.checked_at) \
                     ORDER BY h.root_id \
                     FOR UPDATE OF h SKIP LOCKED \
                 ) locked \
                 WHERE h.community_id = $1 AND h.root_id = locked.root_id",
            )
            .bind(community.as_uuid())
            .bind(&roots)
            .bind(&checked_ats)
            .bind(&seen_ats)
            .execute(tx.conn())
            .await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// Each batch is its own admitted transaction. Returns whether every row
    /// was rebuilt before `deadline`.
    async fn rebuild(
        &self,
        community: CommunityId,
        wanting: &Wanting,
        deadline: tokio::time::Instant,
    ) -> Result<bool> {
        for batch in wanting.channels.chunks(FILL_BATCH) {
            if tokio::time::Instant::now() >= deadline {
                return Ok(false);
            }
            let mut tx = self.begin_repair(community).await?;
            // Take every row first, creating missing ones, in channel order.
            // An edit stored from here on waits for this transaction, and
            // one stored before is visible to the scan.
            sqlx::query(
                "INSERT INTO channel_heads AS h (community_id, channel_id, updated_at) \
                 SELECT $1, c.id, clock_timestamp() \
                 FROM unnest($2::uuid[]) AS c(id) ORDER BY c.id \
                 ON CONFLICT (community_id, channel_id) DO UPDATE \
                    SET updated_at = h.updated_at",
            )
            .bind(community.as_uuid())
            .bind(batch)
            .execute(tx.conn())
            .await?;
            // Only while the row still names the deleted head or edit: a
            // message stored since then, or another reader, already replaced
            // it. An edit can only be newer, so a deleted one clears the head
            // and the fill installs it again with its latest live edit, or
            // with none.
            sqlx::query(
                "UPDATE channel_heads h SET head_id = NULL, head_created_at = NULL, \
                    head_received_at = NULL, head_pubkey = NULL, head_text = NULL, \
                    head_edit_at = NULL, head_edit_id = NULL, updated_at = clock_timestamp() \
                 WHERE h.community_id = $1 AND h.channel_id = ANY($2) AND h.head_id IS NOT NULL \
                    AND (NOT EXISTS (SELECT 1 FROM events e \
                        WHERE e.community_id = $1 AND e.created_at = h.head_created_at \
                            AND e.id = h.head_id AND e.deleted_at IS NULL) \
                    OR (h.head_edit_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM events e \
                        WHERE e.community_id = $1 AND e.created_at = h.head_edit_at \
                            AND e.id = h.head_edit_id AND e.deleted_at IS NULL)))",
            )
            .bind(community.as_uuid())
            .bind(batch)
            .execute(tx.conn())
            .await?;
            // `other` is only defined next to a head, so it goes with a cleared
            // one. When only `other` was deleted the head stays: the fill may
            // not reach back far enough to find it again.
            sqlx::query(
                "UPDATE channel_heads h SET other_id = NULL, other_created_at = NULL, \
                    other_received_at = NULL, updated_at = clock_timestamp() \
                 WHERE h.community_id = $1 AND h.channel_id = ANY($2) AND h.other_id IS NOT NULL \
                    AND (h.head_id IS NULL OR NOT EXISTS (SELECT 1 FROM events e \
                        WHERE e.community_id = $1 AND e.created_at = h.other_created_at \
                            AND e.id = h.other_id AND e.deleted_at IS NULL))",
            )
            .bind(community.as_uuid())
            .bind(batch)
            .execute(tx.conn())
            .await?;
            // Deleting an agent head does not clear `person_*`. Only when
            // `person_id` itself is deleted do we clear it and mark `seen_at`
            // unverified so `fill_channels` records its bounded scan floor.
            sqlx::query(
                "UPDATE channel_heads h SET person_id = NULL, person_created_at = NULL, \
                    person_received_at = NULL, person_known_from = NULL, \
                    person_checked_at = NULL, seen_at = NULL, \
                    updated_at = clock_timestamp() \
                 WHERE h.community_id = $1 AND h.channel_id = ANY($2) AND h.person_id IS NOT NULL \
                    AND NOT EXISTS (SELECT 1 FROM events e \
                        WHERE e.community_id = $1 AND e.created_at = h.person_created_at \
                            AND e.id = h.person_id AND e.deleted_at IS NULL)",
            )
            .bind(community.as_uuid())
            .bind(batch)
            .execute(tx.conn())
            .await?;
            fill_channels(tx.conn(), community, batch).await?;
            tx.commit().await?;
        }
        for batch in wanting.threads.chunks(FILL_BATCH) {
            if tokio::time::Instant::now() >= deadline {
                return Ok(false);
            }
            let (channels, roots): (Vec<Uuid>, Vec<Vec<u8>>) = batch.iter().cloned().unzip();
            let mut tx = self.begin_repair(community).await?;
            sqlx::query(
                "INSERT INTO thread_heads AS h (community_id, root_id, channel_id, updated_at) \
                 SELECT $1, t.root, t.channel, clock_timestamp() \
                 FROM unnest($2::uuid[], $3::bytea[]) AS t(channel, root) \
                 WHERE EXISTS (SELECT 1 FROM channels c \
                    WHERE c.community_id = $1 AND c.id = t.channel) \
                 ORDER BY t.root \
                 ON CONFLICT (community_id, root_id) DO UPDATE SET updated_at = h.updated_at",
            )
            .bind(community.as_uuid())
            .bind(&channels)
            .bind(&roots)
            .execute(tx.conn())
            .await?;
            sqlx::query(
                "UPDATE thread_heads h SET activity_at = NULL, activity_id = NULL, \
                    activity_created_at = NULL, activity_pubkey = NULL, activity_text = NULL, \
                    updated_at = clock_timestamp() \
                 WHERE h.community_id = $1 AND h.root_id = ANY($2) AND h.activity_id IS NOT NULL \
                    AND NOT EXISTS (SELECT 1 FROM events e \
                        WHERE e.community_id = $1 AND e.created_at = h.activity_created_at \
                            AND e.id = h.activity_id AND e.deleted_at IS NULL)",
            )
            .bind(community.as_uuid())
            .bind(&roots)
            .execute(tx.conn())
            .await?;
            // scope-lint: manual: h and e bind community_id = $1
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE thread_heads h SET other_id = NULL, other_created_at = NULL, \
                    other_received_at = NULL, updated_at = clock_timestamp() \
                 WHERE h.community_id = $1 AND h.root_id = ANY($2) AND h.other_id IS NOT NULL \
                    AND (h.activity_id IS NULL OR NOT EXISTS (SELECT 1 FROM events e \
                        WHERE e.community_id = $1 AND e.created_at = h.other_created_at \
                            AND e.id = h.other_id AND e.deleted_at IS NULL AND {earns}))",
                earns = earns_attention_sql("e.tags"),
            )))
            .bind(community.as_uuid())
            .bind(&roots)
            .execute(tx.conn())
            .await?;
            sqlx::query(
                "UPDATE thread_heads h SET person_id = NULL, person_created_at = NULL, \
                    person_received_at = NULL, person_known_from = NULL, \
                    person_checked_at = NULL, seen_at = NULL, \
                    updated_at = clock_timestamp() \
                 WHERE h.community_id = $1 AND h.root_id = ANY($2) AND h.person_id IS NOT NULL \
                    AND NOT EXISTS (SELECT 1 FROM events e \
                        WHERE e.community_id = $1 AND e.created_at = h.person_created_at \
                            AND e.id = h.person_id AND e.deleted_at IS NULL)",
            )
            .bind(community.as_uuid())
            .bind(&roots)
            .execute(tx.conn())
            .await?;
            fill_threads(tx.conn(), community, &channels, &roots).await?;
            tx.commit().await?;
        }
        Ok(true)
    }

    /// Build the shared rows a first read would otherwise rebuild: every
    /// conversation's, and that of every thread with a reply within the
    /// horizon. An operator runs it once, after the relays that keep the rows
    /// up to date are deployed and before clients read the list.
    ///
    /// It only rebuilds rows that are missing or unverified, in the batches a
    /// read uses, so it is safe to run while the relay serves and to run
    /// again: a second run continues where a failed one stopped.
    pub async fn warm_activity(&self, community: CommunityId) -> Result<Warmed> {
        let mut warmed = Warmed::default();
        let mut after: Option<Uuid> = None;
        loop {
            // scope-lint: manual: c, h on community_id = $1; channel_wanting_status() probes key on c.community_id
            let channels: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT c.id FROM channels c \
                 LEFT JOIN channel_heads h ON h.community_id = c.community_id \
                    AND h.channel_id = c.id \
                 WHERE c.community_id = $1 AND c.deleted_at IS NULL \
                    AND ($2::uuid IS NULL OR c.id > $2) AND ({wanting}) = 1 \
                 ORDER BY c.id LIMIT $3",
                wanting = channel_wanting_status("", "NULL::timestamptz"),
            )))
            .bind(community.as_uuid())
            .bind(after)
            .bind(WARM_PAGE)
            .fetch_all(&self.pool)
            .await?;
            let Some(last) = channels.last().copied() else {
                break;
            };
            after = Some(last);
            let skipped = self.warm(community, &channels, &[]).await?;
            warmed.channels += channels.len() as u64 - skipped;
            warmed.skipped += skipped;
        }
        // Threads by the time of their replies, one window of history at a
        // step, so no step reads more than a window of the reply index.
        let now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&self.pool)
            .await?;
        let mut from = now - chrono::Duration::seconds(HORIZON_SECONDS);
        while from < now {
            let to = (from + chrono::Duration::hours(WARM_WINDOW_HOURS)).min(now);
            let mut after: Option<Vec<u8>> = None;
            loop {
                // scope-lint: manual: tm, h on community_id = $1; thread_wanting_status() probes bind community_id = $1
                let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SELECT DISTINCT ON (tm.root_event_id) tm.channel_id, tm.root_event_id \
                     FROM thread_metadata tm \
                     LEFT JOIN thread_heads h ON h.community_id = $1 \
                        AND h.root_id = tm.root_event_id \
                     WHERE tm.community_id = $1 AND tm.event_created_at >= $2 \
                        AND tm.event_created_at < $3 AND tm.depth >= 1 \
                        AND tm.root_event_id IS NOT NULL \
                        AND ($4::bytea IS NULL OR tm.root_event_id > $4) \
                        AND ({wanting}) = 1 \
                     ORDER BY tm.root_event_id LIMIT $5",
                    wanting = thread_wanting_status(
                        "tm.root_event_id",
                        "tm.channel_id",
                        "",
                        "NULL::timestamptz"
                    ),
                )))
                .bind(community.as_uuid())
                .bind(from)
                .bind(to)
                .bind(after.as_deref())
                .bind(WARM_PAGE)
                .fetch_all(&self.pool)
                .await?;
                let threads = rows
                    .iter()
                    .map(|row| Ok((row.try_get("channel_id")?, row.try_get("root_event_id")?)))
                    .collect::<Result<Vec<(Uuid, Vec<u8>)>>>()?;
                let Some((_, last)) = threads.last().cloned() else {
                    break;
                };
                after = Some(last);
                let skipped = self.warm(community, &[], &threads).await?;
                warmed.threads += threads.len() as u64 - skipped;
                warmed.skipped += skipped;
            }
            from = to;
        }
        Ok(warmed)
    }

    /// Rebuild rows for [`Db::warm_activity`], a read's batch at a time, and
    /// return how many were skipped. A batch can lose a row to the background
    /// writer for a moment, so it is tried again; one that keeps failing is
    /// counted and left for a read, so it cannot stop the run or a rerun.
    async fn warm(
        &self,
        community: CommunityId,
        channels: &[Uuid],
        threads: &[(Uuid, Vec<u8>)],
    ) -> Result<u64> {
        let batches = channels
            .chunks(FILL_BATCH)
            .map(|batch| Wanting {
                channels: batch.to_vec(),
                ..Wanting::default()
            })
            .chain(threads.chunks(FILL_BATCH).map(|batch| Wanting {
                threads: batch.to_vec(),
                ..Wanting::default()
            }));
        let mut skipped = 0;
        for wanting in batches {
            let mut attempt = 1;
            loop {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
                match self.rebuild(community, &wanting, deadline).await {
                    Ok(true) => break,
                    result if attempt < WARM_ATTEMPTS => {
                        if let Err(error) = result {
                            tracing::debug!(error_kind = %error.kind(), attempt, "activity warm batch failed");
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(
                            250 * u64::from(attempt),
                        ))
                        .await;
                        attempt += 1;
                    }
                    result => {
                        let rows = (wanting.channels.len() + wanting.threads.len()) as u64;
                        tracing::warn!(error = ?result.err(), rows, "activity warm batch skipped");
                        skipped += rows;
                        break;
                    }
                }
            }
        }
        Ok(skipped)
    }

    /// Opens and drops the transaction every repair write runs in, for the
    /// admission test.
    #[cfg(test)]
    pub(super) async fn begin_repair_for_test(&self, community: CommunityId) -> Result<()> {
        self.begin_repair(community).await.map(drop)
    }

    async fn begin_repair(&self, community: CommunityId) -> Result<crate::CommunityTx> {
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            observability::WriterOperation::SubscriptionHistory,
        )
        .await?;
        sqlx::raw_sql(
            "SET LOCAL statement_timeout = '5000ms'; SET LOCAL lock_timeout = '500ms'; \
             SET LOCAL jit = off",
        )
        .execute(tx.conn())
        .await?;
        Ok(tx)
    }
}

fn eligible() -> Vec<i32> {
    ELIGIBLE_KINDS.to_vec()
}

/// Merge each channel's stored history into its row and record how far the
/// log was read. The caller holds the rows, and this is its own statement, so
/// its snapshot sees every edit and deletion committed before they were taken.
/// With only the newest message of each author, newest first, the head is the
/// first, `other` is the second, and `person` is the newest author without an
/// `agent_owner_pubkey`.
async fn fill_channels(
    conn: &mut PgConnection,
    community: CommunityId,
    channels: &[Uuid],
) -> Result<()> {
    // scope-lint: manual: inserts community_id $1; events, thread_metadata, users reads bind community_id = $1; upsert on (community_id, channel_id)
    let sql = format!(
        r#"INSERT INTO channel_heads AS h (community_id, channel_id, head_id, head_created_at,
                head_received_at, head_pubkey, head_text, head_edit_at, head_edit_id, seen_at,
                updated_at, other_id, other_created_at, other_received_at,
                person_id, person_created_at, person_received_at, person_known_from,
                person_checked_at)
            SELECT $1, c.id, t.id, t.created_at, t.received_at, t.pubkey, left(COALESCE(edit.content, t.content), $5), edit.created_at, edit.id,
                newest.created_at, clock_timestamp(), t.other_id, t.other_created_at,
                t.other_received_at, t.person_id, t.person_created_at, t.person_received_at,
                t.person_known_from, t.person_checked_at
            FROM unnest($2::uuid[]) AS c(id)
            LEFT JOIN LATERAL (
                SELECT created_at FROM events
                WHERE community_id = $1 AND channel_id = c.id
                ORDER BY created_at DESC LIMIT 1
            ) newest ON true
            LEFT JOIN LATERAL (
                WITH recent AS (
                    SELECT id, created_at, received_at, pubkey, kind, deleted_at, tags, content
                    FROM events
                    WHERE community_id = $1 AND channel_id = c.id
                    ORDER BY created_at DESC, id LIMIT $4
                ),
                authors AS (
                    SELECT DISTINCT ON (recent.pubkey) recent.id, recent.created_at,
                        recent.received_at, recent.pubkey, recent.content
                    FROM recent
                    LEFT JOIN thread_metadata tm ON tm.community_id = $1
                        AND tm.event_created_at = recent.created_at AND tm.event_id = recent.id
                    WHERE recent.kind = ANY($3) AND recent.deleted_at IS NULL
                        AND (tm.depth IS NULL OR tm.depth = 0 OR (tm.depth = 1 AND tm.broadcast))
                        AND {earns}
                    ORDER BY recent.pubkey, recent.received_at DESC, recent.id
                ),
                head AS (
                    SELECT id, created_at, received_at, pubkey, content,
                        lead(id) OVER w AS other_id,
                        lead(created_at) OVER w AS other_created_at,
                        lead(received_at) OVER w AS other_received_at
                    FROM authors
                    WINDOW w AS (ORDER BY received_at DESC, id)
                    ORDER BY received_at DESC, id LIMIT 1
                ),
                person AS (
                    SELECT a.id, a.created_at, a.received_at
                    FROM authors a
                    WHERE {is_person}
                    ORDER BY a.received_at DESC, a.id LIMIT 1
                ),
                bounds AS (
                    SELECT count(*) AS scanned, min(created_at) AS oldest_created_at FROM recent
                )
                SELECT head.id, head.created_at, head.received_at, head.pubkey, head.content,
                    head.other_id, head.other_created_at, head.other_received_at,
                    person.id AS person_id, person.created_at AS person_created_at,
                    person.received_at AS person_received_at,
                    CASE WHEN bounds.scanned < $4 THEN NULL
                         ELSE bounds.oldest_created_at + {LATE_ARRIVAL} END AS person_known_from,
                    CASE WHEN head.received_at IS NOT NULL
                         THEN LEAST(head.received_at, statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds')
                    END AS person_checked_at
                FROM bounds
                LEFT JOIN head ON true
                LEFT JOIN person ON true
            ) t ON true
            LEFT JOIN LATERAL (
                SELECT content, created_at, id FROM events
                WHERE community_id = $1 AND channel_id = c.id AND kind = 40003
                    AND deleted_at IS NULL AND {target} = t.id
                ORDER BY created_at DESC, id DESC LIMIT 1
            ) edit ON t.id IS NOT NULL
            ORDER BY c.id
            {merge}"#,
        merge = channel_merge_sql(
            &not_future("EXCLUDED.seen_at"),
            &not_future("EXCLUDED.seen_at"),
            true,
        ),
        target = crate::store::media::MEDIA_EDIT_TARGET_SQL,
        earns = earns_attention_sql("recent.tags"),
        is_person = is_person_sql("$1", "a.pubkey"),
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(channels)
        .bind(eligible())
        .bind(FILL_SCAN)
        .bind(PREVIEW_CHARS as i32)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The same for threads: the newest stored reply. A
/// thread row shows a reply as stored; edits are not applied to it.
async fn fill_threads(
    conn: &mut PgConnection,
    community: CommunityId,
    channels: &[Uuid],
    roots: &[Vec<u8>],
) -> Result<()> {
    // scope-lint: manual: inserts community_id $1; thread_metadata, events, users, channels bind community_id = $1; upsert on (community_id, root_id)
    let sql = format!(
        r#"INSERT INTO thread_heads AS h (community_id, root_id, channel_id, activity_at,
                activity_id, activity_created_at, activity_pubkey, activity_text,
                seen_at, updated_at, other_id, other_created_at, other_received_at,
                person_id, person_created_at, person_received_at, person_known_from,
                person_checked_at)
            SELECT $1, t.root, t.channel, a.received_at, a.id, a.created_at, a.pubkey,
                left(a.content, $6), newest.event_created_at, clock_timestamp(),
                a.other_id, a.other_created_at, a.other_received_at,
                a.person_id, a.person_created_at, a.person_received_at, a.person_known_from,
                a.person_checked_at
            FROM unnest($2::uuid[], $3::bytea[]) AS t(channel, root)
            LEFT JOIN LATERAL (
                SELECT event_created_at FROM thread_metadata
                WHERE community_id = $1 AND root_event_id = t.root
                ORDER BY event_created_at DESC LIMIT 1
            ) newest ON true
            LEFT JOIN LATERAL (
                WITH recent AS (
                    SELECT event_id, event_created_at FROM thread_metadata
                    WHERE community_id = $1 AND root_event_id = t.root
                    ORDER BY event_created_at DESC, event_id LIMIT $5
                ),
                authors AS (
                    SELECT DISTINCT ON (e.pubkey) e.id, e.created_at, e.received_at, e.pubkey,
                        e.content
                    FROM recent
                    JOIN events e ON e.community_id = $1 AND e.created_at = recent.event_created_at
                        AND e.id = recent.event_id
                    WHERE e.kind = ANY($4) AND e.deleted_at IS NULL AND e.channel_id = t.channel
                        AND {earns}
                    ORDER BY e.pubkey, e.received_at DESC, e.id
                ),
                head AS (
                    SELECT id, created_at, received_at, pubkey, content,
                        lead(id) OVER w AS other_id,
                        lead(created_at) OVER w AS other_created_at,
                        lead(received_at) OVER w AS other_received_at
                    FROM authors
                    WINDOW w AS (ORDER BY received_at DESC, id)
                    ORDER BY received_at DESC, id LIMIT 1
                ),
                person AS (
                    SELECT a.id, a.created_at, a.received_at
                    FROM authors a
                    WHERE {is_person}
                    ORDER BY a.received_at DESC, a.id LIMIT 1
                ),
                bounds AS (
                    SELECT count(*) AS scanned, min(event_created_at) AS oldest_created_at
                    FROM recent
                )
                SELECT head.id, head.created_at, head.received_at, head.pubkey, head.content,
                    head.other_id, head.other_created_at, head.other_received_at,
                    person.id AS person_id, person.created_at AS person_created_at,
                    person.received_at AS person_received_at,
                    CASE WHEN bounds.scanned < $5 THEN NULL
                         ELSE bounds.oldest_created_at + {LATE_ARRIVAL} END AS person_known_from,
                    CASE WHEN head.received_at IS NOT NULL
                         THEN LEAST(head.received_at, statement_timestamp() - interval '{COMMIT_SKEW_SECONDS} seconds')
                    END AS person_checked_at
                FROM bounds
                LEFT JOIN head ON true
                LEFT JOIN person ON true
            ) a ON true
            WHERE EXISTS (SELECT 1 FROM channels c WHERE c.community_id = $1 AND c.id = t.channel)
            ORDER BY t.root
            {merge}"#,
        merge = thread_merge_sql(
            &not_future("EXCLUDED.seen_at"),
            &not_future("EXCLUDED.seen_at"),
            true,
        ),
        earns = earns_attention_sql("e.tags"),
        is_person = is_person_sql("$1", "a.pubkey"),
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(channels)
        .bind(roots)
        .bind(eligible())
        .bind(FILL_SCAN)
        .bind(PREVIEW_CHARS as i32)
        .execute(&mut *conn)
        .await?;
    Ok(())
}
