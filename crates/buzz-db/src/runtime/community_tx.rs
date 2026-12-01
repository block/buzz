//! Community-admitted write transactions.

use std::collections::BTreeSet;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use super::scope::Scope;
use crate::deletion::{DeletionStore, ServingWriteLease};
use crate::{DbError, Result};

/// A write transaction that has passed community write admission, for one
/// [`Scope`].
///
/// Its only constructors take the shared community admission lock (or
/// validate a serving write lease) on the transaction they wrap, for the
/// community of the scope they record, so construction and admission are one
/// step. Write helpers take `&mut CommunityTx` and read the community from
/// it, so the compiler rejects a raw [`sqlx::Transaction`] or a transaction
/// admitted for a different community. A [`Scope::Fleet`] scope names no
/// community, so admission rejects it.
///
/// The constructors that take only a community, which today are all of them,
/// record that community's [`Scope::Home`]. That is a default, not a
/// statement about which rows the transaction writes: an event write admitted
/// this way still writes its event's channel. Writers move to the scope they
/// write one store area at a time. Until then, admission is enforced by
/// community, as before.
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
/// ```compile_fail,E0624
/// async fn forge(
///     tx: sqlx::Transaction<'static, sqlx::Postgres>,
///     store: &buzz_db::deletion::DeletionStore,
///     scope: buzz_db::Scope,
/// ) -> buzz_db::Result<buzz_db::CommunityTx> {
///     buzz_db::CommunityTx::admit(tx, store, scope).await
/// }
/// ```
///
/// Nor can it replace the transaction an admitted value wraps:
///
/// ```compile_fail,E0616
/// fn swap(admitted: &mut buzz_db::CommunityTx, raw: sqlx::Transaction<'static, sqlx::Postgres>) {
///     admitted.tx = raw;
/// }
/// ```
///
/// or the scope it was admitted for:
///
/// ```compile_fail,E0616
/// fn widen(admitted: &mut buzz_db::CommunityTx, scope: buzz_db::Scope) {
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
    community: CommunityId,
    scope: Scope,
    /// Channels whose TTL deadline [`CommunityTx::commit`] refreshes.
    ttl_refresh_channels: BTreeSet<Uuid>,
    push_enqueue: Option<super::push_enqueue::PushEnqueue>,
    push_events: Vec<StagedPushEvent>,
}

struct StagedPushEvent {
    event_id: Vec<u8>,
    created_at: DateTime<Utc>,
}

impl CommunityTx {
    /// Take the shared admission lock for the community of `scope` on `tx`
    /// and wrap it. A [`Scope::Fleet`] scope has no community and is rejected
    /// before any statement runs.
    pub(crate) async fn admit(
        mut tx: Transaction<'static, Postgres>,
        store: &DeletionStore,
        scope: Scope,
    ) -> Result<Self> {
        let community = scope.community().ok_or_else(|| {
            DbError::InvalidData("a write transaction must name one community".into())
        })?;
        store.guard_transaction(&mut tx, community).await?;
        Ok(Self {
            tx,
            community,
            scope,
            ttl_refresh_channels: BTreeSet::new(),
            push_enqueue: None,
            push_events: Vec::new(),
        })
    }

    /// Validate `lease` on `tx` under the community admission lock and wrap
    /// it for the lease's community, with that community's [`Scope::Home`]
    /// scope.
    pub(super) async fn admit_with_serving_lease(
        mut tx: Transaction<'static, Postgres>,
        store: &DeletionStore,
        lease: &ServingWriteLease,
    ) -> Result<Self> {
        store
            .guard_transaction_with_serving_lease(&mut tx, lease)
            .await?;
        Ok(Self {
            tx,
            community: lease.community_id,
            scope: Scope::Home(lease.community_id),
            ttl_refresh_channels: BTreeSet::new(),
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
        self.community
    }

    /// The scope this transaction was admitted for. Its community is
    /// [`CommunityTx::community`]. A transaction opened with only a community
    /// reports that community's [`Scope::Home`], whatever rows it writes; see
    /// [`CommunityTx`].
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    /// The admitted connection, for statements inside this crate.
    ///
    /// Crate-private on purpose: a public `&mut PgConnection` would let safe
    /// code `std::mem::swap` another connection in while keeping the proof of
    /// admission.
    pub(crate) fn conn(&mut self) -> &mut PgConnection {
        &mut self.tx
    }

    /// Record that an event committed with this transaction belongs to
    /// `channel_id`, so [`CommunityTx::commit`] refreshes the channel's TTL.
    pub(crate) fn record_channel_event(&mut self, channel_id: Option<Uuid>, kind: i32) {
        if let Some(channel) = crate::store::event_follow_up::ttl_refresh_channel(channel_id, kind)
        {
            self.ttl_refresh_channels.insert(channel);
        }
    }

    /// Commit the transaction. This is the only commit path for admitted
    /// writes.
    ///
    /// Refreshes the TTL of every channel that received an event first, as
    /// the last statement before COMMIT.
    pub async fn commit(mut self) -> Result<()> {
        if !self.ttl_refresh_channels.is_empty() {
            crate::store::event_follow_up::refresh_channel_ttls(
                &mut self.tx,
                self.community,
                &self.ttl_refresh_channels,
            )
            .await?;
        }
        self.tx.commit().await?;
        if let Some(producer) = self.push_enqueue {
            for event in self.push_events {
                producer.submit(self.community, event.event_id, event.created_at);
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
