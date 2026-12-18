//! The governed Git land: the one transaction in which a push takes effect
//! (`docs/spec/GitGovernanceLand.tla`, protocol "row").
//!
//! ```text
//!   hold      community shared ─► repo row KEY SHARE ─► announcement key ─►
//!             every key a revoking writer takes, shared ─► the authority,
//!             read in this transaction
//!   decide    (the caller's pure evaluator)
//!   swap      UPDATE manifest WHERE it is still the one read
//!             AND clock_timestamp() is before the authority's expiry
//!   receipt   (the caller's audit entry) ─► commit
//! ```
//!
//! No authority write can commit between `hold` and the commit: each one
//! takes, exclusively, a lock `hold` holds shared. Lands share all of them,
//! so they do not wait on each other to hold or decide. They do wait twice:
//! on the row, where a second swap waits for the first to commit and then
//! misses, and on the receipt, whose append takes the community's audit
//! chain exclusively until commit. So a community's lands, refusals and
//! governance writes commit one at a time. The audit lock is always taken
//! last, so it adds no cycle.
//!
//! The repository's `git_repo_names.manifest` is the committed state; the
//! object-store pointer is a cache written after commit.
use std::collections::BTreeMap;

use crate::{CommunityTx, Db, Result};
use buzz_core::governance::{GrantAction, RepoCoordinate};
use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::Row as _;
use uuid::Uuid;

const KIND_GIT_REPO_ANNOUNCEMENT: i32 = buzz_core::kind::KIND_GIT_REPO_ANNOUNCEMENT as i32;

/// The repository row as a land holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// Bumped by every repository-scoped authority write.
    pub version: u64,
    /// The committed manifest digest, if the row has one yet.
    pub manifest: Option<String>,
    /// The bound channel, once pinned.
    pub channel: Option<Uuid>,
}

/// What the relay knows about one key in the bound channel, read under a
/// land's locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    /// An unexpired ban names the key.
    pub banned: bool,
    /// The key is a member of the community.
    pub community_member: bool,
    /// Its stored role in the bound channel, if it is an active member.
    pub channel_role: Option<String>,
}

/// The facts of a key and, for an agent with a recorded owner, its owner's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFacts {
    /// The key's own facts.
    pub key: Facts,
    /// Its recorded owner and the owner's facts, if it is an agent with one.
    pub owner: Option<(Vec<u8>, Facts)>,
}

impl Facts {
    /// Admitted on its own: unbanned, and a community member unless the
    /// relay is open.
    pub fn admitted(&self, open: bool) -> bool {
        !self.banned && (open || self.community_member)
    }
}

impl KeyFacts {
    /// Git authority requires the key's admission and, when recorded, its
    /// owner's admission on both the direct and delegated routes.
    pub fn git_admitted(&self, open: bool) -> bool {
        self.admitted(open)
            && self
                .owner
                .as_ref()
                .is_none_or(|(_, owner)| owner.admitted(open))
    }

    /// Check Git admission for the key and its complete recorded owner chain.
    /// The caller chooses whether the read holds roster locks until its transaction ends.
    pub async fn read_admitted(
        &self,
        tx: &mut CommunityTx,
        reader: &[u8],
        open: bool,
        lock_membership: bool,
    ) -> Result<bool> {
        let community = tx.community();
        self.read_admitted_on(tx.conn(), community, reader, open, lock_membership)
            .await
    }

    async fn read_admitted_on(
        &self,
        conn: &mut sqlx::PgConnection,
        community: CommunityId,
        reader: &[u8],
        open: bool,
        lock_membership: bool,
    ) -> Result<bool> {
        if !self.git_admitted(open) {
            return Ok(false);
        }
        if self.owner.is_none() {
            return Ok(true);
        }
        Ok(
            controlling_person_on(conn, community, Uuid::nil(), reader, open, lock_membership)
                .await?
                .is_ok(),
        )
    }

    /// Admitted to the community: on its own, or, for an unbanned agent,
    /// through its recorded owner's admission, as the relay admits an agent
    /// its owner vouches for. Repository authority is evaluated separately:
    /// the key's own channel role or an owner-capped Git grant.
    pub fn admitted(&self, open: bool) -> bool {
        self.key.admitted(open)
            || (!self.key.banned && self.owner.as_ref().is_some_and(|(_, o)| o.admitted(open)))
    }
}

/// A won swap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swapped {
    /// The database clock when the swap's condition held.
    pub swapped_at: DateTime<Utc>,
    /// The authority version the swap committed under.
    pub version: u64,
}

/// Hold everything that can revoke a push to `repo` until the transaction
/// ends, and read its row. `None` when the repository has no row.
///
/// Lock order matches the writers': community, repository row, then the
/// announcement's replacement key (its rules), the admission key (bans,
/// timeouts, owner links), the channel's membership key
/// (role changes, removals), and the channel row (archive). Call before
/// reading any authority.
pub async fn hold(tx: &mut CommunityTx, repo: &RepoCoordinate) -> Result<Option<Held>> {
    let community = tx.community();
    crate::governance::fence_community_shared(tx, community).await?;
    let row = sqlx::query(
        "SELECT authority_version, manifest, channel_id FROM git_repo_names \
         WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3 FOR KEY SHARE",
    )
    .bind(community.as_uuid())
    .bind(&repo.name)
    .bind(&repo.owner)
    .fetch_optional(tx.conn())
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let version: i64 = row.try_get("authority_version")?;
    let held = Held {
        version: u64::try_from(version)
            .map_err(|_| crate::DbError::InvalidData("invalid authority version".into()))?,
        manifest: row.try_get("manifest")?,
        channel: row.try_get("channel_id")?,
    };
    hold_announcement(tx, repo).await?;
    crate::relay_invite::lock_admission_shared(tx.conn(), community).await?;
    if let Some(channel) = held.channel {
        hold_channel(tx, channel).await?;
    }
    Ok(Some(held))
}

/// For a read, after [`hold`] and any first pin: share the repository row,
/// which a land's swap must lock to move it, and read its manifest. A land
/// that commits first is seen; one that commits later waits for the read.
/// Shared, not taken in [`hold`], so first-touch readers pinning the same
/// row never hold it against each other. `None` when the row has no
/// manifest yet.
pub async fn hold_manifest(tx: &mut CommunityTx, repo: &RepoCoordinate) -> Result<Option<String>> {
    let community = tx.community();
    let manifest: Option<Option<String>> = sqlx::query_scalar(
        "SELECT manifest FROM git_repo_names \
         WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3 FOR SHARE",
    )
    .bind(community.as_uuid())
    .bind(&repo.name)
    .bind(&repo.owner)
    .fetch_optional(tx.conn())
    .await?;
    Ok(manifest.flatten())
}

/// Hold the announcement's replacement key, which every replacement of it
/// takes exclusively, so its rules cannot change before commit. Deleting the
/// announcement takes no such key, but it only removes rules: a land judged
/// under the stricter ones it removes is still allowed under what is left.
pub(crate) async fn hold_announcement(tx: &mut CommunityTx, repo: &RepoCoordinate) -> Result<()> {
    let owner = hex::decode(&repo.owner)
        .map_err(|_| crate::DbError::InvalidData("invalid repository owner".into()))?;
    let key = crate::replaceable::event_replacement_lock_key(
        tx.community(),
        KIND_GIT_REPO_ANNOUNCEMENT,
        &owner,
        Some(repo.name.as_bytes()),
    );
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(key)
        .execute(tx.conn())
        .await?;
    Ok(())
}

/// Hold the channel's membership key and then the channel row, both shared.
pub(crate) async fn hold_channel(tx: &mut CommunityTx, channel: Uuid) -> Result<()> {
    let community = tx.community();
    crate::channel_members::acquire_channel_membership_lock_shared(tx.conn(), community, channel)
        .await?;
    sqlx::query("SELECT 1 FROM channels WHERE community_id = $1 AND id = $2 FOR SHARE")
        .bind(community.as_uuid())
        .bind(channel)
        .fetch_optional(tx.conn())
        .await?;
    Ok(())
}

/// Pin the bound channel on a row that has none, then hold it. Only the first
/// pin counts; afterwards a governed rebind is the only way to move it.
pub async fn pin_channel(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
    channel: Uuid,
) -> Result<Option<Uuid>> {
    let community = tx.community();
    let pinned: Option<Option<Uuid>> = sqlx::query_scalar(
        "UPDATE git_repo_names SET channel_id = COALESCE(channel_id, $4) \
         WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3 RETURNING channel_id",
    )
    .bind(community.as_uuid())
    .bind(&repo.name)
    .bind(&repo.owner)
    .bind(channel)
    .fetch_optional(tx.conn())
    .await?;
    let pinned = pinned.flatten();
    if let Some(channel) = pinned {
        hold_channel(tx, channel).await?;
    }
    Ok(pinned)
}

/// Extract the channel from the first `buzz-channel` announcement tag.
pub(crate) fn announced_channel(tags: &[Vec<String>]) -> Option<Uuid> {
    tags.iter()
        .find(|tag| tag.first().is_some_and(|name| name == "buzz-channel"))
        .and_then(|tag| tag.get(1))
        .and_then(|value| value.parse().ok())
}

/// The repository's bound channel: its pin, or on a row with none yet,
/// `announced` pinned now. `None` when there is no pin and nothing to pin
/// (or no row).
///
/// The pin is the binding, the only one: the read gate, the hook, the land
/// and governance all read it, and an announcement's tag only ever seeds it.
/// Re-announcements supply the stored binding when there is one. The update
/// only fills a NULL; it waits on a land that is pinning the same row in its
/// own transaction.
pub async fn bind_channel(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
    announced: Option<Uuid>,
) -> Result<Option<Uuid>> {
    let community = tx.community();
    if let Some(channel) = announced {
        sqlx::query(
            "UPDATE git_repo_names SET channel_id = $4 \
             WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3 \
               AND channel_id IS NULL",
        )
        .bind(community.as_uuid())
        .bind(&repo.name)
        .bind(&repo.owner)
        .bind(channel)
        .execute(tx.conn())
        .await?;
    }
    let pinned: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT channel_id FROM git_repo_names \
         WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3",
    )
    .bind(community.as_uuid())
    .bind(&repo.name)
    .bind(&repo.owner)
    .fetch_optional(tx.conn())
    .await?;
    Ok(pinned.flatten())
}

/// Move the pin to `channel`: a governed bind, whose command holds the
/// repository's exclusive fence and has checked an admin of both channels.
/// Nothing else moves a pin.
pub async fn rebind(tx: &mut CommunityTx, repo: &RepoCoordinate, channel: Uuid) -> Result<()> {
    let community = tx.community();
    let moved = sqlx::query(
        "UPDATE git_repo_names SET channel_id = $4 \
         WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3",
    )
    .bind(community.as_uuid())
    .bind(&repo.name)
    .bind(&repo.owner)
    .bind(channel)
    .execute(tx.conn())
    .await?;
    if moved.rows_affected() != 1 {
        return Err(crate::DbError::AccessDenied(
            "restricted: governance authority required".into(),
        ));
    }
    Ok(())
}

/// The facts the evaluator credits `key` with in `channel`, read under the
/// land's locks. Locks the key's community membership, and an agent's
/// owner's, so neither can be removed before commit.
///
/// The owner's row is locked first, then the key's. `read_admitted` and
/// `controlling_person` lock further owners afterwards, in chain order, which
/// reverses a member removal's owner-then-agents order. Callers hold the
/// community fence, which a removal takes exclusively before it locks any row
/// (`begin_member_removal`), so the two never interleave; were they to, Postgres
/// would abort one side, which fails closed. The owner link itself cannot move
/// under the land, which holds admission.
pub async fn key_facts(tx: &mut CommunityTx, channel: Uuid, key: &[u8]) -> Result<KeyFacts> {
    let community = tx.community();
    load_key_facts(tx.conn(), community, channel, key, true).await
}

/// Read-door snapshot of key and owner facts, without roster row locks.
/// Unlike a land, this snapshot does not fence later membership changes.
pub async fn key_facts_for_read(
    tx: &mut CommunityTx,
    channel: Uuid,
    key: &[u8],
) -> Result<KeyFacts> {
    let community = tx.community();
    load_key_facts(tx.conn(), community, channel, key, false).await
}

async fn load_key_facts(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    channel: Uuid,
    key: &[u8],
    lock_membership: bool,
) -> Result<KeyFacts> {
    let owner: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(community.as_uuid())
    .bind(key)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    let owner = match owner {
        Some(owner) => {
            let facts = facts(conn, community, channel, &owner, lock_membership).await?;
            Some((owner, facts))
        }
        None => None,
    };
    Ok(KeyFacts {
        key: facts(conn, community, channel, key, lock_membership).await?,
        owner,
    })
}

/// One key's facts, optionally locking its community membership for a land.
async fn facts(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    channel: Uuid,
    key: &[u8],
    lock_membership: bool,
) -> Result<Facts> {
    // scope-lint: roster: returns the role; Git authority and governance deny a writer
    let row = sqlx::query(
        "SELECT \
           EXISTS (SELECT 1 FROM community_bans WHERE community_id = $1 AND pubkey = $3 \
                   AND banned AND (ban_expires_at IS NULL OR ban_expires_at > clock_timestamp())) \
             AS banned, \
           (SELECT m.role::text FROM channel_members m JOIN channels c \
              ON c.community_id = m.community_id AND c.id = m.channel_id AND c.deleted_at IS NULL \
            WHERE m.community_id = $1 AND m.channel_id = $2 AND m.pubkey = $3 \
              AND m.removed_at IS NULL) AS channel_role",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    let membership_query = if lock_membership {
        "SELECT 1 FROM relay_members WHERE community_id = $1 AND pubkey = encode($2, 'hex') FOR KEY SHARE"
    } else {
        "SELECT 1 FROM relay_members WHERE community_id = $1 AND pubkey = encode($2, 'hex')"
    };
    let member: Option<i32> = sqlx::query_scalar(membership_query)
        .bind(community.as_uuid())
        .bind(key)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(Facts {
        banned: row.try_get("banned")?,
        community_member: member.is_some(),
        channel_role: row.try_get("channel_role")?,
    })
}

/// Whether the bound channel is archived (or gone), read under the land's
/// lock on its row.
pub async fn channel_closed(tx: &mut CommunityTx, channel: Uuid) -> Result<bool> {
    let community = tx.community();
    let open: Option<bool> = sqlx::query_scalar(
        "SELECT archived_at IS NULL AND deleted_at IS NULL FROM channels \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .fetch_optional(tx.conn())
    .await?;
    Ok(open != Some(true))
}

/// Every reserved repository in the transaction's community.
pub async fn reserved_repos(tx: &mut CommunityTx) -> Result<Vec<RepoCoordinate>> {
    let community = tx.community();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT owner_pubkey, repo_id FROM git_repo_names \
         WHERE community_id = $1",
    )
    .bind(community.as_uuid())
    .fetch_all(tx.conn())
    .await?;
    Ok(rows
        .into_iter()
        .map(|(owner, name)| RepoCoordinate { owner, name })
        .collect())
}

/// Whether the community admits only roster members, read in the caller's
/// transaction so a Git decision applies the setting it read with its other
/// authority ([`Db::community_requires_relay_membership`]). An inactive
/// community fails closed; a missing row stays open.
///
/// Holds the community fence shared until commit: closing the community
/// takes it alone, so a close and a decision that read the community open
/// are serialized. A caller that needs the fence alone takes it first.
pub async fn members_only(tx: &mut CommunityTx) -> Result<bool> {
    let community = tx.community();
    crate::governance::fence_community_shared(tx, community).await?;
    Ok(sqlx::query_scalar(
        "SELECT require_relay_membership OR archived_at IS NOT NULL \
         OR deleted_at IS NOT NULL OR deletion_state <> 'active' FROM communities WHERE id = $1",
    )
    .bind(community.as_uuid())
    .fetch_optional(tx.conn())
    .await?
    .unwrap_or(false))
}

/// The tags of the repository's current announcement, read in the land.
pub async fn announcement_tags(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
) -> Result<Option<Vec<Vec<String>>>> {
    let community = tx.community();
    let tags: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT tags FROM events WHERE community_id = $1 AND kind = $4 \
         AND pubkey = decode($2, 'hex') AND d_tag = $3 AND deleted_at IS NULL \
         ORDER BY created_at DESC, id ASC LIMIT 1",
    )
    .bind(community.as_uuid())
    .bind(&repo.owner)
    .bind(&repo.name)
    .bind(KIND_GIT_REPO_ANNOUNCEMENT)
    .fetch_optional(tx.conn())
    .await?;
    Ok(tags.map(serde_json::from_value).transpose()?)
}

/// Why a swap did not move the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Miss {
    /// A concurrent land won, the row is gone, or the authority expired.
    Superseded,
    /// The swap would have won, but the caller's issuer assertion expired.
    IssuerExpired,
    /// The virtual grant that admitted this change is no longer current.
    GrantRetired,
}

/// Move the repository from `seen` to `new` if it is still at `seen` and the
/// database clock is before both `grant_until` and `issuer_until`.
///
/// The row is locked before the clock is read. A single conditional UPDATE
/// would read the clock, then wait on any holder of the row, and re-check
/// only if the holder changed it, so it could write past a deadline.
/// A second swap of the same row waits here for the first to commit, then
/// sees the committed value and misses.
///
/// One clock read decides the write and the reason. The issuer's deadline
/// is reported apart from the grant's, and only when nothing else missed:
/// `IssuerExpired` means the swap would otherwise have won.
pub async fn swap(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
    seen: Option<&str>,
    new: &str,
    grant_until: Option<DateTime<Utc>>,
    issuer_until: Option<DateTime<Utc>>,
    virtual_grant: Option<crate::nip_fi_virtual::VirtualGrant>,
) -> Result<std::result::Result<Swapped, Miss>> {
    let community = tx.community();
    sqlx::query(
        "SELECT 1 FROM git_repo_names \
         WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3 \
         FOR NO KEY UPDATE",
    )
    .bind(community.as_uuid())
    .bind(&repo.name)
    .bind(&repo.owner)
    .execute(tx.conn())
    .await?;
    // Serialize with removal through commit. Time spent waiting for the
    // grant lock counts against both deadlines below.
    if let Some(grant) = virtual_grant {
        if !grant.lock_current(tx).await? {
            return Ok(Err(Miss::GrantRetired));
        }
    }
    // `cur` reads the locked row against one clock sample; `up` writes only
    // when all three hold. The outer SELECT returns the decision even when
    // `up` is empty, which RETURNING alone would not.
    let row = sqlx::query(
        "WITH now AS MATERIALIZED (SELECT clock_timestamp() AS t), \
         cur AS MATERIALIZED ( \
           SELECT r.manifest IS NOT DISTINCT FROM $4 AS cas_ok, \
                  ($6::timestamptz IS NULL OR now.t < $6) AS grant_live, \
                  ($7::timestamptz IS NULL OR now.t < $7) AS issuer_live, \
                  now.t, r.authority_version \
           FROM git_repo_names r, now \
           WHERE r.community_id = $1 AND r.repo_id = $2 AND r.owner_pubkey = $3), \
         up AS ( \
           UPDATE git_repo_names r SET manifest = $5 FROM cur \
           WHERE r.community_id = $1 AND r.repo_id = $2 AND r.owner_pubkey = $3 \
             AND cur.cas_ok AND cur.grant_live AND cur.issuer_live \
           RETURNING 1) \
         SELECT cur.cas_ok, cur.grant_live, cur.issuer_live, cur.t, cur.authority_version, \
                EXISTS (SELECT 1 FROM up) AS swapped \
         FROM cur",
    )
    .bind(community.as_uuid())
    .bind(&repo.name)
    .bind(&repo.owner)
    .bind(seen)
    .bind(new)
    .bind(grant_until)
    .bind(issuer_until)
    .fetch_optional(tx.conn())
    .await?;
    let Some(row) = row else {
        return Ok(Err(Miss::Superseded));
    };
    if row.try_get("swapped")? {
        let version: i64 = row.try_get("authority_version")?;
        return Ok(Ok(Swapped {
            swapped_at: row.try_get("t")?,
            version: u64::try_from(version)
                .map_err(|_| crate::DbError::InvalidData("invalid authority version".into()))?,
        }));
    }
    let (cas_ok, grant_live): (bool, bool) = (row.try_get("cas_ok")?, row.try_get("grant_live")?);
    Ok(Err(if cas_ok && grant_live {
        Miss::IssuerExpired
    } else {
        Miss::Superseded
    }))
}

/// The newest stored event, retained ones included, at a kind:30618
/// coordinate from a stamp on.
const NEXT_REF_STATE_SQL: &str = "SELECT extract(epoch FROM max(created_at))::bigint FROM events \
     WHERE community_id = $1 AND kind = $2 AND pubkey = $3 AND d_tag = $4 \
       AND created_at >= to_timestamp($5)";

/// The `created_at` for this relay's next kind:30618 on `repo_id`: `at`, or
/// one second after the coordinate's newest stored event at or after `at`
/// when there is one.
///
/// Readers take the latest event at a coordinate, so a notice stamped at or
/// below an older one would be shadowed by it: by an event a relay with a
/// faster clock wrote before an upgrade, or by the empty notice of an earlier
/// reservation of the name. Soft-deleted events count too: one retained at
/// the chosen stamp could carry the new notice's id, and the insert would
/// then store nothing. A stored event below `at` sorts before the notice and
/// cannot share its id, so only the range from `at` is read, through
/// `idx_events_community_pubkey_kind_created` (the parameterized index holds
/// live rows only). `at` stays near now: a land passes its manifest's
/// `published_at`, which `next_published_at` makes at least the writing
/// instance's clock (plus one after an unstamped parent), and a reservation
/// passes the current time. Read under the repository row's lock,
/// so the lands that write this coordinate take their stamps one at a time.
pub async fn next_ref_state_at(
    tx: &mut CommunityTx,
    relay: &[u8],
    repo_id: &str,
    at: u64,
) -> Result<u64> {
    let since = i64::try_from(at)
        .map_err(|_| crate::DbError::InvalidData("kind:30618 stamp out of range".into()))?;
    let newest: Option<i64> = sqlx::query_scalar(NEXT_REF_STATE_SQL)
        .bind(tx.community().as_uuid())
        .bind(buzz_core::kind::KIND_GIT_REPO_STATE as i32)
        .bind(relay)
        .bind(repo_id)
        .bind(since)
        .fetch_one(tx.conn())
        .await?;
    Ok(match newest.and_then(|newest| u64::try_from(newest).ok()) {
        Some(newest) => at.max(newest.saturating_add(1)),
        None => at,
    })
}

/// Maximum number of ownership edges Git can attribute in one community.
const MAX_OWNER_DEPTH: i32 = 16;

/// Resolve the current Git actor under the admission fence. The immediate
/// owner's role caps the grant separately. Return a refusal when the actor
/// has no bounded controller or when a further owner lacks admission.
pub async fn controlling_person(
    tx: &mut CommunityTx,
    channel: Uuid,
    actor: &[u8],
    open: bool,
) -> Result<std::result::Result<Vec<u8>, &'static str>> {
    let community = tx.community();
    controlling_person_on(tx.conn(), community, channel, actor, open, true).await
}

async fn controlling_person_on(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    channel: Uuid,
    actor: &[u8],
    open: bool,
    lock_membership: bool,
) -> Result<std::result::Result<Vec<u8>, &'static str>> {
    let path: Vec<(Vec<u8>, Option<Vec<u8>>, i32)> = sqlx::query_as(
        "WITH RECURSIVE path(key, depth) AS (
            SELECT $2::bytea, 0
            UNION ALL
            SELECT u.agent_owner_pubkey, p.depth + 1 FROM path p
            JOIN users u ON u.community_id=$1 AND u.pubkey=p.key
            WHERE u.agent_owner_pubkey IS NOT NULL AND p.depth < $3
        )
        SELECT p.key, u.agent_owner_pubkey, p.depth FROM path p
        LEFT JOIN users u ON u.community_id=$1 AND u.pubkey=p.key ORDER BY p.depth",
    )
    .bind(community.as_uuid())
    .bind(actor)
    .bind(MAX_OWNER_DEPTH)
    .fetch_all(&mut *conn)
    .await?;
    for (key, next, depth) in path {
        if depth >= 2
            && !facts(conn, community, channel, &key, lock_membership)
                .await?
                .admitted(open)
        {
            return Ok(Err("controlling owner is not admitted"));
        }
        if next.is_none() {
            return Ok(Ok(key));
        }
    }
    Ok(Err(
        "agent ownership chain is cyclic or longer than 16 edges",
    ))
}

/// One repository's push receipts, through `idx_audit_git_landed`.
const INTRODUCERS_SQL: &str = "WITH RECURSIVE attribution(key) AS (
    SELECT seed FROM audit_log a CROSS JOIN LATERAL
        unnest(ARRAY[a.actor_pubkey,decode(a.detail->>'for','hex')]) AS seed
    WHERE a.community_id=$1 AND a.object_id=$2 AND a.action='git_landed' AND a.detail->>'kind'='push'
      AND seed IS NOT NULL
      AND ($3::text[] IS NULL OR NOT (a.detail ? 'brought') OR (a.detail->'brought') ?| $3::text[])
    UNION
    SELECT u.agent_owner_pubkey FROM attribution a JOIN users u
        ON u.community_id=$1 AND u.pubkey=a.key WHERE u.agent_owner_pubkey IS NOT NULL
) SELECT encode(key,'hex') FROM attribution";

/// All principals who brought any of these commits on any ref. For legacy
/// push receipts without commit lists, conservatively exclude that pusher.
/// Without a complete commit list, exclude every prior pusher.
/// Resolve later ownership registrations under the land's admission fence.
pub async fn introducers(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
    commits: Option<&[String]>,
) -> Result<Vec<String>> {
    // UNION over keys visits a shared ancestor or a historical cycle just once.
    Ok(sqlx::query_scalar(INTRODUCERS_SQL)
        .bind(tx.community().as_uuid())
        .bind(repo.to_string())
        .bind(commits)
        .fetch_all(tx.conn())
        .await?)
}

/// Each key and every owner recorded above it, each with its recorded
/// owner. A cycle is visited once.
const OWNER_EDGES_SQL: &str = "WITH RECURSIVE closure(key) AS (
    SELECT unnest($2::bytea[])
    UNION
    SELECT u.agent_owner_pubkey FROM closure c JOIN users u
        ON u.community_id=$1 AND u.pubkey=c.key WHERE u.agent_owner_pubkey IS NOT NULL
) SELECT encode(c.key,'hex'), encode(u.agent_owner_pubkey,'hex') FROM closure c
    LEFT JOIN users u ON u.community_id=$1 AND u.pubkey=c.key";

/// `keys` (hex) and every owner recorded above them, each mapped to its
/// recorded owner (`None` for none), read in the land's transaction so an
/// ownership registered since a commit was signed counts.
pub async fn owner_edges(
    tx: &mut CommunityTx,
    keys: &[String],
) -> Result<BTreeMap<String, Option<String>>> {
    if keys.is_empty() {
        return Ok(BTreeMap::new());
    }
    let keys = keys
        .iter()
        .map(hex::decode)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| crate::DbError::InvalidData("invalid signer key".into()))?;
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(OWNER_EDGES_SQL)
        .bind(tx.community().as_uuid())
        .bind(&keys)
        .fetch_all(tx.conn())
        .await?;
    Ok(rows.into_iter().collect())
}

/// Authority and committed state of a pinned, ungoverned repository from one
/// current primary snapshot.
pub struct ReadSnapshot {
    /// Authority version read with the reader and repository.
    pub version: u64,
    /// The committed manifest digest, if the repository has landed.
    pub manifest: Option<String>,
    /// Whether the reader and its recorded owner chain are admitted.
    pub admitted: bool,
    /// The reader and its recorded owner's admission and channel roles.
    pub facts: KeyFacts,
    /// The highest live grant the owner issued to the reader, if any.
    pub grant: Option<GrantAction>,
}

impl Db {
    /// Check whether the read can be decided without taking land locks.
    ///
    /// The snapshot is the read's decision point. A floor, rebind, revocation
    /// or land committed before it is observed. A later commit cannot change
    /// what this request already picked. Governed reads still record and
    /// decide under their locks. Unpinned rows fall back to first-touch pinning.
    #[datastore_span(name = "git_ungoverned_read_snapshot", system = "postgresql")]
    pub async fn git_ungoverned_read_snapshot(
        &self,
        community: CommunityId,
        repo: &RepoCoordinate,
        reader: &[u8],
        open: bool,
    ) -> Result<Option<ReadSnapshot>> {
        let conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let mut tx = sqlx::Transaction::begin(
            conn,
            Some(sqlx::SqlStr::from_static(
                "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
            )),
        )
        .await?;
        let row: Option<(Uuid, Option<String>, bool, i64)> = sqlx::query_as(
            "SELECT repo.channel_id, repo.manifest, c.require_relay_membership, repo.authority_version \
             FROM git_repo_names repo JOIN communities c ON c.id = repo.community_id \
             WHERE repo.community_id = $1 AND repo.repo_id = $2 AND repo.owner_pubkey = $3 \
               AND repo.channel_id IS NOT NULL AND c.deletion_state = 'active' \
               AND c.deleted_at IS NULL AND c.archived_at IS NULL \
               AND NOT EXISTS (SELECT 1 FROM audit_log a WHERE a.community_id = repo.community_id \
                 AND a.action = 'governance_changed' AND a.detail->>'document' = ANY($4))",
        )
        .bind(community.as_uuid())
        .bind(&repo.name)
        .bind(&repo.owner)
        .bind(&crate::governance::governing_documents(repo)[..])
        .fetch_optional(&mut *tx)
        .await?;
        let Some((channel, manifest, members_only, version)) = row else {
            tx.rollback().await?;
            return Ok(None);
        };
        let facts = load_key_facts(&mut tx, community, channel, reader, false).await?;
        let admitted = facts
            .read_admitted_on(&mut tx, community, reader, open && !members_only, false)
            .await?;
        let grant = match &facts.owner {
            Some((owner, _)) => crate::git_grants::highest(
                // A floor makes the repository governed, so no lifetime cap
                // can apply in the ungoverned snapshot.
                &crate::git_grants::live_on(&mut tx, community, repo, reader, owner, None).await?,
            ),
            None => None,
        };
        tx.commit().await?;
        Ok(Some(ReadSnapshot {
            version: u64::try_from(version)
                .map_err(|_| crate::DbError::InvalidData("invalid authority version".into()))?,
            manifest,
            admitted,
            facts,
            grant,
        }))
    }

    /// The repository's committed manifest digest, read from the writer.
    #[datastore_span(name = "git_repo_manifest", system = "postgresql")]
    pub async fn git_repo_manifest(
        &self,
        community: CommunityId,
        repo: &RepoCoordinate,
    ) -> Result<Option<String>> {
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let manifest: Option<Option<String>> = sqlx::query_scalar(
            "SELECT manifest FROM git_repo_names \
             WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3",
        )
        .bind(community.as_uuid())
        .bind(&repo.name)
        .bind(&repo.owner)
        .fetch_optional(&mut *connection)
        .await?;
        Ok(manifest.flatten())
    }

    /// [`bind_channel`] in its own transaction, for paths outside a land.
    #[datastore_span(name = "git_repo_channel", system = "postgresql")]
    pub async fn git_repo_channel(
        &self,
        community: CommunityId,
        repo: &RepoCoordinate,
        announced: Option<Uuid>,
    ) -> Result<Option<Uuid>> {
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let channel = bind_channel(&mut tx, repo, announced).await?;
        tx.commit().await?;
        Ok(channel)
    }

    /// Adopt `cache`, a manifest a relay that predates governed lands
    /// published directly on the committed `row`, for an ungoverned
    /// repository: move the row to it. False, moving nothing, if the row
    /// moved meanwhile or governance is in force for the repository.
    /// Governance writes hold the community or the row, so neither can
    /// change between the swap and the check.
    #[datastore_span(name = "git_repo_adopt", system = "postgresql")]
    pub async fn git_repo_adopt(
        &self,
        community: CommunityId,
        repo: &RepoCoordinate,
        row: &str,
        cache: &str,
    ) -> Result<bool> {
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        crate::governance::fence_community_shared(&mut tx, community).await?;
        if swap(&mut tx, repo, Some(row), cache, None, None, None)
            .await?
            .is_err()
            || crate::governance::governed(&mut tx, repo).await?
        {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Resolve a cache fallback when a repository has no committed manifest.
    /// A governed repository accepts only the exact announcement seed. A
    /// read observes the digest; a write or enable pins it. None means the
    /// cache was refused.
    #[datastore_span(name = "git_repo_bootstrap_manifest", system = "postgresql")]
    pub async fn git_repo_bootstrap_manifest(
        &self,
        community: CommunityId,
        repo: &RepoCoordinate,
        digest: &str,
        announcement_seed: bool,
        pin: bool,
    ) -> Result<Option<String>> {
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        crate::governance::fence_community_shared(&mut tx, community).await?;
        let existing: Option<Option<String>> = sqlx::query_scalar(
            "SELECT manifest FROM git_repo_names \
             WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3 FOR UPDATE",
        )
        .bind(community.as_uuid())
        .bind(&repo.name)
        .bind(&repo.owner)
        .fetch_optional(tx.conn())
        .await?;
        if let Some(Some(committed)) = existing {
            tx.commit().await?;
            return Ok(Some(committed));
        }
        if !announcement_seed && crate::governance::governed(&mut tx, repo).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        if pin && existing.is_some() {
            sqlx::query(
                "UPDATE git_repo_names SET manifest = $4 \
                 WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3",
            )
            .bind(community.as_uuid())
            .bind(&repo.name)
            .bind(&repo.owner)
            .bind(digest)
            .execute(tx.conn())
            .await?;
        }
        tx.commit().await?;
        Ok(Some(digest.to_owned()))
    }
}

#[cfg(test)]
#[path = "git_land/postgres_tests.rs"]
mod postgres_tests;
