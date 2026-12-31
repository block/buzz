//! The store for data that no single community owns.

use sqlx::PgPool;

use crate::Db;

/// The store for operator-global data: rows that belong to the deployment,
/// not to one community.
///
/// "Control plane" here is the operator-global store from the storage plan.
/// It is not the tenant-scoped relational state (channels, membership) that
/// `docs/multi-tenant-relay.md` also calls a control plane.
///
/// A call on this type has no [`crate::Scope`]: every control-plane call
/// works across communities by design, so the type is the scope. Tenant
/// calls stay on [`Db`]. Keeping the two apart lets the control plane move to
/// its own database while tenant data shards.
///
/// Today it shares the writer pool of the [`Db`] it came from, so it is the
/// same database. [`Db::control_plane`] is the one place that would build it
/// from a different pool.
///
/// Tables moved here so far: the operator roster (`relay_operators`,
/// `relay_operator_audit`), the operator-listener registrations and delivery
/// outbox (`operator_listener_pubkeys`, `operator_listener_outbox`), and the
/// storage-accounting handoff (`storage_accounting_snapshots`,
/// `storage_taxonomy_sweeps`). The rest of the operator-global tables move in
/// later steps. `crates/buzz-db/tests/control_plane_source.rs` lists the
/// tenant code that still touches a moved table.
///
/// The NIP-FI replay and disconnect store (`nip_fi_command_replays`,
/// `nip_fi_disconnects`), the community issuer bindings
/// (`community_nip_fi_issuers`), the policy-change receipts
/// (`community_auth_upgrades`), the admin-action state (`relay_admin_actions`)
/// and `product_feedback` also live here. Only their fleet-keyed calls are
/// methods on this type. A writer that changes one of those rows together with
/// a community's rows in one transaction stays on [`Db`] as a known
/// cross-scope write.
///
/// Session advisory locks are infrastructure, not control-plane data: they
/// need a dedicated connection and stay on [`Db`] (see
/// [`Db::try_lock_session_leader`]).
#[derive(Clone, Debug)]
pub struct ControlPlane {
    pub(crate) pool: PgPool,
}

impl ControlPlane {
    /// Build the handle from the writer pool of a store that shares it.
    pub(crate) fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl Db {
    /// The control-plane store: operator-global data that no single
    /// community owns. It shares this handle's writer pool.
    pub fn control_plane(&self) -> ControlPlane {
        ControlPlane::new(self.pool.clone())
    }
}
