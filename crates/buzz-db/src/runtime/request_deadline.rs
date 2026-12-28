//! The deadline belongs to the request future, never to a pool or cache.
//! Each checkout uses the remaining time, including time spent waiting for
//! another request to fill a cache. Dropping a SQLx future alone does not
//! stop PostgreSQL from holding the writer.

use super::observability::{acquire_writer, WriterOperation};
use sqlx::{pool::PoolConnection, PgConnection, PgPool, Postgres, Transaction};
use std::ops::{Deref, DerefMut};
use tokio::time::Instant;

tokio::task_local! {
    static DEADLINE: Instant;
}

/// Bound the entire request and its database work by one absolute deadline.
/// A spawned task does not inherit this scope.
pub async fn with_request_deadline<F: std::future::Future>(
    deadline: Instant,
    request: F,
) -> Result<F::Output, tokio::time::error::Elapsed> {
    tokio::time::timeout_at(deadline, DEADLINE.scope(deadline, request)).await
}

/// Capture before spawning request-owned work. A task joining existing
/// work must leave its original deadline intact.
pub fn current_request_deadline() -> Option<Instant> {
    DEADLINE.try_with(|deadline| *deadline).ok()
}

/// Whether the current operation runs under a request deadline.
pub fn has_request_deadline() -> bool {
    current_request_deadline().is_some()
}

pub(crate) async fn limit(tx: &mut PgConnection) -> crate::Result<()> {
    if let Some(deadline) = current_request_deadline() {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .max(1);
        // Preserve a stricter session setting. PostgreSQL treats zero as unlimited.
        sqlx::query(
            "SELECT set_config('statement_timeout', CASE
                WHEN current_setting('statement_timeout')::interval = interval '0'
                  OR current_setting('statement_timeout')::interval > $1::text::interval
                THEN $1 ELSE current_setting('statement_timeout') END, true)",
        )
        .bind(format!("{remaining}ms"))
        .execute(tx)
        .await?;
    }
    Ok(())
}

// Only reads use this wrapper. SQLx rolls back on drop, so SET LOCAL
// cannot affect the next borrower. Ordinary reads stay in autocommit.
enum Read {
    Direct(PoolConnection<Postgres>),
    Scoped(Transaction<'static, Postgres>),
}

impl Deref for Read {
    type Target = PgConnection;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Direct(conn) => conn,
            Self::Scoped(tx) => tx,
        }
    }
}

impl DerefMut for Read {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Direct(conn) => conn,
            Self::Scoped(tx) => tx,
        }
    }
}

pub(crate) async fn acquire_read(
    pool: &PgPool,
    operation: WriterOperation,
) -> crate::Result<impl DerefMut<Target = PgConnection>> {
    let conn = acquire_writer(pool, operation).await?;
    if !has_request_deadline() {
        return Ok(Read::Direct(conn));
    }
    let mut tx = Transaction::begin(conn, None).await?;
    limit(&mut tx).await?;
    Ok(Read::Scoped(tx))
}
