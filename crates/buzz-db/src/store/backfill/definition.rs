//! The definition contract and the transaction handle definitions run on.

use std::fmt;
use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;

use buzz_core::CommunityId;
use serde::{de::DeserializeOwned, Serialize};
use sqlx::{PgConnection, Postgres, Transaction};

use super::types::{
    BackfillId, Batch, BatchOutcome, BatchProgress, Claim, Control, ExecutionLimits, StepError,
    Validation, ValidationOutcome,
};
use super::{Audited, BackfillStore, Checked, OperatorRequest};
use crate::{DbError, Result};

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
    pub(super) tx: Transaction<'static, Postgres>,
}

impl BackfillTx {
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
        Ok(self.admit_community_for_write(community).await?.is_some())
    }

    /// [`admit_community`](Self::admit_community), returning the proof of
    /// admission instead of a flag: `Some` for an active community, `None` for
    /// one that is gone. The proof borrows this transaction, so it cannot
    /// outlive the batch whose deletion lock it stands for. A writer to a
    /// table whose writes need admission takes the proof, so the compiler
    /// checks that its caller admitted the community first.
    pub async fn admit_community_for_write(
        &mut self,
        community: CommunityId,
    ) -> StepResult<Option<AdmittedCommunity<'_>>> {
        use crate::store::deletion::{community_write_admission, CommunityAdmission};
        match community_write_admission(&mut self.tx, community).await {
            Ok(CommunityAdmission::Active) => Ok(Some(AdmittedCommunity {
                community,
                conn: &mut self.tx,
            })),
            Ok(CommunityAdmission::Gone) => Ok(None),
            Ok(CommunityAdmission::Fenced(state)) => Err(StepError::deferred(format!(
                "community {community} is write-fenced ({state})"
            ))),
            // Admission refuses a transaction it cannot read safely, such as
            // the wrong isolation level: a definition defect.
            Err(DbError::AccessDenied(why)) => Err(StepError::blocked(why)),
            Err(error) => Err(error.into()),
        }
    }

    /// The connection, for definitions inside this crate.
    pub(crate) fn conn(&mut self) -> &mut PgConnection {
        &mut self.tx
    }

    /// The connection, for test definitions outside this crate.
    #[cfg(any(test, feature = "test-support"))]
    pub fn connection_for_tests(&mut self) -> &mut PgConnection {
        &mut self.tx
    }
}

/// Proof that [`BackfillTx::admit_community_for_write`] admitted a community on
/// the batch's transaction, and the way to write that community's rows on it.
///
/// Only that method can build one: the fields are private and the type has no
/// constructor, `Default`, `From`, `Clone` or `Deserialize`. It borrows the
/// transaction, so it ends before the next statement on it and cannot be kept
/// past the batch.
///
/// ```compile_fail,E0451
/// use buzz_core::CommunityId;
/// use buzz_db::backfill::AdmittedCommunity;
///
/// fn forge(community: CommunityId, conn: &mut sqlx::PgConnection) {
///     let _proof = AdmittedCommunity { community, conn };
/// }
/// ```
pub struct AdmittedCommunity<'tx> {
    community: CommunityId,
    conn: &'tx mut PgConnection,
}

impl AdmittedCommunity<'_> {
    /// The admitted community. A writer repairs only this community's rows.
    pub fn community(&self) -> CommunityId {
        self.community
    }

    /// The batch connection, for the writer that took the proof.
    pub(crate) fn conn(&mut self) -> &mut PgConnection {
        self.conn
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
