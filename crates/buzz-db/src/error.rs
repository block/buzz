//! Database error types.

use thiserror::Error;

/// Errors produced by database operations.
#[derive(Debug, Error)]
pub enum DbError {
    /// Media authorization could not reserve capacity within its bounded wait.
    #[error("media authorization capacity exceeded")]
    MediaAuthorizationCapacity,

    /// A SQLx driver-level error.
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),

    /// A SQLx migration error.
    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),

    /// Attempted to store an AUTH event (kind 22242), which is forbidden.
    #[error("AUTH events (kind 22242) must not be stored")]
    AuthEventRejected,

    /// Attempted to store an ephemeral event (kinds 20000–29999), which is forbidden.
    #[error("ephemeral events (kind {0}) must not be stored")]
    EphemeralEventRejected(u16),

    /// The requested channel does not exist.
    #[error("channel not found: {0}")]
    ChannelNotFound(uuid::Uuid),

    /// Another listed open channel in the community already has this name
    /// (the `idx_channels_listed_name` index, migration 0083).
    #[error("an open channel named \"{0}\" already exists")]
    ChannelNameTaken(String),

    /// The requested member is not in the channel.
    #[error("member not found in channel {0}")]
    MemberNotFound(uuid::Uuid),

    /// A generic not-found error.
    #[error("not found: {0}")]
    NotFound(String),

    /// The caller lacks permission for the requested operation.
    #[error("access denied: {0}")]
    AccessDenied(String),

    /// Required initial policy cannot be created without issuer bindings.
    #[error("required community creation needs NIP-FI issuer bindings")]
    NipFiBindingRequired,

    /// Invitation admission or minting was denied by authoritative restrictions.
    #[error("invitation principal is restricted")]
    InviteRestricted,

    /// The invitation issuer is not an owner or admin at mint time.
    #[error("invitation issuer is not an owner or admin")]
    InviteIssuerNotAdmin,

    /// The revoker is neither an owner or admin nor the invite's creator.
    #[error("invite revoker is not an owner, admin or the invite's creator")]
    InviteRevokeForbidden,

    /// A verified invitation owner conflicts with the recorded owner.
    #[error("invitation owner does not match the recorded owner")]
    InviteOwnerMismatch,

    /// JSON serialization or deserialization failed.
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    /// A value in the database is malformed or unexpected.
    #[error("invalid data: {0}")]
    InvalidData(String),

    /// A partition the catalog audit had already listed was dropped before the
    /// audit finished. A fresh snapshot sees a consistent catalog.
    #[error("partition catalog changed mid-audit: {0}")]
    PartitionDroppedMidAudit(String),

    /// A serving write admitted before the lifecycle transition is still live.
    /// This is an ordinary retryable drain condition, not a safety violation.
    #[error(
        "community {community_id} still has {active_count} active serving write lease(s): {operations:?}"
    )]
    ServingWritesNotDrained {
        /// Community whose lifecycle transition must retry.
        community_id: uuid::Uuid,
        /// Number of currently unexpired serving-write leases.
        active_count: i64,
        /// Distinct operation categories holding those leases.
        operations: Vec<String>,
    },

    /// A deletion safety invariant is structurally violated and requires
    /// operator/code remediation rather than blind retry.
    #[error("deletion safety error: {0}")]
    DeletionSafety(String),

    /// An artifact sync page exceeds its resource limit.
    #[error("artifact sync limit exceeded")]
    ArtifactSyncLimit,

    /// A complete read-state snapshot exceeds its bounded resource budget.
    #[error("read-state snapshot exceeds event or byte limit")]
    ReadStateSnapshotTooLarge,

    /// A complete membership snapshot exceeds its bounded resource budget.
    #[error("membership snapshot exceeds channel or byte limit")]
    MembershipSnapshotTooLarge,

    /// A complete thread window exceeds its request-wide work allowance.
    #[error("thread window exceeds {0} budget")]
    ThreadWindowBudgetExceeded(&'static str),

    /// A stored timestamp value could not be interpreted.
    #[error("invalid timestamp: {0}")]
    InvalidTimestamp(i64),

    /// A channel event is too old for replica-fence completeness. Retrying the
    /// same signed event cannot make its timestamp newer. Like the mixed-version
    /// trigger's SQLx error, this remains a database error at the relay boundary
    /// (WS OK false / HTTP 500), rather than a different ingest rejection class.
    #[error("database error: events.created_at is below the replica-fence floor")]
    CreatedAtFloorRejected,

    /// A roster mutation would remove the last effective relay Operator,
    /// leaving no one able to administer the deployment through the API.
    /// The transaction is rolled back and the caller must add a replacement
    /// Operator before demoting or deleting the current one.
    #[error("operation would remove the last relay operator")]
    LastOperator,
}

impl DbError {
    /// Whether Postgres cancelled the statement (SQLSTATE 57014:
    /// `statement_timeout` or an explicit cancel).
    ///
    /// Replica-routed reads surface a cancel instead of re-running on the
    /// writer. Usually the cancel means expensive work that the writer would
    /// only repeat at the primary's cost. It can also mean the replica waited
    /// on a lock that only it holds (a replayed `ACCESS EXCLUSIVE` from
    /// primary DDL), when the writer would have answered quickly. That miss is
    /// the accepted price of keeping runaway reads off the primary. Per-call
    /// routed reads record it as the `statement_cancelled` route reason;
    /// `ReadSession` reads return it to the relay, which logs the failed read.
    pub fn is_statement_cancelled(&self) -> bool {
        matches!(
            self,
            DbError::Sqlx(sqlx::Error::Database(db)) if db.code().as_deref() == Some("57014")
        )
    }

    /// Whether a lock wait hit `lock_timeout` (SQLSTATE 55P03). Postgres
    /// rolls back the statement, and the whole transaction if it was in one.
    pub fn is_lock_timeout(&self) -> bool {
        matches!(
            self,
            DbError::Sqlx(sqlx::Error::Database(db)) if db.code().as_deref() == Some("55P03")
        )
    }

    /// Whether the failure is about reaching the database at all (pool
    /// acquire timeout, closed pool, or socket I/O) rather than about the
    /// statement or its tenant. Every later query on the pool is expected to
    /// fail the same way.
    pub fn is_connection_unavailable(&self) -> bool {
        matches!(
            self,
            DbError::Sqlx(sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed | sqlx::Error::Io(_))
        )
    }
}

/// Convenience alias for `Result<T, DbError>`.
pub type Result<T> = std::result::Result<T, DbError>;

/// A fixed description of a driver error for log lines. Postgres primary
/// messages can repeat a bound value (`invalid input syntax for type uuid:
/// "<value>"`), so only the SQLSTATE code is kept.
pub fn sqlx_error_kind(e: &sqlx::Error) -> String {
    match e {
        sqlx::Error::Database(db) => {
            format!("database:{}", db.code().as_deref().unwrap_or("unknown"))
        }
        sqlx::Error::Io(_) => "io".to_owned(),
        _ => sqlx_error_type(e).to_owned(),
    }
}

/// A fixed name for a driver error's class. Socket errors keep their
/// [`std::io::ErrorKind`], which tells a refused or reset connection from a
/// timeout; the rest of an error, including any message, is dropped.
fn sqlx_error_type(e: &sqlx::Error) -> &'static str {
    use std::io::ErrorKind as Io;
    match e {
        sqlx::Error::Database(_) => "database",
        sqlx::Error::RowNotFound => "row_not_found",
        sqlx::Error::PoolTimedOut => "pool_timed_out",
        sqlx::Error::PoolClosed => "pool_closed",
        sqlx::Error::Io(io) => match io.kind() {
            Io::ConnectionRefused => "io_connection_refused",
            Io::ConnectionReset => "io_connection_reset",
            Io::ConnectionAborted => "io_connection_aborted",
            Io::NotConnected => "io_not_connected",
            Io::BrokenPipe => "io_broken_pipe",
            Io::TimedOut => "io_timed_out",
            Io::UnexpectedEof => "io_unexpected_eof",
            _ => "io",
        },
        sqlx::Error::Tls(_) => "tls",
        sqlx::Error::Protocol(_) => "protocol",
        sqlx::Error::Configuration(_) | sqlx::Error::ConfigFile(_) => "configuration",
        sqlx::Error::InvalidArgument(_) => "invalid_argument",
        sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_) => "decode",
        sqlx::Error::Encode(_) => "encode",
        sqlx::Error::TypeNotFound { .. } => "type_not_found",
        sqlx::Error::ColumnIndexOutOfBounds { .. } | sqlx::Error::ColumnNotFound(_) => {
            "column_not_found"
        }
        sqlx::Error::WorkerCrashed => "worker_crashed",
        sqlx::Error::Migrate(_) => "migrate",
        sqlx::Error::InvalidSavePointStatement => "invalid_savepoint_statement",
        sqlx::Error::BeginFailed => "begin_failed",
        _ => "other",
    }
}

/// An error a `#[datastore_span]` function can return.
///
/// Spans record only what this trait yields: a fixed class name, and for a
/// driver error its SQLSTATE and constraint name. Error text never reaches a
/// span, because driver messages and details can repeat bound values
/// (`Key (name)=(<value>) already exists`) and domain errors can carry tenant
/// data (`ChannelNameTaken(String)`).
pub trait DatastoreSpanError {
    /// A constant name for this failure, recorded as `error.type`. It must
    /// never be derived from the error's payload or message.
    fn span_error_type(&self) -> &'static str;

    /// The driver error underneath, if any, whose SQLSTATE and constraint
    /// name the span records.
    fn span_sqlx_error(&self) -> Option<&sqlx::Error> {
        None
    }
}

impl DatastoreSpanError for sqlx::Error {
    fn span_error_type(&self) -> &'static str {
        sqlx_error_type(self)
    }

    fn span_sqlx_error(&self) -> Option<&sqlx::Error> {
        Some(self)
    }
}

impl DatastoreSpanError for DbError {
    fn span_error_type(&self) -> &'static str {
        use DbError as E;
        // Exhaustive on purpose: a new variant must choose its own name.
        match self {
            E::MediaAuthorizationCapacity => "media_authorization_capacity",
            E::Sqlx(e) => sqlx_error_type(e),
            E::Migrate(_) => "migrate",
            E::AuthEventRejected => "auth_event_rejected",
            E::EphemeralEventRejected(_) => "ephemeral_event_rejected",
            E::ChannelNotFound(_) => "channel_not_found",
            E::ChannelNameTaken(_) => "channel_name_taken",
            E::MemberNotFound(_) => "member_not_found",
            E::NotFound(_) => "not_found",
            E::AccessDenied(_) => "access_denied",
            E::NipFiBindingRequired => "nip_fi_binding_required",
            E::InviteRestricted => "invite_restricted",
            E::InviteIssuerNotAdmin => "invite_issuer_not_admin",
            E::InviteOwnerMismatch => "invite_owner_mismatch",
            E::InviteRevokeForbidden => "invite_revoke_forbidden",
            E::Serde(_) => "serde",
            E::InvalidData(_) => "invalid_data",
            E::PartitionDroppedMidAudit(_) => "partition_dropped_mid_audit",
            E::ServingWritesNotDrained { .. } => "serving_writes_not_drained",
            E::DeletionSafety(_) => "deletion_safety",
            E::ArtifactSyncLimit => "artifact_sync_limit",
            E::ReadStateSnapshotTooLarge => "read_state_snapshot_too_large",
            E::MembershipSnapshotTooLarge => "membership_snapshot_too_large",
            E::ThreadWindowBudgetExceeded(_) => "thread_window_budget_exceeded",
            E::InvalidTimestamp(_) => "invalid_timestamp",
            E::CreatedAtFloorRejected => "created_at_floor_rejected",
            E::LastOperator => "last_operator",
        }
    }

    fn span_sqlx_error(&self) -> Option<&sqlx::Error> {
        match self {
            DbError::Sqlx(e) => Some(e),
            _ => None,
        }
    }
}

impl DbError {
    /// A fixed description of this error for log lines: never the
    /// message, which can repeat bound values.
    pub fn kind(&self) -> String {
        use DbError as E;
        let kind = match self {
            E::Sqlx(e) => return sqlx_error_kind(e),
            E::Serde(_) => "serde",
            E::InvalidData(_) => "invalid_data",
            E::NotFound(_) | E::ChannelNotFound(_) | E::MemberNotFound(_) => "not_found",
            E::AccessDenied(_) => "access_denied",
            E::NipFiBindingRequired => "nip_fi_binding_required",
            _ => "other",
        };
        kind.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::DbError;

    #[test]
    fn connection_unavailable_covers_only_pool_and_io_failures() {
        for error in [
            sqlx::Error::PoolTimedOut,
            sqlx::Error::PoolClosed,
            sqlx::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        ] {
            assert!(DbError::Sqlx(error).is_connection_unavailable());
        }
        for error in [
            DbError::Sqlx(sqlx::Error::RowNotFound),
            DbError::Sqlx(sqlx::Error::Protocol("bad frame".into())),
            DbError::AccessDenied("write-fenced".into()),
            DbError::InvalidData("bad row".into()),
        ] {
            assert!(!error.is_connection_unavailable(), "{error:?}");
        }
    }
}
