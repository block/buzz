//! Git grants: an owner's signed delegation of Git authority to its agent,
//! held by the community (`git_grants`), revocable, and judged at use.
//!
//! A grant covers one repository or, as `*`, every repository in the
//! community. Its level is a ceiling: callers cap it by the owner's current
//! role in the repository. A repository grant or revocation fences like a
//! repository rules write (community shared, then the repository row, which
//! waits for every land in flight there); a community-wide one fences like a
//! floor write (community alone), so it is ordered against every land.

use crate::{CommunityTx, DbError, Result};
use buzz_core::governance::RepoCoordinate;
use buzz_core::governance::{Body, DocumentId, GrantAction, GrantCommand, GrantOp, GrantScope};
use chrono::{DateTime, Utc};
use nostr::Event;
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

fn invalid(reason: impl Into<String>) -> DbError {
    DbError::InvalidData(reason.into())
}
fn denied(reason: &str) -> DbError {
    DbError::AccessDenied(format!("restricted: {reason}"))
}

/// One live grant: its level, and when it lapses (`None`: unbounded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// The highest action granted, before the owner's cap.
    pub level: GrantAction,
    /// When it lapses, if it does.
    pub expires_at: Option<DateTime<Utc>>,
}

/// A grant as `git_grants` queries list it.
#[derive(Debug, Clone, Serialize)]
pub struct GrantSummary {
    /// The granting command's event ID; a revocation names it.
    pub id: String,
    /// The repository coordinate, or `*` for every repository.
    pub scope: String,
    /// The owner who issued it.
    pub owner: String,
    /// The agent it delegates to.
    pub agent: String,
    /// The level granted.
    pub level: GrantAction,
    /// When it lapses, if it does.
    pub expires_at: Option<DateTime<Utc>>,
    /// When the relay recorded it.
    pub created_at: DateTime<Utc>,
}

/// What a grant command did. The caller audits a non-replay, then commits.
#[derive(Debug, Clone)]
pub enum GrantOutcome {
    /// A grant is recorded.
    Granted {
        /// Its ID, the granting event's.
        id: String,
        /// What it covers.
        scope: GrantScope,
        /// The agent, lowercase hexadecimal.
        agent: String,
        /// The level granted.
        level: GrantAction,
        /// When it lapses, if it does.
        expires_at: Option<DateTime<Utc>>,
        /// This exact command was already applied.
        replay: bool,
    },
    /// A grant is revoked.
    Revoked {
        /// The revoked grant's ID.
        id: String,
        /// What it covered.
        scope: GrantScope,
        /// This exact command was already applied.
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
fn parse_level(s: &str) -> Result<GrantAction> {
    match s {
        "read" => Ok(GrantAction::Read),
        "push" => Ok(GrantAction::Push),
        "manage" => Ok(GrantAction::Manage),
        _ => Err(invalid("invalid stored grant level")),
    }
}

/// Whether a stored channel role may delegate `level` in its repository.
fn covers(role: Option<&str>, level: &GrantAction) -> bool {
    match level {
        GrantAction::Read => matches!(role, Some("owner" | "admin" | "member" | "guest" | "bot")),
        GrantAction::Push => matches!(role, Some("owner" | "admin" | "member" | "bot")),
        GrantAction::Manage => matches!(role, Some("owner" | "admin")),
    }
}

/// The community's grant lifetime cap, if it has a floor.
async fn lifetime_cap(tx: &mut CommunityTx) -> Result<Option<u64>> {
    match crate::governance::body(tx, &DocumentId::Floor)
        .await?
        .map(|d| d.body)
    {
        None => Ok(None),
        Some(Body::Floor {
            max_grant_seconds, ..
        }) => Ok(Some(max_grant_seconds)),
        Some(_) => Err(invalid("invalid floor")),
    }
}

// A row counts while it is unrevoked and unexpired and, under a lifetime cap,
// bounded within it: the cap is read at use, so tightening it, or installing
// a floor over an unbounded grant, ends a grant at once. $1 community, $2 cap.
// The two statements below spell it out as static text; this is the owner the
// unit test compares them with.
#[cfg(test)]
const LIVE_GRANT: &str = "revoked_at IS NULL \
     AND (expires_at IS NULL OR expires_at > clock_timestamp()) \
     AND ($2::bigint IS NULL OR (expires_at IS NOT NULL \
          AND expires_at - created_at <= make_interval(secs => $2::bigint)))";

/// The statement of [`live_on`]. It spells out the live predicate (a unit test
/// pins it), so the scope lint reads it whole.
const LIVE_GRANTS_SQL: &str = "SELECT level, expires_at FROM git_grants \
     WHERE community_id = $1 AND agent_pubkey = $3 AND owner_pubkey = $4 \
     AND (repo_owner IS NULL OR (repo_owner = $5 AND repo_id = $6)) AND \
     revoked_at IS NULL \
     AND (expires_at IS NULL OR expires_at > clock_timestamp()) \
     AND ($2::bigint IS NULL OR (expires_at IS NOT NULL \
          AND expires_at - created_at <= make_interval(secs => $2::bigint)))";

/// The statement of [`list`]. It spells out the live predicate (a unit test pins it).
const LIST_GRANTS_SQL: &str =
    "SELECT grant_event_id, owner_pubkey, encode(agent_pubkey, 'hex') AS agent,
            repo_owner IS NULL AS everywhere, level, expires_at, created_at
     FROM git_grants g WHERE community_id = $1 AND \
     revoked_at IS NULL \
     AND (expires_at IS NULL OR expires_at > clock_timestamp()) \
     AND ($2::bigint IS NULL OR (expires_at IS NOT NULL \
          AND expires_at - created_at <= make_interval(secs => $2::bigint))) \
     AND ((repo_owner = $3 AND repo_id = $4) OR (
         repo_owner IS NULL
         AND EXISTS (SELECT 1 FROM channel_members m JOIN channels c
             ON c.community_id=m.community_id AND c.id=m.channel_id AND c.deleted_at IS NULL
             WHERE m.community_id=$1 AND m.channel_id=$5 AND m.pubkey=g.owner_pubkey
               AND m.removed_at IS NULL AND m.role IN ('owner','admin','member','guest','bot'))
         AND NOT EXISTS (SELECT 1 FROM community_bans b WHERE b.community_id=$1
             AND b.pubkey=g.owner_pubkey AND b.banned
             AND (b.ban_expires_at IS NULL OR b.ban_expires_at > clock_timestamp()))
         AND ($6 OR EXISTS (SELECT 1 FROM relay_members r WHERE r.community_id=$1
             AND r.pubkey=encode(g.owner_pubkey,'hex')))))
     ORDER BY created_at DESC, grant_event_id LIMIT $7";

fn cap_param(cap: Option<u64>) -> Result<Option<i64>> {
    cap.map(|c| i64::try_from(c).map_err(|_| invalid("invalid grant lifetime cap")))
        .transpose()
}

/// The live grants `owner` issued to `agent` covering `repo`, for the caller
/// to cap by the owner's current role. Pass the agent's recorded owner.
pub async fn live(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
    agent: &[u8],
    owner: &[u8],
) -> Result<Vec<Grant>> {
    let cap = cap_param(lifetime_cap(tx).await?)?;
    let community = tx.community();
    live_on(tx.conn(), community, repo, agent, owner, cap).await
}

pub(crate) async fn live_on(
    conn: &mut sqlx::PgConnection,
    community: buzz_core::CommunityId,
    repo: &RepoCoordinate,
    agent: &[u8],
    owner: &[u8],
    cap: Option<i64>,
) -> Result<Vec<Grant>> {
    let rows = sqlx::query(LIVE_GRANTS_SQL)
        .bind(community.as_uuid())
        .bind(cap)
        .bind(agent)
        .bind(owner)
        .bind(&repo.owner)
        .bind(&repo.name)
        .fetch_all(conn)
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(Grant {
                level: parse_level(row.try_get("level")?)?,
                expires_at: row.try_get("expires_at")?,
            })
        })
        .collect()
}

/// The highest level among `grants`.
pub fn highest(grants: &[Grant]) -> Option<GrantAction> {
    grants.iter().map(|g| g.level).max()
}

/// When authority that needs `level` lapses: the latest expiry among the
/// grants that reach it, `Some(None)` if one is unbounded, `None` if none do.
pub fn deadline(grants: &[Grant], level: &GrantAction) -> Option<Option<DateTime<Utc>>> {
    let mut reaching = grants.iter().filter(|g| g.level >= *level).peekable();
    reaching.peek()?;
    Some(
        reaching
            .map(|g| g.expires_at)
            .try_fold(None, |latest: Option<DateTime<Utc>>, at| {
                at.map(|at| latest.max(Some(at)))
            })
            .flatten(),
    )
}

async fn clock(tx: &mut CommunityTx) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(tx.conn())
            .await?,
    )
}

/// Take the fences a grant write in `scope` needs and return the repository's
/// bound channel, if it is one repository.
async fn fence(tx: &mut CommunityTx, scope: &GrantScope) -> Result<Option<Uuid>> {
    let community = tx.community();
    let channel = match scope {
        GrantScope::Repo(repo) => {
            crate::governance::fence_community_shared(tx, community).await?;
            crate::governance::fence_repo_exclusive(tx, repo).await?;
            crate::git_land::hold_announcement(tx, repo).await?;
            Some(repo)
        }
        GrantScope::Community => {
            crate::governance::fence_community_exclusive(tx, community).await?;
            None
        }
    };
    // Stabilizes bans and first owner links before either key is checked.
    crate::relay_invite::lock_admission_shared(tx.conn(), community).await?;
    match channel {
        Some(repo) => {
            let ch = crate::governance::repo_channel(tx, repo).await?;
            crate::git_land::hold_channel(tx, ch).await?;
            Ok(Some(ch))
        }
        None => Ok(None),
    }
}

/// The grant an accepted revoke event revoked. It runs under the fences, so it
/// reads `idx_git_grants_revoke_event` rather than scanning the table.
pub(crate) const REVOKE_REPLAY_SQL: &str =
    "SELECT grant_event_id FROM git_grants WHERE community_id = $1 AND revoke_event_id = $2";

/// Validate and apply a signed grant command in an admitted transaction.
/// The caller appends the audit entry for a non-replay outcome, then commits.
pub async fn prepare_command(
    tx: &mut CommunityTx,
    event: &Event,
    open: bool,
) -> Result<GrantOutcome> {
    let command = GrantCommand::parse(event).map_err(invalid)?;
    let community = tx.community();
    if command.community != *community.as_uuid() {
        return Err(denied("grant community mismatch"));
    }
    let channel = fence(tx, &command.scope).await?;
    let actor = event.pubkey.as_bytes().as_slice();
    let id = event.id.to_hex();
    match command.op {
        GrantOp::Grant {
            agent,
            level,
            expires_at,
        } => {
            let replay = sqlx::query(
                "SELECT level, expires_at FROM git_grants \
                 WHERE community_id = $1 AND grant_event_id = $2",
            )
            .bind(community.as_uuid())
            .bind(&id)
            .fetch_optional(tx.conn())
            .await?;
            if let Some(row) = replay {
                return Ok(GrantOutcome::Granted {
                    id,
                    scope: command.scope,
                    agent: agent.to_hex(),
                    level: parse_level(row.try_get("level")?)?,
                    expires_at: row.try_get("expires_at")?,
                    replay: true,
                });
            }
            let now = clock(tx).await?;
            if now.abs_diff(event.created_at.as_secs() as i64) > 120 {
                return Err(invalid("invalid: stale grant command"));
            }
            // An unowned, admitted issuer, in the repository with a role
            // that covers the level; community-wide, the level is a ceiling.
            let facts =
                crate::git_land::key_facts(tx, channel.unwrap_or_else(Uuid::nil), actor).await?;
            if facts.owner.is_some() || !facts.key.admitted(open) {
                return Err(denied("only an admitted owner may grant"));
            }
            if channel.is_some() && !covers(facts.key.channel_role.as_deref(), &level) {
                return Err(denied("your role does not cover that level"));
            }
            // The issuer must already be the agent's recorded owner. A grant
            // never records one.
            let recorded: Option<Vec<u8>> = sqlx::query_scalar(
                "SELECT agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2",
            )
            .bind(community.as_uuid())
            .bind(agent.as_bytes().as_slice())
            .fetch_optional(tx.conn())
            .await?
            .flatten();
            if recorded.as_deref() != Some(actor) {
                return Err(denied("you are not this agent's recorded owner"));
            }
            match (lifetime_cap(tx).await?, expires_at) {
                (_, Some(at)) if at as i64 <= now => {
                    return Err(invalid("invalid: grant already expired"));
                }
                (Some(cap), Some(at)) if at as i64 - now > cap as i64 => {
                    return Err(invalid(format!(
                        "invalid: grant lifetime exceeds the community's {cap}s"
                    )));
                }
                (Some(cap), None) => {
                    return Err(invalid(format!(
                        "invalid: this community caps grants at {cap}s; set expires_at"
                    )));
                }
                _ => {}
            }
            let expires_at = expires_at
                .map(|at| {
                    DateTime::from_timestamp(at as i64, 0).ok_or_else(|| invalid("invalid expiry"))
                })
                .transpose()?;
            let repo = command.scope.repo();
            if let Some(repo) = repo {
                if let Some(cap) = crate::governance::repo_delegation_ceiling(tx, repo).await? {
                    if level > cap {
                        return Err(denied(&format!(
                            "this repository caps delegated grants at {}",
                            level_str(&cap)
                        )));
                    }
                }
            }
            sqlx::query(
                "INSERT INTO git_grants (community_id, grant_event_id, owner_pubkey, \
                 agent_pubkey, repo_owner, repo_id, level, created_at, expires_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp(), $8)",
            )
            .bind(community.as_uuid())
            .bind(&id)
            .bind(actor)
            .bind(agent.as_bytes().as_slice())
            .bind(repo.map(|r| &r.owner))
            .bind(repo.map(|r| &r.name))
            .bind(level_str(&level))
            .bind(expires_at)
            .execute(tx.conn())
            .await?;
            Ok(GrantOutcome::Granted {
                id,
                scope: command.scope,
                agent: agent.to_hex(),
                level,
                expires_at,
                replay: false,
            })
        }
        GrantOp::Revoke { grant } => {
            let replay: Option<String> = sqlx::query_scalar(REVOKE_REPLAY_SQL)
                .bind(community.as_uuid())
                .bind(&id)
                .fetch_optional(tx.conn())
                .await?;
            if let Some(id) = replay {
                return Ok(GrantOutcome::Revoked {
                    id,
                    scope: command.scope,
                    replay: true,
                });
            }
            if clock(tx).await?.abs_diff(event.created_at.as_secs() as i64) > 120 {
                return Err(invalid("invalid: stale revoke command"));
            }
            let row = sqlx::query(
                "SELECT owner_pubkey, repo_owner, repo_id, revoked_at IS NOT NULL AS revoked \
                 FROM git_grants WHERE community_id = $1 AND grant_event_id = $2 FOR UPDATE",
            )
            .bind(community.as_uuid())
            .bind(&grant)
            .fetch_optional(tx.conn())
            .await?
            .ok_or_else(|| denied("no such grant here"))?;
            let stored: Option<String> = row.try_get("repo_owner")?;
            let in_scope = match (&command.scope, stored) {
                (GrantScope::Community, None) => true,
                (GrantScope::Repo(r), Some(owner)) => {
                    owner == r.owner
                        && row.try_get::<Option<String>, _>("repo_id")? == Some(r.name.clone())
                }
                _ => false,
            };
            if !in_scope {
                return Err(denied("no such grant here"));
            }
            // The issuer may always narrow its own delegation. Otherwise an
            // unowned direct admin of the repository, or for a community-wide
            // grant an authorized community admin.
            let issuer: Vec<u8> = row.try_get("owner_pubkey")?;
            if issuer != actor {
                let facts =
                    crate::git_land::key_facts(tx, channel.unwrap_or_else(Uuid::nil), actor)
                        .await?;
                let allowed = facts.owner.is_none()
                    && match channel {
                        Some(_) => {
                            facts.key.admitted(open)
                                && matches!(
                                    facts.key.channel_role.as_deref(),
                                    Some("owner" | "admin")
                                )
                        }
                        None => crate::governance::community_admin(tx, actor).await?,
                    };
                if !allowed {
                    return Err(denied("only its issuer or an admin may revoke a grant"));
                }
            }
            if row.try_get("revoked")? {
                return Err(invalid("conflict: grant already revoked"));
            }
            sqlx::query(
                "UPDATE git_grants SET revoked_at = clock_timestamp(), revoked_by = $3, \
                 revoke_event_id = $4 WHERE community_id = $1 AND grant_event_id = $2",
            )
            .bind(community.as_uuid())
            .bind(&grant)
            .bind(actor)
            .bind(&id)
            .execute(tx.conn())
            .await?;
            Ok(GrantOutcome::Revoked {
                id: grant,
                scope: command.scope,
                replay: false,
            })
        }
    }
}

/// Maximum live grants returned in a repository grant response.
pub const LIST_LIMIT: usize = 200;

/// The live grants that cover `repo`, for a reader of it: its own, and the
/// community-wide ones whose issuer can currently read it there, so one
/// repository's list reveals no grant that does not reach it. The extra row
/// lets the caller disclose truncation without counting all matching grants.
pub async fn list(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
    actor: &[u8],
    open: bool,
) -> Result<Vec<GrantSummary>> {
    crate::git_land::hold(tx, repo)
        .await?
        .ok_or_else(|| denied("repository read denied"))?;
    crate::governance::authorize_read(tx, &DocumentId::Rules(repo.clone()), actor, open).await?;
    let channel = crate::governance::repo_channel(tx, repo).await?;
    let cap = cap_param(lifetime_cap(tx).await?)?;
    let community = tx.community();
    let rows = sqlx::query(LIST_GRANTS_SQL)
        .bind(community.as_uuid())
        .bind(cap)
        .bind(&repo.owner)
        .bind(&repo.name)
        .bind(channel)
        .bind(open)
        .bind(LIST_LIMIT as i64 + 1)
        .fetch_all(tx.conn())
        .await?;
    let mut grants = Vec::with_capacity(rows.len());
    for row in rows {
        let owner: Vec<u8> = row.try_get("owner_pubkey")?;
        let everywhere: bool = row.try_get("everywhere")?;
        grants.push(GrantSummary {
            id: row.try_get("grant_event_id")?,
            scope: if everywhere {
                "*".into()
            } else {
                repo.to_string()
            },
            owner: hex::encode(owner),
            agent: row.try_get("agent")?,
            level: parse_level(row.try_get("level")?)?,
            expires_at: row.try_get("expires_at")?,
            created_at: row.try_get("created_at")?,
        });
    }
    Ok(grants)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deadline_is_the_latest_grant_that_reaches_the_level() {
        let at = |h: i64| Some(DateTime::from_timestamp(h * 3600, 0).unwrap());
        let g = |level, expires_at| Grant { level, expires_at };
        // Manage until noon, push until five.
        let grants = [g(GrantAction::Manage, at(12)), g(GrantAction::Push, at(17))];
        assert_eq!(deadline(&grants, &GrantAction::Read), Some(at(17)));
        assert_eq!(deadline(&grants, &GrantAction::Push), Some(at(17)));
        assert_eq!(deadline(&grants, &GrantAction::Manage), Some(at(12)));
        assert_eq!(highest(&grants), Some(GrantAction::Manage));
        // An unbounded grant that reaches the level never lapses.
        let grants = [g(GrantAction::Push, at(17)), g(GrantAction::Read, None)];
        assert_eq!(deadline(&grants, &GrantAction::Read), Some(None));
        assert_eq!(deadline(&grants, &GrantAction::Push), Some(at(17)));
        assert_eq!(deadline(&grants, &GrantAction::Manage), None);
        assert_eq!(deadline(&[], &GrantAction::Read), None);
        assert_eq!(highest(&[]), None);
    }

    #[test]
    fn the_live_predicate_is_spelled_as_its_owner_gives_it() {
        let flat = |sql: &str| sql.split_whitespace().collect::<Vec<_>>().join(" ");
        for sql in [LIVE_GRANTS_SQL, LIST_GRANTS_SQL] {
            assert!(flat(sql).contains(&flat(LIVE_GRANT)), "{sql}");
        }
    }
}
