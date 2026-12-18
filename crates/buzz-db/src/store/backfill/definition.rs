//! The definition contract and the transaction handle definitions run on.

use std::fmt;
use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;

use std::collections::BTreeSet;

use buzz_core::CommunityId;
use serde::{de::DeserializeOwned, Serialize};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use super::types::{
    BackfillId, Batch, BatchOutcome, BatchProgress, Claim, Control, ExecutionLimits, StepError,
    Validation, ValidationOutcome,
};
use super::{Audited, BackfillStore, Checked, OperatorRequest};
use crate::{CommunityTx, DbError, Result, WriteScope};

/// A boxed, sendable future, so definitions can be stored as trait objects.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Result of a definition step.
pub type StepResult<T> = std::result::Result<T, StepError>;

/// A backfill definition: application code that names a stable ID, a source
/// ordering, a batch bound, a mutation and a validation.
///
/// Every process that registers an ID must implement the same behavior for
/// it. A change to the source set, ordering, mutation or validation needs a
/// new ID.
///
/// The engine calls these methods inside transactions it owns and commits:
///
/// - [`Backfill::capture_bound`] runs in the `start` transaction.
/// - [`Backfill::run_batch`] runs in a batch transaction that also advances
///   the checkpoint and checks the claim before it commits.
/// - [`Backfill::validate`] runs in a read-only transaction.
///
/// Definitions never commit, and never write outside the transaction they are
/// given. They take [`BackfillTx::admit_community`] for every community whose
/// tenant rows they change.
pub trait Backfill: Send + Sync + 'static {
    /// A source position. Its order must be total and stable; use a compound
    /// key when the natural key is not unique.
    type Position: Serialize + DeserializeOwned + Ord + Clone + fmt::Debug + Send + Sync;

    /// The stable ID.
    fn id(&self) -> &BackfillId;

    /// A short, informational description for operators.
    fn description(&self) -> &str;

    /// Most source items one batch may cover.
    fn batch_limit(&self) -> NonZeroU32;

    /// Return the greatest source position that exists now, or `None` when
    /// the source set is empty.
    fn capture_bound<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<Self::Position>>>;

    /// Repair source positions in `batch`, in order, up to its limit, and
    /// return the greatest one covered.
    fn run_batch<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        batch: Batch<'a, Self::Position>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<Self::Position>>>;

    /// Check the postcondition for every source position through `bound`
    /// (`None` for an empty source set). Must only read.
    fn validate<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a Self::Position>,
    ) -> BoxFuture<'a, StepResult<Validation>>;
}

/// The transaction a definition step runs on.
///
/// Outside this crate it exposes only community admission, so definitions
/// that run SQL live in `buzz-db` with the tables they repair.
pub struct BackfillTx {
    /// `None` only while [`BackfillTx::with_admitted_scope`] has lent the
    /// transaction to a [`CommunityTx`]; it is back before that call returns.
    tx: Option<Transaction<'static, Postgres>>,
    /// The pool the transaction came from, for the [`CommunityTx`] a bridge
    /// call builds.
    pool: PgPool,
    /// Communities [`BackfillTx::admit_community`] found active on this
    /// transaction. Their shared deletion lock is held until it ends.
    admitted: BTreeSet<CommunityId>,
}

impl BackfillTx {
    pub(super) fn new(tx: Transaction<'static, Postgres>, pool: PgPool) -> Self {
        Self {
            tx: Some(tx),
            pool,
            admitted: BTreeSet::new(),
        }
    }

    /// The transaction, unless a bridge call has it.
    pub(super) fn txn(&mut self) -> Result<&mut Transaction<'static, Postgres>> {
        self.tx.as_mut().ok_or_else(|| {
            DbError::InvalidData("backfill transaction is lent to a community write".into())
        })
    }

    /// Consume the handle for its transaction.
    pub(super) fn into_txn(self) -> Result<Transaction<'static, Postgres>> {
        self.tx.ok_or_else(|| {
            DbError::InvalidData("backfill transaction is lent to a community write".into())
        })
    }

    /// Take the shared community deletion lock for `community` and check that
    /// it still admits writes. Call it before touching any of its tenant rows.
    ///
    /// - `Ok(true)`: the community is active; write its rows.
    /// - `Ok(false)`: the community is missing or tombstoned, which is final;
    ///   skip its rows.
    /// - A deferred error: a deletion has write-fenced the community and may
    ///   still be aborted. Return it, so the batch rolls back and retries
    ///   later without moving the checkpoint past those rows. A deferral does
    ///   not use up the retry budget.
    pub async fn admit_community(&mut self, community: CommunityId) -> StepResult<bool> {
        use crate::store::deletion::{community_write_admission, CommunityAdmission};
        match community_write_admission(self.txn()?, community).await {
            Ok(CommunityAdmission::Active) => {
                self.admitted.insert(community);
                Ok(true)
            }
            Ok(CommunityAdmission::Gone) => Ok(false),
            Ok(CommunityAdmission::Fenced(state)) => Err(StepError::deferred(format!(
                "community {community} is write-fenced ({state})"
            ))),
            // Admission refuses a transaction it cannot read safely, such as
            // the wrong isolation level: a definition defect.
            Err(DbError::AccessDenied(why)) => Err(StepError::blocked(why)),
            Err(error) => Err(error.into()),
        }
    }

    /// The connection, for definitions inside this crate. A step that holds
    /// the connection never overlaps a [`BackfillTx::with_admitted_scope`]
    /// call, which borrows the handle mutably.
    pub(crate) fn conn(&mut self) -> StepResult<&mut PgConnection> {
        Ok(&mut **self.txn()?)
    }

    /// The connection, for test definitions outside this crate.
    #[cfg(any(test, feature = "test-support"))]
    pub fn connection_for_tests(&mut self) -> Result<&mut PgConnection> {
        Ok(&mut **self.txn()?)
    }

    /// Run `write` on a [`CommunityTx`] over this batch's transaction, so a
    /// definition can reuse a relay writer that takes one. Crate-private:
    /// nothing outside `buzz-db` gets a [`CommunityTx`] from a backfill.
    ///
    /// The scope's community must already be admitted on this transaction by
    /// [`BackfillTx::admit_community`], which took its deletion lock and
    /// checked its lifecycle; anything else is refused as a definition defect,
    /// not admitted here. The writes are the batch's own: they commit or roll
    /// back with its checkpoint, under the claim fence the engine checks
    /// before it commits. The channel TTL refresh the write stages runs before
    /// the transaction is handed back. Other follow-ups a normal commit
    /// hands off afterwards (channel activity, push) are dropped: a backfill
    /// is not a new message. The transaction is handed back whether or not
    /// `write` succeeds.
    pub(crate) async fn with_admitted_scope<T>(
        &mut self,
        scope: WriteScope,
        write: impl for<'a> FnOnce(&'a mut CommunityTx) -> BoxFuture<'a, Result<T>>,
    ) -> StepResult<T> {
        let Some(tx) = self.tx.take() else {
            return Err(StepError::blocked(
                "backfill transaction is lent to another community write",
            ));
        };
        // The constructor checks `admitted` itself: it builds no value for a
        // community this transaction has not admitted.
        let mut writer = match CommunityTx::within_admitted_backfill(
            &self.admitted,
            tx,
            scope,
            self.pool.clone(),
        ) {
            Ok(writer) => writer,
            Err((tx, error)) => {
                self.tx = Some(tx);
                return Err(StepError::blocked(error.to_string()));
            }
        };
        let mut result = write(&mut writer).await;
        if result.is_ok() {
            if let Err(error) = writer.flush_channel_ttl_refreshes().await {
                result = Err(error);
            }
        }
        // No `CommunityTx::commit` hand-offs: staged activity rows and push events are
        // dropped on purpose (a re-sign must not make a channel look active); only the
        // TTL refreshes above are flushed.
        self.tx = Some(writer.into_backfill_transaction());
        Ok(result?)
    }
}

/// A [`Backfill`] with its position type erased, so a registry can hold
/// definitions of different types. Every [`Backfill`] implements it.
pub trait AnyBackfill: Send + Sync + 'static {
    /// The stable ID.
    fn id(&self) -> &BackfillId;

    /// Informational description.
    fn description(&self) -> &str;

    /// `start`: capture the bound and begin execution, audited for
    /// `request`. See [`BackfillStore::start`].
    fn start<'a>(
        &'a self,
        store: &'a BackfillStore,
        limits: &'a ExecutionLimits,
        request: &'a OperatorRequest,
    ) -> BoxFuture<'a, Result<Audited<Control>>>;

    /// `validate`: diagnostic validation, audited for `request`. See
    /// [`BackfillStore::check`].
    fn check<'a>(
        &'a self,
        store: &'a BackfillStore,
        limits: &'a ExecutionLimits,
        request: &'a OperatorRequest,
    ) -> BoxFuture<'a, Result<Audited<Checked>>>;

    /// Start if due. See [`BackfillStore::start_when_due`].
    fn start_when_due<'a>(
        &'a self,
        store: &'a BackfillStore,
        limits: &'a ExecutionLimits,
    ) -> BoxFuture<'a, Result<Control>>;

    /// Run one fenced batch under `claim`. See [`BackfillStore::run_batch`].
    fn run_batch<'a>(
        &'a self,
        store: &'a BackfillStore,
        claim: &'a Claim,
        limits: &'a ExecutionLimits,
    ) -> BoxFuture<'a, Result<BatchOutcome>>;

    /// Validate under `claim` and complete on success. See
    /// [`BackfillStore::validate_and_complete`].
    fn validate_and_complete<'a>(
        &'a self,
        store: &'a BackfillStore,
        claim: &'a Claim,
        limits: &'a ExecutionLimits,
    ) -> BoxFuture<'a, Result<ValidationOutcome>>;
}

impl<B: Backfill> AnyBackfill for B {
    fn id(&self) -> &BackfillId {
        Backfill::id(self)
    }

    fn description(&self) -> &str {
        Backfill::description(self)
    }

    fn start<'a>(
        &'a self,
        store: &'a BackfillStore,
        limits: &'a ExecutionLimits,
        request: &'a OperatorRequest,
    ) -> BoxFuture<'a, Result<Audited<Control>>> {
        Box::pin(store.start(self, limits, request))
    }

    fn check<'a>(
        &'a self,
        store: &'a BackfillStore,
        limits: &'a ExecutionLimits,
        request: &'a OperatorRequest,
    ) -> BoxFuture<'a, Result<Audited<Checked>>> {
        Box::pin(store.check(self, limits, request))
    }

    fn start_when_due<'a>(
        &'a self,
        store: &'a BackfillStore,
        limits: &'a ExecutionLimits,
    ) -> BoxFuture<'a, Result<Control>> {
        Box::pin(store.start_when_due(self, limits))
    }

    fn run_batch<'a>(
        &'a self,
        store: &'a BackfillStore,
        claim: &'a Claim,
        limits: &'a ExecutionLimits,
    ) -> BoxFuture<'a, Result<BatchOutcome>> {
        Box::pin(store.run_batch(self, claim, limits))
    }

    fn validate_and_complete<'a>(
        &'a self,
        store: &'a BackfillStore,
        claim: &'a Claim,
        limits: &'a ExecutionLimits,
    ) -> BoxFuture<'a, Result<ValidationOutcome>> {
        Box::pin(store.validate_and_complete(self, claim, limits))
    }
}
