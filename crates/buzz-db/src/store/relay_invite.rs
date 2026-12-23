//! Use-limited relay invite persistence (v2 opaque tokens).
//!
//! Unlike the stateless v1 HMAC invite tokens in `buzz-relay::invite_token`,
//! v2 invites are backed by durable rows in `relay_invites`. The table stores
//! only `SHA-256(code)` — never the reusable bearer secret — so a leaked
//! database does not immediately yield valid invite codes.
//!
//! Every lookup binds both `(community_id, token_hash)` to prevent cross-tenant
//! authorization seams: a code minted on tenant A presented to tenant B returns
//! `Invalid`, not a membership.
//!
//! ## Atomic redemption
//!
//! `claim_relay_invite` executes the full redemption in one PostgreSQL
//! transaction: `SELECT FOR UPDATE` on the invite row, membership insert,
//! join-policy evidence insert, and `use_count` increment all commit together.
//! `FOR UPDATE` serializes concurrent claims for one invite across relay
//! processes — exactly one claimant can win the final slot.

use crate::Scope;
use buzz_core::invite::{
    encode_v2_code, hash_v2_code, MAX_INVITE_TTL_SECS, MAX_INVITE_USES, MIN_INVITE_TTL_SECS,
    V2_SECRET_LEN,
};
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row as _};
use uuid::Uuid;

use crate::error::Result;
use crate::relay_members::{write_nip43_membership_snapshot, MembershipWrite};
use crate::{CommunityId, Db};

mod claim_owner;
mod manage;
mod revocation;

/// Test-only pause point in the invite claim, keyed by community so
/// concurrent tests arm independent gates. Compiled out of non-test builds.
#[cfg(test)]
pub(crate) mod test_hook {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex};

    use tokio::sync::{oneshot, Notify};

    use crate::CommunityId;

    struct Gate {
        arrived: oneshot::Sender<()>,
        release: Arc<Notify>,
    }

    static BEFORE_MEMBERSHIP_INSERT: LazyLock<Mutex<HashMap<CommunityId, Gate>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// Arm a one-shot pause for `community`'s next claim, just before its
    /// membership INSERT. Await the receiver to know the claim got there;
    /// `notify_one` on the release lets it continue.
    pub(crate) fn arm_before_membership_insert(
        community: CommunityId,
    ) -> (oneshot::Receiver<()>, Arc<Notify>) {
        let (arrived, rx) = oneshot::channel();
        let release = Arc::new(Notify::new());
        BEFORE_MEMBERSHIP_INSERT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                community,
                Gate {
                    arrived,
                    release: release.clone(),
                },
            );
        (rx, release)
    }

    pub(super) async fn before_membership_insert(community: CommunityId) {
        let gate = BEFORE_MEMBERSHIP_INSERT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&community);
        if let Some(gate) = gate {
            let _ = gate.arrived.send(());
            gate.release.notified().await;
        }
    }
}
use crate::relay_members::{is_admin, lock_member_role};
pub use claim_owner::{claim_relay_membership_with_owner, MembershipClaimResult};
pub use manage::{
    list_relay_invites, revoke_relay_invite, InviteSelector, InviteStatus, InviteSummary,
    RevokedInvite, MAX_INVITE_LIST_LIMIT,
};
pub(crate) use revocation::{
    revoke_banned_issuer_invites, revoke_former_admin_invites, revoke_restricted_agent_invites,
};

/// Outcome of a v2 invite claim. Expected invalid/expired/exhausted states are
/// typed variants so the relay layer can map them to distinct HTTP responses
/// without inspecting database errors.
#[derive(Debug, PartialEq)]
pub enum ClaimOutcome {
    /// A new relay member was inserted. `use_count` is the post-increment count;
    /// `uses_remaining` is `None` for unlimited invites.
    Joined {
        /// Post-claim use count.
        use_count: i32,
        /// Remaining slots, or `None` when the invite is unlimited.
        uses_remaining: Option<i32>,
    },
    /// The claimer was already a member. `use_count` was NOT incremented.
    AlreadyMember {
        /// Current use count (unchanged by this claim).
        use_count: i32,
        /// Remaining slots, or `None` when the invite is unlimited.
        uses_remaining: Option<i32>,
    },
    /// The invite's `expires_at` has passed.
    Expired,
    /// The invite's use budget is fully consumed.
    Exhausted,
    /// No invite row matches `(community_id, token_hash)`.
    Invalid,
    /// The issuer's invitation was permanently revoked.
    Revoked,
    /// The issuer or its owner is currently banned or timed out.
    IssuerRestricted,
    /// The claimant or its verified owner is banned or timed out.
    Restricted,
}

/// A completed claim and whether its committed transaction first recorded an owner.
pub struct InviteClaimResult {
    /// Membership or denial outcome.
    pub outcome: ClaimOutcome,
    /// Notify ownerless sockets only after a successful commit created the link.
    pub owner_link_created: bool,
    /// User rows first created by this successful transaction.
    pub users_created: u64,
}

impl From<ClaimOutcome> for InviteClaimResult {
    fn from(outcome: ClaimOutcome) -> Self {
        Self {
            outcome,
            owner_link_created: false,
            users_created: 0,
        }
    }
}

/// A freshly minted v2 invite, including the plaintext code and metadata.
#[derive(Debug)]
pub struct MintedInvite {
    /// The full v2 code string (`v2.<base64url secret>`). Returned to the caller
    /// exactly once; the database stores only the SHA-256 hash.
    pub code: String,
    /// When the invite expires (UTC); `None` for an invite that never expires.
    pub expires_at: Option<DateTime<Utc>>,
    /// `None` means unlimited; `Some(n)` means at most `n` uses.
    pub max_uses: Option<i32>,
    /// Remaining uses at mint time (equals `max_uses` when bounded, `None`
    /// when unlimited).
    pub uses_remaining: Option<i32>,
    /// The invite's database-generated UUID.
    pub invite_id: uuid::Uuid,
}

/// How long a minted invite stays claimable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteExpiry {
    /// Expires this many seconds after minting, within the shared lifetime range.
    After(u64),
    /// Never expires; stored as a NULL `expires_at`. Revoke it to shut it off.
    Never,
}

fn validate_mint_inputs(expiry: InviteExpiry, max_uses: Option<i32>) -> Result<()> {
    if let InviteExpiry::After(ttl_secs) = expiry {
        if !(MIN_INVITE_TTL_SECS..=MAX_INVITE_TTL_SECS).contains(&ttl_secs) {
            return Err(crate::error::DbError::InvalidData(format!(
                "ttl_secs must be between {MIN_INVITE_TTL_SECS} and {MAX_INVITE_TTL_SECS}"
            )));
        }
    }

    if let Some(max_uses) = max_uses {
        if !(1..=MAX_INVITE_USES).contains(&max_uses) {
            return Err(crate::error::DbError::InvalidData(format!(
                "max_uses must be between 1 and {MAX_INVITE_USES}"
            )));
        }
    }

    Ok(())
}

fn is_canonical_invite_pubkey(pubkey: &str) -> bool {
    pubkey.len() == 64
        && pubkey
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Mint a v2 invite: generate a 32-byte random secret, hash it, persist the
/// row, and return the plaintext code plus metadata.
///
/// A finite `expiry` must be in the shared invite lifetime range.
/// `max_uses` must be `None` (unlimited) or `Some(1..=10000)`.
pub async fn mint_relay_invite(
    pool: &PgPool,
    community: CommunityId,
    created_by: &str,
    expiry: InviteExpiry,
    max_uses: Option<i32>,
) -> Result<MintedInvite> {
    mint(pool, community, created_by, expiry, max_uses, false).await
}

/// Like [`mint_relay_invite`], but refuses with
/// [`DbError::InviteIssuerNotAdmin`](crate::DbError::InviteIssuerNotAdmin)
/// unless `created_by` is an owner or admin inside the mint transaction. The
/// role row is held `FOR SHARE` through commit, so a concurrent demotion,
/// removal or ownership transfer either lands first and refuses this mint or
/// waits for it.
pub async fn mint_relay_invite_as_admin(
    pool: &PgPool,
    community: CommunityId,
    created_by: &str,
    expiry: InviteExpiry,
    max_uses: Option<i32>,
) -> Result<MintedInvite> {
    mint(pool, community, created_by, expiry, max_uses, true).await
}

async fn mint(
    pool: &PgPool,
    community: CommunityId,
    created_by: &str,
    expiry: InviteExpiry,
    max_uses: Option<i32>,
    require_admin: bool,
) -> Result<MintedInvite> {
    validate_mint_inputs(expiry, max_uses)?;
    if !is_canonical_invite_pubkey(created_by) {
        return Err(crate::error::DbError::InvalidData(
            "invalid invitation issuer".into(),
        ));
    }

    // Generate 32 random bytes and encode as base64url — this is the secret.
    let secret: [u8; V2_SECRET_LEN] = rand::random();
    let code = encode_v2_code(&secret);
    let token_hash = hash_v2_code(&code);
    let now = Utc::now();
    let expires_at = match expiry {
        InviteExpiry::After(ttl_secs) => Some(now + chrono::Duration::seconds(ttl_secs as i64)),
        InviteExpiry::Never => None,
    };

    // Mint a v2 opaque invite inside the same lifecycle gate as every other
    // community-scoped database write. The app-side guard is the community
    // fence: it holds the shared deletion lock and refuses quiescing writes
    // before the insert.
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    lock_admission(tx.conn(), community).await?;
    if require_admin && !is_admin(lock_member_role(tx.conn(), community, created_by).await?) {
        return Err(crate::DbError::InviteIssuerNotAdmin);
    }
    if principal_restricted(tx.conn(), community, created_by).await? {
        return Err(crate::DbError::InviteRestricted);
    }
    let invite_id = buzz_core::new_row_id();
    sqlx::query(
        "INSERT INTO relay_invites \
         (id, community_id, token_hash, max_uses, expires_at, created_by, legacy_admission) \
         VALUES ($1, $2, $3, $4, $5, $6, false)",
    )
    .bind(invite_id)
    .bind(community.as_uuid())
    .bind(token_hash.as_slice())
    .bind(max_uses)
    .bind(expires_at)
    .bind(created_by)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;

    Ok(MintedInvite {
        code,
        expires_at,
        max_uses,
        uses_remaining: max_uses,
        invite_id,
    })
}

/// Lock invitation admission against community restriction and owner writes.
/// Call before reading restrictions or locking an invite row, and hold to commit.
/// A joined claim holds it through its NIP-43 membership snapshot, so mint, ban,
/// timeout and first owner link wait for that snapshot, which grows with the
/// member count. Claims reject unknown codes before taking it.
pub(crate) async fn lock_admission(
    tx: &mut sqlx::PgConnection,
    community: CommunityId,
) -> Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(\
         hashtextextended('invite-admission:' || $1::text, 0))",
    )
    .bind(community.as_uuid())
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Hold invitation admission shared: a governed Git land holds it while it
/// decides, so no ban or first owner link commits under it, and lands do not
/// wait on each other for it.
pub(crate) async fn lock_admission_shared(
    tx: &mut sqlx::PgConnection,
    community: CommunityId,
) -> Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared(\
         hashtextextended('invite-admission:' || $1::text, 0))",
    )
    .bind(community.as_uuid())
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Record that `pubkey` accepted `policy_version`, on the claim's transaction.
///
/// The member row is locked `FOR KEY SHARE` first (`NotFound` when it is gone),
/// so a concurrent removal of the member, which locks it `FOR UPDATE` and then
/// deletes the member's acceptances, either waits for this transaction and
/// deletes the acceptance with the member, or commits first and this write
/// fails. A membership `INSERT ... ON CONFLICT DO NOTHING` locks nothing when
/// the member already exists, so it cannot stand in for this lock.
async fn record_join_policy_acceptance(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    pubkey: &str,
    policy_version: &str,
) -> Result<()> {
    crate::store::reference_check::require_relay_member(conn, community, pubkey).await?;
    sqlx::query(
        "INSERT INTO join_policy_acceptances (community_id, pubkey, policy_version) \
         VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .bind(policy_version)
    .execute(conn)
    .await?;
    Ok(())
}

/// Authoritative, transaction-local lookup; nonmembers need no user row.
pub(crate) async fn principal_restricted(
    tx: &mut sqlx::PgConnection,
    community: CommunityId,
    pubkey: &str,
) -> Result<bool> {
    if !is_canonical_invite_pubkey(pubkey) {
        return Err(crate::DbError::InvalidData(
            "invalid invitation principal".into(),
        ));
    }
    let bytes = hex::decode(pubkey)
        .map_err(|_| crate::DbError::InvalidData("invalid invitation principal".into()))?;
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM agent_key_revocations WHERE community_id=$1 AND agent_pubkey=$2)
         OR EXISTS (SELECT 1 FROM community_bans \
         WHERE community_id = $1 AND pubkey IN (\
             SELECT $2::bytea UNION ALL \
             SELECT agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2\
         ) AND ((banned AND (ban_expires_at IS NULL OR ban_expires_at > clock_timestamp())) \
                OR muted_until > clock_timestamp()))",
    )
    .bind(community.as_uuid())
    .bind(bytes)
    .fetch_one(&mut *tx)
    .await?)
}

/// Whether a restriction row permanently revokes an invite from this principal.
/// Unrepaired legacy rows treat every retained restriction as history; the
/// maintenance repair clears that marker after its historical decision. New
/// and repaired rows only treat a currently active ban as permanent revocation.
async fn has_revoking_restriction(
    tx: &mut sqlx::PgConnection,
    community: CommunityId,
    pubkey: &[u8],
    legacy_admission: bool,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM agent_key_revocations WHERE community_id=$1 AND agent_pubkey=$2)
         OR EXISTS (SELECT 1 FROM community_bans restriction \
         WHERE restriction.community_id = $1 \
           AND (restriction.pubkey = $2 OR restriction.pubkey = ( \
               SELECT agent_owner_pubkey FROM users \
               WHERE community_id = $1 AND pubkey = $2)) \
           AND ($3 OR (restriction.banned \
               AND (restriction.ban_expires_at IS NULL \
                    OR restriction.ban_expires_at > clock_timestamp()))))",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .bind(legacy_admission)
    .fetch_one(&mut *tx)
    .await?)
}

async fn persist_claim_revocation(
    tx: &mut sqlx::PgConnection,
    community: CommunityId,
    invite_id: uuid::Uuid,
) -> Result<()> {
    sqlx::query(
        "UPDATE relay_invites SET revoked_at = clock_timestamp() \
         WHERE community_id = $1 AND id = $2 AND revoked_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(invite_id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

fn log_claim_outcome(
    community: CommunityId,
    invite_id: Option<uuid::Uuid>,
    outcome: &'static str,
    max_uses: Option<i32>,
    use_count: Option<i32>,
) {
    tracing::info!(
        community = %community,
        invite_id = ?invite_id,
        outcome,
        max_uses = ?max_uses,
        use_count = ?use_count,
        "relay invite claim completed"
    );
}

/// Maximum rows deleted by one retention sweep so cleanup cannot monopolize
/// the invite table on a busy deployment.
const RETENTION_SWEEP_BATCH_SIZE: i64 = 1_000;

/// Delete one bounded batch of invite rows expired or revoked before `cutoff`.
///
/// The relay calls this from its leader-only periodic tick. Each arm reads its
/// own index in order, so old rows drain first without turning cleanup into an
/// unbounded transaction.
pub async fn reap_expired_relay_invites(pool: &PgPool, cutoff: DateTime<Utc>) -> Result<u64> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    // Keep the original global expiry order and 1,000-row ceiling. The state
    // read only narrows candidates; admission below is the write authority.
    // Exclude fenced tenants so they cannot fill the LIMIT page.
    // scope-lint: fleet: finds expired invites in every community; admission is per community
    let candidates = sqlx::query(
        "SELECT community_id, id FROM (\
           (SELECT invite.community_id, invite.id, invite.expires_at AS eligible_at \
            FROM relay_invites invite \
            JOIN communities community ON community.id = invite.community_id \
            WHERE invite.expires_at < $1 AND community.deletion_state = 'active' \
              AND community.deleted_at IS NULL \
            ORDER BY invite.expires_at LIMIT $2) \
           UNION ALL \
           (SELECT invite.community_id, invite.id, invite.revoked_at AS eligible_at \
            FROM relay_invites invite \
            JOIN communities community ON community.id = invite.community_id \
            WHERE invite.revoked_at IS NOT NULL AND invite.revoked_at < $1 AND community.deletion_state = 'active' \
              AND community.deleted_at IS NULL \
            ORDER BY invite.revoked_at LIMIT $2)\
         ) candidate \
         GROUP BY community_id, id ORDER BY MIN(eligible_at), community_id, id LIMIT $2",
    )
    .bind(cutoff)
    .bind(RETENTION_SWEEP_BATCH_SIZE)
    .fetch_all(&mut *connection)
    .await?;
    drop(connection);

    let mut ordered_communities = Vec::new();
    let mut ids_by_community = std::collections::HashMap::<Uuid, Vec<Uuid>>::new();
    for row in candidates {
        let community: Uuid = row.try_get("community_id")?;
        let id: Uuid = row.try_get("id")?;
        if !ids_by_community.contains_key(&community) {
            ordered_communities.push(community);
        }
        ids_by_community.entry(community).or_default().push(id);
    }

    let ids_by_community = &ids_by_community;
    let deleted = crate::sweep_admitted_communities(
        pool,
        ordered_communities,
        crate::observability::WriterOperation::Maintenance,
        "relay_invite_reap",
        |id, mut tx| async move {
            let result = sqlx::query(
                "DELETE FROM relay_invites WHERE community_id = $1 AND id = ANY($2) \
                 AND (expires_at < $3 OR revoked_at < $3)",
            )
            .bind(id)
            .bind(&ids_by_community[&id])
            .bind(cutoff)
            .execute(tx.conn())
            .await?;
            tx.commit().await?;
            Ok(result.rows_affected())
        },
    )
    .await;
    Ok(deleted.into_iter().sum())
}

/// Atomically claim a v2 relay invite.
///
/// Executes the full redemption in one PostgreSQL transaction:
/// 1. Hash the presented code.
/// 2. `SELECT ... FOR UPDATE` on the invite row scoped by `(community, token_hash)`.
/// 3. If no row → `Invalid`.
/// 4. If `expires_at <= now()` → `Expired`.
/// 5. Check existing membership.
/// 6. If already a member → insert policy evidence (if configured), commit,
///    return `AlreadyMember` (no increment).
/// 7. If `max_uses` is set and `use_count >= max_uses` → `Exhausted`.
/// 8. Insert relay member with role `member`, `added_by = 'invite'`.
/// 9. Insert join-policy acceptance evidence (if configured).
/// 10. Increment `use_count`.
/// 11. Commit.
///
/// `FOR UPDATE` serializes concurrent claims so exactly one claimant wins the
/// final slot. Membership insertion, policy evidence, and consumption share
/// one commit — a failure in any rolls back all.
pub async fn claim_relay_invite(
    pool: &PgPool,
    community: CommunityId,
    token_hash: &[u8; 32],
    claimer_pubkey: &str,
    policy_version: Option<&str>,
    relay_keypair: &nostr::Keys,
) -> Result<MembershipWrite<ClaimOutcome>> {
    let write = claim_relay_invite_with_owner(
        pool,
        community,
        token_hash,
        claimer_pubkey,
        policy_version,
        None,
        relay_keypair,
    )
    .await?;
    Ok(MembershipWrite {
        outcome: write.outcome.outcome,
        snapshot: write.snapshot,
    })
}

/// Claim an invite with a caller-verified owner while keeping restriction checks,
/// owner persistence, membership, policy evidence, invite consumption, and the
/// NIP-43 membership snapshot in one admitted transaction.
pub async fn claim_relay_invite_with_owner(
    pool: &PgPool,
    community: CommunityId,
    token_hash: &[u8; 32],
    claimer_pubkey: &str,
    policy_version: Option<&str>,
    verified_owner: Option<&str>,
    relay_keypair: &nostr::Keys,
) -> Result<MembershipWrite<InviteClaimResult>> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;

    // Unknown codes are free to forge, so reject them after the tenant fence
    // but before the community-wide admission lock; the locked read below
    // stays authoritative.
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM relay_invites \
         WHERE community_id = $1 AND token_hash = $2)",
    )
    .bind(community.as_uuid())
    .bind(token_hash)
    .fetch_one(tx.conn())
    .await?;
    if !known {
        tx.rollback().await?;
        log_claim_outcome(community, None, "invalid", None, None);
        return Ok(MembershipWrite::unchanged(ClaimOutcome::Invalid.into()));
    }

    lock_admission(tx.conn(), community).await?;
    if claim_owner::claimant_restricted(tx.conn(), community, claimer_pubkey, verified_owner)
        .await?
    {
        tx.rollback().await?;
        log_claim_outcome(community, None, "restricted", None, None);
        return Ok(MembershipWrite::unchanged(ClaimOutcome::Restricted.into()));
    }

    // `FOR UPDATE` serializes concurrent claims so exactly one claimant wins
    // the final slot, while admission serializes issuer/owner restriction changes.
    let row = sqlx::query(
        "SELECT id, max_uses, use_count, expires_at, created_by, revoked_at, legacy_admission \
         FROM relay_invites \
         WHERE community_id = $1 AND token_hash = $2 \
         FOR UPDATE",
    )
    .bind(community.as_uuid())
    .bind(token_hash)
    .fetch_optional(tx.conn())
    .await?;

    let Some(invite) = row else {
        tx.rollback().await?;
        log_claim_outcome(community, None, "invalid", None, None);
        return Ok(MembershipWrite::unchanged(ClaimOutcome::Invalid.into()));
    };

    let invite_id: uuid::Uuid = invite.try_get("id")?;
    let max_uses: Option<i32> = invite.try_get("max_uses")?;
    let use_count: i32 = invite.try_get("use_count")?;
    // `None` never expires; revocation and use limits still apply below.
    let expires_at: Option<DateTime<Utc>> = invite.try_get("expires_at")?;
    if expires_at.is_some_and(|at| at <= Utc::now()) {
        tx.rollback().await?;
        log_claim_outcome(
            community,
            Some(invite_id),
            "expired",
            max_uses,
            Some(use_count),
        );
        return Ok(MembershipWrite::unchanged(ClaimOutcome::Expired.into()));
    }

    let revoked_at: Option<DateTime<Utc>> = invite.try_get("revoked_at")?;
    let issuer: String = invite.try_get("created_by")?;
    let legacy_admission: bool = invite.try_get("legacy_admission")?;
    if revoked_at.is_some() {
        tx.rollback().await?;
        log_claim_outcome(
            community,
            Some(invite_id),
            "revoked",
            max_uses,
            Some(use_count),
        );
        return Ok(MembershipWrite::unchanged(ClaimOutcome::Revoked.into()));
    }
    if !is_canonical_invite_pubkey(&issuer) {
        if legacy_admission {
            persist_claim_revocation(tx.conn(), community, invite_id).await?;
            tx.commit().await?;
            log_claim_outcome(
                community,
                Some(invite_id),
                "revoked",
                max_uses,
                Some(use_count),
            );
            return Ok(MembershipWrite::unchanged(ClaimOutcome::Revoked.into()));
        }
        tx.rollback().await?;
        log_claim_outcome(
            community,
            Some(invite_id),
            "invalid",
            max_uses,
            Some(use_count),
        );
        return Ok(MembershipWrite::unchanged(ClaimOutcome::Invalid.into()));
    }

    let issuer_bytes = hex::decode(&issuer)
        .map_err(|_| crate::DbError::InvalidData("invalid invitation issuer".into()))?;
    if has_revoking_restriction(tx.conn(), community, &issuer_bytes, legacy_admission).await? {
        persist_claim_revocation(tx.conn(), community, invite_id).await?;
        tx.commit().await?;
        log_claim_outcome(
            community,
            Some(invite_id),
            "revoked",
            max_uses,
            Some(use_count),
        );
        return Ok(MembershipWrite::unchanged(ClaimOutcome::Revoked.into()));
    }
    // An issuer who is no longer an owner or admin loses their invites, as a
    // ban does; the role writers revoke eagerly, this catches older rows.
    if !crate::relay_members::is_admin(
        crate::relay_members::lock_member_role(tx.conn(), community, &issuer).await?,
    ) {
        persist_claim_revocation(tx.conn(), community, invite_id).await?;
        tx.commit().await?;
        log_claim_outcome(
            community,
            Some(invite_id),
            "revoked",
            max_uses,
            Some(use_count),
        );
        return Ok(MembershipWrite::unchanged(ClaimOutcome::Revoked.into()));
    }
    if principal_restricted(tx.conn(), community, &issuer).await? {
        tx.rollback().await?;
        log_claim_outcome(
            community,
            Some(invite_id),
            "issuer_restricted",
            max_uses,
            Some(use_count),
        );
        return Ok(MembershipWrite::unchanged(
            ClaimOutcome::IssuerRestricted.into(),
        ));
    }

    let uses_remaining = || max_uses.map(|mu| mu - use_count);
    // `FOR KEY SHARE` holds the member row to commit. A removal locks it
    // `FOR UPDATE` before it deletes the member's acceptances, so it either
    // waits for this claim and then deletes the acceptance written below, or
    // commits first and this read finds no member.
    let existing = sqlx::query(
        "SELECT 1 FROM relay_members WHERE community_id = $1 AND pubkey = $2 FOR KEY SHARE",
    )
    .bind(community.as_uuid())
    .bind(claimer_pubkey)
    .fetch_optional(tx.conn())
    .await?;

    if existing.is_some() {
        if let Some(version) = policy_version {
            record_join_policy_acceptance(tx.conn(), community, claimer_pubkey, version).await?;
        }
        let owner =
            claim_owner::persist_claim_owner(&mut tx, claimer_pubkey, verified_owner).await?;
        tx.commit().await?;
        log_claim_outcome(
            community,
            Some(invite_id),
            "already_member",
            max_uses,
            Some(use_count),
        );
        return Ok(MembershipWrite::unchanged(InviteClaimResult {
            outcome: ClaimOutcome::AlreadyMember {
                use_count,
                uses_remaining: uses_remaining(),
            },
            owner_link_created: owner.link_created,
            users_created: owner.users_created,
        }));
    }

    if max_uses.is_some_and(|max_uses| use_count >= max_uses) {
        tx.rollback().await?;
        log_claim_outcome(
            community,
            Some(invite_id),
            "exhausted",
            max_uses,
            Some(use_count),
        );
        return Ok(MembershipWrite::unchanged(ClaimOutcome::Exhausted.into()));
    }

    // Test hook: pauses after the member lookup above found nothing, so a test
    // can add the member before this insert and hit its conflict branch.
    #[cfg(test)]
    test_hook::before_membership_insert(community).await;

    let inserted = sqlx::query(
        "INSERT INTO relay_members (community_id, pubkey, role, added_by, auto_join_pending) \
         VALUES ($1, $2, 'member', 'invite', gen_random_uuid()) \
         ON CONFLICT (community_id, pubkey) DO NOTHING",
    )
    .bind(community.as_uuid())
    .bind(claimer_pubkey)
    .execute(tx.conn())
    .await?
    .rows_affected()
        > 0;

    if let Some(version) = policy_version {
        // When the insert above hit a conflict, the member row is another
        // transaction's, which nothing here has locked yet.
        record_join_policy_acceptance(tx.conn(), community, claimer_pubkey, version).await?;
    }

    if !inserted {
        let owner =
            claim_owner::persist_claim_owner(&mut tx, claimer_pubkey, verified_owner).await?;
        tx.commit().await?;
        log_claim_outcome(
            community,
            Some(invite_id),
            "already_member",
            max_uses,
            Some(use_count),
        );
        return Ok(MembershipWrite::unchanged(InviteClaimResult {
            outcome: ClaimOutcome::AlreadyMember {
                use_count,
                uses_remaining: uses_remaining(),
            },
            owner_link_created: owner.link_created,
            users_created: owner.users_created,
        }));
    }

    let new_use_count = use_count + 1;
    sqlx::query("UPDATE relay_invites SET use_count = $1 WHERE community_id = $2 AND id = $3")
        .bind(new_use_count)
        .bind(community.as_uuid())
        .bind(invite_id)
        .execute(tx.conn())
        .await?;

    let owner = claim_owner::persist_claim_owner(&mut tx, claimer_pubkey, verified_owner).await?;
    let snapshot = write_nip43_membership_snapshot(&mut tx, relay_keypair).await?;
    tx.commit().await?;

    let new_uses_remaining = max_uses.map(|mu| mu - new_use_count);
    log_claim_outcome(
        community,
        Some(invite_id),
        "joined",
        max_uses,
        Some(new_use_count),
    );

    Ok(MembershipWrite {
        outcome: InviteClaimResult {
            outcome: ClaimOutcome::Joined {
                use_count: new_use_count,
                uses_remaining: new_uses_remaining,
            },
            owner_link_created: owner.link_created,
            users_created: owner.users_created,
        },
        snapshot: Some(snapshot),
    })
}

impl Db {
    /// Mints a v2 use-limited relay invite for an owner or admin; see
    /// [`mint_relay_invite_as_admin`]. The plaintext code is returned exactly
    /// once; only its SHA-256 hash is persisted.
    ///
    /// `max_uses` is `None` for unlimited or `Some(1..=10000)`.
    /// A finite `expiry` must be in the shared invite lifetime range.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "mint_relay_invite", system = "postgresql")]
    pub async fn mint_relay_invite_as_admin(
        &self,
        scope: Scope,
        created_by: &str,
        expiry: InviteExpiry,
        max_uses: Option<i32>,
    ) -> Result<MintedInvite> {
        let community = scope.home_key()?;
        mint_relay_invite_as_admin(&self.pool, community, created_by, expiry, max_uses).await
    }

    /// Claim an invite and persist caller-verified ownership atomically.
    ///
    /// Scope: [`Scope::Home`]. A cross-scope write when it links an owner: it queues
    /// every searchable event the agent has authored, in any channel, for
    /// reindex.
    #[datastore_span(name = "claim_relay_invite_with_owner", system = "postgresql")]
    pub async fn claim_relay_invite_with_owner(
        &self,
        scope: Scope,
        token_hash: &[u8; 32],
        claimer_pubkey: &str,
        policy_version: Option<&str>,
        verified_owner: Option<&str>,
        relay_keypair: &nostr::Keys,
    ) -> Result<MembershipWrite<InviteClaimResult>> {
        let community = scope.home_key()?;
        claim_relay_invite_with_owner(
            &self.pool,
            community,
            token_hash,
            claimer_pubkey,
            policy_version,
            verified_owner,
            relay_keypair,
        )
        .await
    }

    /// Delete one bounded batch of invites expired before `cutoff`.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "reap_expired_relay_invites", system = "postgresql")]
    pub async fn reap_expired_relay_invites(
        &self,
        scope: Scope,
        cutoff: DateTime<Utc>,
    ) -> Result<u64> {
        scope.fleet_key()?;
        reap_expired_relay_invites(&self.pool, cutoff).await
    }

    /// Atomically claims a v2 relay invite. The full redemption (membership
    /// insert, policy evidence, use_count increment) runs in one PostgreSQL
    /// transaction with `FOR UPDATE` on the invite row.
    ///
    /// `token_hash` is the SHA-256 of the presented v2 code (32 bytes).
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "claim_relay_invite", system = "postgresql")]
    pub async fn claim_relay_invite(
        &self,
        scope: Scope,
        token_hash: &[u8; 32],
        claimer_pubkey: &str,
        policy_version: Option<&str>,
        relay_keypair: &nostr::Keys,
    ) -> Result<MembershipWrite<ClaimOutcome>> {
        let community = scope.home_key()?;
        claim_relay_invite(
            &self.pool,
            community,
            token_hash,
            claimer_pubkey,
            policy_version,
            relay_keypair,
        )
        .await
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::relay_members::is_relay_member;
    use crate::test_support::ScratchDb;
    use sha2::Digest;
    use sqlx::PgPool;
    use uuid::Uuid;

    pub(super) async fn setup_pool() -> PgPool {
        PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to test DB")
    }

    pub(super) async fn make_test_community(pool: &PgPool) -> CommunityId {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(format!("relay-invite-test-{}.example", id.simple()))
            .execute(pool)
            .await
            .expect("insert test community");
        CommunityId::from_uuid(id)
    }

    async fn delete_test_community(pool: &PgPool, community: CommunityId) {
        let mut tx = pool.begin().await.expect("begin test cleanup");
        sqlx::query("DELETE FROM relay_invites WHERE community_id = $1")
            .bind(community.as_uuid())
            .execute(&mut *tx)
            .await
            .expect("delete test invites");
        sqlx::query("DELETE FROM relay_members WHERE community_id = $1")
            .bind(community.as_uuid())
            .execute(&mut *tx)
            .await
            .expect("delete test members");
        // Membership changes write the community's kind:13534 list.
        sqlx::query("DELETE FROM events WHERE community_id = $1")
            .bind(community.as_uuid())
            .execute(&mut *tx)
            .await
            .expect("delete test membership lists");
        sqlx::query("DELETE FROM communities WHERE id = $1")
            .bind(community.as_uuid())
            .execute(&mut *tx)
            .await
            .expect("delete test community");
        tx.commit().await.expect("commit test cleanup");
    }

    pub(super) fn test_pubkey() -> String {
        format!("{:064x}", Uuid::new_v4().as_u128())
    }

    pub(super) async fn use_count(pool: &PgPool, community: CommunityId, invite_id: Uuid) -> i32 {
        sqlx::query_scalar(
            "SELECT use_count FROM relay_invites WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(invite_id)
        .fetch_one(pool)
        .await
        .expect("read invite use_count")
    }

    #[test]
    fn mint_validation_rejects_invalid_bounds_before_database_access() {
        for (ttl, max_uses) in [
            (MIN_INVITE_TTL_SECS - 1, None),
            (MAX_INVITE_TTL_SECS + 1, None),
            (3600, Some(0)),
            (3600, Some(-1)),
            (3600, Some(MAX_INVITE_USES + 1)),
        ] {
            let error = validate_mint_inputs(InviteExpiry::After(ttl), max_uses)
                .expect_err("invalid mint contract");
            assert!(matches!(error, crate::DbError::InvalidData(_)), "{error:?}");
        }
    }

    /// Move `community` on `host` into deletion quiescing, where every
    /// community write is fenced.
    pub(super) async fn quiesce(db: &crate::Db, host: &str, community: CommunityId) {
        let store = db.deletion_store();
        let request = store
            .submit(Some(host), "owner", None, None)
            .await
            .expect("submit deletion request");
        let empty_digest = hex::encode(sha2::Sha256::digest([]));
        let inventory = crate::deletion::FrozenInventory {
            schema: store
                .inventory_schema(community)
                .await
                .expect("inventory schema"),
            storage: crate::deletion::StorageManifest {
                version: 4,
                prefixes: [
                    format!("_meta/{community}/"),
                    format!("_uploads/{community}/"),
                    format!("repos/{community}/"),
                ]
                .into_iter()
                .map(|prefix| crate::deletion::PrefixManifest {
                    prefix,
                    object_count: 0,
                    total_bytes: 0,
                    keys_digest: empty_digest.clone(),
                })
                .collect(),
            },
        };
        store
            .freeze_inventory(request.id, &inventory)
            .await
            .expect("freeze inventory");
        store
            .approve(request.id, "owner", None)
            .await
            .expect("approve deletion");
        let claim = store
            .claim_specific(
                request.id,
                "executor",
                crate::deletion::DEFAULT_LEASE_DURATION,
            )
            .await
            .expect("claim deletion")
            .expect("runnable deletion");
        store
            .begin_quiescing(&claim.lease)
            .await
            .expect("begin quiescing");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn mint_after_quiescing_returns_typed_fence_without_persisting() {
        let scratch =
            ScratchDb::create(&crate::test_support::database_url(), "relay_invite_fence").await;
        let db = crate::Db::new(&crate::DbConfig {
            database_url: scratch.url().to_owned(),
            max_connections: 5,
            min_connections: 0,
            ..crate::DbConfig::default()
        })
        .await
        .expect("connect invite deletion test DB");
        db.migrate().await.expect("migrate invite deletion test DB");
        let pool = db.pool.clone();
        let host = format!("relay-invite-fence-{}.example", Uuid::new_v4().simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create fenced invite community")
            .id;
        quiesce(&db, &host, community).await;

        let error = mint_relay_invite(
            &pool,
            community,
            &test_pubkey(),
            InviteExpiry::After(3600),
            Some(1),
        )
        .await
        .expect_err("quiescing must reject invite minting");
        assert!(matches!(error, crate::error::DbError::AccessDenied(_)));

        let invite_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM relay_invites WHERE community_id = $1")
                .bind(community.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("count relay invites");
        assert_eq!(invite_count, 0, "rejected mint must not persist an invite");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn bounded_claim_exhausts_and_existing_member_retry_does_not_consume() {
        let pool = setup_pool().await;
        let community = make_test_community(&pool).await;
        let first = test_pubkey();
        let second = test_pubkey();
        let invite = crate::test_support::mint_issued_invite(
            &pool,
            community,
            &test_pubkey(),
            InviteExpiry::After(3600),
            Some(1),
        )
        .await
        .expect("mint bounded invite");
        let hash = hash_v2_code(&invite.code);

        let keys = nostr::Keys::generate();
        let joined = claim_relay_invite(&pool, community, &hash, &first, None, &keys)
            .await
            .expect("first claim");
        crate::relay_members::assert_membership_list_matches(
            &pool,
            community,
            &keys,
            joined.snapshot.as_ref(),
        )
        .await;
        assert_eq!(
            joined.outcome,
            ClaimOutcome::Joined {
                use_count: 1,
                uses_remaining: Some(0),
            }
        );
        assert_eq!(
            claim_relay_invite(
                &pool,
                community,
                &hash,
                &first,
                None,
                &nostr::Keys::generate()
            )
            .await
            .map(|write| write.outcome)
            .expect("idempotent retry"),
            ClaimOutcome::AlreadyMember {
                use_count: 1,
                uses_remaining: Some(0),
            }
        );
        assert_eq!(
            claim_relay_invite(
                &pool,
                community,
                &hash,
                &second,
                None,
                &nostr::Keys::generate()
            )
            .await
            .map(|write| write.outcome)
            .expect("exhausted claim"),
            ClaimOutcome::Exhausted
        );
        assert_eq!(use_count(&pool, community, invite.invite_id).await, 1);
        assert!(is_relay_member(&pool, community, &first)
            .await
            .expect("first membership"));
        assert!(!is_relay_member(&pool, community, &second)
            .await
            .expect("second membership"));
        delete_test_community(&pool, community).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn concurrent_claims_serialize_the_final_slot() {
        let pool = setup_pool().await;
        let community = make_test_community(&pool).await;
        let first = test_pubkey();
        let second = test_pubkey();
        let invite = crate::test_support::mint_issued_invite(
            &pool,
            community,
            &test_pubkey(),
            InviteExpiry::After(3600),
            Some(1),
        )
        .await
        .expect("mint bounded invite");
        let hash = hash_v2_code(&invite.code);

        let keys = nostr::Keys::generate();
        let (first_outcome, second_outcome) = tokio::join!(
            claim_relay_invite(&pool, community, &hash, &first, None, &keys),
            claim_relay_invite(&pool, community, &hash, &second, None, &keys),
        );
        let outcomes = [
            first_outcome
                .map(|write| write.outcome)
                .expect("first concurrent claim"),
            second_outcome
                .map(|write| write.outcome)
                .expect("second concurrent claim"),
        ];
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| matches!(outcome, ClaimOutcome::Joined { .. }))
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| matches!(outcome, ClaimOutcome::Exhausted))
                .count(),
            1
        );
        assert_eq!(use_count(&pool, community, invite.invite_id).await, 1);
        let admitted = is_relay_member(&pool, community, &first)
            .await
            .expect("first membership") as u8
            + is_relay_member(&pool, community, &second)
                .await
                .expect("second membership") as u8;
        assert_eq!(admitted, 1);
        delete_test_community(&pool, community).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn expiry_and_tenant_scope_return_typed_failures() {
        let pool = setup_pool().await;
        let community_a = make_test_community(&pool).await;
        let community_b = make_test_community(&pool).await;
        let invite = crate::test_support::mint_issued_invite(
            &pool,
            community_a,
            &test_pubkey(),
            InviteExpiry::After(3600),
            Some(2),
        )
        .await
        .expect("mint invite");
        let hash = hash_v2_code(&invite.code);

        assert_eq!(
            claim_relay_invite(
                &pool,
                community_b,
                &hash,
                &test_pubkey(),
                None,
                &nostr::Keys::generate()
            )
            .await
            .map(|write| write.outcome)
            .expect("cross-tenant claim"),
            ClaimOutcome::Invalid
        );

        sqlx::query(
            "UPDATE relay_invites SET expires_at = now() - interval '1 second' \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community_a.as_uuid())
        .bind(invite.invite_id)
        .execute(&pool)
        .await
        .expect("expire invite");
        assert_eq!(
            claim_relay_invite(
                &pool,
                community_a,
                &hash,
                &test_pubkey(),
                None,
                &nostr::Keys::generate()
            )
            .await
            .map(|write| write.outcome)
            .expect("expired claim"),
            ClaimOutcome::Expired
        );
        assert_eq!(use_count(&pool, community_a, invite.invite_id).await, 0);
        delete_test_community(&pool, community_a).await;
        delete_test_community(&pool, community_b).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn retention_sweep_deletes_only_invites_older_than_cutoff() {
        let pool = setup_pool().await;
        let community = make_test_community(&pool).await;
        let old = crate::test_support::mint_issued_invite(
            &pool,
            community,
            &test_pubkey(),
            InviteExpiry::After(3600),
            Some(1),
        )
        .await
        .expect("mint old invite");
        let recent = crate::test_support::mint_issued_invite(
            &pool,
            community,
            &test_pubkey(),
            InviteExpiry::After(3600),
            Some(1),
        )
        .await
        .expect("mint recent invite");
        let cutoff = Utc::now() - chrono::Duration::days(30);

        sqlx::query("UPDATE relay_invites SET expires_at = $1 WHERE community_id = $2 AND id = $3")
            .bind(cutoff - chrono::Duration::seconds(1))
            .bind(community.as_uuid())
            .bind(old.invite_id)
            .execute(&pool)
            .await
            .expect("age old invite");

        assert_eq!(
            reap_expired_relay_invites(&pool, cutoff)
                .await
                .expect("reap expired invites"),
            1
        );
        let remaining: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM relay_invites WHERE community_id = $1 ORDER BY id")
                .bind(community.as_uuid())
                .fetch_all(&pool)
                .await
                .expect("read remaining invites");
        assert_eq!(remaining, vec![recent.invite_id]);

        delete_test_community(&pool, community).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn retention_sweep_never_deletes_a_permanent_invite() {
        let scratch = ScratchDb::create(
            &crate::test_support::database_url(),
            "relay_invite_permanent",
        )
        .await;
        let db = crate::Db::new(&crate::DbConfig {
            database_url: scratch.url().to_owned(),
            max_connections: 5,
            min_connections: 0,
            ..crate::DbConfig::default()
        })
        .await
        .expect("connect permanent invite database");
        db.migrate()
            .await
            .expect("migrate permanent invite database");
        let pool = db.pool.clone();
        let community = make_test_community(&pool).await;
        let permanent = crate::test_support::mint_issued_invite(
            &pool,
            community,
            &test_pubkey(),
            InviteExpiry::Never,
            None,
        )
        .await
        .expect("mint permanent invite");
        assert_eq!(permanent.expires_at, None);

        for cutoff in [Utc::now(), Utc::now() + chrono::Duration::days(365 * 100)] {
            reap_expired_relay_invites(&pool, cutoff)
                .await
                .expect("reap expired invites");
        }
        let remaining: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM relay_invites WHERE community_id = $1")
                .bind(community.as_uuid())
                .fetch_all(&pool)
                .await
                .expect("read remaining invites");
        assert_eq!(remaining, vec![permanent.invite_id]);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn retention_sweep_skips_quiescing_tenant_while_active_bystanders_progress() {
        let scratch = ScratchDb::create(
            &crate::test_support::database_url(),
            "relay_invite_liveness",
        )
        .await;
        let db = crate::Db::new(&crate::DbConfig {
            database_url: scratch.url().to_owned(),
            max_connections: 5,
            min_connections: 0,
            ..crate::DbConfig::default()
        })
        .await
        .expect("connect invite liveness database");
        db.migrate()
            .await
            .expect("migrate invite liveness database");
        let pool = db.pool.clone();
        let active_a = make_test_community(&pool).await;
        let target = make_test_community(&pool).await;
        let active_x = make_test_community(&pool).await;
        let cutoff = Utc::now();
        for community in [active_a, target, active_x] {
            sqlx::query(
                "INSERT INTO relay_invites \
                 (community_id, token_hash, expires_at, created_by) \
                 VALUES ($1, $2, $3, 'test')",
            )
            .bind(community.as_uuid())
            .bind(sha2::Sha256::digest(community.as_uuid().as_bytes()).as_slice())
            .bind(cutoff - chrono::Duration::seconds(1))
            .execute(&pool)
            .await
            .expect("seed expired invite");
        }
        let mut lifecycle = pool.begin().await.expect("begin lifecycle fixture");
        sqlx::query(
            "SELECT set_config('buzz.deletion_executor_community', $1, true), \
                    set_config('buzz.deletion_fence_generation', '0', true)",
        )
        .bind(target.to_string())
        .execute(&mut *lifecycle)
        .await
        .expect("authorize lifecycle fixture");
        sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
            .bind(target.as_uuid())
            .execute(&mut *lifecycle)
            .await
            .expect("quiesce target");
        lifecycle.commit().await.expect("commit lifecycle fixture");

        assert_eq!(
            reap_expired_relay_invites(&pool, cutoff)
                .await
                .expect("reap active bystanders"),
            2
        );
        let remaining: Vec<Uuid> =
            sqlx::query_scalar("SELECT community_id FROM relay_invites ORDER BY community_id")
                .fetch_all(&pool)
                .await
                .expect("read remaining invite attribution");
        assert_eq!(remaining, vec![*target.as_uuid()]);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn unlimited_invites_count_each_new_member() {
        let pool = setup_pool().await;
        let community = make_test_community(&pool).await;
        let invite = crate::test_support::mint_issued_invite(
            &pool,
            community,
            &test_pubkey(),
            InviteExpiry::After(3600),
            None,
        )
        .await
        .expect("mint unlimited invite");
        let hash = hash_v2_code(&invite.code);

        for (expected_count, pubkey) in [(1, test_pubkey()), (2, test_pubkey())] {
            assert_eq!(
                claim_relay_invite(
                    &pool,
                    community,
                    &hash,
                    &pubkey,
                    None,
                    &nostr::Keys::generate()
                )
                .await
                .map(|write| write.outcome)
                .expect("unlimited claim"),
                ClaimOutcome::Joined {
                    use_count: expected_count,
                    uses_remaining: None,
                }
            );
        }
        assert_eq!(use_count(&pool, community, invite.invite_id).await, 2);
        delete_test_community(&pool, community).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn policy_evidence_failure_rolls_back_membership_and_consumption() {
        let pool = setup_pool().await;
        let community = make_test_community(&pool).await;
        let pubkey = test_pubkey();
        let invite = crate::test_support::mint_issued_invite(
            &pool,
            community,
            &test_pubkey(),
            InviteExpiry::After(3600),
            Some(1),
        )
        .await
        .expect("mint bounded invite");
        let hash = hash_v2_code(&invite.code);

        let error = claim_relay_invite(
            &pool,
            community,
            &hash,
            &pubkey,
            Some("too-short"),
            &nostr::Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect_err("policy CHECK must reject an invalid version");
        assert!(error.driver().is_some(), "{error:?}");
        assert!(!is_relay_member(&pool, community, &pubkey)
            .await
            .expect("membership after rollback"));
        assert_eq!(use_count(&pool, community, invite.invite_id).await, 0);

        assert!(matches!(
            claim_relay_invite(
                &pool,
                community,
                &hash,
                &pubkey,
                None,
                &nostr::Keys::generate()
            )
            .await
            .map(|write| write.outcome)
            .expect("claim after rollback"),
            ClaimOutcome::Joined { use_count: 1, .. }
        ));
        delete_test_community(&pool, community).await;
    }
}

#[cfg(test)]
mod revocation_postgres_tests;

#[cfg(test)]
#[path = "relay_invite/upgrade_postgres_tests.rs"]
mod upgrade_postgres_tests;

#[cfg(test)]
#[path = "relay_invite/repair_batch_postgres_tests.rs"]
mod repair_batch_postgres_tests;

#[cfg(test)]
mod owner_admission_postgres_tests;

#[cfg(test)]
mod writer_protocol_postgres_tests;

#[cfg(test)]
mod manage_postgres_tests;
