//! Relay-side, signed, time-bounded Git repository grants.
//!
//! Grants live in authoritative community state (`git_repo_grants`), scoped to
//! one `(community_id, repo_owner, repo_id)` with mandatory `expires_at` and
//! instant revocation by either the granting owner or a repository admin.
//! Mutations take the repository's exclusive authority fence (`git_repo_names
//! FOR UPDATE`), matching the lock order of governed lands and reads.

use crate::{AdmittedTx, DbError, Result};
use buzz_core::governance::{
    Body, DocumentId, GrantAction, GrantCommand, GrantOp, RepoCoordinate, DEFAULT_MAX_GRANT_SECONDS,
};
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

/// Active relay-side grant level and expiry resolved under a transaction's locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveGrant {
    /// Effective level after applying floor and repo policy caps.
    pub level: GrantAction,
    /// When this grant lapses.
    pub expires_at: DateTime<Utc>,
}

/// Effective delegation policy for one repository (stricter of floor and repo rules).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantPolicy {
    /// Whether member-delegated agent grants are accepted on this repository.
    pub allow_member_grants: bool,
    /// Maximum action level a member grant may confer.
    pub max_grant_level: GrantAction,
    /// Maximum grant lifetime in seconds.
    pub max_grant_seconds: u64,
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

/// Result of preparing a signed `KIND_GIT_GRANT` command in a transaction.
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

fn level_str(level: &GrantAction) -> &'static str {
    match level {
        GrantAction::Read => "read",
        GrantAction::Push => "push",
        GrantAction::Manage => "manage",
    }
}

fn parse_level(s: &str) -> Option<GrantAction> {
    match s {
        "read" => Some(GrantAction::Read),
        "push" => Some(GrantAction::Push),
        "manage" => Some(GrantAction::Manage),
        _ => None,
    }
}

fn role_covers_grant(stored_role: Option<&str>, level: &GrantAction) -> bool {
    match level {
        GrantAction::Read => matches!(
            stored_role,
            Some("owner" | "admin" | "member" | "guest" | "bot")
        ),
        GrantAction::Push => matches!(stored_role, Some("owner" | "admin" | "member" | "bot")),
        GrantAction::Manage => matches!(stored_role, Some("owner" | "admin")),
    }
}

fn is_channel_admin(stored_role: Option<&str>) -> bool {
    matches!(stored_role, Some("owner" | "admin"))
}

/// Resolve effective grant policy for `repo`: community floor (or built-in
/// defaults) intersected with repo rules so the stricter constraint always wins.
pub async fn effective_policy(tx: &mut AdmittedTx, repo: &RepoCoordinate) -> Result<GrantPolicy> {
    let mut policy = match crate::governance::body(tx, &DocumentId::Floor)
        .await?
        .map(|d| d.body)
    {
        None => GrantPolicy {
            allow_member_grants: true,
            max_grant_level: GrantAction::Push,
            max_grant_seconds: DEFAULT_MAX_GRANT_SECONDS,
        },
        Some(Body::Floor {
            max_grant_seconds,
            allow_member_grants,
            max_grant_level,
            ..
        }) => GrantPolicy {
            allow_member_grants,
            max_grant_level,
            max_grant_seconds,
        },
        Some(_) => return Err(invalid("invalid floor")),
    };

    if let Some(doc) = crate::governance::body(tx, &DocumentId::Rules(repo.clone())).await? {
        match doc.body {
            Body::Rules {
                allow_member_grants,
                max_grant_level,
                ..
            } => {
                policy.allow_member_grants &= allow_member_grants;
                if max_grant_level < policy.max_grant_level {
                    policy.max_grant_level = max_grant_level;
                }
            }
            _ => return Err(invalid("invalid repo rules")),
        }
    }

    Ok(policy)
}

/// Look up the highest live, unrevoked relay-side grant for `(repo, agent)`
/// issued by `owner`, subject to effective floor and repo policy caps.
pub async fn active_grant_for_repo(
    tx: &mut AdmittedTx,
    repo: &RepoCoordinate,
    agent: &[u8],
    owner: &[u8],
) -> Result<Option<ActiveGrant>> {
    let policy = effective_policy(tx, repo).await?;
    if !policy.allow_member_grants {
        return Ok(None);
    }
    let community = tx.community();
    let rows = sqlx::query(
        "SELECT level, expires_at FROM git_repo_grants \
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

    let mut best: Option<ActiveGrant> = None;
    for row in rows {
        let raw_level: String = row.try_get("level")?;
        let Some(parsed) = parse_level(&raw_level) else {
            continue;
        };
        let capped = std::cmp::min(parsed, policy.max_grant_level.clone());
        let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
        let replace = match &best {
            None => true,
            Some(prev) => {
                capped > prev.level || (capped == prev.level && expires_at > prev.expires_at)
            }
        };
        if replace {
            best = Some(ActiveGrant {
                level: capped,
                expires_at,
            });
        }
    }
    Ok(best)
}

/// Validate and apply a signed `KIND_GIT_GRANT` command inside an already-open
/// community transaction. Caller appends the audit row and commits.
pub async fn prepare_command(
    tx: &mut AdmittedTx,
    event: &Event,
    open: bool,
) -> Result<GrantOutcome> {
    let command = GrantCommand::parse(event).map_err(invalid)?;
    let community = tx.community();
    if command.community != *community.as_uuid() {
        return Err(denied("restricted: grant community mismatch"));
    }

    // Authority lock order matches governed lands and reads:
    // community shared -> repo exclusive -> announcement -> admission -> channel.
    crate::governance::fence_community_shared(tx, community).await?;
    crate::governance::fence_repo_exclusive(tx, &command.repo).await?;
    crate::git_land::hold_announcement(tx, &command.repo).await?;
    crate::relay_invite::lock_admission_shared(tx.conn(), community).await?;

    let channel = crate::governance::repo_channel(tx, &command.repo).await?;
    crate::git_land::hold_channel(tx, channel).await?;

    let actor = event.pubkey.as_bytes();
    let actor_facts = crate::git_land::key_facts(tx, channel, actor).await?;
    if !actor_facts.git_admitted(open) {
        return Err(denied("restricted: caller not admitted"));
    }

    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(tx.conn())
            .await?;
    let now_u64 = u64::try_from(now).map_err(|_| invalid("invalid database clock"))?;

    match command.op {
        GrantOp::Grant {
            agent,
            level,
            expires_at,
        } => {
            // Idempotent retry by event ID.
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
                let level =
                    parse_level(&raw_level).ok_or_else(|| invalid("invalid grant level"))?;
                let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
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

            // Only root humans (never owned agents) may grant repo access.
            if actor_facts.owner.is_some() {
                return Err(denied("restricted: agents cannot issue repository grants"));
            }
            if !role_covers_grant(actor_facts.key.channel_role.as_deref(), &level) {
                return Err(denied(
                    "restricted: caller lacks channel role for requested grant level",
                ));
            }

            let policy = effective_policy(tx, &command.repo).await?;
            if !policy.allow_member_grants {
                return Err(denied(
                    "restricted: delegated grants are disabled for this repository",
                ));
            }
            if level > policy.max_grant_level {
                return Err(denied(
                    "restricted: requested grant level exceeds repository/floor cap",
                ));
            }
            if expires_at <= now_u64 || expires_at - now_u64 > policy.max_grant_seconds {
                return Err(invalid(format!(
                    "invalid: grant lifetime must be between 1s and {}s",
                    policy.max_grant_seconds
                )));
            }

            let agent_bytes = agent.as_bytes();
            let agent_banned: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM community_bans WHERE community_id = $1 AND pubkey = $2 \
                 AND banned AND (ban_expires_at IS NULL OR ban_expires_at > clock_timestamp()))",
            )
            .bind(community.as_uuid())
            .bind(agent_bytes)
            .fetch_one(tx.conn())
            .await?;
            if agent_banned {
                return Err(denied("restricted: target agent is banned"));
            }

            // Ensure target agent belongs to this owner (first-write-wins, single-hop).
            sqlx::query(
                "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(community.as_uuid())
            .bind(actor)
            .execute(tx.conn())
            .await?;
            sqlx::query(
                "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(community.as_uuid())
            .bind(agent_bytes)
            .execute(tx.conn())
            .await?;

            let existing_owner: Option<Vec<u8>> = sqlx::query_scalar(
                "SELECT agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2 FOR NO KEY UPDATE",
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
                    // Reject chaining: target agent cannot already be an owner of another agent.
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
            .bind(level_str(&level))
            .bind(expires_dt)
            .bind(event.id.to_hex())
            .fetch_one(tx.conn())
            .await?;

            Ok(GrantOutcome::Granted {
                id,
                repo: command.repo,
                agent: agent.to_hex(),
                level,
                expires_at: expires_dt,
                replay: false,
            })
        }
        GrantOp::Revoke { grant_id, agent } => {
            // Idempotent retry by revoke event ID.
            let already_revoked: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM git_repo_grants WHERE community_id = $1 AND revoke_event_id = $2",
            )
            .bind(community.as_uuid())
            .bind(event.id.to_hex())
            .fetch_all(tx.conn())
            .await?;
            if !already_revoked.is_empty() {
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
            let repo_admin = actor_facts.owner.is_none()
                && is_channel_admin(actor_facts.key.channel_role.as_deref());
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

            Ok(GrantOutcome::Revoked {
                repo: command.repo,
                revoked_ids,
                replay: false,
            })
        }
    }
}

/// List all active (unrevoked, unexpired) grants for `repo`, authorized by
/// repository read access.
pub async fn list_active(
    tx: &mut AdmittedTx,
    repo: &RepoCoordinate,
    actor: &[u8],
    open: bool,
) -> Result<Vec<GrantSummary>> {
    let community = tx.community();
    crate::git_land::hold(tx, repo)
        .await?
        .ok_or_else(|| denied("restricted: repository read denied"))?;
    crate::governance::authorize_read(tx, &DocumentId::Rules(repo.clone()), actor, open).await?;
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

    rows.into_iter()
        .map(|row| {
            let raw_level: String = row.try_get("level")?;
            let level = parse_level(&raw_level).ok_or_else(|| invalid("invalid stored level"))?;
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
