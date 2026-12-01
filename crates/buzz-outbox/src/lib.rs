//! Workers that drain the transactional outbox (`buzz_db::outbox`).
//!
//! A writer queues an item with `buzz_db::outbox::enqueue_in_transaction` in
//! the transaction that makes the change. A [`Worker`] for the item's kind
//! claims due items, runs its [`Handler`] on each, and records the
//! [`Outcome`]: done, retry with backoff, or fail. A [`Policy`] sets the
//! kind's batch size, lease, poll interval, backoff and retention.
//!
//! Delivery is at least once: a worker that stops or loses its lease mid-item
//! leaves the item to be claimed again, so a handler must tolerate running
//! the same item twice.
//!
//! The crate holds no SQL. [`Queue`] is the storage seam; [`buzz_db::Db`]
//! implements it over `buzz_db::outbox`.
//!
//! Metrics:
//! - `buzz_outbox_items_total{kind, outcome}`: items by how their claim
//!   ended (`done`, `retry`, `released`, `failed`, `exhausted`, `expired`,
//!   `lost`);
//! - `buzz_outbox_age_seconds{kind}`: how long each leased item had been
//!   queued when it was claimed.

use std::future::Future;
use std::time::Duration;

pub use buzz_db::outbox::{
    AbandonReason, AbandonedItem, Claim, ClaimedItem, Finish, Finished, NewOutboxItem,
};
pub use buzz_db::DbError;

mod policy;
mod worker;

pub use policy::Policy;
pub use worker::{TickReport, Worker};

/// What a handler did with an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The work is done.
    Done,
    /// The work failed and may succeed later. The item is claimed again
    /// after `after`, or after the policy's backoff when `None`. An item on
    /// its last attempt fails instead.
    Retry {
        /// Why this attempt failed.
        error: String,
        /// A delay the handler knows, such as a server's `Retry-After`.
        after: Option<Duration>,
    },
    /// The work can never succeed.
    Fail {
        /// Why it cannot succeed.
        error: String,
    },
}

/// Does the work of one outbox kind.
pub trait Handler: Send + Sync + 'static {
    /// Do the work `item` describes. Must tolerate seeing the same item
    /// again. The worker abandons the call, and retries the item, once the
    /// policy's lease has passed.
    fn handle(&self, item: &ClaimedItem) -> impl Future<Output = Outcome> + Send;
}

/// Durable storage for the outbox. [`buzz_db::Db`] is the production
/// implementation; the methods have the meaning of the `buzz_db::outbox`
/// functions of the same names.
pub trait Queue: Send + Sync + 'static {
    /// Lease up to `limit` due items of `kind` from one community.
    fn claim(
        &self,
        kind: &'static str,
        limit: i64,
        lease: Duration,
    ) -> impl Future<Output = Result<Claim, DbError>> + Send;

    /// End `item`'s claim.
    fn finish(
        &self,
        item: &ClaimedItem,
        finish: Finish,
    ) -> impl Future<Output = Result<Finished, DbError>> + Send;

    /// Delete finished items of `kind` older than their retention.
    fn prune(
        &self,
        kind: &'static str,
        done_age: Duration,
        failed_age: Duration,
        limit: i64,
    ) -> impl Future<Output = Result<u64, DbError>> + Send;
}

impl Queue for buzz_db::Db {
    async fn claim(
        &self,
        kind: &'static str,
        limit: i64,
        lease: Duration,
    ) -> Result<Claim, DbError> {
        buzz_db::outbox::claim_due(self.pool(), &[kind], limit, lease).await
    }

    async fn finish(&self, item: &ClaimedItem, finish: Finish) -> Result<Finished, DbError> {
        buzz_db::outbox::finish(self.pool(), item, finish).await
    }

    async fn prune(
        &self,
        kind: &'static str,
        done_age: Duration,
        failed_age: Duration,
        limit: i64,
    ) -> Result<u64, DbError> {
        buzz_db::outbox::prune(self.pool(), kind, done_age, failed_age, limit).await
    }
}
