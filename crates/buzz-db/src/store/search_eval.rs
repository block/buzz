//! Reads for the search evaluation in `buzz_search::eval`: sampling messages
//! to build known-answer searches from, and rechecking access each time a
//! message's text is read again.
//!
//! Both only see channels the channel directory lists ([`LISTED_CHANNEL_SQL`]).
//! Text comes from [`SearchStore::listed_messages`] alone, which reads the
//! primary, so none from a channel made private or unlisted a moment ago
//! reaches an evaluation. A sample can come from a lagging replica and is
//! ids only. They run on the search store's pools, whose sessions have the
//! event-read statement timeout.

use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::{postgres::PgRow, Row};
use uuid::Uuid;

use super::channel::LISTED_CHANNEL_SQL;
use super::media::edit_target;
use super::search::{AuthorKind, SearchStore};
use super::search_outbox::SEARCHABLE_KINDS;
use crate::{DbError, Result};

/// Most offsets one [`SearchStore::sample_messages`] call takes.
pub const SAMPLE_OFFSETS_MAX: usize = 100;

/// Most messages one offset yields, so a sample isn't one conversation.
pub const SAMPLE_ROWS_PER_OFFSET: i64 = 2;

/// Most rows read per offset and kind, whether or not they qualify. A
/// sparse sample ends short instead of scanning on.
pub const SAMPLE_SCAN_ROWS: i64 = 60;

/// Longest message sampled, in bytes: a cap on what one call can return.
const SAMPLE_TEXT_BYTES: i32 = 16 * 1024;

/// Most messages one [`SearchStore::listed_messages`] call takes: a full
/// search page.
pub const LISTED_MESSAGES_MAX: usize = 500;

/// A message in a listed public channel, as the search evaluation reads it.
#[derive(Clone, PartialEq, Eq)]
pub struct EvalMessage {
    /// 32-byte event id.
    pub event_id: [u8; 32],
    /// Unix seconds.
    pub created_at: i64,
    /// 32-byte pubkey of the author.
    pub pubkey: [u8; 32],
    /// Whether a person or an agent wrote it.
    pub author: AuthorKind,
    /// The channel it is in.
    pub channel_id: Uuid,
    /// Its text now: the latest live edit's, or its own.
    pub text: String,
    /// Whether it has a live edit, or one deleted within the last hour,
    /// which the search index may still hold.
    pub edited: bool,
}

impl EvalMessage {
    /// The key [`SearchStore::listed_messages`] reads it by.
    pub fn key(&self) -> ([u8; 32], i64) {
        (self.event_id, self.created_at)
    }
}

/// Leaves the text out, so logging a message can't log what it says.
impl std::fmt::Debug for EvalMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalMessage")
            .field("event_id", &hex::encode(self.event_id))
            .field("created_at", &self.created_at)
            .field("author", &self.author)
            .field("edited", &self.edited)
            .finish_non_exhaustive()
    }
}

/// What a sampled message's text must hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SampleHolds {
    /// Anything.
    Any,
    /// A Latin letter with a diacritic.
    AccentedLetter,
    /// An `http` or `https` link.
    Link,
    /// At least one of these lowercase words.
    AnyWord(Vec<String>),
}

/// Which messages [`SearchStore::sample_messages`] draws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleStratum {
    /// Oldest `created_at` allowed, in Unix seconds.
    pub since: i64,
    /// The kind of author.
    pub author: AuthorKind,
    /// What the text must hold.
    pub holds: SampleHolds,
    /// Event ids to leave out. Each still counts as a row read.
    pub skip: Vec<[u8; 32]>,
}

impl SearchStore {
    /// Every channel of `community` that the channel directory lists.
    #[datastore_span(name = "eval_listed_channels", system = "postgresql")]
    pub async fn listed_channel_ids(&self, community: CommunityId) -> Result<Vec<Uuid>> {
        // scope-lint: manual: channels WHERE community_id = $1; the {} predicate has no tables
        let sql = format!(
            "SELECT id FROM channels WHERE community_id = $1 AND {LISTED_CHANNEL_SQL} ORDER BY id"
        );
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .fetch_all(self.primary_pool())
            .await?)
    }

    /// When the oldest searchable message of `community` was created, in
    /// Unix seconds. Ignores whether it is live or listed: it only bounds
    /// where [`SearchStore::sample_messages`] offsets are drawn.
    #[datastore_span(name = "eval_oldest_message", system = "postgresql")]
    pub async fn oldest_searchable_message(&self, community: CommunityId) -> Result<Option<i64>> {
        Ok(sqlx::query_scalar(
            "SELECT EXTRACT(EPOCH FROM min(e.created_at))::bigint \
             FROM unnest($2::int[]) AS k(kind) CROSS JOIN LATERAL ( \
                 SELECT created_at FROM events \
                 WHERE community_id = $1 AND kind = k.kind \
                 ORDER BY created_at LIMIT 1) e",
        )
        .bind(community.as_uuid())
        .bind(SEARCHABLE_KINDS.as_slice())
        .fetch_one(self.pool())
        .await?)
    }

    /// The keys (event id, Unix seconds) of up to
    /// [`SAMPLE_ROWS_PER_OFFSET`] messages at or just before each of
    /// `offsets` (Unix seconds) that fit `stratum`: live, never edited,
    /// searchable, in a listed public channel, and at most 16 KiB long. The
    /// caller draws the offsets at random, which makes the sample random
    /// without ordering a community's messages at random. A message near
    /// several offsets is returned once. A replica may answer, so read the
    /// messages with [`SearchStore::listed_messages`], which checks again.
    ///
    /// `relay` is the relay's own key, which counts as an agent's (see
    /// [`AuthorKind::Agent`]).
    ///
    /// Each offset reads at most [`SAMPLE_SCAN_ROWS`] rows per kind along
    /// `idx_events_community_kind_created`, so a stratum with few fitting
    /// messages returns few.
    #[datastore_span(name = "eval_sample_messages", system = "postgresql")]
    pub async fn sample_messages(
        &self,
        community: CommunityId,
        stratum: &SampleStratum,
        offsets: &[i64],
        relay: [u8; 32],
    ) -> Result<Vec<([u8; 32], i64)>> {
        if offsets.len() > SAMPLE_OFFSETS_MAX {
            return Err(DbError::InvalidData(format!(
                "a sample takes at most {SAMPLE_OFFSETS_MAX} offsets"
            )));
        }
        let (holds, words) = match &stratum.holds {
            SampleHolds::Any => ("$8::text[] IS NULL", None),
            // The letters `buzz_search::eval` folds; × and ÷ are not letters.
            SampleHolds::AccentedLetter => (
                "$8::text[] IS NULL AND s.content ~ '[À-ÖØ-öø-ſƠơƯưẠ-ỹ]'",
                None,
            ),
            SampleHolds::Link => ("$8::text[] IS NULL AND s.content ~* 'https?://'", None),
            SampleHolds::AnyWord(words) => (
                "tsvector_to_array(s.search_tsv) && $8::text[]",
                Some(words.clone()),
            ),
        };
        // The innermost LIMIT comes before every other condition, so it
        // bounds the rows read, not the rows returned.
        // scope-lint: manual: events, channels and users are each read WHERE community_id = $1
        let sql = format!(
            "SELECT DISTINCT ON (m.created_at, m.id) m.id, \
                    EXTRACT(EPOCH FROM m.created_at)::bigint AS created_at_s \
             FROM unnest($2::timestamptz[]) AS o(at) CROSS JOIN LATERAL ( \
                 SELECT s.id, s.created_at \
                 FROM unnest($3::int[]) AS k(kind) \
                 CROSS JOIN LATERAL ( \
                     SELECT id, created_at, pubkey, channel_id, content, deleted_at, search_tsv \
                     FROM events \
                     WHERE community_id = $1 AND kind = k.kind \
                       AND created_at <= o.at AND created_at >= $4 \
                     ORDER BY created_at DESC, id LIMIT {SAMPLE_SCAN_ROWS}) s \
                 CROSS JOIN LATERAL (SELECT {agent} AS agent) a \
                 WHERE s.deleted_at IS NULL AND a.agent = $6 AND s.id <> ALL($9::bytea[]) \
                   AND octet_length(s.content) <= $7 AND {holds} \
                   AND s.channel_id IN ( \
                       SELECT id FROM channels WHERE community_id = $1 AND {LISTED_CHANNEL_SQL}) \
                   AND NOT EXISTS ( \
                       SELECT 1 FROM events ed WHERE ed.community_id = $1 \
                         AND ed.channel_id = s.channel_id AND ed.kind = 40003 \
                         AND ed.deleted_at IS NULL AND {target} = s.id) \
                 ORDER BY s.created_at DESC, s.id LIMIT {SAMPLE_ROWS_PER_OFFSET}) m \
             ORDER BY m.created_at, m.id",
            agent = agent_sql("s", "$5"),
            target = edit_target("ed"),
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(timestamps(offsets)?)
            .bind(SEARCHABLE_KINDS.as_slice())
            .bind(timestamp(stratum.since)?)
            .bind(relay.to_vec())
            .bind(stratum.author == AuthorKind::Agent)
            .bind(SAMPLE_TEXT_BYTES)
            .bind(words)
            .bind(
                stratum
                    .skip
                    .iter()
                    .map(|id| id.to_vec())
                    .collect::<Vec<_>>(),
            )
            .persistent(false)
            .fetch_all(self.pool())
            .await?;
        rows.iter()
            .map(|row| Ok((bytes32(row.try_get("id")?)?, row.try_get("created_at_s")?)))
            .collect()
    }

    /// The messages of `keys` (event id, Unix seconds) whose text may be read
    /// now: live, searchable, and in a channel the directory lists **now**.
    /// Each has its current text. Unordered; the rest are left out.
    ///
    /// Reads the primary, so a channel unlisted a moment ago is already out.
    /// Takes at most [`LISTED_MESSAGES_MAX`] keys.
    #[datastore_span(name = "eval_listed_messages", system = "postgresql")]
    pub async fn listed_messages(
        &self,
        community: CommunityId,
        keys: &[([u8; 32], i64)],
        relay: [u8; 32],
    ) -> Result<Vec<EvalMessage>> {
        if keys.len() > LISTED_MESSAGES_MAX {
            return Err(DbError::InvalidData(format!(
                "at most {LISTED_MESSAGES_MAX} messages can be read at once"
            )));
        }
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let keys: std::collections::BTreeSet<_> = keys.iter().copied().collect();
        let ids: Vec<Vec<u8>> = keys.iter().map(|(id, _)| id.to_vec()).collect();
        let seconds: Vec<i64> = keys.iter().map(|(_, seconds)| *seconds).collect();
        // The recently deleted edits are read once, along
        // idx_events_community_deleted.
        // scope-lint: manual: events, channels and users are each read WHERE community_id = $1
        let sql = format!(
            "SELECT e.id, EXTRACT(EPOCH FROM e.created_at)::bigint AS created_at_s, \
                    e.pubkey, {agent} AS agent, e.channel_id, \
                    COALESCE(edit.content, e.content) AS content, \
                    edit.id IS NOT NULL OR e.id IN ( \
                        SELECT {target} FROM events ed \
                        WHERE ed.community_id = $1 AND ed.kind = 40003 \
                          AND ed.deleted_at > now() - interval '1 hour' \
                          AND {target} IS NOT NULL) AS edited \
             FROM unnest($2::bytea[], $3::timestamptz[]) AS k(id, created_at) \
             JOIN events e \
               ON e.community_id = $1 AND e.created_at = k.created_at AND e.id = k.id \
             LEFT JOIN LATERAL ( \
                 SELECT ed.id, ed.content FROM events ed \
                 WHERE ed.community_id = $1 AND ed.channel_id = e.channel_id \
                   AND ed.kind = 40003 AND ed.deleted_at IS NULL AND {target} = e.id \
                 ORDER BY ed.created_at DESC, ed.id DESC LIMIT 1) edit ON true \
             WHERE e.deleted_at IS NULL AND e.kind = ANY($4) \
               AND e.channel_id IN ( \
                   SELECT id FROM channels WHERE community_id = $1 AND {LISTED_CHANNEL_SQL})",
            agent = agent_sql("e", "$5"),
            target = edit_target("ed"),
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(ids)
            .bind(timestamps(&seconds)?)
            .bind(SEARCHABLE_KINDS.as_slice())
            .bind(relay.to_vec())
            .persistent(false)
            .fetch_all(self.primary_pool())
            .await?;
        rows.iter().map(eval_message).collect()
    }
}

/// SQL that is true when the author of the event aliased `alias` is an
/// [`AuthorKind::Agent`], as the `search_from` filter decides it. `relay` is
/// the relay key's placeholder and `$1` the community.
fn agent_sql(alias: &str, relay: &str) -> String {
    format!(
        "({alias}.pubkey = {relay} OR EXISTS ( \
             SELECT 1 FROM users u WHERE u.community_id = $1 \
               AND u.pubkey = {alias}.pubkey AND u.agent_owner_pubkey IS NOT NULL))"
    )
}

fn eval_message(row: &PgRow) -> Result<EvalMessage> {
    Ok(EvalMessage {
        event_id: bytes32(row.try_get("id")?)?,
        created_at: row.try_get("created_at_s")?,
        pubkey: bytes32(row.try_get("pubkey")?)?,
        author: if row.try_get("agent")? {
            AuthorKind::Agent
        } else {
            AuthorKind::Person
        },
        channel_id: row.try_get("channel_id")?,
        text: row.try_get("content")?,
        edited: row.try_get("edited")?,
    })
}

fn bytes32(bytes: Vec<u8>) -> Result<[u8; 32]> {
    bytes
        .try_into()
        .map_err(|_| DbError::InvalidData("expected 32 bytes".into()))
}

fn timestamps(seconds: &[i64]) -> Result<Vec<DateTime<Utc>>> {
    seconds.iter().copied().map(timestamp).collect()
}

fn timestamp(seconds: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(seconds, 0).ok_or(DbError::InvalidTimestamp(seconds))
}
