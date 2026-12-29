//! Append-only evidence read under the caller's admitted land transaction.
use crate::{CommunityTx, DbError, Result};
use buzz_core::governance::{Evidence, EvidenceBody, RepoCoordinate};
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
    /// Required check names and their currently trusted signers.
    pub checks: std::collections::BTreeMap<&'a str, &'a std::collections::BTreeSet<String>>,
}

/// Fold the immutable log into the inputs a land can use. For each reviewer
/// preserve the exact base and the first qualifying alternative base for relaxed
/// rules. Gate evaluation still checks standing, independence and freshness.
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
            AND detail->'evidence'->>'repo'=$2 AND detail->'evidence'->>'head'=ANY($3)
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
        ), checks AS (
            SELECT DISTINCT ON (w.head,e->'body'->>'name') seq,actor_pubkey,e,issuer
            FROM candidates JOIN wanted w ON w.head=e->>'head'
            WHERE e->'body'->>'type'='check'
                AND (w.checks->(e->'body'->>'name')) ? encode(actor_pubkey,'hex')
            ORDER BY w.head,e->'body'->>'name',seq DESC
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
/// and commit in this same transaction. True means an already recorded event.
pub async fn prepare(
    tx: &mut CommunityTx,
    event: &nostr::Event,
    open: bool,
) -> Result<(Evidence, bool)> {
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
    governance::fence_repo_exclusive(tx, &repo).await?;
    governance::authorize_read(tx, &DocumentId::Rules(repo), event.pubkey.as_bytes(), open).await?;
    let replay: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_log WHERE community_id=$1 AND action='git_evidence' AND object_id=$2)")
        .bind(community.as_uuid()).bind(event.id.to_hex()).fetch_one(tx.conn()).await?;
    if !replay {
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(tx.conn())
                .await?;
        let timestamp = i64::try_from(event.created_at.as_secs())
            .map_err(|_| DbError::InvalidData("invalid evidence time".into()))?;
        if now.abs_diff(timestamp) > 120 {
            return Err(DbError::InvalidData("invalid: stale evidence".into()));
        }
        // The exclusive repo fence serializes this check with the append. A
        // producer can always update an existing subject, including withdrawing
        // an approval or turning a passing check into a failure.
        let (kind, name) = match &evidence.body {
            EvidenceBody::Approval { .. } => ("approval", None),
            EvidenceBody::Check { name, .. } => ("check", Some(name.as_str())),
        };
        let allowed: bool = sqlx::query_scalar(
            "WITH subjects AS (
                 SELECT DISTINCT detail->'evidence'->>'git_ref' AS git_ref,
                     detail->'evidence'->>'base' AS base,
                     detail->'evidence'->'body'->>'type' AS kind,
                     detail->'evidence'->'body'->>'name' AS name
                 FROM audit_log WHERE community_id=$1 AND action='git_evidence'
                 AND detail->'evidence'->>'repo'=$2 AND detail->'evidence'->>'head'=$3
                 AND actor_pubkey=$4
             )
             SELECT count(*) < 256 OR COALESCE(bool_or(git_ref=$5 AND base=$6 AND kind=$7
                        AND name IS NOT DISTINCT FROM $8), false) FROM subjects",
        )
        .bind(community.as_uuid())
        .bind(&evidence.repo)
        .bind(&evidence.head)
        .bind(event.pubkey.as_bytes().as_slice())
        .bind(&evidence.git_ref)
        .bind(&evidence.base)
        .bind(kind)
        .bind(name)
        .fetch_one(tx.conn())
        .await?;
        if !allowed {
            return Err(DbError::InvalidData(
                "evidence subject limit reached for signer and head".into(),
            ));
        }
    }
    Ok((evidence, replay))
}
