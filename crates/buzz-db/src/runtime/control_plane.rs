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
/// Tables moved here so far: `relay_operators` and `relay_operator_audit`
/// (the operator roster and its audit trail). The rest of the operator-global
/// tables move in later steps. `crates/buzz-db/tests/control_plane_source.rs`
/// lists the tenant code that still touches a moved table.
#[derive(Clone, Debug)]
pub struct ControlPlane {
    pub(crate) pool: PgPool,
}

impl Db {
    /// The control-plane store: operator-global data that no single
    /// community owns. It shares this handle's writer pool.
    pub fn control_plane(&self) -> ControlPlane {
        ControlPlane {
            pool: self.pool.clone(),
        }
    }
}
