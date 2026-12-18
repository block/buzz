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
}

// One probe per kind on `idx_events_addressable`. A channel's discovery
// events are written after its row, so `created_at` bounds them from below
// and, at run time, prunes the monthly `events` partitions to the ones since
// the channel was created. The hour of slack covers a relay clock behind the
// database's: events carry the relay's time, the channel row the database's.
// `$also` adds further conditions on `e`, such as a constant floor the
// planner can prune with whatever join it picks.
//
// Expands to the probe as a string literal, with the kinds array and relay
// pubkey as the given bind parameters, so each query stays static SQL.
// scope-lint: manual: probe reads events with e.community_id = ch.community_id (outer row is filtered)
macro_rules! missing_kind_probe {
    ($kinds:literal, $relay:literal, $also:literal) => {
        concat!(
            "SELECT 1 FROM unnest(",
            $kinds,
            "::int[]) AS wanted(kind)
             WHERE NOT EXISTS (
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
             )"
        )
    };
}

// scope-lint: manual: channels ch.community_id = $1; probe joins events on ch.community_id
const CHANNEL_MISSING_DISCOVERY_SQL: &str = concat!(
    "SELECT EXISTS (
        SELECT 1 FROM channels ch
        WHERE ch.community_id = $1 AND ch.id = $2 AND ch.deleted_at IS NULL
          AND EXISTS (",
    missing_kind_probe!("$4", "$3", ""),
    "))"
);

// scope-lint: fleet: relay maintenance scan over channels of every active community
const LIST_CHANNELS_MISSING_DISCOVERY_SQL: &str = concat!(
    "SELECT ch.community_id, community.host, ch.id, ch.created_at
     FROM channels ch
     JOIN communities community
       ON community.id = ch.community_id
      AND community.archived_at IS NULL
      AND community.deleted_at IS NULL
      AND community.deletion_state = 'active'
     WHERE ch.deleted_at IS NULL
       AND ch.created_at >= $1
       AND ch.created_at < $2
       AND (ch.created_at, ch.id) > ($3, $4)
       AND EXISTS (",
    missing_kind_probe!(
        "$6",
        "$5",
        "AND e.created_at >= $1::timestamptz - INTERVAL '1 hour'"
    ),
    ")
     ORDER BY ch.created_at, ch.id
     LIMIT $7"
);

/// Whether the live channel `channel_id` lacks a live relay-signed event of
/// any of [`GROUP_DISCOVERY_KINDS`]. A deleted or unknown channel lacks
/// nothing.
pub async fn channel_missing_discovery(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    relay_pubkey: &[u8],
) -> Result<bool> {
    let mut connection =
        observability::acquire_writer(pool, observability::WriterOperation::EventWrite).await?;
    let missing: bool = sqlx::query_scalar(CHANNEL_MISSING_DISCOVERY_SQL)
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(relay_pubkey)
        .bind(GROUP_DISCOVERY_KINDS.as_slice())
        .fetch_one(&mut *connection)
        .await?;
    Ok(missing)
}

/// One page, in `(created_at, id)` order, of live channels in active
/// communities created from `created_since` until `created_before` that
/// lack a live relay-signed event of any of [`GROUP_DISCOVERY_KINDS`].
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
            })
        })
        .collect()
}

/// A group stored as mentionable or published as mentionable, with both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionableGroupPublication {
    /// Community that owns the group.
    pub community_id: CommunityId,
    /// Canonical host for the owning community.
    pub host: String,
    /// The group.
    pub channel_id: Uuid,
    /// Whether the group is archived.
    pub archived: bool,
    /// Whether the group is stored as mentionable.
    pub mentionable: bool,
    /// Whether its live relay-signed kind:39000 carries `["mentionable"]`.
    pub published: bool,
}

// scope-lint: fleet: relay maintenance scan over groups of every active community
// The bare flag is the tag `["mentionable"]` exactly: containment
// (`@> '[["mentionable"]]'`) would also match `["handle", "mentionable"]`.
// A group that is neither stored nor published as mentionable has nothing to
// reconcile, so it is left out of the page, but the published-flag probe is
// evaluated for every group of every active community before that filter
// applies, so a pass costs one probe per group in the fleet. That is why this
// is the operator-run `buzz-admin reconcile-mentionable-groups`, run once, and
// not a pass any relay makes at startup.
const LIST_MENTIONABLE_GROUP_PUBLICATION_SQL: &str = "
    SELECT * FROM (
        SELECT ch.community_id, community.host, ch.id,
               ch.archived_at IS NOT NULL AS archived, ch.mentionable,
               published.published
        FROM channels ch
        JOIN communities community
          ON community.id = ch.community_id
         AND community.archived_at IS NULL
         AND community.deleted_at IS NULL
         AND community.deletion_state = 'active'
        CROSS JOIN LATERAL (
            SELECT EXISTS (
                SELECT 1 FROM events e, jsonb_array_elements(e.tags) AS tag
                WHERE e.community_id = ch.community_id
                  AND e.kind = 39000
                  AND e.pubkey = $2
                  AND e.channel_id = ch.id
                  AND e.deleted_at IS NULL
                  AND e.created_at >= ch.created_at - INTERVAL '1 hour'
                  AND tag = '[\"mentionable\"]'::jsonb
            ) AS published
        ) published
        WHERE ch.channel_type = 'group' AND ch.deleted_at IS NULL
          AND (ch.community_id, ch.id) > ($1, $3)
          AND (ch.mentionable OR published.published)
        ORDER BY ch.community_id, ch.id
        LIMIT $4
    ) page";

/// One page, in `(community_id, id)` order after `after`, of undeleted groups
/// in active communities that are stored as mentionable or whose live
/// kind:39000 publishes the `mentionable` flag, each with both. Groups that
/// are neither are not listed. An internal cross-community maintenance read.
pub async fn list_mentionable_group_publication(
    pool: &PgPool,
    relay_pubkey: &[u8],
    after: Option<(CommunityId, Uuid)>,
    limit: i64,
) -> Result<Vec<MentionableGroupPublication>> {
    let mut connection =
        observability::acquire_writer(pool, observability::WriterOperation::Maintenance).await?;
    let (after_community, after_id) =
        after.map_or((Uuid::nil(), Uuid::nil()), |(c, id)| (*c.as_uuid(), id));
    let rows = sqlx::query(LIST_MENTIONABLE_GROUP_PUBLICATION_SQL)
        .bind(after_community)
        .bind(relay_pubkey)
        .bind(after_id)
        .bind(limit)
        .fetch_all(&mut *connection)
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(MentionableGroupPublication {
                community_id: CommunityId::from_uuid(row.try_get("community_id")?),
                host: row.try_get("host")?,
                channel_id: row.try_get("id")?,
                archived: row.try_get("archived")?,
                mentionable: row.try_get("mentionable")?,
                published: row.try_get("published")?,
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
        // creation time (with the same 1h clock slack as missing_kind_probe!)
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

    /// Whether a live channel lacks any of its relay-signed discovery events.
    /// See [`channel_missing_discovery`].
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "channel_missing_discovery", system = "postgresql")]
    pub async fn channel_missing_discovery(
        &self,
        scope: Scope,
        relay_pubkey: &[u8],
    ) -> Result<bool> {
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

    /// One page of groups stored as mentionable and whether their kind:39000
    /// says so. See [`list_mentionable_group_publication`].
    ///
    /// Scope: [`Scope::Fleet`]; the page spans every community.
    #[datastore_span(name = "list_mentionable_group_publication", system = "postgresql")]
    pub async fn list_mentionable_group_publication(
        &self,
        scope: Scope,
        relay_pubkey: &[u8],
        after: Option<(CommunityId, Uuid)>,
        limit: i64,
    ) -> Result<Vec<MentionableGroupPublication>> {
        scope.fleet_key()?;
        list_mentionable_group_publication(&self.pool, relay_pubkey, after, limit).await
    }
}
