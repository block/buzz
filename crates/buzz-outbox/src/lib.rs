//! Workers that drain the transactional outbox (`buzz_db::outbox`).
//!
//! A writer queues an item with `buzz_db::outbox::enqueue_in_transaction` in
//! the transaction that makes the change. A [`Worker`] for the item's kind
//! finds scopes (a community and channel) with due items, claims a batch
//! across them, runs its [`Handler`] on every item of the batch at once, and
//! records each [`Outcome`]: done, retry with backoff, defer, or fail. A
//! [`Policy`] sets the kind's batch size (which is also how many handlers
//! run at once), lease, poll interval, backoff and retention.
//!
//! Delivery is at least once while a worker reaches the database within its
//! lease: a worker that stops or loses its lease mid-item leaves the item to
//! be claimed again, so a handler must tolerate running the same item twice.
//! A lease that ends without a finish counts as an attempt, so an item with
//! `max_attempts` 1 can be exhausted without a handler run if its worker
//! stalls for a full lease. The worker abandons a handler call before its
//! lease ends, so it never finishes an item another claim may hold.
//!
//! The crate holds no SQL. [`Queue`] is the storage seam;
//! [`buzz_db::outbox::OutboxStore`], from `Db::outbox_store`, implements it.
//!
//! Metrics:
//! - `buzz_outbox_items_total{kind, outcome}`: items by how their claim
//!   ended (`done`, `retry`, `deferred`, `released`, `failed`, `exhausted`,
//!   `expired`, `lost`);
//! - `buzz_outbox_age_seconds{kind}`: how long each leased item had been
//!   queued when it was claimed.

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

use std::future::Future;
use std::time::Duration;

use buzz_core::CommunityId;
pub use buzz_db::outbox::{
    AbandonReason, AbandonedItem, Claim, ClaimedItem, Finish, Finished, NewOutboxItem, OutboxStore,
    Scope,
};
pub use buzz_db::DbError;

mod policy;
mod worker;

pub use policy::{Policy, MIN_DEFER, MIN_INTERVAL, MIN_LEASE};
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
    /// The work is not ready yet. The item is claimed again after `after`,
    /// on the same attempt, so a deferral never uses up attempts. The delay
    /// is at least the policy's poll interval and [`MIN_DEFER`].
    Defer {
        /// Delay before the next claim.
        after: Duration,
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
    /// again. The worker runs the items of a batch at once, each starting
    /// as soon as its claim returns, and abandons the call, retrying the
    /// item, shortly before the claim's lease ends.
    /// It starts no call once that deadline has passed; it releases the
    /// item instead.
    fn handle(&self, item: &ClaimedItem) -> impl Future<Output = Outcome> + Send;
}

/// Durable storage for the outbox. [`buzz_db::outbox::OutboxStore`] is the
/// production implementation; the methods have the meaning of its methods
/// of the same names.
pub trait Queue: Send + Sync + 'static {
    /// Up to `limit` scopes with due items of `kind`, outside `skip`.
    fn due_scopes(
        &self,
        kind: &'static str,
        skip: &[CommunityId],
        limit: i64,
    ) -> impl Future<Output = Result<Vec<Scope>, DbError>> + Send;

    /// Lease up to `limit` due items of `kind` in one scope.
    fn claim(
        &self,
        scope: Scope,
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

    /// Up to `limit` scopes with finished items of `kind` older than their
    /// retention, outside `skip`.
    fn finished_scopes(
        &self,
        kind: &'static str,
        done_age: Duration,
        failed_age: Duration,
        skip: &[CommunityId],
        limit: i64,
    ) -> impl Future<Output = Result<Vec<Scope>, DbError>> + Send;

    /// Delete up to `limit` finished items of `kind` in one scope older than
    /// their retention.
    fn prune(
        &self,
        scope: Scope,
        kind: &'static str,
        done_age: Duration,
        failed_age: Duration,
        limit: i64,
    ) -> impl Future<Output = Result<u64, DbError>> + Send;
}

// The calls name `OutboxStore` so they reach its inherent methods, never
// these trait methods of the same names.
impl Queue for OutboxStore {
    async fn due_scopes(
        &self,
        kind: &'static str,
        skip: &[CommunityId],
        limit: i64,
    ) -> Result<Vec<Scope>, DbError> {
        OutboxStore::due_scopes(self, &[kind], skip, limit).await
    }

    async fn claim(
        &self,
        (community, channel_id): Scope,
        kind: &'static str,
        limit: i64,
        lease: Duration,
    ) -> Result<Claim, DbError> {
        OutboxStore::claim_due(self, community, channel_id, &[kind], limit, lease).await
    }

    async fn finish(&self, item: &ClaimedItem, finish: Finish) -> Result<Finished, DbError> {
        OutboxStore::finish(self, item, finish).await
    }

    async fn finished_scopes(
        &self,
        kind: &'static str,
        done_age: Duration,
        failed_age: Duration,
        skip: &[CommunityId],
        limit: i64,
    ) -> Result<Vec<Scope>, DbError> {
        OutboxStore::finished_scopes(self, kind, done_age, failed_age, skip, limit).await
    }

    async fn prune(
        &self,
        (community, channel_id): Scope,
        kind: &'static str,
        done_age: Duration,
        failed_age: Duration,
        limit: i64,
    ) -> Result<u64, DbError> {
        OutboxStore::prune(
            self, community, channel_id, kind, done_age, failed_age, limit,
        )
        .await
    }
}
