//! Append-only evidence read under the caller's admitted land transaction.
use crate::{CommunityTx, DbError, Result};
use buzz_core::governance::{CheckContext, CheckStatus, Evidence, EvidenceBody, RepoCoordinate};
use sqlx::Row;

/// The producer's class as a verified NIP-FI assertion stated it when the
/// statement was admitted, recorded as `detail.issuer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Issuer {
    /// A person acting for themselves.
    Person,
    /// An agent key acting for a verified owner (`nip-fi-agent+jwt`).
    Agent,
    /// An OAuth client acting as itself (an `at+jwt` client subject).
    Client,
}

impl Issuer {
    /// The stored value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Agent => "agent",
            Self::Client => "client",
        }
    }

    fn parse(stored: &str) -> Option<Self> {
        match stored {
            "person" => Some(Self::Person),
            "agent" => Some(Self::Agent),
            "client" => Some(Self::Client),
            _ => None,
        }
    }
}

/// Producer statement with the authoritative audit ordering.
#[derive(Clone, Debug)]
pub struct EvidenceRow {
    /// Sequence assigned when the statement was accepted.
    pub seq: i64,
    /// Producer public key; standing must be resolved at land time.
    pub actor: String,
    /// Exact signed subject and statement, without reusable credentials.
    pub evidence: Evidence,
    /// The producer's class at admission; `None` when none was verified
    /// or the stored value is unknown.
    pub issuer: Option<Issuer>,
}

/// Policy-relevant evidence for one proposed change, read under the land fence.
#[derive(serde::Serialize)]
pub struct DecisionSubject<'a> {
    /// Destination ref.
    pub git_ref: &'a str,
    /// Incoming commit.
    pub head: &'a str,
    /// Observed old tip.
    pub base: &'a str,
    /// Whether the destination requires reviews.
    pub reviews: bool,
    /// Required checks, each with the keys whose results count for it.
    pub checks: Vec<WantedCheck<'a>>,
}

/// One required check: its name, binding, and the producers that count.
#[derive(serde::Serialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WantedCheck<'a> {
    /// Check name.
    pub name: &'a str,
    /// What a result must bind.
    pub context: CheckContext,
    /// Trusted keys, narrowed to the rule's pin; empty means unmet.
    pub producers: std::collections::BTreeSet<&'a str>,
}

/// Fold the immutable log into the inputs a land can use. For each reviewer
/// preserve the exact base and the first qualifying alternative base for relaxed
/// rules. For each required check and producer, return every row of the
/// current run on the bound subject: at most a pending and a terminal row,
/// however many reruns the history holds. Gate evaluation still checks
/// standing, independence, freshness, trust and run order.
pub async fn read_in_transaction(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
    channel: uuid::Uuid,
    subjects: &[DecisionSubject<'_>],
    attested: bool,
) -> Result<Vec<EvidenceRow>> {
    let community = tx.community();
    let heads: Vec<_> = subjects.iter().map(|s| s.head).collect();
    let rows = sqlx::query(
        "
        WITH wanted AS (
            SELECT * FROM jsonb_to_recordset($4) AS s(git_ref text, head text, base text, reviews bool, checks jsonb)
        ), candidates AS NOT MATERIALIZED (
            SELECT seq, actor_pubkey, detail->'evidence' AS e, detail->>'issuer' AS issuer
            FROM audit_log WHERE community_id=$1 AND action='git_evidence'
            AND detail->'evidence'->>'repo'=$2
            AND (detail->'evidence'->>'head'=ANY($3) OR detail->'evidence'->>'merge'=ANY($3))
        ), latest_approvals AS (
            SELECT DISTINCT ON (actor_pubkey,w.git_ref,w.head,w.base,e->>'base')
                seq,actor_pubkey,e,issuer,w.git_ref,w.head,w.base AS target
            FROM candidates JOIN wanted w ON w.reviews AND w.git_ref=e->>'git_ref' AND w.head=e->>'head'
            JOIN channel_members m ON m.community_id=$1 AND m.channel_id=$5 AND m.pubkey=actor_pubkey
                AND m.removed_at IS NULL AND m.role IN ('member','bot','admin','owner')
            WHERE e->'body'->>'type'='approval'
            ORDER BY actor_pubkey,w.git_ref,w.head,w.base,e->>'base',seq DESC
        ), approvals AS (
            SELECT DISTINCT ON (actor_pubkey,git_ref,head,target,(target=e->>'base'))
                seq,actor_pubkey,e,issuer
            FROM latest_approvals WHERE e->'body'->'approved'='true'::jsonb
                AND (NOT $6 OR issuer='person')
            ORDER BY actor_pubkey,git_ref,head,target,(target=e->>'base'),(e->>'base') COLLATE \"C\"
        ), required AS (
            SELECT w.git_ref,w.head,w.base,c.name,c.context,c.producers
            FROM wanted w, jsonb_to_recordset(w.checks) AS c(name text, context text, producers jsonb)
        ), bound AS (
            -- A field binds exactly when the gate judges it. A stored version 1
            -- result is a commit result in a run of its own, older than any
            -- signed run.
            SELECT seq,actor_pubkey,e,issuer,
                rank() OVER (PARTITION BY r.git_ref,r.head,r.base,r.name,r.context,actor_pubkey
                    ORDER BY e->'body'->>'type'='check_run' DESC,
                        CASE WHEN e->'body'->>'type'='check_run' THEN (e->'body'->>'run')::bigint ELSE seq END DESC
                ) AS newest
            FROM candidates JOIN required r ON r.name=e->'body'->>'name'
                AND r.context=COALESCE(e->>'context','commit')
                AND r.producers ? encode(actor_pubkey,'hex')
                AND CASE r.context
                    WHEN 'commit' THEN e->>'head'=r.head
                    WHEN 'target' THEN e->>'head'=r.head AND e->>'git_ref'=r.git_ref AND e->>'base'=r.base
                    ELSE e->>'merge'=r.head AND e->>'git_ref'=r.git_ref AND e->>'base'=r.base
                END
            WHERE e->'body'->>'type' IN ('check','check_run')
        ), checks AS (
            SELECT DISTINCT seq,actor_pubkey,e,issuer FROM bound WHERE newest=1
        )
        SELECT seq,encode(actor_pubkey,'hex') AS actor,e AS evidence,issuer
        FROM (SELECT * FROM approvals UNION ALL SELECT * FROM checks) chosen ORDER BY seq",
    )
    .bind(community.as_uuid())
    .bind(repo.to_string())
    .bind(heads)
    .bind(serde_json::to_value(subjects)?)
    .bind(channel)
    .bind(attested)
    .fetch_all(tx.conn())
    .await?;
    rows.into_iter()
        .map(|row| {
            let evidence: Evidence = serde_json::from_value(row.try_get("evidence")?)?;
            evidence.validate().map_err(DbError::InvalidData)?;
            if evidence.community != *community.as_uuid() || evidence.repo != repo.to_string() {
                return Err(DbError::InvalidData("invalid stored evidence scope".into()));
            }
            Ok(EvidenceRow {
                seq: row.try_get("seq")?,
                actor: row.try_get("actor")?,
                evidence,
                issuer: row
                    .try_get::<Option<String>, _>("issuer")?
                    .as_deref()
                    .and_then(Issuer::parse),
            })
        })
        .collect()
}

/// Validate and fence an evidence append. The caller must append its audit row
/// and commit in this same transaction. `Some` carries the repo's authority
/// version under the exclusive fence. `None` means there is nothing to append:
/// an already recorded event, a run status already recorded, or a pending
/// status after the run finished. A terminal status that contradicts the
/// run's is refused.
pub async fn prepare(
    tx: &mut CommunityTx,
    event: &nostr::Event,
    open: bool,
) -> Result<(Evidence, Option<u64>)> {
    use super::governance;
    use buzz_core::governance::DocumentId;
    let evidence = Evidence::parse(event).map_err(DbError::InvalidData)?;
    let community = tx.community();
    if evidence.community != *community.as_uuid() {
        return Err(DbError::AccessDenied(
            "restricted: evidence community mismatch".into(),
        ));
    }
    let repo: RepoCoordinate = evidence.repo.parse().map_err(DbError::InvalidData)?;
    governance::fence_community_shared(tx, community).await?;
    // Every kind can supersede evidence a land counted. One exclusive rule.
    let version = governance::fence_repo_exclusive(tx, &repo).await?;
    governance::authorize_read(tx, &DocumentId::Rules(repo), event.pubkey.as_bytes(), open).await?;
    let replay: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_log WHERE community_id=$1 AND action='git_evidence' AND object_id=$2)")
        .bind(community.as_uuid()).bind(event.id.to_hex()).fetch_one(tx.conn()).await?;
    if replay {
        return Ok((evidence, None));
    }
    {
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(tx.conn())
                .await?;
        let timestamp = i64::try_from(event.created_at.as_secs())
            .map_err(|_| DbError::InvalidData("invalid evidence time".into()))?;
        if now.abs_diff(timestamp) > 120 {
            return Err(DbError::InvalidData("invalid: stale evidence".into()));
        }
    }
    if let EvidenceBody::CheckRun { name, run, status } = &evidence.body {
        // The statuses this producer already recorded for this run of the
        // check on the same bound subject. The exclusive fence serializes
        // this read with the append. It runs before the subject limit, so a
        // retry of a recorded result is a no-op even on a full head.
        let recorded: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT e->'body'->>'status' FROM (
                 SELECT detail->'evidence' AS e FROM audit_log
                 WHERE community_id=$1 AND action='git_evidence' AND actor_pubkey=$2
                 AND detail->'evidence'->>'repo'=$3
                 AND (detail->'evidence'->>'head'=$5 OR detail->'evidence'->>'merge'=$5)
             ) rows
             WHERE e->'body'->>'type'='check_run' AND e->'body'->>'name'=$4
                 AND COALESCE(e->>'context','commit')=$8 AND e->'body'->>'run'=$9
                 AND CASE $8
                     WHEN 'commit' THEN e->>'head'=$5
                     WHEN 'target' THEN e->>'head'=$5 AND e->>'git_ref'=$6 AND e->>'base'=$7
                     ELSE e->>'merge'=$5 AND e->>'git_ref'=$6 AND e->>'base'=$7
                 END",
        )
        .bind(community.as_uuid())
        .bind(event.pubkey.as_bytes().as_slice())
        .bind(&evidence.repo)
        .bind(name)
        .bind(evidence.merge.as_deref().unwrap_or(&evidence.head))
        .bind(&evidence.git_ref)
        .bind(&evidence.base)
        .bind(evidence.context.as_str())
        .bind(run.to_string())
        .fetch_all(tx.conn())
        .await?;
        let wire = |s: CheckStatus| match s {
            CheckStatus::Pending => "pending",
            CheckStatus::Passed => "passed",
            CheckStatus::Failed => "failed",
        };
        let terminal = recorded.iter().find(|s| *s != "pending");
        if recorded.iter().any(|s| s == wire(*status))
            || (*status == CheckStatus::Pending && terminal.is_some())
        {
            return Ok((evidence, None));
        }
        if terminal.is_some() {
            return Err(DbError::InvalidData(
                "invalid: check run already finished".into(),
            ));
        }
    }
    {
        // At most 256 subjects per signer and judged object: the merge in
        // merge context, else the head. A subject is what the gate judges,
        // so provenance neither consumes another object's capacity nor
        // partitions its own. A producer can always update an existing
        // subject, including withdrawing an approval or finishing a run.
        // The exclusive repo fence serializes this check with the append.
        let kind = match &evidence.body {
            EvidenceBody::Approval { .. } => "approval",
            _ => "check_run",
        };
        // A commit-context check binds the object alone.
        let bound = kind == "approval" || !evidence.context.is_commit();
        let allowed: bool = sqlx::query_scalar(
            "WITH rows AS (
                 SELECT e->'body'->>'type' AS kind, e->'body'->>'name' AS name,
                     COALESCE(e->>'context','commit') AS context,
                     e->>'git_ref' AS git_ref, e->>'base' AS base
                 FROM (SELECT detail->'evidence' AS e FROM audit_log
                     WHERE community_id=$1 AND action='git_evidence' AND actor_pubkey=$4
                     AND detail->'evidence'->>'repo'=$2
                     AND (detail->'evidence'->>'head'=$3 OR detail->'evidence'->>'merge'=$3)) r
                 WHERE COALESCE(e->>'merge', e->>'head')=$3
             ), subjects AS (
                 SELECT DISTINCT kind, name, context,
                     CASE WHEN kind='approval' OR context<>'commit' THEN git_ref END AS git_ref,
                     CASE WHEN kind='approval' OR context<>'commit' THEN base END AS base
                 FROM rows
             )
             SELECT count(*) < 256 OR COALESCE(bool_or(kind=$7
                        AND name IS NOT DISTINCT FROM $8 AND context=$9
                        AND git_ref IS NOT DISTINCT FROM $5
                        AND base IS NOT DISTINCT FROM $6), false) FROM subjects",
        )
        .bind(community.as_uuid())
        .bind(&evidence.repo)
        .bind(evidence.merge.as_deref().unwrap_or(&evidence.head))
        .bind(event.pubkey.as_bytes().as_slice())
        .bind(bound.then_some(&evidence.git_ref))
        .bind(bound.then_some(&evidence.base))
        .bind(kind)
        .bind(evidence.body.check_name())
        .bind(evidence.context.as_str())
        .fetch_one(tx.conn())
        .await?;
        if !allowed {
            return Err(DbError::InvalidData(
                "evidence subject limit reached for signer and object".into(),
            ));
        }
    }
    Ok((evidence, Some(version)))
}
