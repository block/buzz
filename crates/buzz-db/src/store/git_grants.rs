//! Relay-side, signed, time-bounded Git repository grants.
//!
//! Grants live in authoritative community state (`git_repo_grants`), scoped to
//! one `(community_id, repo_owner, repo_id)` with mandatory `expires_at` and
//! instant revocation by either the granting owner or a repository admin.

use crate::{AdmittedTx, Db, DbError, Result};
use buzz_core::channel::MemberRole;
use buzz_core::git_grant::{
    GrantAction, GrantCommand, GrantOp, RepoCoordinate, DEFAULT_MAX_GRANT_LEVEL,
    DEFAULT_MAX_GRANT_SECONDS,
};
use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use nostr::Event;
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

fn invalid(reason: impl Into<String>) -> DbError {
    DbError::InvalidData(reason.into())
}

fn denied(reason: impl Into<String>) -> DbError {
    DbError::AccessDenied(reason.into())
}

/// Public summary of one active grant returned by `git_grants` queries.
#[derive(Debug, Clone, Serialize)]
pub struct GrantSummary {
    /// Grant row UUID (used for targeted revocation).
    pub id: Uuid,
    /// Hex pubkey of the human member who granted access.
    pub owner: String,
    /// Hex pubkey of the agent receiving access.
    pub agent: String,
    /// Granted level (`read`, `push`, or `manage`).
    pub level: GrantAction,
    /// Grant expiry timestamp.
    pub expires_at: DateTime<Utc>,
    /// Grant creation timestamp.
    pub created_at: DateTime<Utc>,
}

/// Result of applying a signed `KIND_GIT_GRANT` command.
#[derive(Debug, Clone)]
pub enum GrantOutcome {
    /// A new (or replayed) grant row is in place.
    Granted {
        /// Grant row UUID.
        id: Uuid,
        /// Target repository.
        repo: RepoCoordinate,
        /// Target agent hex pubkey.
        agent: String,
        /// Granted level.
        level: GrantAction,
        /// Grant expiry timestamp.
        expires_at: DateTime<Utc>,
        /// True if this exact signed event was already applied.
        replay: bool,
    },
    /// Zero or more matching active grants were revoked.
    Revoked {
        /// Target repository.
        repo: RepoCoordinate,
        /// Revoked grant UUIDs.
        revoked_ids: Vec<Uuid>,
        /// True if this exact signed revoke event was already applied.
        replay: bool,
    },
}

fn git_role(stored: &str) -> Option<MemberRole> {
    match stored.parse::<MemberRole>() {
        Ok(MemberRole::Bot) => Some(MemberRole::Member),
        Ok(role) => Some(role),
        Err(_) => None,
    }
}

fn grant_role(level: GrantAction) -> MemberRole {
    match level {
        GrantAction::Read => MemberRole::Guest,
        GrantAction::Push => MemberRole::Member,
        GrantAction::Manage => MemberRole::Admin,
    }
}

fn lesser(a: MemberRole, b: MemberRole) -> MemberRole {
    if a.permission_level() <= b.permission_level() {
        a
    } else {
        b
    }
}

fn role_covers_grant(role: Option<MemberRole>, level: GrantAction) -> bool {
    role.is_some_and(|r| r.has_at_least(grant_role(level)))
}

async fn is_banned(tx: &mut AdmittedTx, pubkey: &[u8]) -> Result<bool> {
    let community = tx.community();
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM community_bans WHERE community_id = $1 AND pubkey = $2 \
         AND banned AND (ban_expires_at IS NULL OR ban_expires_at > clock_timestamp()))",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .fetch_one(tx.conn())
    .await?)
}

async fn is_community_member(tx: &mut AdmittedTx, pubkey: &[u8]) -> Result<bool> {
    let community = tx.community();
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM relay_members WHERE community_id = $1 AND pubkey = encode($2, 'hex'))",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .fetch_one(tx.conn())
    .await?)
}

async fn channel_role(tx: &mut AdmittedTx, channel: Uuid, pubkey: &[u8]) -> Result<Option<String>> {
    let community = tx.community();
    Ok(sqlx::query_scalar(
        "SELECT m.role::text FROM channel_members m \
         JOIN channels c ON c.community_id = m.community_id AND c.id = m.channel_id \
         WHERE m.community_id = $1 AND m.channel_id = $2 AND m.pubkey = $3 \
           AND m.removed_at IS NULL AND c.deleted_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(pubkey)
    .fetch_optional(tx.conn())
    .await?)
}

async fn recorded_owner(tx: &mut AdmittedTx, pubkey: &[u8]) -> Result<Option<Vec<u8>>> {
    let community = tx.community();
    Ok(sqlx::query_scalar::<_, Option<Vec<u8>>>(
        "SELECT agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .fetch_optional(tx.conn())
    .await?
    .flatten())
}

async fn repo_channel(tx: &mut AdmittedTx, repo: &RepoCoordinate) -> Result<Uuid> {
    let community = tx.community();
    let tags: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT tags FROM events WHERE community_id = $1 AND kind = 30617 \
         AND pubkey = decode($2, 'hex') AND d_tag = $3 AND deleted_at IS NULL \
         ORDER BY created_at DESC, id ASC LIMIT 1",
    )
    .bind(community.as_uuid())
    .bind(&repo.owner)
    .bind(&repo.name)
    .fetch_optional(tx.conn())
    .await?;
    let tags: Vec<Vec<String>> = tags
        .map(serde_json::from_value)
        .transpose()?
        .ok_or_else(|| denied("restricted: repository not found"))?;
    let mut bindings = tags
        .iter()
        .filter(|t| t.first().is_some_and(|s| s == "buzz-channel"));
    let first = bindings
        .next()
        .and_then(|t| t.get(1))
        .and_then(|v| v.parse::<Uuid>().ok());
    if bindings.next().is_some() {
        return Err(denied("restricted: ambiguous repository channel binding"));
    }
    first.ok_or_else(|| denied("restricted: repository has no channel binding"))
}

async fn active_grant_role(
    tx: &mut AdmittedTx,
    repo: &RepoCoordinate,
    agent: &[u8],
    owner: &[u8],
) -> Result<Option<MemberRole>> {
    let community = tx.community();
    let levels: Vec<String> = sqlx::query_scalar(
        "SELECT level FROM git_repo_grants \
         WHERE community_id = $1 AND repo_owner = $2 AND repo_id = $3 \
           AND agent_pubkey = $4 AND owner_pubkey = $5 \
           AND revoked_at IS NULL AND expires_at > clock_timestamp()",
    )
    .bind(community.as_uuid())
    .bind(&repo.owner)
    .bind(&repo.name)
    .bind(agent)
    .bind(owner)
    .fetch_all(tx.conn())
    .await?;
    Ok(levels
        .iter()
        .filter_map(|s| s.parse::<GrantAction>().ok())
        .map(|lvl| std::cmp::min(lvl, DEFAULT_MAX_GRANT_LEVEL))
        .map(grant_role)
        .max_by_key(|r| r.permission_level()))
}

async fn effective_role_in_tx(
    tx: &mut AdmittedTx,
    channel: Uuid,
    repo: &RepoCoordinate,
    actor: &[u8],
    open: bool,
) -> Result<Option<MemberRole>> {
    if is_banned(tx, actor).await? {
        return Ok(None);
    }
    let own = channel_role(tx, channel, actor)
        .await?
        .as_deref()
        .and_then(git_role);
    let owner = recorded_owner(tx, actor).await?;
    match owner {
        None => {
            if !open && !is_community_member(tx, actor).await? {
                return Ok(None);
            }
            Ok(own)
        }
        Some(owner) => {
            if is_banned(tx, &owner).await? {
                return Ok(None);
            }
            if !open && !is_community_member(tx, &owner).await? {
                return Ok(None);
            }
            let Some(owner_role) = channel_role(tx, channel, &owner)
                .await?
                .as_deref()
                .and_then(git_role)
            else {
                return Ok(None);
            };
            let grant = active_grant_role(tx, repo, actor, &owner).await?;
            let candidate = own
                .into_iter()
                .chain(grant)
                .max_by_key(|r| r.permission_level());
            Ok(candidate.map(|r| lesser(owner_role, r)))
        }
    }
}

/// Resolve `actor`'s effective Git role for `repo` bound to `channel`:
/// for humans, their channel role; for owned agents,
/// `min(owner_channel_role, max(own_channel_role, active_grant_role))`,
/// gated by admission and ban checks for both the agent and its owner.
pub async fn effective_git_role(
    db: &Db,
    community: CommunityId,
    channel: Uuid,
    repo: &RepoCoordinate,
    actor: &[u8],
    open: bool,
) -> Result<Option<MemberRole>> {
    let mut tx = db.begin_event_write_transaction(community).await?;
    let role = effective_role_in_tx(&mut tx, channel, repo, actor, open).await?;
    tx.rollback().await?;
    Ok(role)
}

/// Validate and apply a signed `KIND_GIT_GRANT` command (grant or revoke).
pub async fn apply_command(
    db: &Db,
    community: CommunityId,
    event: &Event,
    open: bool,
) -> Result<GrantOutcome> {
    let command = GrantCommand::parse(event).map_err(invalid)?;
    if command.community != *community.as_uuid() {
        return Err(denied("restricted: grant community mismatch"));
    }

    let mut tx = db.begin_event_write_transaction(community).await?;
    crate::relay_invite::lock_admission(tx.conn(), community).await?;
    let channel = repo_channel(&mut tx, &command.repo).await?;
    crate::channel_members::acquire_channel_membership_lock_shared(tx.conn(), community, channel)
        .await?;

    let actor = event.pubkey.as_bytes();
    if is_banned(&mut tx, actor).await? {
        return Err(denied("restricted: caller is banned"));
    }
    if !open && !is_community_member(&mut tx, actor).await? {
        return Err(denied("restricted: caller not a community member"));
    }
    let actor_owner = recorded_owner(&mut tx, actor).await?;
    let actor_role = channel_role(&mut tx, channel, actor)
        .await?
        .as_deref()
        .and_then(git_role);

    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(tx.conn())
            .await?;
    let now_u64 = u64::try_from(now).map_err(|_| invalid("invalid database clock"))?;

    let outcome = match command.op {
        GrantOp::Grant {
            agent,
            level,
            expires_at,
        } => {
            let existing = sqlx::query(
                "SELECT id, level, expires_at FROM git_repo_grants \
                 WHERE community_id = $1 AND grant_event_id = $2",
            )
            .bind(community.as_uuid())
            .bind(event.id.to_hex())
            .fetch_optional(tx.conn())
            .await?;
            if let Some(row) = existing {
                let id: Uuid = row.try_get("id")?;
                let raw_level: String = row.try_get("level")?;
                let level = raw_level
                    .parse::<GrantAction>()
                    .map_err(|_| invalid("invalid grant level"))?;
                let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
                tx.rollback().await?;
                return Ok(GrantOutcome::Granted {
                    id,
                    repo: command.repo,
                    agent: agent.to_hex(),
                    level,
                    expires_at,
                    replay: true,
                });
            }

            if now_u64.abs_diff(event.created_at.as_secs()) > 120 {
                return Err(invalid("invalid: stale grant command"));
            }
            if actor_owner.is_some() {
                return Err(denied("restricted: agents cannot issue repository grants"));
            }
            if !role_covers_grant(actor_role, level) {
                return Err(denied(
                    "restricted: caller lacks channel role for requested grant level",
                ));
            }
            if level > DEFAULT_MAX_GRANT_LEVEL {
                return Err(denied(
                    "restricted: requested grant level exceeds maximum delegatable level",
                ));
            }
            if expires_at <= now_u64 || expires_at - now_u64 > DEFAULT_MAX_GRANT_SECONDS {
                return Err(invalid(format!(
                    "invalid: grant lifetime must be between 1s and {DEFAULT_MAX_GRANT_SECONDS}s"
                )));
            }

            let agent_bytes = agent.as_bytes();
            if is_banned(&mut tx, agent_bytes).await? {
                return Err(denied("restricted: target agent is banned"));
            }

            // Ensure target agent belongs to this owner (first-write-wins, single-hop).
            for pk in [actor.as_slice(), agent_bytes.as_slice()] {
                sqlx::query(
                    "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING",
                )
                .bind(community.as_uuid())
                .bind(pk)
                .execute(tx.conn())
                .await?;
            }
            let existing_owner: Option<Vec<u8>> = sqlx::query_scalar(
                "SELECT agent_owner_pubkey FROM users \
                 WHERE community_id = $1 AND pubkey = $2 FOR NO KEY UPDATE",
            )
            .bind(community.as_uuid())
            .bind(agent_bytes)
            .fetch_optional(tx.conn())
            .await?
            .flatten();
            match existing_owner {
                Some(recorded) if recorded.as_slice() != actor => {
                    return Err(denied("restricted: agent is owned by another user"));
                }
                None => {
                    let owns_agents: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM users WHERE community_id = $1 AND agent_owner_pubkey = $2)",
                    )
                    .bind(community.as_uuid())
                    .bind(agent_bytes)
                    .fetch_one(tx.conn())
                    .await?;
                    if owns_agents {
                        return Err(denied("restricted: target pubkey already owns agents"));
                    }
                    sqlx::query(
                        "UPDATE users SET agent_owner_pubkey = $1 \
                         WHERE community_id = $2 AND pubkey = $3 AND agent_owner_pubkey IS NULL",
                    )
                    .bind(actor)
                    .bind(community.as_uuid())
                    .bind(agent_bytes)
                    .execute(tx.conn())
                    .await?;
                }
                Some(_) => {}
            }

            let expires_dt = DateTime::from_timestamp(
                i64::try_from(expires_at).map_err(|_| invalid("invalid expires_at"))?,
                0,
            )
            .ok_or_else(|| invalid("invalid expires_at"))?;

            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO git_repo_grants \
                 (community_id, repo_owner, repo_id, owner_pubkey, agent_pubkey, level, expires_at, grant_event_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
            )
            .bind(community.as_uuid())
            .bind(&command.repo.owner)
            .bind(&command.repo.name)
            .bind(actor)
            .bind(agent_bytes)
            .bind(level.as_str())
            .bind(expires_dt)
            .bind(event.id.to_hex())
            .fetch_one(tx.conn())
            .await?;

            GrantOutcome::Granted {
                id,
                repo: command.repo,
                agent: agent.to_hex(),
                level,
                expires_at: expires_dt,
                replay: false,
            }
        }
        GrantOp::Revoke { grant_id, agent } => {
            let already_revoked: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM git_repo_grants WHERE community_id = $1 AND revoke_event_id = $2",
            )
            .bind(community.as_uuid())
            .bind(event.id.to_hex())
            .fetch_all(tx.conn())
            .await?;
            if !already_revoked.is_empty() {
                tx.rollback().await?;
                return Ok(GrantOutcome::Revoked {
                    repo: command.repo,
                    revoked_ids: already_revoked,
                    replay: true,
                });
            }

            if now_u64.abs_diff(event.created_at.as_secs()) > 120 {
                return Err(invalid("invalid: stale revoke command"));
            }

            // A direct repo admin can revoke any grant on the repo; otherwise
            // the caller may only revoke grants they themselves issued.
            let repo_admin = actor_owner.is_none()
                && actor_role.is_some_and(|r| r.has_at_least(MemberRole::Admin));
            let agent_bytes = agent.map(|k| k.as_bytes().to_vec());
            let revoked_ids: Vec<Uuid> = if repo_admin {
                sqlx::query_scalar(
                    "UPDATE git_repo_grants \
                     SET revoked_at = clock_timestamp(), revoked_by = $4, revoke_event_id = $5 \
                     WHERE community_id = $1 AND repo_owner = $2 AND repo_id = $3 \
                       AND revoked_at IS NULL \
                       AND ($6::uuid IS NULL OR id = $6) \
                       AND ($7::bytea IS NULL OR agent_pubkey = $7) \
                     RETURNING id",
                )
                .bind(community.as_uuid())
                .bind(&command.repo.owner)
                .bind(&command.repo.name)
                .bind(actor)
                .bind(event.id.to_hex())
                .bind(grant_id)
                .bind(agent_bytes.as_deref())
                .fetch_all(tx.conn())
                .await?
            } else {
                sqlx::query_scalar(
                    "UPDATE git_repo_grants \
                     SET revoked_at = clock_timestamp(), revoked_by = $4, revoke_event_id = $5 \
                     WHERE community_id = $1 AND repo_owner = $2 AND repo_id = $3 \
                       AND owner_pubkey = $4 \
                       AND revoked_at IS NULL \
                       AND ($6::uuid IS NULL OR id = $6) \
                       AND ($7::bytea IS NULL OR agent_pubkey = $7) \
                     RETURNING id",
                )
                .bind(community.as_uuid())
                .bind(&command.repo.owner)
                .bind(&command.repo.name)
                .bind(actor)
                .bind(event.id.to_hex())
                .bind(grant_id)
                .bind(agent_bytes.as_deref())
                .fetch_all(tx.conn())
                .await?
            };

            GrantOutcome::Revoked {
                repo: command.repo,
                revoked_ids,
                replay: false,
            }
        }
    };

    tx.commit().await?;
    Ok(outcome)
}

/// List all active (unrevoked, unexpired) grants for `repo`, authorized by
/// current repository read access.
pub async fn list_active(
    db: &Db,
    community: CommunityId,
    repo: &RepoCoordinate,
    actor: &[u8],
    open: bool,
) -> Result<Vec<GrantSummary>> {
    let mut tx = db.begin_event_write_transaction(community).await?;
    let channel = repo_channel(&mut tx, repo).await?;
    if effective_role_in_tx(&mut tx, channel, repo, actor, open)
        .await?
        .is_none()
    {
        return Err(denied("restricted: repository read denied"));
    }
    let rows = sqlx::query(
        "SELECT id, encode(owner_pubkey, 'hex') AS owner, encode(agent_pubkey, 'hex') AS agent, \
                level, expires_at, created_at \
         FROM git_repo_grants \
         WHERE community_id = $1 AND repo_owner = $2 AND repo_id = $3 \
           AND revoked_at IS NULL AND expires_at > clock_timestamp() \
         ORDER BY created_at DESC",
    )
    .bind(community.as_uuid())
    .bind(&repo.owner)
    .bind(&repo.name)
    .fetch_all(tx.conn())
    .await?;
    tx.rollback().await?;

    rows.into_iter()
        .map(|row| {
            let raw_level: String = row.try_get("level")?;
            let level = raw_level
                .parse::<GrantAction>()
                .map_err(|_| invalid("invalid stored level"))?;
            Ok(GrantSummary {
                id: row.try_get("id")?,
                owner: row.try_get("owner")?,
                agent: row.try_get("agent")?,
                level,
                expires_at: row.try_get("expires_at")?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect()
}
