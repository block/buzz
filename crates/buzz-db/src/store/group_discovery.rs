//! Reading relay-signed channel discovery events and finding missing ones.
//!
//! The relay publishes a channel's kind:39000 (metadata), kind:39001
//! (admins) and kind:39002 (members) after the channel's own write commits,
//! so a failure in between leaves a healthy channel that clients cannot
//! confirm. These reads find such channels so the relay can publish them
//! again.

use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{observability, Db, Result, Scope};

/// The relay-signed kinds every live channel has one live event of.
pub const GROUP_DISCOVERY_KINDS: [i32; 3] = [39000, 39001, 39002];

/// A live channel with at least one of [`GROUP_DISCOVERY_KINDS`] missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelMissingDiscovery {
    /// Community that owns the channel.
    pub community_id: CommunityId,
    /// Canonical host for the owning community.
    pub host: String,
    /// The channel.
    pub channel_id: Uuid,
    /// When the channel was created; with `channel_id`, the scan's cursor.
    pub created_at: DateTime<Utc>,
    /// The kinds it lacks, ascending and never empty.
    pub missing_kinds: Vec<i32>,
}

// The kinds of `$kinds` that channel `ch` lacks, as `missing.missing_kinds`:
// ascending, or NULL when it lacks none. One probe per kind on
// `idx_events_addressable`. The probe is a scalar subquery tested with
// `IS NULL` rather than `NOT EXISTS`: PostgreSQL pulls a `NOT EXISTS` up into
// an anti join, which can walk the channel's whole history on the
// channel/time index instead of probing each kind. A channel's discovery
// events are written after its row, so `created_at` bounds them from below
// and, at run time, prunes the monthly `events` partitions to the ones since
// the channel was created.
// The hour of slack covers a relay clock behind the database's: events carry
// the relay's time, the channel row the database's. `$also` adds further
// conditions on `e`, such as a constant floor the planner can prune with
// whatever join it picks.
//
// Expands to a `CROSS JOIN LATERAL` as a string literal, with the kinds
// array and relay pubkey as the given bind parameters, so each query stays
// static SQL.
macro_rules! missing_kinds_join {
    ($kinds:literal, $relay:literal, $also:literal) => {
        concat!(
            "CROSS JOIN LATERAL (
                 SELECT array_agg(wanted.kind ORDER BY wanted.kind) AS missing_kinds
                 FROM unnest(",
            $kinds,
            "::int[]) AS wanted(kind)
                 WHERE (
                     SELECT 1 FROM events e
                     WHERE e.community_id = ch.community_id
                       AND e.kind = wanted.kind
                       AND e.pubkey = ",
            $relay,
            "
                       AND e.channel_id = ch.id
                       AND e.deleted_at IS NULL
                       AND e.created_at >= ch.created_at - INTERVAL '1 hour'
                       ",
            $also,
            "
                     LIMIT 1
                 ) IS NULL
             ) missing"
        )
    };
}

// scope-lint: manual: channels ch.community_id = $1; probe joins events on ch.community_id
const CHANNEL_MISSING_DISCOVERY_SQL: &str = concat!(
    "SELECT missing.missing_kinds
     FROM channels ch
     ",
    missing_kinds_join!("$4", "$3", ""),
    "
     WHERE ch.community_id = $1 AND ch.id = $2 AND ch.deleted_at IS NULL"
);

// scope-lint: fleet: relay maintenance scan over channels of every active community
const LIST_CHANNELS_MISSING_DISCOVERY_SQL: &str = concat!(
    "SELECT ch.community_id, community.host, ch.id, ch.created_at, missing.missing_kinds
     FROM channels ch
     JOIN communities community
       ON community.id = ch.community_id
      AND community.archived_at IS NULL
      AND community.deleted_at IS NULL
      AND community.deletion_state = 'active'
     ",
    missing_kinds_join!(
        "$6",
        "$5",
        "AND e.created_at >= $1::timestamptz - INTERVAL '1 hour'"
    ),
    "
     WHERE ch.deleted_at IS NULL
       AND ch.created_at >= $1
       AND ch.created_at < $2
       AND (ch.created_at, ch.id) > ($3, $4)
       AND missing.missing_kinds IS NOT NULL
     ORDER BY ch.created_at, ch.id
     LIMIT $7"
);

/// The [`GROUP_DISCOVERY_KINDS`] the live channel `channel_id` lacks a live
/// relay-signed event of, ascending. A deleted or unknown channel lacks
/// nothing.
pub async fn channel_missing_discovery(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    relay_pubkey: &[u8],
) -> Result<Vec<i32>> {
    let mut connection =
        observability::acquire_writer(pool, observability::WriterOperation::EventWrite).await?;
    let missing: Option<Option<Vec<i32>>> = sqlx::query_scalar(CHANNEL_MISSING_DISCOVERY_SQL)
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(relay_pubkey)
        .bind(GROUP_DISCOVERY_KINDS.as_slice())
        .fetch_optional(&mut *connection)
        .await?;
    Ok(missing.flatten().unwrap_or_default())
}

/// One page, in `(created_at, id)` order, of live channels in active
/// communities created from `created_since` until `created_before` that
/// lack a live relay-signed event of any of [`GROUP_DISCOVERY_KINDS`], each
/// with the kinds it lacks.
///
/// `after` is the previous page's last `(created_at, channel_id)`. A page
/// shorter than `limit` is the last one. This is an internal
/// cross-community maintenance read: callers must keep each channel's
/// community when publishing for it.
pub async fn list_channels_missing_discovery(
    pool: &PgPool,
    relay_pubkey: &[u8],
    created_since: DateTime<Utc>,
    created_before: DateTime<Utc>,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> Result<Vec<ChannelMissingDiscovery>> {
    let mut connection =
        observability::acquire_writer(pool, observability::WriterOperation::Maintenance).await?;
    let (after_created_at, after_id) = after.unwrap_or((created_since, Uuid::nil()));
    let rows = sqlx::query(LIST_CHANNELS_MISSING_DISCOVERY_SQL)
        .bind(created_since)
        .bind(created_before)
        .bind(after_created_at)
        .bind(after_id)
        .bind(relay_pubkey)
        .bind(GROUP_DISCOVERY_KINDS.as_slice())
        .bind(limit)
        .fetch_all(&mut *connection)
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(ChannelMissingDiscovery {
                community_id: CommunityId::from_uuid(row.try_get("community_id")?),
                host: row.try_get("host")?,
                channel_id: row.try_get("id")?,
                created_at: row.try_get("created_at")?,
                missing_kinds: row.try_get("missing_kinds")?,
            })
        })
        .collect()
}

impl Db {
    /// Look up an active listed stream or forum by name in [`Scope::Community`].
    /// Read the channel and its current signed metadata in one writer snapshot.
    /// A channel awaiting publication is an error, never a definitive miss.
    #[datastore_span(name = "listed_channel_metadata", system = "postgresql")]
    pub async fn listed_channel_metadata(
        &self,
        scope: Scope,
        name: &str,
        relay_pubkey: &[u8],
        allowed: Option<&[Uuid]>,
    ) -> Result<Vec<buzz_core::StoredEvent>> {
        let community = scope.whole_community_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::SubscriptionHistory,
        )
        .await?;
        // Keep the partial predicate of idx_channels_listed_name literal.
        // Probe idx_events_addressable only for that channel, bounded by its
        // creation time (with the same 1h clock slack as missing_kinds_join!)
        // so PostgreSQL prunes monthly events partitions. Order newest-first
        // matching NIP-16 / replaceable.rs in case historical data holds two
        // live rows. The outer LIMIT 2 lets an installation missing the unique
        // index fail closed.
        let rows = sqlx::query(
            "SELECT ch.name, e.id, e.pubkey, e.created_at, e.kind, e.tags, e.content,
                    e.sig, e.received_at, e.channel_id
             FROM channels ch
             LEFT JOIN LATERAL (
                 SELECT id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id
                 FROM events
                 WHERE community_id = $1 AND channel_id = ch.id AND kind = 39000
                   AND pubkey = $3 AND deleted_at IS NULL
                   AND created_at >= ch.created_at - INTERVAL '1 hour'
                 ORDER BY created_at DESC, id ASC
                 LIMIT 1
             ) e ON true
             WHERE ch.community_id = $1 AND lower(ch.name) = lower($2)
               AND ch.visibility = 'open' AND NOT ch.unlisted
               AND ch.channel_type IN ('stream', 'forum') AND ch.deleted_at IS NULL
               AND ch.archived_at IS NULL AND NOT ch.admin_adds
               AND ($4::uuid[] IS NULL OR ch.id = ANY($4))
             LIMIT 2",
        )
        .bind(community.as_uuid())
        .bind(name)
        .bind(relay_pubkey)
        .bind(allowed)
        .fetch_all(&mut *conn)
        .await?;
        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
            let stored_name: String = row.try_get("name")?;
            // PostgreSQL lower() may fold non-ASCII characters; protocol
            // matching ignores ASCII case only.
            if !stored_name.eq_ignore_ascii_case(name) {
                continue;
            }
            let pending = || crate::DbError::InvalidData("channel metadata unavailable".into());
            let id = row
                .try_get::<Option<Uuid>, _>("channel_id")?
                .ok_or_else(pending)?;
            let stored = crate::event::row_to_stored_event(row)?.ok_or_else(pending)?;
            if buzz_core::channel_lookup::listed_channel_id(&stored.event, &stored_name) != Some(id)
            {
                return Err(pending());
            }
            events.push(stored);
        }
        Ok(events)
    }

    /// The relay-signed discovery kinds a live channel lacks. See
    /// [`channel_missing_discovery`].
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "channel_missing_discovery", system = "postgresql")]
    pub async fn channel_missing_discovery(
        &self,
        scope: Scope,
        relay_pubkey: &[u8],
    ) -> Result<Vec<i32>> {
        let (community_id, channel_id) = scope.channel_key()?;
        channel_missing_discovery(&self.pool, community_id, channel_id, relay_pubkey).await
    }

    /// One page of channels lacking relay-signed discovery events. See
    /// [`list_channels_missing_discovery`].
    ///
    /// Scope: [`Scope::Fleet`]; the page spans every community.
    #[datastore_span(name = "list_channels_missing_discovery", system = "postgresql")]
    pub async fn list_channels_missing_discovery(
        &self,
        scope: Scope,
        relay_pubkey: &[u8],
        created_since: DateTime<Utc>,
        created_before: DateTime<Utc>,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: i64,
    ) -> Result<Vec<ChannelMissingDiscovery>> {
        scope.fleet_key()?;
        list_channels_missing_discovery(
            &self.pool,
            relay_pubkey,
            created_since,
            created_before,
            after,
            limit,
        )
        .await
    }
}
