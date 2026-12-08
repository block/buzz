//! NIP-AR atomic artifact acceptance. Payloads remain opaque signed events.
//!
//! Channel write permission is checked by the relay's ordinary ingest gates
//! before this transaction; here the relay only serializes each identity and
//! compares the expected head.
use crate::{Db, DbError, Result, Scope};
use buzz_core::artifact::{ArtifactEnvelope, ArtifactOp};
use buzz_core::{CommunityId, StoredEvent};
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use sqlx::Row;
use uuid::Uuid;

/// Acceptance outcome. Only a stale-`prev` conflict carries the current head,
/// which the caller discloses after authorizing its channel.
#[derive(Debug)]
pub enum ArtifactOutcome {
    /// Accepted once; stored events to publish (the revision, plus the source
    /// removal on a move).
    Accepted(Vec<StoredEvent>),
    /// Identical previously accepted event; no repeated side effects.
    Duplicate,
    /// `prev` or identity no longer matches; the client should reconcile.
    Conflict(&'static str),
    /// Protocol violation with a public-safe reason.
    Rejected(&'static str),
}

/// Conflict for a non-create revision whose artifact is missing or lives
/// outside every channel the sender was authorized for.
pub const HEAD_UNAVAILABLE: &str = "artifact head unavailable";

fn invalid(message: &str) -> DbError {
    DbError::InvalidData(message.into())
}

/// The replaced revision (`prev`) was readable in the source, so it
/// distinguishes repeated moves without revealing other activity.
fn removal_marker(keys: &Keys, artifact: Uuid, source: Uuid, prev: &[u8]) -> Result<Event> {
    let tags = [
        ["ar", "1"].map(str::to_owned),
        ["d".into(), artifact.to_string()],
        ["h".into(), source.to_string()],
        ["reason".into(), "moved".into()],
        ["prev".into(), hex::encode(prev)],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<std::result::Result<Vec<_>, _>>()
    .map_err(|e| invalid(&e.to_string()))?;
    EventBuilder::new(Kind::Custom(45011), "")
        .tags(tags)
        .sign_with_keys(keys)
        .map_err(|e| invalid(&e.to_string()))
}

/// Physically remove an artifact's retained revisions and their mentions.
/// Artifact revisions are never search-indexed, so nothing is queued.
async fn erase_revisions(
    tx: &mut crate::CommunityTx,
    community: CommunityId,
    artifact: Uuid,
) -> Result<()> {
    sqlx::query(
        "WITH removed AS (
            DELETE FROM events e USING artifact_revisions r
            WHERE r.community_id=$1 AND r.artifact_id=$2
              AND e.community_id=r.community_id AND e.id=r.event_id
            RETURNING e.id
        ) DELETE FROM event_mentions m USING removed
          WHERE m.community_id=$1 AND m.event_id=removed.id",
    )
    // Revisions carry no partition key: plan with bound values.
    .persistent(false)
    .bind(community.as_uuid())
    .bind(artifact)
    .execute(tx.conn())
    .await?;
    Ok(())
}

impl Db {
    /// Check the durable acceptance ledger, which survives redaction and retention.
    ///
    /// Scope: any community scope (lookup by artifact or event id). The caller
    /// passes the most specific scope it knows; this is a remaining cross-scope
    /// query.
    pub async fn artifact_accepted(&self, scope: Scope, id: &[u8]) -> Result<bool> {
        let community = scope.community_key()?;
        let mut conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM artifact_revisions WHERE community_id=$1 AND event_id=$2)",
        )
        .bind(community.as_uuid())
        .bind(id)
        .fetch_one(&mut *conn)
        .await?)
    }

    /// Current home channel, read before authorizing a move's source.
    ///
    /// Scope: any community scope (lookup by artifact or event id). The caller
    /// passes the most specific scope it knows; this is a remaining cross-scope
    /// query.
    pub async fn artifact_home(&self, scope: Scope, artifact: Uuid) -> Result<Option<Uuid>> {
        let community = scope.community_key()?;
        let mut conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        Ok(sqlx::query_scalar(
            "SELECT channel_id FROM artifact_heads WHERE community_id=$1 AND artifact_id=$2",
        )
        .bind(community.as_uuid())
        .bind(artifact)
        .fetch_optional(&mut *conn)
        .await?)
    }

    /// Atomically compare the expected head, store the full revision, advance
    /// the head, and on a move store the source removal. `authorized_source` is
    /// the move source the caller authorized; a head that has since moved elsewhere
    /// conflicts. Relay keys only sign removals.
    ///
    /// Scope: [`Scope::Channel`] of the artifact's home, `env.home`; any other
    /// channel is rejected. A move also writes the source channel, so this is
    /// a remaining cross-scope write.
    pub async fn accept_artifact(
        &self,
        scope: Scope,
        event: &Event,
        env: &ArtifactEnvelope,
        authorized_source: Option<Uuid>,
        relay_keys: &Keys,
    ) -> Result<ArtifactOutcome> {
        let (community, home) = scope.channel_key()?;
        if home != env.home {
            return Err(invalid("artifact scope is not the artifact home channel"));
        }
        let mut tx = self
            .begin_event_write_transaction(crate::WriteScope::Channel(community, home))
            .await?;
        sqlx::query("SET LOCAL statement_timeout='5s'")
            .execute(tx.conn())
            .await?;
        // A coordinate lock handles the missing-row create race as well as edits.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(format!("artifact:{}:{}", community.as_uuid(), env.id))
            .execute(tx.conn())
            .await?;
        let duplicate: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM artifact_revisions WHERE community_id=$1 AND event_id=$2)",
        )
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(tx.conn())
        .await?;
        if duplicate {
            return Ok(ArtifactOutcome::Duplicate);
        }
        let head = sqlx::query(
            "SELECT event_id,channel_id,artifact_type,root,deleted,creator,purged FROM artifact_heads WHERE community_id=$1 AND artifact_id=$2 FOR UPDATE",
        )
        .bind(community.as_uuid())
        .bind(env.id)
        .fetch_optional(tx.conn())
        .await?;
        let source = head.as_ref().map(|h| h.get::<Uuid, _>("channel_id"));
        let old_root = head
            .as_ref()
            .and_then(|h| h.get::<Option<Vec<u8>>, _>("root"));
        match (&head, env.op) {
            (Some(_), ArtifactOp::Create) => {
                return Ok(ArtifactOutcome::Conflict("artifact identity is taken"))
            }
            (None, ArtifactOp::Create) => {}
            (None, _) => return Ok(ArtifactOutcome::Conflict(HEAD_UNAVAILABLE)),
            // The caller authorized writes only in `h`, or for a move in the
            // source it read before this transaction. A head anywhere else
            // answers like a missing one, before any check that describes it.
            (Some(_), op)
                if source
                    != match op {
                        ArtifactOp::Move => authorized_source,
                        _ => Some(env.home),
                    } =>
            {
                return Ok(ArtifactOutcome::Conflict(HEAD_UNAVAILABLE))
            }
            (Some(head), op) => {
                let current: Vec<u8> = head.get("event_id");
                if env.prev.as_deref() != Some(current.as_slice()) {
                    return Ok(ArtifactOutcome::Conflict("artifact head changed"));
                }
                if env.artifact_type != head.get::<String, _>("artifact_type") {
                    return Ok(ArtifactOutcome::Rejected("artifact type is immutable"));
                }
                // Durable head state, so it holds even if a payload is gone.
                if head.get::<bool, _>("purged") {
                    return Ok(ArtifactOutcome::Rejected("purged artifacts cannot change"));
                }
                if head.get::<bool, _>("deleted")
                    != matches!(op, ArtifactOp::Restore | ArtifactOp::Purge)
                {
                    return Ok(ArtifactOutcome::Rejected(
                        "deleted artifacts accept only restore or purge; live ones accept neither",
                    ));
                }
                if (op == ArtifactOp::Move) != (source != Some(env.home)) {
                    return Ok(ArtifactOutcome::Rejected(
                        "only move changes home and move must change home",
                    ));
                }
                if matches!(op, ArtifactOp::Delete | ArtifactOp::Purge) && env.root != old_root {
                    return Ok(ArtifactOutcome::Rejected("delete and purge preserve root"));
                }
            }
        }
        if head.is_none() || env.root != old_root || source != Some(env.home) {
            if let Some(root) = &env.root {
                let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM events WHERE community_id=$1 AND id=$2 AND channel_id=$3 AND deleted_at IS NULL AND kind IN (9,40002,45001,45003))")
                    .bind(community.as_uuid()).bind(root).bind(env.home).fetch_one(tx.conn()).await?;
                if !exists {
                    return Ok(ArtifactOutcome::Rejected(
                        "root must be an existing conversation anchor in home",
                    ));
                }
            }
        }
        // Heads from before migration 0123 lack `creator`. Capture it from the
        // creation revision while that payload remains.
        let creator: Option<Vec<u8>> = match head.as_ref() {
            None => Some(event.pubkey.as_bytes().to_vec()),
            Some(head) => match head.get::<Option<Vec<u8>>, _>("creator") {
                Some(creator) => Some(creator),
                None => {
                    sqlx::query_scalar(
                        r#"SELECT e.pubkey FROM artifact_revisions r
                       JOIN events e ON e.community_id=r.community_id AND e.id=r.event_id
                       WHERE r.community_id=$1 AND r.artifact_id=$2
                         AND e.tags @> '[["op","create"]]'::jsonb"#,
                    )
                    .persistent(false)
                    .bind(community.as_uuid())
                    .bind(env.id)
                    .fetch_optional(tx.conn())
                    .await?
                }
            },
        };
        if env.op == ArtifactOp::Purge {
            let signer = event.pubkey.as_bytes().as_slice();
            // Fails closed when the creator can no longer be established.
            let owner = match &creator {
                None => false,
                Some(creator) if creator.as_slice() == signer => true,
                Some(creator) => sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM users WHERE community_id=$1 AND pubkey=$2 AND agent_owner_pubkey=$3)",
                )
                .bind(community.as_uuid())
                .bind(creator)
                .bind(signer)
                .fetch_one(tx.conn())
                .await?,
            };
            if !owner {
                return Ok(ArtifactOutcome::Rejected(
                    "only the artifact creator or their agent owner can purge",
                ));
            }
            erase_revisions(&mut tx, community, env.id).await?;
        }
        sqlx::query(
            "INSERT INTO artifact_revisions (community_id,event_id,artifact_id,source_channel_id,modified_at) VALUES ($1,$2,$3,$4,clock_timestamp())",
        )
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(env.id)
        .bind(if env.op == ArtifactOp::Move { source } else { None })
        .execute(tx.conn())
        .await?;
        sqlx::query("INSERT INTO artifact_heads (community_id,artifact_id,event_id,channel_id,artifact_type,root,deleted,creator,purged,modified_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,clock_timestamp()) ON CONFLICT (community_id,artifact_id) DO UPDATE SET event_id=EXCLUDED.event_id,channel_id=EXCLUDED.channel_id,root=EXCLUDED.root,deleted=EXCLUDED.deleted,creator=EXCLUDED.creator,purged=EXCLUDED.purged,modified_at=clock_timestamp()")
            .bind(community.as_uuid()).bind(env.id).bind(event.id.as_bytes().as_slice()).bind(env.home).bind(&env.artifact_type).bind(&env.root).bind(matches!(env.op, ArtifactOp::Delete | ArtifactOp::Purge)).bind(&creator).bind(env.op == ArtifactOp::Purge).execute(tx.conn()).await?;
        let (stored, _) =
            crate::event::insert_event_in_transaction(&mut tx, event, Some(env.home)).await?;
        crate::insert_mentions_in_transaction(&mut tx, event, Some(env.home)).await?;
        let mut accepted = vec![stored];
        if let (ArtifactOp::Move, Some(source), Some(prev)) = (env.op, source, &env.prev) {
            let removal = removal_marker(relay_keys, env.id, source, prev)?;
            let (stored, _) =
                crate::event::insert_event_in_transaction(&mut tx, &removal, Some(source)).await?;
            accepted.push(stored);
        }
        tx.commit().await?;
        Ok(ArtifactOutcome::Accepted(accepted))
    }
}
