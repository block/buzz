//! Reading relay-signed channel discovery events and finding missing ones.
//!
//! The relay publishes a channel's kind:39000 (metadata), kind:39001
//! (admins) and kind:39002 (members) after the channel's own write commits,
//! so a failure in between leaves a healthy channel that clients cannot
//! confirm. These reads find such channels so the relay can publish them
//! again. A separate read finds the channels whose kind:39000 was signed
//! before the relay added NIP-MA's `community` tag, the event an owner copies
//! the community from.

use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{observability, Db, Result, Scope};

/// The relay-signed kinds every live channel has one live event of. A channel
/// with a membership authority has no relay-signed kind:39002, and the reads
/// below leave it out of what they require.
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
// A channel with a membership authority (NIP-MA) has no relay-signed
// kind:39002, ever: its list is the authority's. The probe does not want one,
// or such a channel would read as missing a kind forever and be republished on
// every reopen and sweep. The literal is `KIND_NIP29_GROUP_MEMBERS`.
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
             WHERE (wanted.kind <> 39002 OR ch.membership_authority IS NULL)
               AND NOT EXISTS (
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

/// A channel whose live relay-signed kind:39000 lacks the `community` tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelWithUntaggedMetadata {
    /// Community that owns the channel.
    pub community_id: CommunityId,
    /// Canonical host for the owning community.
    pub host: String,
    /// The channel.
    pub channel_id: Uuid,
}

// One seek per active community on `idx_events_addressable` (community, kind,
// pubkey, channel): the live kind:39000 rows the relay signed, in channel
// order, each tested for the tag: a `community` tag is the tag whose key (position 0)
// is `community` and whose value (position 1) is the owning community, not any
// array that merely contains the string, such as a `name` tag of a channel
// called `community`. Once every row carries it the read only
// walks the live rows and returns nothing. The cursor `($2, $3)` is the
// previous page's last `(community_id, channel_id)`; a community after it
// starts from the nil channel.
// scope-lint: fleet: relay maintenance scan over channels of every active community
const LIST_CHANNELS_WITH_UNTAGGED_METADATA_SQL: &str =
    "SELECT community.id AS community_id, community.host, stale.channel_id
     FROM communities community
     JOIN LATERAL (
         SELECT e.channel_id FROM events e
         JOIN channels ch
           ON ch.community_id = e.community_id AND ch.id = e.channel_id AND ch.deleted_at IS NULL
         WHERE e.community_id = community.id
           AND e.kind = 39000
           AND e.pubkey = $1
           AND e.deleted_at IS NULL
           AND e.channel_id > CASE WHEN community.id = $2 THEN $3
                                   ELSE '00000000-0000-0000-0000-000000000000'::uuid END
           AND NOT EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) AS tag(value)
                           WHERE tag.value ->> 0 = 'community'
                             AND tag.value ->> 1 = community.id::text)
         ORDER BY e.channel_id
         LIMIT $4
     ) stale ON true
     WHERE community.id >= $2
       AND community.archived_at IS NULL
       AND community.deleted_at IS NULL
       AND community.deletion_state = 'active'
     ORDER BY community.id, stale.channel_id
     LIMIT $4";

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

/// One page, in `(community_id, channel_id)` order, of live channels in
/// active communities whose live relay-signed kind:39000 lacks the
/// `community` tag. `after` is the previous page's last
/// `(community_id, channel_id)`. A page shorter than `limit` is the last one.
/// An internal cross-community maintenance read: callers must keep each
/// channel's community when publishing for it.
pub async fn list_channels_with_untagged_metadata(
    pool: &PgPool,
    relay_pubkey: &[u8],
    after: Option<(CommunityId, Uuid)>,
    limit: i64,
) -> Result<Vec<ChannelWithUntaggedMetadata>> {
    let mut connection =
        observability::acquire_writer(pool, observability::WriterOperation::Maintenance).await?;
    let (after_community, after_channel) =
        after.map_or((Uuid::nil(), Uuid::nil()), |(c, ch)| (*c.as_uuid(), ch));
    let rows = sqlx::query(LIST_CHANNELS_WITH_UNTAGGED_METADATA_SQL)
        .bind(relay_pubkey)
        .bind(after_community)
        .bind(after_channel)
        .bind(limit)
        .fetch_all(&mut *connection)
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(ChannelWithUntaggedMetadata {
                community_id: CommunityId::from_uuid(row.try_get("community_id")?),
                host: row.try_get("host")?,
                channel_id: row.try_get("channel_id")?,
            })
        })
        .collect()
}

/// Whether a live channel of community `$1` has a live relay-signed (`$2`)
/// kind:39000 without the `community` tag, as [`LIST_CHANNELS_WITH_UNTAGGED_METADATA_SQL`]
/// decides it: the tag at position 0 is `community` and the value at position 1
/// the community. One pass over the community's live kind:39000 rows, found by
/// the community/kind/pubkey index: it stops at the first untagged row, but in
/// the healthy case, with none, it reads every one. It runs only when a create
/// or an upgrade names a membership authority, never on an ordinary request.
const COMMUNITY_HAS_UNTAGGED_METADATA_SQL: &str = "SELECT EXISTS (
         SELECT 1 FROM events e
         JOIN channels ch
           ON ch.community_id = e.community_id AND ch.id = e.channel_id AND ch.deleted_at IS NULL
         WHERE e.community_id = $1
           AND e.kind = 39000
           AND e.pubkey = $2
           AND e.deleted_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) AS tag(value)
                           WHERE tag.value ->> 0 = 'community'
                             AND tag.value ->> 1 = $1::text))";

/// [`Db::community_has_untagged_group_metadata`] on a caller's connection, for
/// a write that decides it under its own locks.
pub(crate) async fn community_has_untagged_group_metadata_on(
    connection: &mut sqlx::PgConnection,
    community: CommunityId,
    relay_pubkey: &[u8],
) -> Result<bool> {
    Ok(sqlx::query_scalar(COMMUNITY_HAS_UNTAGGED_METADATA_SQL)
        .bind(community.as_uuid())
        .bind(relay_pubkey)
        .fetch_one(connection)
        .await?)
}

/// Why a channel can't name a membership authority yet: the community still
/// has a kind:39000 without its `community` tag. The text after the `error: `
/// prefix a caller adds.
pub const METADATA_NOT_REPAIRED: &str = "membership authority channels are unavailable while the community's channel metadata is being repaired; try again after the relay's startup repair reports repaired=0";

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

    /// Whether any live channel of the community still has a kind:39000
    /// without the `community` tag: the metadata a startup repair
    /// ([`Db::list_channels_with_untagged_metadata`]) has not reached yet, or
    /// that a replica of an older release wrote after it did.
    ///
    /// Scope: [`Scope::Community`].
    #[datastore_span(name = "community_has_untagged_group_metadata", system = "postgresql")]
    pub async fn community_has_untagged_group_metadata(
        &self,
        scope: Scope,
        relay_pubkey: &[u8],
    ) -> Result<bool> {
        let community = scope.community_key()?;
        let mut connection = self.pool.acquire().await?;
        community_has_untagged_group_metadata_on(&mut connection, community, relay_pubkey).await
    }

    /// One page of channels whose kind:39000 lacks the `community` tag. See
    /// [`list_channels_with_untagged_metadata`].
    ///
    /// Scope: [`Scope::Fleet`]; the page spans every community.
    #[datastore_span(name = "list_channels_with_untagged_metadata", system = "postgresql")]
    pub async fn list_channels_with_untagged_metadata(
        &self,
        scope: Scope,
        relay_pubkey: &[u8],
        after: Option<(CommunityId, Uuid)>,
        limit: i64,
    ) -> Result<Vec<ChannelWithUntaggedMetadata>> {
        scope.fleet_key()?;
        list_channels_with_untagged_metadata(&self.pool, relay_pubkey, after, limit).await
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
}
