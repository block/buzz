//! Community-admitted write transactions.

use std::collections::{BTreeMap, BTreeSet};

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use super::scope::WriteScope;
use crate::deletion::{DeletionStore, ServingWriteLease};
use crate::{DbError, Result};

/// A write transaction that has passed community write admission, for one
/// [`WriteScope`].
///
/// Its only constructors take the shared community admission lock (or
/// validate a serving write lease) on the transaction they wrap, for the
/// community of the scope they record, so construction and admission are one
/// step. Write helpers take `&mut CommunityTx` and read the community from
/// it, so the compiler rejects a raw [`sqlx::Transaction`] or a transaction
/// admitted for a different community. A [`WriteScope`] always names one
/// community, so the compiler rejects a fleet or channel-list scope.
///
/// A transaction records the scope its caller opened it with. Callers that
/// have not moved to a narrower scope yet pass the community's
/// [`WriteScope::Community`]: the transaction may write any channel.
/// Admission is enforced by the scope's community.
///
/// Outside this crate the value exposes neither the inner transaction nor its
/// connection, so code there can't swap in another connection or run
/// statements on it, and [`CommunityTx::commit`] and [`CommunityTx::rollback`]
/// are the only ways it can end the transaction. Inside the crate, the
/// `conn()` accessor hands statements the connection; the type can't stop
/// crate code from issuing a raw `COMMIT` through it. Internal writers must
/// preserve this transaction boundary and use `commit()` for staged follow-up
/// work. Dropping the value without committing rolls back, as with
/// [`sqlx::Transaction`].
///
/// These are live regressions for the guarantee. Event-write helpers accept an
/// admitted transaction:
///
/// ```no_run
/// async fn write(tx: &mut buzz_db::CommunityTx, event: &nostr::Event) {
///     let _ = buzz_db::event::insert_event_in_transaction(tx, event, None).await;
/// }
/// ```
///
/// but not a raw transaction, which carries no proof of admission:
///
/// ```compile_fail
/// async fn write(tx: &mut sqlx::Transaction<'static, sqlx::Postgres>, event: &nostr::Event) {
///     let _ = buzz_db::event::insert_event_in_transaction(tx, event, None).await;
/// }
/// ```
///
/// Code outside the crate cannot construct one through a conversion:
///
/// ```compile_fail
/// fn forge(tx: sqlx::Transaction<'static, sqlx::Postgres>) -> buzz_db::CommunityTx {
///     tx.into()
/// }
/// ```
///
/// through the admitting constructor, which is crate-private:
///
/// ```compile_fail
/// async fn forge(
///     tx: sqlx::Transaction<'static, sqlx::Postgres>,
///     store: &buzz_db::deletion::DeletionStore,
///     scope: buzz_db::WriteScope,
/// ) -> buzz_db::Result<buzz_db::CommunityTx> {
///     buzz_db::CommunityTx::admit(tx, store, scope).await
/// }
/// ```
///
/// Nor can it replace the transaction an admitted value wraps:
///
/// ```compile_fail
/// fn swap(admitted: &mut buzz_db::CommunityTx, raw: sqlx::Transaction<'static, sqlx::Postgres>) {
///     admitted.tx = raw;
/// }
/// ```
///
/// or the scope it was admitted for:
///
/// ```compile_fail
/// fn widen(admitted: &mut buzz_db::CommunityTx, scope: buzz_db::WriteScope) {
///     admitted.scope = scope;
/// }
/// ```
///
/// and cannot reach the connection to swap it out, through a dereference:
///
/// ```compile_fail
/// fn swap(tx: &mut buzz_db::CommunityTx, other: &mut sqlx::PgConnection) {
///     std::mem::swap(&mut **tx, other);
/// }
/// ```
///
/// or through `AsMut`:
///
/// ```compile_fail
/// fn swap(tx: &mut buzz_db::CommunityTx, other: &mut sqlx::PgConnection) {
///     std::mem::swap(AsMut::<sqlx::PgConnection>::as_mut(tx), other);
/// }
/// ```
#[must_use = "dropping a CommunityTx rolls it back; call commit()"]
pub struct CommunityTx {
    tx: Transaction<'static, Postgres>,
    scope: WriteScope,
    /// Channels whose TTL deadline [`CommunityTx::commit`] refreshes.
    ttl_refresh_channels: BTreeSet<Uuid>,
    /// Channels explicitly known to have no TTL (`ttl_seconds IS NULL`), whose
    /// TTL refresh [`CommunityTx::commit`] skips to avoid unnecessary
    /// savepoints and zero-row updates on permanent channels.
    skip_ttl_refresh_channels: BTreeSet<Uuid>,
    /// Searchable event IDs whose `search_outbox` row was already inserted in
    /// the same statement as the `events` insert on this transaction.
    search_outbox_enqueued: Vec<[u8; 32]>,
    /// Activity rows [`CommunityTx::commit`] hands off once committed.
    activity: BTreeMap<Uuid, crate::store::activity::Staged>,
    /// Arrival facts of events inserted on this transaction, for the mention
    /// rows written after them.
    arrivals: Vec<Arrival>,
    /// The pool this transaction came from, for that hand-off.
    pool: sqlx::PgPool,
    push_enqueue: Option<super::push_enqueue::PushEnqueue>,
    push_events: Vec<StagedPushEvent>,
}

/// When an event inserted on this transaction arrived, and its thread root
/// when it is a reply.
#[derive(Clone, Copy)]
pub(crate) struct Arrival {
    pub(crate) event_id: [u8; 32],
    pub(crate) received_at: DateTime<Utc>,
    pub(crate) root: Option<[u8; 32]>,
}

/// Most arrivals remembered per transaction; a mention insert past it reads
/// the event row instead.
const MAX_ARRIVALS: usize = 64;

struct StagedPushEvent {
    event_id: Vec<u8>,
    created_at: DateTime<Utc>,
}

impl CommunityTx {
    /// Take the shared admission lock for the community of `scope` on `tx`
    /// and wrap it.
    pub(crate) async fn admit(
        mut tx: Transaction<'static, Postgres>,
        store: &DeletionStore,
        scope: WriteScope,
    ) -> Result<Self> {
        let community = scope.community();
        store.guard_transaction(&mut tx, community).await?;
        Ok(Self {
            tx,
            scope,
            ttl_refresh_channels: BTreeSet::new(),
            skip_ttl_refresh_channels: BTreeSet::new(),
            search_outbox_enqueued: Vec::new(),
            activity: BTreeMap::new(),
            arrivals: Vec::new(),
            pool: store.pool().clone(),
            push_enqueue: None,
            push_events: Vec::new(),
        })
    }

    /// Validate `lease` on `tx` under the community admission lock and wrap
    /// it with `scope`, which must name the lease's community.
    pub(super) async fn admit_with_serving_lease(
        mut tx: Transaction<'static, Postgres>,
        store: &DeletionStore,
        lease: &ServingWriteLease,
        scope: WriteScope,
    ) -> Result<Self> {
        if scope.community() != lease.community_id {
            return Err(DbError::InvalidData(
                "serving write scope is not the lease's community".into(),
            ));
        }
        store
            .guard_transaction_with_serving_lease(&mut tx, lease)
            .await?;
        Ok(Self {
            tx,
            scope,
            ttl_refresh_channels: BTreeSet::new(),
            skip_ttl_refresh_channels: BTreeSet::new(),
            search_outbox_enqueued: Vec::new(),
            activity: BTreeMap::new(),
            arrivals: Vec::new(),
            pool: store.pool().clone(),
            push_enqueue: None,
            push_events: Vec::new(),
        })
    }

    pub(crate) fn set_push_enqueue(&mut self, producer: Option<super::push_enqueue::PushEnqueue>) {
        self.push_enqueue = producer;
    }

    pub(crate) fn record_push_event(
        &mut self,
        event_id: &[u8],
        created_at: DateTime<Utc>,
        kind: i32,
    ) {
        if self.push_enqueue.is_some()
            && crate::store::event_follow_up::PUSH_MATCH_KINDS.contains(&kind)
        {
            // Bound transaction-local staging as well as the shared worker queue.
            if self.push_events.len() < super::push_enqueue::CAPACITY {
                self.push_events.push(StagedPushEvent {
                    event_id: event_id.to_vec(),
                    created_at,
                });
            } else {
                super::push_enqueue::record_drop("transaction_full");
            }
        }
    }

    /// The community this transaction was admitted for.
    pub fn community(&self) -> CommunityId {
        self.scope.community()
    }

    /// The scope this transaction was admitted for. Its community is
    /// [`CommunityTx::community`]. See [`CommunityTx`] for the
    /// [`WriteScope::Community`] default.
    pub fn scope(&self) -> WriteScope {
        self.scope
    }

    /// The admitted connection, for statements inside this crate.
    ///
    /// Crate-private on purpose: a public `&mut PgConnection` would let safe
    /// code `std::mem::swap` another connection in while keeping the proof of
    /// admission.
    pub(crate) fn conn(&mut self) -> &mut PgConnection {
        &mut self.tx
    }

    /// This transaction's server process ID. Tests only: needs the
    /// `test-support` feature outside this crate.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn backend_pid(&mut self) -> Result<i32> {
        Ok(sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *self.tx)
            .await?)
    }

    /// Skip [`CommunityTx::commit`]'s channel TTL refresh for `channel`, used
    /// when the caller already knows the channel is permanent (`ttl_seconds IS
    /// NULL`).
    pub fn skip_channel_ttl_refresh(&mut self, channel: Uuid) {
        self.skip_ttl_refresh_channels.insert(channel);
        self.ttl_refresh_channels.remove(&channel);
    }

    /// Record that `event_id` already inserted its `search_outbox` row inside
    /// the event insert statement on this transaction.
    pub(crate) fn mark_search_outbox_enqueued(&mut self, event_id: [u8; 32]) {
        self.search_outbox_enqueued.push(event_id);
    }

    /// Consume the marker indicating `event_id` was already enqueued into
    /// `search_outbox` on this transaction.
    pub(crate) fn take_search_outbox_enqueued(&mut self, event_id: &[u8]) -> bool {
        if let Some(pos) = self
            .search_outbox_enqueued
            .iter()
            .position(|id| id.as_slice() == event_id)
        {
            self.search_outbox_enqueued.swap_remove(pos);
            true
        } else {
            false
        }
    }

    /// Record that an event committed with this transaction belongs to
    /// `channel_id`, so [`CommunityTx::commit`] refreshes the channel's TTL.
    pub(crate) fn record_channel_event(&mut self, channel_id: Option<Uuid>, kind: i32) {
        if let Some(channel) = crate::store::event_follow_up::ttl_refresh_channel(channel_id, kind)
        {
            if !self.skip_ttl_refresh_channels.contains(&channel) {
                self.ttl_refresh_channels.insert(channel);
            }
        }
    }

    /// Run any staged channel TTL refreshes now, clearing the staged set so
    /// [`CommunityTx::commit`] will not run them a second time.
    ///
    /// Callers that insert a channel event and then lock another table also
    /// locked by channel deletion (such as `scheduled_sends`) call this before
    /// acquiring that second lock, preserving the deletion lock order
    /// (channel TTL/row lock before `scheduled_sends`) and avoiding deadlocks.
    pub async fn flush_channel_ttl_refreshes(&mut self) -> Result<()> {
        let channels = std::mem::take(&mut self.ttl_refresh_channels);
        if !channels.is_empty() {
            crate::store::event_follow_up::refresh_channel_ttls(
                &mut self.tx,
                self.scope.community(),
                &channels,
            )
            .await?;
        }
        Ok(())
    }

    /// What this transaction contributes to `channel`'s activity rows.
    pub(crate) fn channel_activity(
        &mut self,
        channel: Uuid,
    ) -> &mut crate::store::activity::Staged {
        self.activity.entry(channel).or_default()
    }

    /// Remember when an event inserted on this transaction arrived.
    pub(crate) fn record_arrival(&mut self, arrival: Arrival) {
        if self.arrivals.len() < MAX_ARRIVALS {
            self.arrivals.push(arrival);
        }
    }

    /// The arrival recorded for `event_id` on this transaction, if any.
    pub(crate) fn arrival(&self, event_id: &[u8; 32]) -> Option<Arrival> {
        self.arrivals
            .iter()
            .rev()
            .find(|arrival| &arrival.event_id == event_id)
            .copied()
    }

    /// Commit the transaction. This is the only commit path for admitted
    /// writes.
    ///
    /// Refreshes the TTL of every channel that received an event first, as
    /// the last statement before COMMIT. Activity rows are handed off only
    /// after the commit, so no message waits on another message's row.
    pub async fn commit(mut self) -> Result<()> {
        self.flush_channel_ttl_refreshes().await?;
        self.tx.commit().await?;
        if !self.activity.is_empty() {
            crate::store::activity::submit(&self.pool, self.scope.community(), self.activity);
        }
        if let Some(producer) = self.push_enqueue {
            for event in self.push_events {
                producer.submit(self.scope.community(), event.event_id, event.created_at);
            }
        }
        Ok(())
    }

    /// Roll the transaction back explicitly.
    pub async fn rollback(self) -> Result<()> {
        self.tx.rollback().await?;
        Ok(())
    }
}

impl std::fmt::Debug for CommunityTx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommunityTx")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "community_tx/postgres_tests.rs"]
mod postgres_tests;
