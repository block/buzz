//! User-specific submission and inventory preparation over the shared deletion tables.
use crate::Db;
use sqlx::PgPool;
/// Which deletion stage handles each event kind; shared by every stage.
#[macro_use]
pub mod event_kinds;
/// Bounded cleanup of one human's community account records.
pub mod account_batches;
mod agent_ownership;
/// Ordered user and owned-agent content cleanup in read-only and delete modes.
pub mod content_batches;
mod discovery;
mod inventory;
mod media;
/// Profile cleanup with read-only preview and bounded delete batches.
pub mod profile_batches;
/// What user deletion does with every relay table; shared by every stage.
pub mod table_registry;
pub use agent_ownership::UserDeletionTargets;
mod requests;
pub use discovery::normalize_user_deletion_pubkey;
pub use inventory::UserDeletionInventory;

/// Select whether a cleanup handler reports or applies its operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    /// Report operations without changing source data.
    ReadOnly,
    /// Apply the reported operations.
    Delete,
}

const MAX_COMMUNITIES: usize = 1000;

/// Database operations that prepare user-deletion requests.
#[derive(Clone)]
pub struct UserDeletionStore {
    pool: PgPool,
    account_snapshot_signer: Option<nostr::Keys>,
}
impl Db {
    /// Access user-specific deletion request preparation using the writer pool.
    pub fn user_deletion_store(&self) -> UserDeletionStore {
        UserDeletionStore {
            pool: self.pool.clone(),
            account_snapshot_signer: None,
        }
    }
}

#[cfg(test)]
#[path = "inventory_postgres_tests.rs"]
mod postgres_tests;

#[cfg(test)]
mod discovery_postgres_tests;

impl UserDeletionStore {
    /// Configure the deployment's existing relay key for atomic account roster repair.
    /// Never generate an ephemeral key: readers trust the serving relay's identity.
    pub fn with_account_snapshot_signer(mut self, signer: nostr::Keys) -> Self {
        self.account_snapshot_signer = Some(signer);
        self
    }
}

/// Statement timeout inside a transaction holding a community's exclusive
/// deletion lock, which blocks every writer in that community.
const LOCKED_STATEMENT_TIMEOUT: &str = "3s";
/// Longest a cleanup batch may hold a community's exclusive deletion lock
/// before it starts to commit. Measured from when the lock is granted, so
/// time spent waiting for it does not count.
const LOCKED_HOLD_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

/// How long to wait for PostgreSQL to end a session that ran out of budget.
const TERMINATE_WAIT_MS: i64 = 2_000;

/// Start of the error [`within_hold_budget`] returns, so failure records can
/// tell it apart from a statement or lock timeout.
const HOLD_BUDGET_EXCEEDED: &str = "held the community deletion lock longer than";

#[cfg(test)]
tokio::task_local! {
    /// A shorter hold budget for tests that run inside its scope.
    pub(crate) static TEST_HOLD_BUDGET: std::time::Duration;
}

fn hold_budget() -> std::time::Duration {
    #[cfg(test)]
    if let Ok(budget) = TEST_HOLD_BUDGET.try_with(|budget| *budget) {
        return budget;
    }
    LOCKED_HOLD_BUDGET
}

/// The exclusive community deletion lock, as just granted to one session.
#[derive(Clone, Copy)]
struct HeldLock {
    /// The holding session's backend, so it can be ended from outside.
    pid: i32,
    /// When the lock was granted; the hold budget starts here.
    at: std::time::Instant,
}

impl HeldLock {
    /// Take the community's exclusive deletion lock on `conn`, which is
    /// inside a transaction whose limits are already set.
    async fn take(conn: &mut sqlx::PgConnection, community: uuid::Uuid) -> crate::Result<Self> {
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *conn)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(crate::deletion::community_deletion_lock_key(
                crate::CommunityId::from_uuid(community),
            ))
            .execute(&mut *conn)
            .await?;
        Ok(Self {
            pid,
            at: std::time::Instant::now(),
        })
    }
}

/// Run `work`, which holds the exclusive community deletion lock `held`, and
/// fail if it is still running when the hold budget has passed since the
/// lock was granted. A per-statement limit alone does not bound how long a
/// transaction of many statements holds the lock.
///
/// On expiry the holding session is ended from a new connection made with
/// `pool`'s options, before `work` is dropped. Dropping alone is not enough: the statement
/// would keep running on the server, still holding the lock, until its own
/// statement timeout, and the next could start with a fresh one. Ending the
/// session cancels the statement, rolls the transaction back and releases
/// the lock at once. Commit stays outside, so a commit is never abandoned
/// with its outcome unknown.
async fn within_hold_budget<T>(
    held: HeldLock,
    pool: &sqlx::PgPool,
    hint: &str,
    work: impl std::future::Future<Output = crate::Result<T>>,
) -> crate::Result<T> {
    let budget = hold_budget();
    let mut work = Box::pin(work);
    tokio::select! {
        result = &mut work => return result,
        () = tokio::time::sleep(budget.saturating_sub(held.at.elapsed())) => {}
    }
    // A connection of its own: the pool may have none to spare while `work`
    // holds one, and must never hand out the session being ended.
    let ended = async {
        use sqlx::Connection as _;
        let mut conn = sqlx::PgConnection::connect_with(&pool.connect_options()).await?;
        let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, $2)")
            .bind(held.pid)
            .bind(TERMINATE_WAIT_MS)
            .fetch_one(&mut conn)
            .await?;
        let _ = conn.close().await;
        crate::Result::Ok(ended)
    }
    .await;
    drop(work);
    let released = match ended {
        Ok(true) => "its session was ended, so the transaction rolled back",
        Ok(false) | Err(_) => {
            "ending its session could not be confirmed; the server rolls the \
             transaction back when the statement or connection ends"
        }
    };
    Err(crate::DbError::DeletionSafety(format!(
        "{HOLD_BUDGET_EXCEEDED} {}ms without finishing; {released}; {hint}",
        budget.as_millis()
    )))
}

/// Whether `error` is the hold-budget failure from [`within_hold_budget`].
fn exceeded_hold_budget(error: &crate::DbError) -> bool {
    matches!(error, crate::DbError::DeletionSafety(message) if message.starts_with(HOLD_BUDGET_EXCEEDED))
}

/// Verify the worker still owns this running stage for the approved target.
/// Hold the parent lock through the batch commit.
async fn validate_cleanup_stage(
    tx: &mut sqlx::PgConnection,
    lease: &crate::entity_deletion::EntityLease,
    stage_id: uuid::Uuid,
    stage: &str,
    community: Option<uuid::Uuid>,
    target: &str,
) -> crate::Result<()> {
    use crate::store::entity_deletion::{lock_owned, validate_approved_inventory};
    let request = lock_owned(tx, lease).await?;
    validate_approved_inventory(tx, &request).await?;
    let inputs =
        UserDeletionInventory::read(&request)?.non_owner_inputs(&request.target, community)?;
    if request.status != "running" || normalize_user_deletion_pubkey(&request.target)? != target {
        return Err(crate::DbError::DeletionSafety(format!(
            "{stage} target or status changed"
        )));
    }
    let matches: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM entity_deletion_stage_history
         WHERE id=$1 AND request_id=$2 AND stage=$5 AND is_current
         AND status='running' AND target_community_id=$3 AND metadata_json->'inputs'=$4)",
    )
    .bind(stage_id)
    .bind(lease.request_id)
    .bind(community)
    .bind(inputs)
    .bind(stage)
    .fetch_one(&mut *tx)
    .await?;
    if !matches {
        return Err(crate::DbError::DeletionSafety(format!(
            "{stage} is not current or outside approved scope"
        )));
    }
    Ok(())
}
