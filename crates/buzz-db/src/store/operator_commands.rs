//! Optional dual control for operator actions, on the control-plane store.
//!
//! An operator command records one proposed `Operators` action. Completing
//! its quorum executes it: the proposal itself in signer mode 1, the approval
//! of a second, different operator in mode 2. Execution, consuming the
//! command and writing its receipt share one transaction
//! ([`CommandCompletion`]), so a lost response can only ever replay the
//! committed receipt.
//!
//! The signer mode lives in `operator_signer_mode` (absent row: 1). Every
//! completion holds the mode lock shared; a mode change holds it exclusively
//! and runs only from a quiet state ([`CommandCompletion::set_signer_mode`]).

use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Row as _, Transaction};
use uuid::Uuid;

use crate::error::{DbError, Result};

/// Advisory-lock key serializing mode changes with mode-dependent writes.
pub(crate) const SIGNER_MODE_LOCK: &str = "operator_signer_mode";

/// The command kind that changes the signer mode.
const SIGNER_MODE_KIND: &str = "signer_mode";

/// Why the store refused a command step. The relay maps each to a 409 code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CommandRefusal {
    /// The id already names a command with a different kind or intent.
    #[error("command id reused with a different intent")]
    IdReused,
    /// The command was cancelled.
    #[error("command cancelled")]
    Cancelled,
    /// The command already executed (cancel only).
    #[error("command already executed")]
    Executed,
    /// Mode 2 needs a second, different operator.
    #[error("the approver must differ from the proposer")]
    SameSigner,
    /// A signer-mode change found other pending work.
    #[error("the signer mode changes only from a quiet state")]
    NotQuiet,
    /// The resulting roster has fewer eligible operator keys than the mode.
    #[error("too few eligible operators for the signer mode")]
    Quorum,
}

/// Lifecycle of a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandStatus {
    /// Waiting for its quorum or a cancel.
    Pending,
    /// Executed; the receipt is final.
    Executed,
    /// Cancelled; never executes.
    Cancelled,
}

impl CommandStatus {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Executed => "executed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One `operator_commands` row.
#[derive(Debug, Clone, PartialEq)]
pub struct OperatorCommand {
    /// Caller-chosen id; retries reuse it.
    pub id: Uuid,
    /// Command kind, such as `operator_upsert`.
    pub kind: String,
    /// The exact approved parameters and expected state.
    pub intent: Value,
    /// Provenance only: the community the command acts on, if any.
    pub target_community: Option<Uuid>,
    /// Proposer pubkey (32 bytes).
    pub proposed_by: Vec<u8>,
    /// Proposal time.
    pub proposed_at: DateTime<Utc>,
    /// Approver pubkey in mode 2.
    pub approved_by: Option<Vec<u8>>,
    /// Approval time.
    pub approved_at: Option<DateTime<Utc>>,
    /// Who cancelled it.
    pub cancelled_by: Option<Vec<u8>>,
    /// When it was cancelled.
    pub cancelled_at: Option<DateTime<Utc>>,
    /// When it executed.
    pub executed_at: Option<DateTime<Utc>>,
    /// The executed action's result.
    pub receipt: Option<Value>,
    /// The effect after commit the executed command still owes, if any:
    /// written with the receipt, cleared by
    /// [`crate::ControlPlane::clear_operator_command_effects`].
    pub effects_pending: Option<Value>,
}

impl OperatorCommand {
    /// Current lifecycle state.
    pub fn status(&self) -> CommandStatus {
        if self.executed_at.is_some() {
            CommandStatus::Executed
        } else if self.cancelled_at.is_some() {
            CommandStatus::Cancelled
        } else {
            CommandStatus::Pending
        }
    }
}

/// A command to propose.
#[derive(Debug, Clone)]
pub struct NewCommand<'a> {
    /// Caller-chosen id.
    pub id: Uuid,
    /// Command kind.
    pub kind: &'a str,
    /// Typed intent, serialized.
    pub intent: &'a Value,
    /// Provenance community.
    pub target_community: Option<Uuid>,
    /// Proposer pubkey.
    pub proposed_by: &'a [u8],
}

macro_rules! columns {
    () => {
        "id, kind, intent, target_community, proposed_by, proposed_at, \
         approved_by, approved_at, cancelled_by, cancelled_at, executed_at, receipt, \
         effects_pending"
    };
}

fn decode(row: &sqlx::postgres::PgRow) -> std::result::Result<OperatorCommand, sqlx::Error> {
    Ok(OperatorCommand {
        id: row.try_get("id")?,
        kind: row.try_get("kind")?,
        intent: row.try_get("intent")?,
        target_community: row.try_get("target_community")?,
        proposed_by: row.try_get("proposed_by")?,
        proposed_at: row.try_get("proposed_at")?,
        approved_by: row.try_get("approved_by")?,
        approved_at: row.try_get("approved_at")?,
        cancelled_by: row.try_get("cancelled_by")?,
        cancelled_at: row.try_get("cancelled_at")?,
        executed_at: row.try_get("executed_at")?,
        receipt: row.try_get("receipt")?,
        effects_pending: row.try_get("effects_pending")?,
    })
}

async fn fetch(
    executor: impl sqlx::PgExecutor<'_>,
    id: Uuid,
    lock: bool,
) -> Result<Option<OperatorCommand>> {
    let sql = if lock {
        // scope-lint: manual: operator_commands is a deployment-global table keyed by command id, not per community
        concat!(
            "SELECT ",
            columns!(),
            " FROM operator_commands WHERE id = $1 FOR UPDATE"
        )
    } else {
        // scope-lint: manual: operator_commands is a deployment-global table keyed by command id, not per community
        concat!(
            "SELECT ",
            columns!(),
            " FROM operator_commands WHERE id = $1"
        )
    };
    // scope-lint: manual: operator_commands is a deployment-global table keyed by command id, not per community
    let row = sqlx::query(sql).bind(id).fetch_optional(executor).await?;
    Ok(row.as_ref().map(decode).transpose()?)
}

/// Read the signer mode while holding the mode lock shared for the rest of
/// `tx`. Every write whose behaviour depends on the mode reads it this way,
/// so a mode change cannot commit underneath it.
pub(crate) async fn signer_mode_for_write(tx: &mut sqlx::PgConnection) -> Result<u8> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(SIGNER_MODE_LOCK)
        .execute(&mut *tx)
        .await?;
    read_mode(&mut *tx).await
}

/// Refuse a direct (non-command) write of an action the signer mode
/// reserves for commands: [`DbError::DualControlRequired`] in mode 2. Holds
/// the mode lock shared for the rest of `tx`, so the write commits under the
/// mode it checked. Command completions never call this.
pub(crate) async fn require_single_signer(tx: &mut sqlx::PgConnection) -> Result<()> {
    if signer_mode_for_write(tx).await? > 1 {
        return Err(DbError::DualControlRequired);
    }
    Ok(())
}

async fn read_mode(executor: impl sqlx::PgExecutor<'_>) -> Result<u8> {
    let signers: Option<i16> = sqlx::query_scalar("SELECT signers FROM operator_signer_mode")
        .fetch_optional(executor)
        .await?;
    Ok(signers.map_or(1, |s| s as u8))
}

/// Whether anything other than `own` keeps the deployment from a quiet state.
pub(crate) async fn is_quiet(tx: &mut Transaction<'_, Postgres>, own: Uuid) -> Result<bool> {
    let busy: bool = sqlx::query_scalar(
        r#"SELECT
             EXISTS (SELECT 1 FROM operator_commands
                     WHERE executed_at IS NULL AND cancelled_at IS NULL AND id <> $1)
          OR EXISTS (SELECT 1 FROM community_deletion_requests
                     WHERE stage NOT IN ('aborted', 'retention_pending'))
          OR EXISTS (SELECT 1 FROM community_deletion_requests request
                     WHERE request.stage = 'retention_pending'
                       AND request.fence_generation IS NOT NULL
                       AND NOT EXISTS (SELECT 1 FROM community_deletion_checkpoints checkpoint
                           WHERE checkpoint.request_id = request.id
                             AND checkpoint.stage = 'retention_pending'
                             AND checkpoint.unit_key = $2
                             AND checkpoint.status = 'completed'))
          OR EXISTS (SELECT 1 FROM entity_deletion_requests
                     WHERE status IN ('approved', 'running', 'retry_wait')
                       AND target NOT LIKE 'read-only:%')"#,
    )
    .bind(own)
    .bind(crate::store::deletion::SEARCH_INDEX_RESWEEP_UNIT)
    .fetch_one(&mut **tx)
    .await?;
    Ok(!busy)
}

/// A command whose quorum is complete, locked inside its execution
/// transaction. Run the action's store write on [`Self::tx`], then
/// [`Self::finish`] with its receipt; dropping it rolls everything back.
pub struct CommandCompletion {
    /// The execution transaction, holding the command row and the mode lock.
    pub tx: Transaction<'static, Postgres>,
    /// The command being executed.
    pub command: OperatorCommand,
    /// The signer mode in force for this execution.
    pub signers: u8,
}

impl CommandCompletion {
    /// The command's target community when it is still served at
    /// `normalized_host`, read on this completion's transaction.
    pub async fn confirm_target_host(
        &mut self,
        normalized_host: &str,
    ) -> Result<Option<buzz_core::CommunityId>> {
        let Some(target) = self.command.target_community else {
            return Ok(None);
        };
        // scope-lint: manual: reads the communities row itself by id = $1 (the command's target community)
        let found: Option<Uuid> = sqlx::query_scalar(concat!(
            "SELECT id FROM communities WHERE id = $1 AND lower(host) = lower($2) AND ",
            super::community::serving_community!()
        ))
        .bind(target)
        .bind(normalized_host)
        .fetch_optional(&mut *self.tx)
        .await?;
        Ok(found.map(buzz_core::CommunityId::from_uuid))
    }

    /// Record the receipt and commit the action with it.
    pub async fn finish(self, receipt: &Value) -> Result<OperatorCommand> {
        self.finish_with_effects(receipt, None).await
    }

    /// [`Self::finish`], also recording the effect after commit the command
    /// now owes, so a replay can run it if this request does not.
    pub async fn finish_with_effects(
        mut self,
        receipt: &Value,
        effects: Option<&Value>,
    ) -> Result<OperatorCommand> {
        // scope-lint: manual: operator_commands is a deployment-global table keyed by command id, not per community
        let row = sqlx::query(concat!(
            "UPDATE operator_commands \
             SET executed_at = now(), receipt = $2, effects_pending = $3 \
             WHERE id = $1 RETURNING ",
            columns!()
        ))
        .bind(self.command.id)
        .bind(receipt)
        .bind(effects)
        .fetch_one(&mut *self.tx)
        .await?;
        let command = decode(&row)?;
        self.tx.commit().await?;
        Ok(command)
    }
}

/// What a propose or approve call found.
pub enum Step {
    /// The command is final (executed); replay its receipt.
    Done(OperatorCommand),
    /// Still waiting for a second operator.
    Pending(OperatorCommand),
    /// The quorum is complete: execute inside this transaction.
    Execute(Box<CommandCompletion>),
}

async fn begin(pool: &PgPool) -> Result<Transaction<'static, Postgres>> {
    let connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    Ok(sqlx::Transaction::begin(connection, None).await?)
}

/// Lock `id` and decide what its signer `signer` completes. `approving`
/// distinguishes an approval from a (retried) proposal.
async fn step(
    mut tx: Transaction<'static, Postgres>,
    id: Uuid,
    signer: &[u8],
    approving: bool,
) -> Result<Step> {
    // A command's kind never changes, so it can be read before any lock. A
    // signer-mode change takes the mode lock exclusively up front: taking it
    // shared and upgrading later would deadlock two concurrent mode changes.
    let kind: Option<String> =
        sqlx::query_scalar("SELECT kind FROM operator_commands WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if kind.as_deref() == Some(SIGNER_MODE_KIND) {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(SIGNER_MODE_LOCK)
            .execute(&mut *tx)
            .await?;
    }
    let signers = signer_mode_for_write(&mut tx).await?;
    let command = fetch(&mut *tx, id, true)
        .await?
        .ok_or_else(|| DbError::NotFound(format!("operator command {id}")))?;
    match command.status() {
        CommandStatus::Executed => return Ok(Step::Done(command)),
        CommandStatus::Cancelled => {
            return Err(DbError::OperatorCommand(CommandRefusal::Cancelled))
        }
        CommandStatus::Pending => {}
    }
    if signers == 1 {
        // Mode 1 completes on the proposal; an approval of a command left
        // pending by an earlier mode-2 period is the same completion.
        return Ok(Step::Execute(Box::new(CommandCompletion {
            tx,
            command,
            signers,
        })));
    }
    if !approving {
        tx.commit().await?;
        return Ok(Step::Pending(command));
    }
    if command.proposed_by == signer {
        return Err(DbError::OperatorCommand(CommandRefusal::SameSigner));
    }
    // scope-lint: manual: operator_commands is a deployment-global table keyed by command id, not per community
    let row = sqlx::query(concat!(
        "UPDATE operator_commands SET approved_by = $2, approved_at = now() \
         WHERE id = $1 RETURNING ",
        columns!()
    ))
    .bind(id)
    .bind(signer)
    .fetch_one(&mut *tx)
    .await?;
    Ok(Step::Execute(Box::new(CommandCompletion {
        tx,
        command: decode(&row)?,
        signers,
    })))
}

impl crate::ControlPlane {
    /// The deployment's signer mode: 1 or 2.
    #[datastore_span(name = "operator_signer_mode", system = "postgresql")]
    pub async fn operator_signer_mode(&self) -> Result<u8> {
        read_mode(&self.pool).await
    }

    /// Fetch one command.
    #[datastore_span(name = "get_operator_command", system = "postgresql")]
    pub async fn get_operator_command(&self, id: Uuid) -> Result<Option<OperatorCommand>> {
        fetch(&self.pool, id, false).await
    }

    /// The community each command's `(request id, digest)` pair would delete,
    /// by command id, for pairs naming an unblocked `inventoried` request with
    /// exactly that digest. The three slices are parallel columns.
    #[datastore_span(name = "inventoried_community_deletion_targets", system = "postgresql")]
    pub async fn inventoried_community_deletion_targets(
        &self,
        commands: &[Uuid],
        ids: &[Uuid],
        digests: &[String],
    ) -> Result<Vec<(Uuid, Uuid, String)>> {
        // scope-lint: manual: deletion requests are deployment-global operator records keyed by request id
        let rows = sqlx::query(
            "SELECT wanted.command_id, r.community_id, r.community_host \
             FROM unnest($1::uuid[], $2::uuid[], $3::text[]) AS wanted(command_id, id, digest) \
             JOIN community_deletion_requests r \
               ON r.id = wanted.id AND encode(r.inventory_digest, 'hex') = wanted.digest \
             WHERE r.stage = 'inventoried' AND r.blocked_at IS NULL",
        )
        .bind(commands)
        .bind(ids)
        .bind(digests)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
            .collect::<std::result::Result<_, sqlx::Error>>()?)
    }

    /// The user each command's `(request id, digest)` pair would delete, by
    /// command id, for pairs naming an original `inventoried` user request with
    /// exactly that digest. The three slices are parallel columns.
    #[datastore_span(name = "inventoried_user_deletion_targets", system = "postgresql")]
    pub async fn inventoried_user_deletion_targets(
        &self,
        commands: &[Uuid],
        ids: &[Uuid],
        digests: &[String],
    ) -> Result<Vec<(Uuid, String)>> {
        // scope-lint: manual: deletion requests are deployment-global operator records keyed by request id
        let rows = sqlx::query(
            "SELECT wanted.command_id, r.target \
             FROM unnest($1::uuid[], $2::uuid[], $3::text[]) AS wanted(command_id, id, digest) \
             JOIN entity_deletion_requests r \
               ON r.id = wanted.id AND r.inventory_digest = wanted.digest \
             WHERE r.status = 'inventoried' AND r.entity_type = 'user' \
               AND r.target ~ '^[0-9a-f]{64}$'",
        )
        .bind(commands)
        .bind(ids)
        .bind(digests)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<std::result::Result<_, sqlx::Error>>()?)
    }

    /// Commands waiting for a quorum or cancel, oldest first.
    #[datastore_span(name = "list_pending_operator_commands", system = "postgresql")]
    pub async fn list_pending_operator_commands(&self) -> Result<Vec<OperatorCommand>> {
        // scope-lint: manual: operator_commands is a deployment-global table keyed by command id, not per community; lists every pending command by design
        let rows = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM operator_commands \
             WHERE executed_at IS NULL AND cancelled_at IS NULL ORDER BY proposed_at, id"
        ))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(decode)
            .collect::<std::result::Result<_, _>>()?)
    }

    /// Record a proposal, or find the one a retry already recorded. Reusing an
    /// id with a different kind, intent or proposer is refused.
    #[datastore_span(name = "propose_operator_command", system = "postgresql")]
    pub async fn propose_operator_command(&self, new: NewCommand<'_>) -> Result<Step> {
        let mut tx = begin(&self.pool).await?;
        sqlx::query(
            "INSERT INTO operator_commands (id, kind, intent, target_community, proposed_by) \
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (id) DO NOTHING",
        )
        .bind(new.id)
        .bind(new.kind)
        .bind(new.intent)
        .bind(new.target_community)
        .bind(new.proposed_by)
        .execute(&mut *tx)
        .await?;
        // Kind, intent and proposer never change, so this read takes no
        // lock: `step` locks the row after the mode lock, the order an
        // approval takes them in.
        let existing = fetch(&mut *tx, new.id, false)
            .await?
            .ok_or_else(|| DbError::NotFound(format!("operator command {}", new.id)))?;
        if existing.kind != new.kind
            || &existing.intent != new.intent
            || existing.proposed_by != new.proposed_by
        {
            return Err(DbError::OperatorCommand(CommandRefusal::IdReused));
        }
        step(tx, new.id, new.proposed_by, false).await
    }

    /// Approve a pending command as `approver`, executing it when this
    /// completes the quorum.
    #[datastore_span(name = "approve_operator_command", system = "postgresql")]
    pub async fn approve_operator_command(&self, id: Uuid, approver: &[u8]) -> Result<Step> {
        step(begin(&self.pool).await?, id, approver, true).await
    }

    /// Take up again a completion whose transaction an action lost (a
    /// bounded capture that timed out), as the same step: the approval when
    /// it carried one, else the proposal, whose row the lost transaction may
    /// have inserted. Answers what the command is now; another request may
    /// have completed it meanwhile.
    #[datastore_span(name = "resume_operator_command", system = "postgresql")]
    pub async fn resume_operator_command(&self, lost: &OperatorCommand) -> Result<Step> {
        match &lost.approved_by {
            Some(approver) => self.approve_operator_command(lost.id, approver).await,
            None => {
                self.propose_operator_command(NewCommand {
                    id: lost.id,
                    kind: &lost.kind,
                    intent: &lost.intent,
                    target_community: lost.target_community,
                    proposed_by: &lost.proposed_by,
                })
                .await
            }
        }
    }

    /// Cancel a pending command. Cancelling twice is a no-op; an executed
    /// command cannot be cancelled.
    #[datastore_span(name = "cancel_operator_command", system = "postgresql")]
    pub async fn cancel_operator_command(&self, id: Uuid, by: &[u8]) -> Result<OperatorCommand> {
        let mut tx = begin(&self.pool).await?;
        let command = fetch(&mut *tx, id, true)
            .await?
            .ok_or_else(|| DbError::NotFound(format!("operator command {id}")))?;
        let command = match command.status() {
            CommandStatus::Executed => {
                return Err(DbError::OperatorCommand(CommandRefusal::Executed))
            }
            CommandStatus::Cancelled => command,
            CommandStatus::Pending => decode(
                // scope-lint: manual: operator_commands is a deployment-global table keyed by command id, not per community
                &sqlx::query(concat!(
                    "UPDATE operator_commands SET cancelled_by = $2, cancelled_at = now() \
                     WHERE id = $1 RETURNING ",
                    columns!()
                ))
                .bind(id)
                .bind(by)
                .fetch_one(&mut *tx)
                .await?,
            )?,
        };
        tx.commit().await?;
        Ok(command)
    }

    /// Record that an executed command's outstanding effect completed (or
    /// was superseded), so replays stop running it.
    #[datastore_span(name = "clear_operator_command_effects", system = "postgresql")]
    pub async fn clear_operator_command_effects(&self, id: Uuid) -> Result<()> {
        sqlx::query("UPDATE operator_commands SET effects_pending = NULL WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Whether `pubkey` holds the service operator role.
    #[datastore_span(name = "is_service_operator", system = "postgresql")]
    pub async fn is_service_operator(&self, pubkey: &[u8]) -> Result<bool> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM service_operators WHERE pubkey = $1)")
                .bind(pubkey)
                .fetch_one(&self.pool)
                .await?,
        )
    }
}
