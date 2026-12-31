//! Database error types.

use thiserror::Error;

/// Errors produced by database operations.
#[derive(Debug, Error)]
pub enum DbError {
    /// Media authorization could not reserve capacity within its bounded wait.
    #[error("media authorization capacity exceeded")]
    MediaAuthorizationCapacity,

    /// A unique or exclusion constraint rejected the write (SQLSTATE 23505,
    /// 23P01).
    #[error("database error: {0}")]
    Conflict(#[source] DriverError),

    /// A lock wait hit `lock_timeout` (SQLSTATE 55P03). Postgres rolls back
    /// the statement, and the whole transaction if it was in one.
    #[error("database error: {0}")]
    LockTimeout(#[source] DriverError),

    /// The server cancelled the statement (SQLSTATE 57014:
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
    #[error("database error: {0}")]
    Cancelled(#[source] DriverError),

    /// The server broke a deadlock by failing this statement (SQLSTATE
    /// 40P01).
    #[error("database error: {0}")]
    Deadlock(#[source] DriverError),

    /// The database could not be reached at all: a pool acquire timeout, a
    /// closed pool, or socket I/O. This is not about the statement or its
    /// tenant, so every later query on the pool is expected to fail the
    /// same way.
    #[error("database error: {0}")]
    Unavailable(#[source] DriverError),

    /// A write reached a read-only server or transaction (SQLSTATE 25006).
    #[error("database error: {0}")]
    ReadOnly(#[source] DriverError),

    /// A live subscription's history read could not be served by a replica
    /// proved to hold everything committed before its live confirm, within
    /// its deadline. With replica routing configured the read is not sent to
    /// the writer; the caller should end the subscription retryably. The
    /// string is the route reason.
    #[error("live history read unavailable: {0}")]
    LiveHistoryUnavailable(&'static str),

    /// Any other driver failure.
    #[error("database error: {0}")]
    Database(#[source] DriverError),

    /// Applying the schema migrations failed.
    #[error("migration error: {0}{hint}", hint = .0.recovery_hint())]
    Migrate(#[source] MigrationError),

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

    /// A repository announcement conflicts with the name registry or binding.
    #[error("{0}")]
    GitAnnouncementRejected(String),

    /// Another group in the community already has this name (the
    /// `idx_channels_group_name` index, migration 0122).
    #[error("a group named \"{0}\" already exists")]
    GroupNameTaken(String),

    /// Another group in the community already has this handle (the
    /// `idx_channels_group_handle` index, migration 20261215152500).
    #[error("a group with handle \"{0}\" already exists")]
    GroupHandleTaken(String),

    /// The requested member is not in the channel.
    #[error("member not found in channel {0}")]
    MemberNotFound(uuid::Uuid),

    /// A generic not-found error.
    #[error("not found: {0}")]
    NotFound(String),

    /// The caller lacks permission for the requested operation.
    #[error("access denied: {0}")]
    AccessDenied(String),

    /// The signer is banned or timed out in the community.
    #[error("access denied: the signer is banned or timed out")]
    SignerRestricted(crate::moderation::RestrictionState),
    /// The signer lacks the relay membership this community requires.
    #[error("access denied: the signer must be a relay member")]
    SignerSeatRequired,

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

    /// A channel import request or session is fenced by a durable NIP-FI
    /// disconnect record or withdrawn virtual grant.
    #[error("channel import requester disconnected")]
    ChannelImportDisconnected,

    /// A channel import request was refused by community moderation (ban or active timeout).
    #[error("channel import requester restricted")]
    ChannelImportRestricted {
        /// Whether the refusal is a community ban (`false` indicates a temporary timeout).
        banned: bool,
        /// Whether the requester's own key (rather than an agent owner) is banned.
        own_banned: bool,
    },

    /// A channel import operation conflicted with existing session state
    /// (e.g. an open session already exists, community session cap exceeded,
    /// duplicate source message ID, or invalid terminal transition).
    #[error("channel import conflict: {0}")]
    ChannelImportConflict(String),
}

impl DbError {
    /// Whether the server cancelled the statement. See [`DbError::Cancelled`].
    pub fn is_statement_cancelled(&self) -> bool {
        matches!(self, DbError::Cancelled(_))
    }

    /// Whether a live history read was refused for want of a proved replica.
    /// See [`DbError::LiveHistoryUnavailable`].
    pub fn is_live_history_unavailable(&self) -> bool {
        matches!(self, DbError::LiveHistoryUnavailable(_))
    }

    /// Whether a lock wait hit `lock_timeout`. See [`DbError::LockTimeout`].
    pub fn is_lock_timeout(&self) -> bool {
        matches!(self, DbError::LockTimeout(_))
    }

    /// Whether the database could not be reached. See
    /// [`DbError::Unavailable`].
    pub fn is_connection_unavailable(&self) -> bool {
        matches!(self, DbError::Unavailable(_))
    }

    /// The driver error inside any driver variant.
    pub(crate) fn driver(&self) -> Option<&sqlx::Error> {
        use DbError as E;
        match self {
            E::Conflict(e)
            | E::LockTimeout(e)
            | E::Cancelled(e)
            | E::Deadlock(e)
            | E::Unavailable(e)
            | E::ReadOnly(e)
            | E::Database(e) => Some(&e.0),
            _ => None,
        }
    }

    /// The driver error inside any driver variant, by value; any other
    /// error comes back unchanged. Tests use it to match exact driver errors.
    #[cfg(test)]
    pub(crate) fn into_driver(self) -> std::result::Result<sqlx::Error, Self> {
        use DbError as E;
        match self {
            E::Conflict(e)
            | E::LockTimeout(e)
            | E::Cancelled(e)
            | E::Deadlock(e)
            | E::Unavailable(e)
            | E::ReadOnly(e)
            | E::Database(e) => Ok(e.0),
            other => Err(other),
        }
    }
}

/// A database driver failure. Only `buzz-db` sees the driver error inside;
/// callers match on the [`DbError`] variant that holds it.
///
/// ```
/// fn conflict(error: &buzz_db::DbError) -> bool {
///     matches!(error, buzz_db::DbError::Conflict(_))
/// }
/// ```
///
/// ```compile_fail
/// fn peek(error: &buzz_db::DbError) -> Option<&sqlx::Error> {
///     match error {
///         buzz_db::DbError::Conflict(driver) => Some(&driver.0),
///         _ => None,
///     }
/// }
/// ```
///
/// ```compile_fail
/// fn peek(error: &buzz_db::DbError) -> Option<&sqlx::Error> {
///     error.driver()
/// }
/// ```
#[derive(Debug, Error)]
#[error(transparent)]
pub struct DriverError(pub(crate) sqlx::Error);

/// A schema migration failure. Only `buzz-db` sees the driver error inside.
#[derive(Debug, Error)]
#[error(transparent)]
pub struct MigrationError(pub(crate) sqlx::migrate::MigrateError);

impl MigrationError {
    fn recovery_hint(&self) -> &'static str {
        // This migration only validates the two moderation channel checks.
        // A timeout during validation does not imply that rows need repair.
        match &self.0 {
            sqlx::migrate::MigrateError::ExecuteMigration(
                sqlx::Error::Database(db),
                20261210222100,
            ) if db.code().as_deref() == Some("23514") => {
                "\nSee the required stop for 20261210222000 in the Buzz repository's \
                 deploy/charts/buzz/README.md. If no relay is running, start a build \
                 that includes #10367 with auto-migration off. Complete moderation.home_channel.v1 \
                 and retry only after scripts/maintenance/check-moderation-home-channel-ready.sql \
                 exits successfully with completed|0|0."
            }
            _ => "",
        }
    }
}

impl From<sqlx::Error> for DbError {
    /// Map a driver error to the variant that names what went wrong. This
    /// is the only place that reads SQLSTATE codes to classify an error.
    fn from(error: sqlx::Error) -> Self {
        let variant = match &error {
            sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed | sqlx::Error::Io(_) => {
                DbError::Unavailable
            }
            sqlx::Error::Database(db) => match db.code().as_deref() {
                // unique_violation, exclusion_violation
                Some("23505" | "23P01") => DbError::Conflict,
                // lock_not_available
                Some("55P03") => DbError::LockTimeout,
                // query_canceled
                Some("57014") => DbError::Cancelled,
                // deadlock_detected
                Some("40P01") => DbError::Deadlock,
                // read_only_sql_transaction
                Some("25006") => DbError::ReadOnly,
                _ => DbError::Database,
            },
            _ => DbError::Database,
        };
        variant(DriverError(error))
    }
}

impl From<sqlx::migrate::MigrateError> for DbError {
    fn from(error: sqlx::migrate::MigrateError) -> Self {
        DbError::Migrate(MigrationError(error))
    }
}

/// Convenience alias for `Result<T, DbError>`.
pub type Result<T> = std::result::Result<T, DbError>;

/// A fixed description of a driver error for log lines. Postgres primary
/// messages can repeat a bound value (`invalid input syntax for type uuid:
/// "<value>"`), so only the SQLSTATE code is kept.
pub(crate) fn sqlx_error_kind(e: &sqlx::Error) -> String {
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

    /// The database error underneath, if any. The span records its SQLSTATE
    /// and constraint name.
    fn span_db_error(&self) -> Option<&DbError> {
        None
    }

    /// The driver error underneath, as an opaque handle. Only `buzz-db`
    /// overrides this, for its own spans over raw driver calls; everyone
    /// else implements [`DatastoreSpanError::span_db_error`].
    #[doc(hidden)]
    fn span_driver_error(&self) -> Option<SpanDriverError<'_>> {
        self.span_db_error()
            .and_then(DbError::driver)
            .map(SpanDriverError)
    }
}

/// A driver error that a datastore span reads its SQLSTATE and constraint
/// name from. Only `buzz-db` can build one or see inside it.
///
/// Code outside the crate can get the handle but not the driver error:
///
/// ```
/// use buzz_db::error::DatastoreSpanError;
///
/// fn handle(error: &buzz_db::DbError) -> bool {
///     error.span_driver_error().is_some()
/// }
/// ```
///
/// ```compile_fail
/// use buzz_db::error::DatastoreSpanError;
///
/// fn peek(error: &buzz_db::DbError) -> Option<&sqlx::Error> {
///     error.span_driver_error().map(|driver| driver.0)
/// }
/// ```
#[derive(Clone, Copy)]
pub struct SpanDriverError<'a>(pub(crate) &'a sqlx::Error);

impl std::fmt::Debug for SpanDriverError<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SpanDriverError")
    }
}

impl DatastoreSpanError for sqlx::Error {
    fn span_error_type(&self) -> &'static str {
        sqlx_error_type(self)
    }

    fn span_driver_error(&self) -> Option<SpanDriverError<'_>> {
        Some(SpanDriverError(self))
    }
}

impl DatastoreSpanError for DbError {
    fn span_error_type(&self) -> &'static str {
        use DbError as E;
        // Exhaustive on purpose: a new variant must choose its own name.
        match self {
            E::MediaAuthorizationCapacity => "media_authorization_capacity",
            E::Conflict(e)
            | E::LockTimeout(e)
            | E::Cancelled(e)
            | E::Deadlock(e)
            | E::Unavailable(e)
            | E::ReadOnly(e)
            | E::Database(e) => sqlx_error_type(&e.0),
            E::Migrate(_) => "migrate",
            E::AuthEventRejected => "auth_event_rejected",
            E::EphemeralEventRejected(_) => "ephemeral_event_rejected",
            E::ChannelNotFound(_) => "channel_not_found",
            E::ChannelNameTaken(_) => "channel_name_taken",
            E::GitAnnouncementRejected(_) => "git_announcement_rejected",
            E::GroupNameTaken(_) => "group_name_taken",
            E::GroupHandleTaken(_) => "group_handle_taken",
            E::MemberNotFound(_) => "member_not_found",
            E::NotFound(_) => "not_found",
            E::AccessDenied(_) => "access_denied",
            E::SignerRestricted(_) => "signer_restricted",
            E::SignerSeatRequired => "signer_seat_required",
            E::NipFiBindingRequired => "nip_fi_binding_required",
            E::LiveHistoryUnavailable(_) => "live_history_unavailable",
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
            E::ChannelImportDisconnected => "channel_import_disconnected",
            E::ChannelImportRestricted { .. } => "channel_import_restricted",
            E::ChannelImportConflict(_) => "channel_import_conflict",
        }
    }

    fn span_db_error(&self) -> Option<&DbError> {
        Some(self)
    }
}

impl DbError {
    /// A fixed description of this error for log lines: never the
    /// message, which can repeat bound values.
    pub fn kind(&self) -> String {
        use DbError as E;
        if let Some(e) = self.driver() {
            return sqlx_error_kind(e);
        }
        let kind = match self {
            E::Serde(_) => "serde",
            E::InvalidData(_) => "invalid_data",
            E::NotFound(_) | E::ChannelNotFound(_) | E::MemberNotFound(_) => "not_found",
            E::AccessDenied(_) => "access_denied",
            E::NipFiBindingRequired => "nip_fi_binding_required",
            E::ChannelImportDisconnected => "channel_import_disconnected",
            E::ChannelImportRestricted { .. } => "channel_import_restricted",
            E::ChannelImportConflict(_) => "channel_import_conflict",
            _ => "other",
        };
        kind.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::{DatastoreSpanError, DbError};

    #[derive(Debug, thiserror::Error)]
    #[error("server error {code}")]
    struct ServerError {
        code: &'static str,
    }

    impl sqlx::error::DatabaseError for ServerError {
        fn message(&self) -> &str {
            "server error"
        }

        fn code(&self) -> Option<Cow<'_, str>> {
            Some(Cow::Borrowed(self.code))
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }

        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    fn server(code: &'static str) -> DbError {
        DbError::from(sqlx::Error::database(ServerError { code }))
    }

    #[test]
    fn moderation_hint_only_for_the_validation_check_violation() {
        let failure = |version, code| {
            let error = sqlx::Error::database(ServerError { code });
            DbError::from(sqlx::migrate::MigrateError::ExecuteMigration(
                error, version,
            ))
            .to_string()
        };
        let validate = 20261210222100;
        assert!(failure(validate, "23514").contains("moderation.home_channel.v1"));
        for (version, code) in [(validate, "55P03"), (validate, "57014"), (42, "23514")] {
            assert_eq!(
                failure(version, code),
                format!(
                    "migration error: while executing migration {version}: error returned from database: server error {code}"
                )
            );
        }
    }

    #[test]
    fn sqlstate_codes_map_to_their_variants() {
        assert!(matches!(server("23505"), DbError::Conflict(_)));
        assert!(matches!(server("23P01"), DbError::Conflict(_)));
        assert!(matches!(server("55P03"), DbError::LockTimeout(_)));
        assert!(matches!(server("57014"), DbError::Cancelled(_)));
        assert!(matches!(server("40P01"), DbError::Deadlock(_)));
        assert!(matches!(server("25006"), DbError::ReadOnly(_)));
        // Other codes, including other integrity violations, stay generic.
        for code in ["23503", "23514", "40001", "42P01", "28P01"] {
            assert!(matches!(server(code), DbError::Database(_)), "{code}");
        }
    }

    #[test]
    fn only_pool_and_io_failures_are_unavailable() {
        for error in [
            sqlx::Error::PoolTimedOut,
            sqlx::Error::PoolClosed,
            sqlx::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        ] {
            let error = DbError::from(error);
            assert!(matches!(error, DbError::Unavailable(_)), "{error:?}");
            assert!(error.is_connection_unavailable());
        }
        for error in [
            DbError::from(sqlx::Error::RowNotFound),
            DbError::from(sqlx::Error::Protocol("bad frame".into())),
            DbError::AccessDenied("write-fenced".into()),
            DbError::InvalidData("bad row".into()),
        ] {
            assert!(!error.is_connection_unavailable(), "{error:?}");
        }
    }

    #[test]
    fn driver_variants_keep_the_driver_error_for_spans_and_logs() {
        let error = server("55P03");
        assert!(error.is_lock_timeout());
        assert_eq!(
            error.to_string(),
            "database error: error returned from database: server error 55P03"
        );
        assert_eq!(error.kind(), "database:55P03");
        assert!(matches!(
            error.span_driver_error().map(|driver| driver.0),
            Some(sqlx::Error::Database(db)) if db.code().as_deref() == Some("55P03")
        ));
        assert!(matches!(error.into_driver(), Ok(sqlx::Error::Database(_))));

        let cancelled = server("57014");
        assert!(cancelled.is_statement_cancelled());
        assert_eq!(cancelled.span_error_type(), "database");

        let domain = DbError::LastOperator;
        assert!(domain.span_driver_error().is_none());
        assert!(matches!(domain.into_driver(), Err(DbError::LastOperator)));
    }
}
