//! Governance persistence. Commands never enter the ordinary event store.
//! A caller commits the signed state and its audit entry in one admitted tx.
use crate::{CommunityTx, Db, DbError, Result};
use buzz_core::governance::{
    Body, Command, Document, DocumentId, ExpectedHead, GrantAction, RepoCoordinate,
};
use buzz_core::kind::KIND_GOVERNANCE_STATE;
use buzz_core::CommunityId;
use nostr::{Event, EventBuilder, JsonUtil, Keys, Kind, Tag, Timestamp};
use uuid::Uuid;

fn invalid(reason: impl Into<String>) -> DbError {
    DbError::InvalidData(reason.into())
}
fn denied() -> DbError {
    DbError::AccessDenied("restricted: governance authority required".into())
}

/// Prepared accepted state. The caller MUST append the audit entry before commit.
pub struct Prepared {
    /// New or originally accepted signed state.
    pub state: Event,
    /// Historical state replaced by this command.
    pub previous: Option<Event>,
    /// An exact accepted command retry: the head and audit remain unchanged.
    /// The caller's repository fence may still bump its authority version.
    pub replay: bool,
    /// When the agent's Git grants this decision relied on lapse, if they do.
    pub valid_until: Option<i64>,
}

// Authority fences (docs/spec/GitGovernanceLand.tla, protocol "row").
//
//   community  advisory lock: lands and repo-scoped writes share it;
//              floor, trusted checks and protected labels take it alone.
//   repo       its `git_repo_names` row: a land reads it FOR KEY SHARE and
//              swaps the manifest with a plain UPDATE (NO KEY UPDATE), so
//              lands never block each other's reads; an authority write
//              takes FOR UPDATE, so it waits for every land in flight, and
//              bumps `authority_version`.
//
// A community-wide write (the floor, a community grant or its revocation)
// takes the community fence alone and bumps no repository's
// `authority_version`; the audit chain's order records it.
//
// Lock order: community authority, repo row, announcement, admission,
// channel membership and rows in UUID order, then the community roster rows.

pub(crate) fn community_fence_key(community: CommunityId) -> String {
    format!("buzz_git_authority:{}", community.as_uuid())
}

/// Hold the community's authority shared until the transaction ends.
pub async fn fence_community_shared(tx: &mut CommunityTx, community: CommunityId) -> Result<()> {
    community_fence(tx, community, true).await
}
/// Hold the community's authority alone until the transaction ends.
pub async fn fence_community_exclusive(tx: &mut CommunityTx, community: CommunityId) -> Result<()> {
    community_fence(tx, community, false).await
}
async fn community_fence(tx: &mut CommunityTx, community: CommunityId, shared: bool) -> Result<()> {
    if community != tx.community() {
        return Err(denied());
    }
    let sql = if shared {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))"
    } else {
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))"
    };
    sqlx::query(sql)
        .bind(community_fence_key(community))
        .execute(tx.conn())
        .await?;
    Ok(())
}
/// Hold the repository's authority shared and return its version. An
/// unknown repository is a denial.
pub async fn fence_repo_shared(tx: &mut CommunityTx, repo: &RepoCoordinate) -> Result<u64> {
    repo_fence(tx, repo, false).await
}
/// Hold the repository's authority alone, bump its version and return it.
pub async fn fence_repo_exclusive(tx: &mut CommunityTx, repo: &RepoCoordinate) -> Result<u64> {
    repo_fence(tx, repo, true).await?;
    let community = tx.community();
    let version: i64 = sqlx::query_scalar(
        "UPDATE git_repo_names SET authority_version = authority_version + 1 \
         WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3 \
         RETURNING authority_version",
    )
    .bind(community.as_uuid())
    .bind(&repo.name)
    .bind(&repo.owner)
    .fetch_one(tx.conn())
    .await?;
    u64::try_from(version).map_err(|_| invalid("invalid authority version"))
}
async fn repo_fence(tx: &mut CommunityTx, repo: &RepoCoordinate, exclusive: bool) -> Result<u64> {
    let community = tx.community();
    let sql = if exclusive {
        "SELECT authority_version FROM git_repo_names \
         WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3 FOR UPDATE"
    } else {
        "SELECT authority_version FROM git_repo_names \
         WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3 FOR KEY SHARE"
    };
    let version: Option<i64> = sqlx::query_scalar(sql)
        .bind(community.as_uuid())
        .bind(&repo.name)
        .bind(&repo.owner)
        .fetch_optional(tx.conn())
        .await?;
    let version = version.ok_or_else(denied)?;
    u64::try_from(version).map_err(|_| invalid("invalid authority version"))
}

/// Lock community before repository; protected labels also serialize with
/// community-wide policy/schema updates. Both versions commit with the audit.
pub async fn fence_authority_write(tx: &mut CommunityTx, document: &DocumentId) -> Result<()> {
    let community = tx.community();
    match document {
        DocumentId::Floor | DocumentId::Trusted | DocumentId::Labels(_) => {
            fence_community_exclusive(tx, community).await?
        }
        _ => fence_community_shared(tx, community).await?,
    }
    if let Some(repo) = document.repo() {
        fence_repo_exclusive(tx, repo).await?;
    }
    Ok(())
}

async fn fence_authority_read(tx: &mut CommunityTx, document: &DocumentId) -> Result<()> {
    let community = tx.community();
    fence_community_shared(tx, community).await?;
    if let Some(repo) = document.repo() {
        fence_repo_shared(tx, repo).await?;
    }
    Ok(())
}

/// Read the accepted relay-authored head using the caller's transaction.
pub async fn head(tx: &mut CommunityTx, id: &DocumentId) -> Result<Option<Event>> {
    let community = tx.community();
    let value: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT detail->'state' FROM audit_log WHERE community_id=$1 \
         AND action='governance_changed' AND detail->>'document'=$2 ORDER BY seq DESC LIMIT 1",
    )
    .bind(community.as_uuid())
    .bind(id.to_string())
    .fetch_optional(tx.conn())
    .await?;
    value
        .map(|v| {
            Event::from_json(v.to_string()).map_err(|_| invalid("invalid stored governance head"))
        })
        .transpose()
}

pub(crate) async fn body(tx: &mut CommunityTx, id: &DocumentId) -> Result<Option<Document>> {
    head(tx, id)
        .await?
        .map(|e| Document::parse(&e.content, id).map_err(invalid))
        .transpose()
}

/// The repository's bound channel: its pin ([`crate::git_land::bind_channel`]),
/// seeded from the announcement only while it has none. The announcement's
/// author never supplies authority after that.
pub async fn repo_channel(tx: &mut CommunityTx, repo: &RepoCoordinate) -> Result<Uuid> {
    let tags = crate::git_land::announcement_tags(tx, repo)
        .await?
        .ok_or_else(denied)?;
    let announced = crate::git_land::announced_channel(&tags);
    crate::git_land::bind_channel(tx, repo, announced)
        .await?
        .ok_or_else(denied)
}

/// Whether governance is in force for `repo`: its community has a floor,
/// which applies to every repository, or the repository has a document of
/// its own. Reads of a governed repository are recorded.
pub async fn governed(tx: &mut CommunityTx, repo: &RepoCoordinate) -> Result<bool> {
    let community = tx.community();
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log WHERE community_id=$1 \
         AND action='governance_changed' AND detail->>'document'=ANY($2))",
    )
    .bind(community.as_uuid())
    .bind(&governing_documents(repo)[..])
    .fetch_one(tx.conn())
    .await?)
}

pub(crate) fn governing_documents(repo: &RepoCoordinate) -> [String; 4] {
    [
        DocumentId::Floor,
        DocumentId::Rules(repo.clone()),
        DocumentId::Labels(repo.clone()),
        DocumentId::Bind(repo.clone()),
    ]
    .map(|d| d.to_string())
}

/// Unbanned. Archiving is a visibility hint, not a ban (NIP-IA), so it
/// leaves governance exactly as it leaves pushes.
async fn active(tx: &mut CommunityTx, key: &[u8]) -> Result<bool> {
    let community = tx.community();
    Ok(sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM agent_key_revocations WHERE community_id=$1 AND agent_pubkey=$2)
         AND NOT EXISTS (SELECT 1 FROM community_bans WHERE community_id=$1 AND pubkey=$2 \
         AND banned AND (ban_expires_at IS NULL OR ban_expires_at>clock_timestamp()))",
    )
    .bind(community.as_uuid())
    .bind(key)
    .fetch_one(tx.conn())
    .await?)
}
async fn owner(tx: &mut CommunityTx, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let community = tx.community();
    Ok(sqlx::query_scalar::<_, Option<Vec<u8>>>(
        "SELECT agent_owner_pubkey FROM users WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(community.as_uuid())
    .bind(key)
    .fetch_optional(tx.conn())
    .await?
    .flatten())
}
async fn channel_role(tx: &mut CommunityTx, ch: Uuid, key: &[u8]) -> Result<Option<String>> {
    let community = tx.community();
    // scope-lint: roster: returns the role; `admin` names the roles it accepts
    Ok(sqlx::query_scalar("SELECT m.role::text FROM channel_members m JOIN channels c ON c.community_id=m.community_id AND c.id=m.channel_id WHERE m.community_id=$1 AND m.channel_id=$2 AND m.pubkey=$3 AND m.removed_at IS NULL AND c.deleted_at IS NULL")
        .bind(community.as_uuid()).bind(ch).bind(key).fetch_optional(tx.conn()).await?)
}
fn reader(role: Option<&str>) -> bool {
    matches!(role, Some("owner" | "admin" | "member" | "guest" | "bot"))
}
/// A key the channel made a writer: it may not read the channel, and no
/// grant from its owner lifts that.
fn writer(role: Option<&str>) -> bool {
    role == Some("writer")
}
fn admin(role: Option<&str>) -> bool {
    matches!(role, Some("owner" | "admin"))
}
pub(crate) async fn community_admin(tx: &mut CommunityTx, key: &[u8]) -> Result<bool> {
    let community = tx.community();
    let role: Option<String> = sqlx::query_scalar(
        "SELECT role FROM relay_members WHERE community_id=$1 AND pubkey=encode($2,'hex') FOR SHARE",
    )
    .bind(community.as_uuid())
    .bind(key)
    .fetch_optional(tx.conn())
    .await?;
    Ok(active(tx, key).await? && admin(role.as_deref()))
}
/// Whether `key` administers `repo` in channel `ch`: directly, or, when
/// `delegated`, through a live manage grant from an owner who does, within
/// the repository's delegation ceiling.
async fn repo_admin(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
    key: &[u8],
    ch: Uuid,
    delegated: bool,
    open: bool,
) -> Result<bool> {
    let facts = crate::git_land::key_facts(tx, ch, key).await?;
    if !facts.read_admitted(tx, key, open, true).await? {
        return Ok(false);
    }
    if writer(facts.key.channel_role.as_deref()) {
        return Ok(false);
    }
    let own_admin = admin(facts.key.channel_role.as_deref());
    if let Some((owner, owner_facts)) = &facts.owner {
        return Ok(own_admin
            || (delegated
                && admin(owner_facts.channel_role.as_deref())
                && live_grant_level(tx, repo, key, owner).await? == Some(GrantAction::Manage)
                && repo_delegation_ceiling(tx, repo)
                    .await?
                    .is_none_or(|cap| cap >= GrantAction::Manage)));
    }
    Ok(own_admin)
}

/// The strictest delegation ceiling the community floor allows for `repo`, or
/// `None` when no floor or active label cap applies.
pub async fn repo_delegation_ceiling(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
) -> Result<Option<GrantAction>> {
    let Some(Document {
        body: Body::Floor {
            labels: floor_labels,
            ..
        },
        ..
    }) = body(tx, &DocumentId::Floor).await?
    else {
        return Ok(None);
    };
    let repo_labels = match body(tx, &DocumentId::Labels(repo.clone())).await? {
        Some(Document {
            body: Body::Labels { values },
            ..
        }) => Some(values),
        _ => None,
    };
    let effective = buzz_core::governance::effective_labels(&floor_labels, repo_labels.as_ref());
    Ok(buzz_core::governance::delegation_ceiling(
        &floor_labels,
        &effective,
    ))
}

/// The highest live grant level `owner` gave `agent` for `repo`. Callers
/// separately cap it by the owner's channel role.
pub async fn live_grant_level(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
    agent: &[u8],
    owner: &[u8],
) -> Result<Option<GrantAction>> {
    Ok(crate::git_grants::highest(
        &crate::git_grants::live(tx, repo, agent, owner).await?,
    ))
}

async fn clock(tx: &mut CommunityTx) -> Result<u64> {
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(tx.conn())
            .await?;
    u64::try_from(now).map_err(|_| invalid("invalid database clock"))
}

/// Check the current authorization under the caller's authority fences.
/// Hold the locks that protect the signer's authority until commit.
pub async fn authorize(
    tx: &mut CommunityTx,
    command: &Command,
    actor: &[u8],
    open: bool,
) -> Result<Option<Uuid>> {
    let community = tx.community();
    if command.community != *community.as_uuid() {
        return Err(denied());
    }
    let repo = command.document.repo();
    if let Some(repo) = repo {
        crate::git_land::hold_announcement(tx, repo).await?;
    }
    // The admission lock stabilizes bans and first owner links before either
    // key is checked or used to choose which roster rows to lock.
    crate::relay_invite::lock_admission_shared(tx.conn(), community).await?;
    if !active(tx, actor).await? {
        return Err(denied());
    }
    let channel = match repo {
        Some(repo) => Some(repo_channel(tx, repo).await?),
        None => None,
    };
    let allowed = match &command.document {
        DocumentId::Floor | DocumentId::Trusted | DocumentId::Labels(_) => {
            if let Some(owner) = owner(tx, actor).await? {
                // Ownership transfer takes the community row before roster
                // rows and can update both keys. Match that order, then lock
                // the recorded owner first, as cascading member removal does.
                sqlx::query("SELECT 1 FROM communities WHERE id=$1 FOR SHARE")
                    .bind(community.as_uuid())
                    .execute(tx.conn())
                    .await?;
                if !community_admin(tx, &owner).await? {
                    return Err(denied());
                }
                // Every further owner must be admitted, as for repository
                // documents and Git reads.
                let facts = crate::git_land::key_facts(tx, Uuid::nil(), actor).await?;
                if !facts.read_admitted(tx, actor, open, true).await? {
                    return Err(denied());
                }
            }
            community_admin(tx, actor).await?
        }
        DocumentId::Rules(repo) | DocumentId::Bind(repo) => {
            let current = channel.ok_or_else(denied)?;
            let next = match command.body.body {
                Body::Bind { channel } => Some(channel),
                _ => None,
            };
            let mut channels = [current, next.unwrap_or(current)];
            channels.sort_unstable();
            let [first, second] = channels;
            crate::git_land::hold_channel(tx, first).await?;
            if first != second {
                crate::git_land::hold_channel(tx, second).await?;
            }
            let mut allowed = repo_admin(tx, repo, actor, current, true, open).await?;
            if let Some(next) = next {
                allowed &= repo_admin(tx, repo, actor, next, false, open).await?;
            }
            allowed
        }
    };
    if allowed {
        Ok(channel)
    } else {
        Err(denied())
    }
}

/// Authorize a current-document read; errors reveal no repository existence.
/// Channel membership and an owner-capped live grant are independent routes.
/// `open` permits nonmembers of the community, but never bypasses a ban.
pub async fn authorize_read(
    tx: &mut CommunityTx,
    id: &DocumentId,
    actor: &[u8],
    open: bool,
) -> Result<()> {
    if !active(tx, actor).await? {
        return Err(denied());
    }
    if let Some(repo) = id.repo() {
        let ch = repo_channel(tx, repo).await?;
        let facts = crate::git_land::key_facts(tx, ch, actor).await?;
        if !facts.read_admitted(tx, actor, open, true).await? {
            return Err(denied());
        }
        if writer(facts.key.channel_role.as_deref()) {
            return Err(denied());
        }
        let own_read = reader(facts.key.channel_role.as_deref());
        let allowed = if let Some((owner, owner_facts)) = &facts.owner {
            own_read
                || (reader(owner_facts.channel_role.as_deref())
                    && live_grant_level(tx, repo, actor, owner).await?.is_some())
        } else {
            own_read
        };
        if !allowed {
            return Err(denied());
        }
    } else {
        // A community document governs every key with a place in the
        // community: a relay member, or a role in any live channel of it
        // other than a DM, archived or not, guest included. A writer role is
        // write-only and gives no such place. An agent's whole owner chain
        // must also be admitted.
        let community = tx.community();
        let member: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM relay_members WHERE community_id=$1 AND pubkey=encode($2,'hex')) \
             OR EXISTS(SELECT 1 FROM channel_members m JOIN channels c ON c.community_id=m.community_id \
             AND c.id=m.channel_id WHERE m.community_id=$1 AND m.pubkey=$2 AND m.removed_at IS NULL \
             AND m.role::text<>'writer' AND c.deleted_at IS NULL AND c.channel_type<>'dm')",
        )
        .bind(community.as_uuid())
        .bind(actor)
        .fetch_one(tx.conn())
        .await?;
        if !member {
            return Err(denied());
        }
        let facts = crate::git_land::key_facts(tx, Uuid::nil(), actor).await?;
        if !facts.read_admitted(tx, actor, open, true).await? {
            return Err(denied());
        }
    }
    Ok(())
}

async fn validate_against_floor(tx: &mut CommunityTx, command: &Command) -> Result<()> {
    let Body::Labels { values } = &command.body.body else {
        return Ok(());
    };
    let floor = body(tx, &DocumentId::Floor)
        .await?
        .ok_or_else(|| invalid("unavailable: missing floor"))?;
    let Body::Floor { labels, .. } = floor.body else {
        return Err(invalid("invalid floor"));
    };
    if values
        .iter()
        .any(|(key, value)| !labels.get(key).is_some_and(|d| d.values.contains(value)))
    {
        return Err(invalid("invalid protected label value"));
    }
    Ok(())
}

/// What a command's own checks decide: it is an accepted command's exact
/// retry, or it may replace `old`, the current head.
enum Admission {
    Replay(Event),
    Fresh {
        channel: Option<Uuid>,
        old: Option<Event>,
        now: u64,
    },
}

/// When the preflight found a command fresh, issued only when the command
/// sweeps a repository. The governance transaction after the sweep checks
/// freshness at this time, so the 120 seconds apply at preflight for this
/// submission and a long sweep doesn't make it stale: the sweep has no limit
/// of its own. The transaction still checks authority and the head itself.
pub struct Fresh {
    event: nostr::EventId,
    at: u64,
}

/// Authorize `command`, then classify it: a replay, or a fresh command whose
/// expected head, freshness and labels check. Freshness is judged at `fresh`'s
/// time when it was found for this event. Changes nothing.
async fn admit(
    tx: &mut CommunityTx,
    event: &Event,
    command: &Command,
    open: bool,
    fresh: Option<&Fresh>,
) -> Result<Admission> {
    let channel = authorize(tx, command, event.pubkey.as_bytes(), open).await?;
    let community = tx.community();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 39010))")
        .bind(format!("{}:{}", community, command.document))
        .execute(tx.conn())
        .await?;
    let replay:Option<serde_json::Value>=sqlx::query_scalar("SELECT detail->'state' FROM audit_log WHERE community_id=$1 AND action='governance_changed' AND object_id=$2 ORDER BY seq LIMIT 1")
        .bind(community.as_uuid()).bind(event.id.to_hex()).fetch_optional(tx.conn()).await?;
    if let Some(state) = replay {
        let state = Event::from_json(state.to_string())
            .map_err(|_| invalid("invalid recorded governance outcome"))?;
        return Ok(Admission::Replay(state));
    }
    let now = clock(tx).await?;
    let checked_at = match fresh {
        Some(fresh) if fresh.event == event.id => fresh.at,
        _ => now,
    };
    if checked_at.abs_diff(event.created_at.as_secs()) > 120 {
        return Err(invalid("invalid: stale governance command"));
    }
    let old = head(tx, &command.document).await?;
    let matches = match (&command.expected, &old) {
        (ExpectedHead::Absent, None) => true,
        (ExpectedHead::Event(expected), Some(old)) => expected == &old.id.to_hex(),
        _ => false,
    };
    if !matches {
        return Err(invalid("conflict: governance head changed"));
    }
    if old.is_none() {
        let initialized:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_log WHERE community_id=$1 AND action='governance_changed' AND detail->>'document'=$2)")
            .bind(community.as_uuid()).bind(command.document.to_string()).fetch_one(tx.conn()).await?;
        if initialized {
            return Err(invalid(
                "unavailable: initialized governance head is missing",
            ));
        }
    }
    validate_against_floor(tx, command).await?;
    Ok(Admission::Fresh { channel, old, now })
}

/// The repositories `event` would bring under governance if it applied now,
/// by the command's own checks: none for a replay or a later version, else
/// those in its scope that nothing governs yet, and, if there are any, when
/// it was found fresh.
/// Any refusal the command would get is returned. Changes nothing; the
/// command checks again.
pub async fn newly_governed(
    tx: &mut CommunityTx,
    event: &Event,
    open: bool,
) -> Result<(Vec<RepoCoordinate>, Option<Fresh>)> {
    let command = Command::parse(event).map_err(invalid)?;
    // The command's own lock order, shared: community, then repository.
    fence_authority_read(tx, &command.document).await?;
    let Admission::Fresh { old: None, now, .. } = admit(tx, event, &command, open, None).await?
    else {
        return Ok((Vec::new(), None));
    };
    let scope = match &command.document {
        DocumentId::Trusted => return Ok((Vec::new(), None)),
        DocumentId::Floor => crate::git_land::reserved_repos(tx).await?,
        document => document.repo().into_iter().cloned().collect(),
    };
    let mut repos = Vec::new();
    for repo in scope {
        if !governed(tx, &repo).await? {
            repos.push(repo);
        }
    }
    // Only a sweep runs between this check and the command's own; a token
    // for anything else would stretch freshness over a wait for the fence.
    let fresh = (!repos.is_empty()).then_some(Fresh {
        event: event.id,
        at: now,
    });
    Ok((repos, fresh))
}

impl Db {
    /// Prepare a command under an already-admitted and authority-fenced tx.
    /// `fresh` is the preflight's [`newly_governed`] result for this event.
    /// No state is published until the caller appends the private audit entry with `command`, `previous`
    /// and `state`, then commits; any error must drop/rollback the transaction.
    pub async fn prepare_governance_command(
        &self,
        tx: &mut CommunityTx,
        event: &Event,
        keys: &Keys,
        open: bool,
        fresh: Option<&Fresh>,
    ) -> Result<Prepared> {
        let command = Command::parse(event).map_err(invalid)?;
        let (channel, old, now) = match admit(tx, event, &command, open, fresh).await? {
            Admission::Replay(state) => {
                return Ok(Prepared {
                    state,
                    previous: None,
                    replay: true,
                    valid_until: None,
                })
            }
            Admission::Fresh { channel, old, now } => (channel, old, now),
        };
        let community = tx.community();
        // Only a command that needs delegated authority depends on when the
        // grants lapse. A member's own admin role survives an expired grant.
        // Rebinding needs authority in both the old and the new channel.
        let mut needs_grant = false;
        if matches!(command.document, DocumentId::Rules(_) | DocumentId::Bind(_)) {
            let current = channel.ok_or_else(denied)?;
            needs_grant = !admin(
                channel_role(tx, current, event.pubkey.as_bytes())
                    .await?
                    .as_deref(),
            );
            if let Body::Bind { channel: next } = command.body.body {
                needs_grant |= !admin(
                    channel_role(tx, next, event.pubkey.as_bytes())
                        .await?
                        .as_deref(),
                );
            }
        }
        let valid_until = match (needs_grant, command.document.repo()) {
            (true, Some(repo)) => {
                let actor = event.pubkey.as_bytes();
                let owner = owner(tx, actor).await?.ok_or_else(denied)?;
                let grants = crate::git_grants::live(tx, repo, actor, &owner).await?;
                crate::git_grants::deadline(&grants, &GrantAction::Manage)
                    .ok_or_else(denied)?
                    .map(|at| at.timestamp())
            }
            _ => None,
        };
        // A bind moves the pin, the one binding every Git path reads, in the
        // transaction that records it, under the repository's exclusive fence.
        let channel = if let (
            DocumentId::Bind(repo),
            Body::Bind {
                channel: destination,
            },
        ) = (&command.document, &command.body.body)
        {
            // Authorization holds the destination row for the transaction.
            if crate::git_land::channel_closed(tx, *destination).await? {
                return Err(DbError::AccessDenied(
                    "restricted: cannot bind repository to a closed channel".into(),
                ));
            }
            crate::git_land::rebind(tx, repo, *destination).await?;
            Some(*destination)
        } else {
            channel
        };
        let previous_time = old.as_ref().map(|e| e.created_at.as_secs()).unwrap_or(0);
        let next = now.max(
            previous_time
                .checked_add(1)
                .ok_or_else(|| invalid("head timestamp exhausted"))?,
        );
        let revision = old
            .as_ref()
            .map(|e| {
                e.tags
                    .iter()
                    .find_map(|t| {
                        let s = t.as_slice();
                        (s.first().map(String::as_str) == Some("revision"))
                            .then(|| s.get(1))
                            .flatten()
                    })
                    .and_then(|v| v.parse::<u64>().ok())
                    .ok_or_else(|| invalid("missing governance revision"))
            })
            .transpose()?
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| invalid("revision exhausted"))?;
        let tag = |name: &str, value: String| {
            Tag::parse([name.to_string(), value]).map_err(|e| invalid(e.to_string()))
        };
        let mut tags = vec![
            tag("community", community.to_string())?,
            tag("d", command.document.to_string())?,
            tag("prev", command.expected.to_string())?,
            tag("command", event.id.to_hex())?,
            tag("revision", revision.to_string())?,
        ];
        if let Some(repo) = command.document.repo() {
            tags.push(tag("a", repo.to_string())?);
        }
        if let Some(ch) = channel {
            tags.push(tag("h", ch.to_string())?);
        }
        // Sign the validated bytes so serialization cannot expand the accepted document.
        let state = EventBuilder::new(
            Kind::Custom(KIND_GOVERNANCE_STATE as u16),
            event.content.clone(),
        )
        .tags(tags)
        .custom_created_at(Timestamp::from(next))
        .sign_with_keys(keys)
        .map_err(|e| invalid(e.to_string()))?;
        Ok(Prepared {
            state,
            previous: old,
            replay: false,
            valid_until,
        })
    }

    /// [`live_grant_level`] in its own transaction, for the hook outside a land.
    pub async fn git_live_grant_level(
        &self,
        community: CommunityId,
        repo: &RepoCoordinate,
        agent: &[u8],
        owner: &[u8],
    ) -> Result<Option<GrantAction>> {
        let mut tx = self
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await?;
        let level = live_grant_level(&mut tx, repo, agent, owner).await?;
        tx.rollback().await?;
        Ok(level)
    }

    /// [`repo_delegation_ceiling`] in its own transaction, for the hook outside a land.
    pub async fn git_repo_delegation_ceiling(
        &self,
        community: CommunityId,
        repo: &RepoCoordinate,
    ) -> Result<Option<GrantAction>> {
        let mut tx = self
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await?;
        let ceiling = repo_delegation_ceiling(&mut tx, repo).await?;
        tx.rollback().await?;
        Ok(ceiling)
    }

    /// Read a signed governance head with current repository authorization.
    pub async fn governance_head(
        &self,
        community: CommunityId,
        id: &DocumentId,
        actor: &[u8],
        open: bool,
    ) -> Result<Option<Event>> {
        let mut tx = self
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await?;
        let result = read_head(&mut tx, id, actor, open).await?;
        // Commit: resolving the repository may have pinned its channel.
        tx.commit().await?;
        Ok(result)
    }
}

/// [`Db::governance_head`] in the caller's transaction, which commits it.
pub async fn read_head(
    tx: &mut CommunityTx,
    id: &DocumentId,
    actor: &[u8],
    open: bool,
) -> Result<Option<Event>> {
    fence_authority_read(tx, id).await?;
    authorize_read(tx, id, actor, open).await?;
    head(tx, id).await
}

#[cfg(test)]
mod postgres_tests;

#[cfg(test)]
#[path = "governance/document_bytes_tests.rs"]
mod document_bytes_postgres_tests;
