//! Durable source admission. The scope row orders claims and bound head
//! changes, while the operation index allows one holder per resource.
use crate::{CommunityTx, Db, Result, WriteScope};
use buzz_core::{artifact_source::Mode, CommunityId};
use nostr::PublicKey;
use serde::Serialize;
use sqlx::{FromRow, PgConnection};
use uuid::Uuid;

mod inventory;
mod revision;
pub use inventory::{Inventory, InventoryRow};
pub(super) use revision::check_revision;

/// A refusal that discloses no state outside the owner's authorized scope.
pub const UNAVAILABLE: &str = "artifact source admission unavailable";

/// Authenticated key for an artifact source scope.
#[derive(Clone, Copy)]
pub struct SourceScope {
    /// Community selected by the relay.
    pub community: CommunityId,
    /// Authenticated owner.
    pub owner: PublicKey,
    /// Original source channel.
    pub channel: Uuid,
    /// Enrolled scope ID.
    pub id: Uuid,
    /// Operator-configured epoch. None permits only recovery and reconciliation.
    pub epoch: Option<Uuid>,
}

/// A validated artifact source command.
pub enum SourceCommand {
    /// Enroll the owner, channel, and namespace.
    Enroll {
        /// Host-assigned namespace.
        namespace: String,
        /// Immutable artifact type.
        artifact_type: String,
    },
    /// Change coverage by compare-and-swap.
    Coverage {
        /// Expected inventory generation.
        generation: i64,
        /// Whether the legacy baseline has been reconciled.
        complete: bool,
    },
    /// Hold a resource for an operation.
    Reserve(Reservation),
    /// Record the exact operation's release.
    Release(Uuid),
}

/// The verified input for one source reservation.
pub struct Reservation {
    /// Unique operation ID.
    pub operation: Uuid,
    /// Canonical resource hash.
    pub resource: Vec<u8>,
    /// Dispatch or sweep.
    pub mode: Mode,
    /// Verified sweep proof generation and snapshot start time.
    pub proof: Option<(i64, u64)>,
}

/// Readback of the reservation itself, independent of any external outcome.
#[derive(Serialize)]
pub struct SourceOperation {
    /// Whether this operation still holds the resource.
    pub held: bool,
    /// Dispatch or sweep.
    pub mode: Mode,
    /// Whether the dispatch was linked to an accepted artifact revision.
    pub admitted: bool,
}

#[derive(FromRow)]
struct ScopeState {
    complete: bool,
    coverage_generation: i64,
    generation: i64,
    admission_epoch: Uuid,
}

impl ScopeState {
    fn permits_new_admission(&self, epoch: Option<Uuid>) -> bool {
        epoch == Some(self.admission_epoch) && (self.complete || self.coverage_generation == 0)
    }
}

#[derive(FromRow)]
struct Operation {
    resource: Vec<u8>,
    sweep: bool,
    artifact_id: Option<Uuid>,
    released: bool,
}

impl Db {
    /// Apply one private command in a tenant-admitted transaction. A rejected
    /// command leaves no partial change.
    pub async fn artifact_source_command(
        &self,
        scope: SourceScope,
        command: SourceCommand,
    ) -> Result<bool> {
        let mut tx = self
            .begin_event_write_transaction(WriteScope::Channel(scope.community, scope.channel))
            .await?;
        let result = run_command(&mut tx, scope, command).await;
        if matches!(result, Ok(true)) {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        result
    }
}

async fn run_command(
    tx: &mut CommunityTx,
    scope: SourceScope,
    command: SourceCommand,
) -> Result<bool> {
    sqlx::query("SET LOCAL statement_timeout='2s'")
        .execute(tx.conn())
        .await?;
    if !inventory::can_read(tx.conn(), scope, &[scope.channel]).await? {
        return Ok(false);
    }
    if let SourceCommand::Enroll {
        namespace,
        artifact_type,
    } = command
    {
        return enroll(tx, scope, &namespace, &artifact_type).await;
    }
    let Some(current) = load_scope(tx.conn(), scope, true).await? else {
        return Ok(false);
    };
    apply_command(tx, scope, current, command).await
}

// The same lock orders enrollment against unannotated writes of this type,
// including writes to other homes by an older installation.
async fn lock_writer(
    tx: &mut CommunityTx,
    owner: PublicKey,
    artifact_type: &str,
    enroll: bool,
) -> Result<()> {
    let key = format!("artifact-source:{}:{owner}:{artifact_type}", tx.community());
    let statement = if enroll {
        "SELECT pg_advisory_xact_lock(hashtextextended($1,0))"
    } else {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended($1,0))"
    };
    sqlx::query(statement).bind(key).execute(tx.conn()).await?;
    Ok(())
}

async fn enroll(
    tx: &mut CommunityTx,
    scope: SourceScope,
    namespace: &str,
    artifact_type: &str,
) -> Result<bool> {
    let Some(epoch) = scope.epoch else {
        return enrollment_exists(tx, scope, namespace, artifact_type).await;
    };
    lock_writer(tx, scope.owner, artifact_type, true).await?;
    let matched: Option<bool> = sqlx::query_scalar(
        "INSERT INTO artifact_source_scopes (community_id,scope_id,owner,channel_id,namespace,artifact_type,admission_epoch)
         VALUES ($1,$2,$3,$4,$5,$6,$7)
         ON CONFLICT DO NOTHING RETURNING true",
    )
    .bind(scope.community.as_uuid())
    .bind(scope.id)
    .bind(scope.owner.as_bytes())
    .bind(scope.channel)
    .bind(namespace)
    .bind(artifact_type)
    .bind(epoch)
    .fetch_optional(tx.conn())
    .await?;
    if matched.is_some() {
        return Ok(true);
    }
    enrollment_exists(tx, scope, namespace, artifact_type).await
}

async fn enrollment_exists(
    tx: &mut CommunityTx,
    scope: SourceScope,
    namespace: &str,
    artifact_type: &str,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM artifact_source_scopes WHERE community_id=$1 AND scope_id=$2
         AND owner=$3 AND channel_id=$4 AND namespace=$5 AND artifact_type=$6)",
    )
    .bind(scope.community.as_uuid())
    .bind(scope.id)
    .bind(scope.owner.as_bytes())
    .bind(scope.channel)
    .bind(namespace)
    .bind(artifact_type)
    .fetch_one(tx.conn())
    .await?)
}

// scope-lint: manual: both static query forms filter the scope by community_id=$1.
async fn load_scope(
    conn: &mut PgConnection,
    scope: SourceScope,
    lock: bool,
) -> Result<Option<ScopeState>> {
    const READ: &str = "SELECT complete,coverage_generation,generation,admission_epoch
         FROM artifact_source_scopes WHERE community_id=$1 AND scope_id=$2 AND owner=$3 AND channel_id=$4";
    const LOCK: &str = "SELECT complete,coverage_generation,generation,admission_epoch
         FROM artifact_source_scopes WHERE community_id=$1 AND scope_id=$2 AND owner=$3 AND channel_id=$4 FOR UPDATE";
    Ok(sqlx::query_as(if lock { LOCK } else { READ })
        .bind(scope.community.as_uuid())
        .bind(scope.id)
        .bind(scope.owner.as_bytes())
        .bind(scope.channel)
        .fetch_optional(conn)
        .await?)
}

async fn apply_command(
    tx: &mut CommunityTx,
    scope: SourceScope,
    current: ScopeState,
    command: SourceCommand,
) -> Result<bool> {
    match command {
        SourceCommand::Coverage {
            generation,
            complete,
        } => set_coverage(tx, scope, current, (generation, complete)).await,
        SourceCommand::Reserve(reservation) => reserve(tx, scope, current, reservation).await,
        SourceCommand::Release(operation) => {
            let update = sqlx::query(
                "UPDATE artifact_source_operations SET released=true
                 WHERE community_id=$1 AND scope_id=$2 AND operation_id=$3",
            )
            .bind(scope.community.as_uuid())
            .bind(scope.id)
            .bind(operation)
            .execute(tx.conn())
            .await?;
            Ok(update.rows_affected() != 0)
        }
        SourceCommand::Enroll { .. } => Ok(false),
    }
}

async fn set_coverage(
    tx: &mut CommunityTx,
    scope: SourceScope,
    current: ScopeState,
    (generation, complete): (i64, bool),
) -> Result<bool> {
    if current.coverage_generation != generation {
        return Ok(false);
    }
    if complete && scope.epoch != Some(current.admission_epoch) {
        return Ok(false);
    }
    // The first coverage command after a rollback must open reconciliation.
    // Changing the epoch invalidates both cached coverage commands and proofs.
    let epoch = scope.epoch.unwrap_or(current.admission_epoch);
    if (current.complete, current.admission_epoch) != (complete, epoch) {
        sqlx::query(
            "UPDATE artifact_source_scopes SET complete=$3,admission_epoch=$4,generation=generation+1,
               coverage_generation=coverage_generation+1
             WHERE community_id=$1 AND scope_id=$2",
        )
        .bind(scope.community.as_uuid())
        .bind(scope.id)
        .bind(complete)
        .bind(epoch)
        .execute(tx.conn())
        .await?;
    }
    Ok(true)
}

async fn load_operation(
    conn: &mut PgConnection,
    scope: SourceScope,
    operation: Uuid,
) -> Result<Option<Operation>> {
    Ok(sqlx::query_as(
        "SELECT resource,sweep,artifact_id,released FROM artifact_source_operations
         WHERE community_id=$1 AND scope_id=$2 AND operation_id=$3",
    )
    .bind(scope.community.as_uuid())
    .bind(scope.id)
    .bind(operation)
    .fetch_optional(conn)
    .await?)
}

async fn reserve(
    tx: &mut CommunityTx,
    scope: SourceScope,
    current: ScopeState,
    reservation: Reservation,
) -> Result<bool> {
    let Reservation {
        operation,
        resource,
        mode,
        ..
    } = &reservation;
    let sweep = *mode == Mode::Sweep;
    if let Some(saved) = load_operation(tx.conn(), scope, *operation).await? {
        return Ok((saved.released, saved.sweep, &saved.resource) == (false, sweep, resource));
    }
    if !current.permits_new_admission(scope.epoch) {
        return Ok(false);
    }
    if sweep && !inventory::proof_is_current(tx, scope, &current, &reservation).await? {
        return Ok(false);
    }
    if has_blocking_binding(tx, scope, resource).await? {
        return Ok(false);
    }
    let inserted = sqlx::query(
        "INSERT INTO artifact_source_operations (community_id,scope_id,operation_id,resource,sweep)
         VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
    )
    .bind(scope.community.as_uuid())
    .bind(scope.id)
    .bind(operation)
    .bind(resource)
    .bind(sweep)
    .execute(tx.conn())
    .await?;
    Ok(inserted.rows_affected() == 1)
}

// A drifted head cannot substantiate an archived declaration. The caller
// holds the scope lock for both a new reservation and its later consumption.
async fn has_blocking_binding(
    tx: &mut CommunityTx,
    scope: SourceScope,
    resource: &[u8],
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM artifact_source_bindings b
         WHERE b.community_id=$1 AND b.scope_id=$2 AND b.resource=$3
         AND (NOT b.archived OR NOT EXISTS (SELECT 1 FROM artifact_heads h
           WHERE h.community_id=b.community_id AND h.artifact_id=b.artifact_id AND h.event_id=b.event_id)))",
    )
    .bind(scope.community.as_uuid())
    .bind(scope.id)
    .bind(resource)
    .fetch_one(tx.conn())
    .await?)
}
