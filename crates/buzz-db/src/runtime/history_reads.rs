//! Per-pod admission for replica-served subscription-history reads.
//!
//! History pages are the heaviest routed reads. Unbounded, a burst of them
//! fills the reader pool, every further routed read misses its reader acquire
//! budget, and before this gate those misses fell back to the writer, where
//! they starved the authentication, tenant and moderation lookups that only
//! the writer can serve. The gate holds running history transactions below the
//! reader pool's size, and a history read that cannot get a reader is rejected
//! as retryable instead of moved to the writer (see [`super::Db::route_read`]).
//!
//! The cap bounds history transactions, not reader connections. A permit is
//! released when its transaction is dropped, while sqlx still returns the
//! connection asynchronously through the pool's release check. Released
//! connections can therefore briefly hold the slots the cap leaves free for
//! authorization reads: usually one round trip, at most the release check's
//! timeout when reader sockets stall. Authorization reads that miss a reader
//! in that window fall back to the writer as before; history reads on the
//! saturated pool are rejected, not moved to the writer.

use std::time::Duration;

use crate::concurrency_gate::{ConcurrencyGate, GatePermit};

/// How long a history read waits for a permit before it is rejected. The
/// gate is FIFO, so this bounds queueing delay under a burst; a read that
/// would wait longer is shed and the client retries.
pub(crate) const PERMIT_WAIT: Duration = Duration::from_secs(1);

/// History transactions allowed at once: the pool less one fifth (at least
/// one) left to authorization and bootstrap reads, and never below one.
/// 25 → 20, 5 → 4, 2 → 1, 1 → 1. This is the gate's ceiling: an operator may
/// lower the limit at runtime but never raise it past the share that keeps
/// readers free for authorization.
pub(crate) fn cap(read_max_connections: u32) -> u32 {
    read_max_connections
        .saturating_sub((read_max_connections / 5).max(1))
        .max(1)
}

/// The history-read gate for a reader pool of `read_max_connections`, one per
/// `Db` (shared by its clones, so one per relay process).
pub(crate) fn gate_for_read_pool(read_max_connections: u32) -> ConcurrencyGate {
    ConcurrencyGate::new(cap(read_max_connections) as usize)
}

/// A proved reader transaction plus the history permit it was admitted
/// under, if any. The permit is released when the transaction is dropped,
/// wherever the transaction travels: a per-call routed read, or a
/// [`super::ReadSession`] the relay keeps for follow-up queries.
///
/// Owns the underlying [`sqlx::pool::PoolConnection`] directly so that
/// checkouts marked clean (`mark_clean`) queue their `ROLLBACK` and skip
/// `reader_release_check` (letting sqlx pipeline `ROLLBACK` + `Sync` in a
/// single round trip), while errored, cancelled, or unchecked checkouts still
/// run the full release check.
pub(crate) struct ReaderTx {
    conn: sqlx::pool::PoolConnection<sqlx::Postgres>,
    clean_release: bool,
    _permit: Option<GatePermit>,
}

impl ReaderTx {
    /// Open a reader transaction on `conn` using `PgTransactionManager::begin`
    /// (preserving sqlx's in-flight `BEGIN` cancellation rollback guard).
    pub(crate) async fn begin(
        mut conn: sqlx::pool::PoolConnection<sqlx::Postgres>,
        statement: Option<sqlx::SqlStr>,
    ) -> sqlx::Result<Self> {
        use sqlx_core::transaction::TransactionManager as _;
        <sqlx::Postgres as sqlx::Database>::TransactionManager::begin(&mut conn, statement).await?;
        Ok(Self {
            conn,
            clean_release: false,
            _permit: None,
        })
    }

    /// Attach a history-read admission permit to this transaction.
    pub(crate) fn with_permit(mut self, permit: Option<GatePermit>) -> Self {
        self._permit = permit;
        self
    }

    /// Mark this checkout clean so dropping it skips `reader_release_check`
    /// once its `ROLLBACK` is queued. Call only after all queries complete `Ok`.
    pub(crate) fn mark_clean(&mut self) {
        self.clean_release = true;
    }

    /// Clear the clean-release marker before starting a follow-up query on a
    /// long-lived session (`ReadSession`), so a cancellation or error mid-query
    /// fails closed to `reader_release_check`.
    pub(crate) fn clear_clean(&mut self) {
        self.clean_release = false;
    }

    #[cfg(test)]
    pub(crate) async fn begin_on_pool_for_tests(pool: &sqlx::PgPool) -> sqlx::Result<Self> {
        let conn = pool.acquire().await?;
        Self::begin(conn, None).await
    }
}

impl Drop for ReaderTx {
    fn drop(&mut self) {
        use sqlx_core::transaction::TransactionManager as _;
        let depth = <sqlx::Postgres as sqlx::Database>::TransactionManager::get_transaction_depth(
            &self.conn,
        );
        let can_skip =
            self.clean_release && depth == 1 && !sqlx::Connection::should_flush(&*self.conn);
        <sqlx::Postgres as sqlx::Database>::TransactionManager::start_rollback(&mut self.conn);
        if can_skip {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let return_fut = self.conn.return_to_pool();
                handle.spawn(super::with_skip_reader_release_check(return_fut));
            }
        }
    }
}

impl std::ops::Deref for ReaderTx {
    type Target = sqlx::PgConnection;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

impl std::ops::DerefMut for ReaderTx {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.conn
    }
}

#[cfg(test)]
mod tests {
    use super::cap;

    #[test]
    fn cap_leaves_a_fifth_of_the_reader_pool_and_never_reaches_zero() {
        for (pool, expected) in [(25, 20), (10, 8), (5, 4), (4, 3), (2, 1), (1, 1), (0, 1)] {
            assert_eq!(cap(pool), expected, "pool={pool}");
        }
    }
}
