//! Deployment-global relay operator/moderator roster persistence, on the
//! control-plane store ([`crate::ControlPlane`]).
//!
//! Backs the `relay_operators` table from `migrations/0035_relay_operators.sql`.
//!
//! Config-backed operators (`RELAY_OPERATOR_PUBKEYS`, owner-fallback) are
//! resolved at request time in the relay — this module only handles DB rows.
//! Config outranks DB: a DB moderator row for a config-backed Operator is
//! never returned as authoritative; that check happens at the relay layer.
//!
//! Lane ownership: relay admin API (Duncan).

use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Postgres, Row as _, Transaction};

use crate::error::{DbError, Result};

/// Advisory-lock namespace for per-target roster mutation serialization. The
/// hashed key is `<namespace><hex-pubkey>`, scoping the lock to one target so
/// mutations of different operators never contend.
const OPERATOR_LOCK_NAMESPACE: &str = "relay_operator:";

/// Well-known advisory-lock key for roster-wide serialization. Every roster
/// and service-operator mutation takes this single lock, so the last-
/// operator invariant is computed against a snapshot no concurrent removal can
/// invalidate — a per-target lock cannot see a race between two *different*
/// targets both dropping to zero — and one key never becomes both kinds of
/// operator. Always acquired before any per-target lock,
/// giving a consistent lock order (deadlock-free: `remove` takes only this
/// lock, `upsert` takes this then per-target).
const OPERATOR_ROSTER_LOCK: &str = "relay_operator_roster";

/// Take a transaction-scoped advisory lock keyed by the target pubkey. Held
/// until the transaction commits or rolls back; serializes the read/upsert/audit
/// sequence against a concurrent mutation of the same target (see `upsert`).
async fn acquire_operator_lock(conn: &mut PgConnection, pubkey: &[u8]) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("{OPERATOR_LOCK_NAMESPACE}{}", hex::encode(pubkey)))
        .execute(conn)
        .await?;
    Ok(())
}

/// Take the transaction-scoped roster-wide advisory lock. Serializes all
/// roster mutations against each other so the last-operator check sees a
/// stable count.
///
/// The signer-mode lock is taken shared first, so every roster writer orders
/// its locks mode-then-roster, the order a signer-mode change uses.
pub(crate) async fn acquire_roster_lock(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    crate::store::operator_commands::signer_mode_for_write(tx).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(OPERATOR_ROSTER_LOCK)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Number of DB rows currently carrying the `operator` role, read inside the
/// mutation transaction after the change is applied.
async fn db_operator_count(tx: &mut Transaction<'_, Postgres>) -> Result<i64> {
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM relay_operators WHERE role = 'operator'")
            .fetch_one(&mut **tx)
            .await?;
    Ok(count)
}

/// In two-signer mode, refuse a removal that leaves fewer distinct eligible
/// operator keys than the mode. The caller holds the roster lock.
async fn enforce_signer_quorum(
    tx: &mut Transaction<'_, Postgres>,
    config_keys: &[Vec<u8>],
) -> Result<()> {
    let signers = crate::store::operator_commands::signer_mode_for_write(tx).await?;
    if signers > 1 {
        check_quorum(tx, config_keys, signers).await?;
    }
    Ok(())
}

/// A row in `relay_operators`.
#[derive(Debug, Clone)]
pub struct RelayOperatorRecord {
    /// 32-byte pubkey (binary).
    pub pubkey: Vec<u8>,
    /// `"operator"` | `"moderator"`.
    pub role: String,
    /// Pubkey of the operator who added this entry (32 bytes binary).
    pub added_by: Vec<u8>,
    /// Row creation timestamp.
    pub created_at: DateTime<Utc>,
}

/// Insert or update a relay operator/moderator DB row, recording the mutation
/// in the append-only `relay_operator_audit` trail within the same transaction.
///
/// If the pubkey already exists, updates the role and added_by atomically. The
/// pre-image (`prev_role`) is read under the transaction so the audit row
/// captures the role the upsert overwrites. A per-target advisory lock (held
/// for the transaction) serializes concurrent mutations of the same target so
/// the pre-image can never be misread across the absent-row race.
///
/// `config_operator_exists` is the request-time snapshot of whether any
/// config-backed operator (`RELAY_OPERATOR_PUBKEYS` or active owner fallback)
/// is effective. A demotion (`role == "moderator"`) that would leave no
/// effective operator — no config operator and no remaining DB `operator` row —
/// is rolled back with [`DbError::LastOperator`]. Grants and promotions to
/// operator never remove an operator, so they skip the invariant check. In
/// signer mode 2 this direct write is refused with
/// [`DbError::DualControlRequired`]; only an operator command changes the
/// roster then.
pub(crate) async fn upsert(
    pool: &PgPool,
    pubkey: &[u8],
    role: &str,
    added_by: &[u8],
    config_operator_exists: bool,
) -> Result<()> {
    let connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let mut tx = sqlx::Transaction::begin(connection, None).await?;
    crate::store::operator_commands::require_single_signer(&mut tx).await?;
    upsert_in_transaction(&mut tx, pubkey, role, added_by, config_operator_exists, &[]).await?;
    tx.commit().await?;
    Ok(())
}

/// [`upsert`] inside a caller's transaction, such as a completing operator
/// command. `config_keys` are the configured operator keys counted by the
/// signer-mode quorum check (see [`crate::store::operator_commands`]).
pub(crate) async fn upsert_in_transaction(
    tx: &mut Transaction<'_, Postgres>,
    pubkey: &[u8],
    role: &str,
    added_by: &[u8],
    config_operator_exists: bool,
    config_keys: &[Vec<u8>],
) -> Result<()> {
    // Take the roster-wide lock BEFORE the per-target lock on every upsert. A
    // demotion can drop the effective-operator count, so its post-mutation
    // count must be race-free (a per-target lock cannot observe a concurrent
    // removal of a *different* operator); a promotion must not race a
    // service-operator grant of the same key, which takes only this lock.
    // The invariant below is enforced only once the pre-image confirms this
    // actually demoted an operator.
    acquire_roster_lock(tx).await?;
    let demotion_candidate = role == "moderator";

    // Serialize concurrent mutations of the SAME target before the pre-image
    // read. `SELECT ... FOR UPDATE` locks nothing when the row is absent, so
    // two concurrent first-time grants could both read `prev_role = NULL`; the
    // loser of the insert race would then overwrite the winner's row while
    // still auditing `prev_role = NULL`, erasing the first grant from the very
    // history this audit exists to record. A transaction-scoped advisory lock
    // keyed by the pubkey makes the read/upsert/audit atomic against a
    // concurrent mutation of the same target. `remove` needs no such lock: its
    // `DELETE ... RETURNING` takes the row lock and reads the pre-image in one
    // statement, so there is no absent-row read gap to widen.
    acquire_operator_lock(tx, pubkey).await?;

    // A key is an ordinary operator or a service operator, never both.
    let service: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM service_operators WHERE pubkey = $1)")
            .bind(pubkey)
            .fetch_one(&mut **tx)
            .await?;
    if service {
        return Err(DbError::AccessDenied(
            "a service operator cannot also be an ordinary operator".into(),
        ));
    }

    // Pre-image read inside the transaction: the role the upsert overwrites,
    // or NULL when the target has no prior row.
    let prev_role: Option<String> =
        sqlx::query_scalar("SELECT role FROM relay_operators WHERE pubkey = $1 FOR UPDATE")
            .bind(pubkey)
            .fetch_optional(&mut **tx)
            .await?;

    sqlx::query(
        r#"
        INSERT INTO relay_operators (pubkey, role, added_by)
        VALUES ($1, $2, $3)
        ON CONFLICT (pubkey) DO UPDATE SET
            role = EXCLUDED.role,
            added_by = EXCLUDED.added_by
        "#,
    )
    .bind(pubkey)
    .bind(role)
    .bind(added_by)
    .execute(&mut **tx)
    .await?;

    sqlx::query(
        r#"
        INSERT INTO relay_operator_audit
            (actor_pubkey, target_pubkey, op, prev_role, new_role)
        VALUES ($1, $2, 'grant', $3, $4)
        "#,
    )
    .bind(added_by)
    .bind(pubkey)
    .bind(prev_role.as_deref())
    .bind(role)
    .execute(&mut **tx)
    .await?;

    // Enforce the last-operator invariant only when this mutation actually
    // demoted an operator (`prev_role == "operator"`, `new_role == "moderator"`).
    // A fresh moderator grant (prev_role NULL) or a moderator→moderator no-op
    // never removed an operator, so it must not trip the invariant even when the
    // roster is empty. Dropping the tx without committing rolls the demotion and
    // its audit row back.
    let demotion = demotion_candidate && prev_role.as_deref() == Some("operator");
    if demotion && !config_operator_exists && db_operator_count(tx).await? == 0 {
        return Err(DbError::LastOperator);
    }
    if demotion {
        enforce_signer_quorum(tx, config_keys).await?;
    }
    Ok(())
}

/// Remove a relay operator/moderator DB row, recording the revocation in the
/// append-only `relay_operator_audit` trail within the same transaction.
///
/// Returns `true` if a row was deleted (and audited), `false` if the pubkey was
/// not found (idempotent no-op; no audit row is written).
///
/// `config_operator_exists` is the request-time snapshot of whether any
/// config-backed operator is effective. Deleting the sole effective operator —
/// no config operator and no remaining DB `operator` row — is rolled back with
/// [`DbError::LastOperator`]. The roster-wide lock (taken before the delete)
/// serializes this against every other operator-removing mutation so two
/// concurrent deletes of different operators cannot both race to zero. In
/// signer mode 2 this direct write is refused with
/// [`DbError::DualControlRequired`].
pub(crate) async fn remove(
    pool: &PgPool,
    pubkey: &[u8],
    actor: &[u8],
    config_operator_exists: bool,
) -> Result<bool> {
    let connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let mut tx = sqlx::Transaction::begin(connection, None).await?;
    crate::store::operator_commands::require_single_signer(&mut tx).await?;
    let removed =
        remove_in_transaction(&mut tx, pubkey, actor, config_operator_exists, None, &[]).await?;
    tx.commit().await?;
    Ok(removed)
}

/// Reuse the roster invariant and audit write inside offline cleanup's batch.
pub(crate) async fn remove_in_transaction(
    tx: &mut Transaction<'_, Postgres>,
    pubkey: &[u8],
    actor: &[u8],
    config_operator_exists: bool,
    deletion_request_id: Option<uuid::Uuid>,
    config_keys: &[Vec<u8>],
) -> Result<bool> {
    // Serialize against every other operator-removing mutation before the
    // delete so the post-delete count reflects a stable roster.
    acquire_roster_lock(tx).await?;

    // Capture the pre-image role the delete removes; also gates the audit row
    // so a no-op delete of an absent pubkey writes nothing.
    let prev_role: Option<String> =
        sqlx::query_scalar("DELETE FROM relay_operators WHERE pubkey = $1 RETURNING role")
            .bind(pubkey)
            .fetch_optional(&mut **tx)
            .await?;

    let removed = prev_role.is_some();
    if removed {
        sqlx::query(
            r#"
            INSERT INTO relay_operator_audit
                (actor_pubkey, target_pubkey, op, prev_role, new_role, deletion_request_id)
            VALUES ($1, $2, 'revoke', $3, NULL, $4)
            "#,
        )
        .bind(actor)
        .bind(pubkey)
        .bind(prev_role.as_deref())
        .bind(deletion_request_id)
        .execute(&mut **tx)
        .await?;

        // Deleting an operator can empty the roster. Dropping the tx here rolls
        // the delete and its audit row back.
        if !config_operator_exists && db_operator_count(tx).await? == 0 {
            return Err(DbError::LastOperator);
        }
        enforce_signer_quorum(tx, config_keys).await?;
    }

    Ok(removed)
}

/// Fetch one relay operator/moderator row by pubkey.
pub(crate) async fn get(pool: &PgPool, pubkey: &[u8]) -> Result<Option<RelayOperatorRecord>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let row = sqlx::query(
        "SELECT pubkey, role, added_by, created_at FROM relay_operators WHERE pubkey = $1",
    )
    .bind(pubkey)
    .fetch_optional(&mut *connection)
    .await?;

    row.map(
        |r| -> std::result::Result<RelayOperatorRecord, sqlx::Error> {
            Ok(RelayOperatorRecord {
                pubkey: r.try_get("pubkey")?,
                role: r.try_get("role")?,
                added_by: r.try_get("added_by")?,
                created_at: r.try_get("created_at")?,
            })
        },
    )
    .transpose()
    .map_err(crate::error::DbError::from)
}

/// List all relay operator/moderator rows, ordered by creation time.
pub(crate) async fn list(pool: &PgPool) -> Result<Vec<RelayOperatorRecord>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let rows = sqlx::query(
        "SELECT pubkey, role, added_by, created_at FROM relay_operators ORDER BY created_at ASC",
    )
    .fetch_all(&mut *connection)
    .await?;

    rows.into_iter()
        .map(
            |r| -> std::result::Result<RelayOperatorRecord, sqlx::Error> {
                Ok(RelayOperatorRecord {
                    pubkey: r.try_get("pubkey")?,
                    role: r.try_get("role")?,
                    added_by: r.try_get("added_by")?,
                    created_at: r.try_get("created_at")?,
                })
            },
        )
        .collect::<std::result::Result<Vec<_>, sqlx::Error>>()
        .map_err(crate::error::DbError::from)
}

impl crate::ControlPlane {
    /// Take the roster lock on `tx`, a transaction on this handle's writer
    /// (see [`acquire_roster_lock`]).
    pub(crate) async fn lock_roster(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        acquire_roster_lock(tx).await
    }

    /// Whether `pubkey` is on the roster or a service operator. The caller
    /// must already hold the roster lock on `conn`'s transaction, so an
    /// appointment or service grant either committed before this read or
    /// waits for that transaction to finish.
    pub(crate) async fn is_rostered_or_service(
        &self,
        conn: &mut PgConnection,
        pubkey: &[u8],
    ) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM relay_operators WHERE pubkey = $1) \
                 OR EXISTS (SELECT 1 FROM service_operators WHERE pubkey = $1)",
        )
        .bind(pubkey)
        .fetch_one(conn)
        .await?)
    }

    /// Fetch one relay operator/moderator row by pubkey (32-byte binary).
    #[datastore_span(name = "get_relay_operator", system = "postgresql")]
    pub async fn get_relay_operator(&self, pubkey: &[u8]) -> Result<Option<RelayOperatorRecord>> {
        get(&self.pool, pubkey).await
    }

    /// List all relay operator/moderator rows ordered by creation time.
    #[datastore_span(name = "list_relay_operators", system = "postgresql")]
    pub async fn list_relay_operators(&self) -> Result<Vec<RelayOperatorRecord>> {
        list(&self.pool).await
    }

    /// Insert or update a relay operator/moderator row (upsert by pubkey).
    ///
    /// `config_operator_exists` is the caller's request-time snapshot of
    /// whether a config-backed operator is effective; a demotion that would
    /// leave no effective operator is rejected with [`DbError::LastOperator`].
    #[datastore_span(name = "upsert_relay_operator", system = "postgresql")]
    pub async fn upsert_relay_operator(
        &self,
        pubkey: &[u8],
        role: &str,
        added_by: &[u8],
        config_operator_exists: bool,
    ) -> Result<()> {
        upsert(&self.pool, pubkey, role, added_by, config_operator_exists).await
    }

    /// Remove a relay operator/moderator row. Returns `true` if deleted.
    /// Records the revocation in the append-only audit trail; `actor` is the
    /// authenticated operator performing the removal. `config_operator_exists`
    /// is the caller's request-time snapshot of whether a config-backed
    /// operator is effective; deleting the sole effective operator is rejected
    /// with [`DbError::LastOperator`].
    #[datastore_span(name = "remove_relay_operator", system = "postgresql")]
    pub async fn remove_relay_operator(
        &self,
        pubkey: &[u8],
        actor: &[u8],
        config_operator_exists: bool,
    ) -> Result<bool> {
        remove(&self.pool, pubkey, actor, config_operator_exists).await
    }
}

/// Distinct eligible ordinary operator keys after the change in `tx`: every
/// config key and every stored `operator` row, each key once, minus service
/// operators. The caller holds the roster lock.
pub(crate) async fn eligible_operator_count(
    tx: &mut Transaction<'_, Postgres>,
    config_keys: &[Vec<u8>],
) -> Result<i64> {
    let count: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM (
               SELECT pubkey FROM relay_operators WHERE role = 'operator'
               UNION SELECT unnest($1::bytea[])
           ) keys(pubkey)
           WHERE NOT EXISTS (SELECT 1 FROM service_operators s WHERE s.pubkey = keys.pubkey)"#,
    )
    .bind(config_keys)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

/// Enforce the quorum invariant on the roster `tx` is about to commit. The
/// caller holds the roster lock and has applied its change.
pub(crate) async fn check_quorum(
    tx: &mut Transaction<'_, Postgres>,
    config_keys: &[Vec<u8>],
    signers: u8,
) -> Result<()> {
    if eligible_operator_count(tx, config_keys).await? < i64::from(signers) {
        return Err(DbError::OperatorCommand(
            crate::store::operator_commands::CommandRefusal::Quorum,
        ));
    }
    Ok(())
}

/// Roster-touching steps of a completing operator command.
impl crate::store::operator_commands::CommandCompletion {
    /// Change the signer mode inside a completing `signer_mode` command.
    /// Runs only from a quiet state and, when raising, only with enough
    /// eligible operator keys.
    #[datastore_span(name = "command_set_signer_mode", system = "postgresql")]
    pub async fn set_signer_mode(&mut self, signers: u8, config_keys: &[Vec<u8>]) -> Result<()> {
        if !(1..=2).contains(&signers) {
            return Err(DbError::InvalidData(format!("signer mode {signers}")));
        }
        let tx = &mut self.tx;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(crate::store::operator_commands::SIGNER_MODE_LOCK)
            .execute(&mut **tx)
            .await?;
        if !crate::store::operator_commands::is_quiet(tx, self.command.id).await? {
            return Err(DbError::OperatorCommand(
                crate::store::operator_commands::CommandRefusal::NotQuiet,
            ));
        }
        acquire_roster_lock(tx).await?;
        check_quorum(tx, config_keys, signers).await?;
        sqlx::query(
            "INSERT INTO operator_signer_mode (singleton, signers, command_id) VALUES (true, $1, $2) \
             ON CONFLICT (singleton) DO UPDATE SET signers = EXCLUDED.signers, \
             command_id = EXCLUDED.command_id, updated_at = now()",
        )
        .bind(i16::from(signers))
        .bind(self.command.id)
        .execute(&mut **tx)
        .await?;
        self.signers = signers;
        Ok(())
    }

    /// Grant the service role inside a completing command. A key holding an
    /// ordinary roster row or a config operator key cannot also be a service
    /// operator; the grant must not break the quorum it no longer counts in.
    #[datastore_span(name = "command_grant_service_operator", system = "postgresql")]
    pub async fn grant_service_operator(
        &mut self,
        pubkey: &[u8],
        config_keys: &[Vec<u8>],
    ) -> Result<bool> {
        let tx = &mut self.tx;
        acquire_roster_lock(tx).await?;
        let ordinary: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM relay_operators WHERE pubkey = $1)")
                .bind(pubkey)
                .fetch_one(&mut **tx)
                .await?;
        if ordinary || config_keys.iter().any(|k| k == pubkey) {
            return Err(DbError::AccessDenied(
                "a service operator cannot also be an ordinary operator".into(),
            ));
        }
        let granted = sqlx::query(
            "INSERT INTO service_operators (pubkey, command_id) VALUES ($1, $2) \
             ON CONFLICT (pubkey) DO NOTHING",
        )
        .bind(pubkey)
        .bind(self.command.id)
        .execute(&mut **tx)
        .await?
        .rows_affected()
            == 1;
        Ok(granted)
    }

    /// Whether `pubkey` may still sign this command: a config operator key or
    /// a stored `operator` row, and not a service operator. Read under the
    /// roster lock, so no concurrent roster change or service grant lands
    /// between this check and the command's execution.
    #[datastore_span(name = "command_signer_eligible", system = "postgresql")]
    pub async fn signer_eligible(
        &mut self,
        pubkey: &[u8],
        config_keys: &[Vec<u8>],
    ) -> Result<bool> {
        let tx = &mut self.tx;
        acquire_roster_lock(tx).await?;
        let eligible: bool = sqlx::query_scalar(
            r#"SELECT ($2 OR EXISTS (SELECT 1 FROM relay_operators
                                     WHERE pubkey = $1 AND role = 'operator'))
                  AND NOT EXISTS (SELECT 1 FROM service_operators WHERE pubkey = $1)"#,
        )
        .bind(pubkey)
        .bind(config_keys.iter().any(|key| key == pubkey))
        .fetch_one(&mut **tx)
        .await?;
        Ok(eligible)
    }

    /// Revoke the service role inside a completing command.
    #[datastore_span(name = "command_revoke_service_operator", system = "postgresql")]
    pub async fn revoke_service_operator(&mut self, pubkey: &[u8]) -> Result<bool> {
        let tx = &mut self.tx;
        acquire_roster_lock(tx).await?;
        Ok(
            sqlx::query("DELETE FROM service_operators WHERE pubkey = $1")
                .bind(pubkey)
                .execute(&mut **tx)
                .await?
                .rows_affected()
                == 1,
        )
    }

    /// Grant or change a roster role inside this command, with the
    /// signer-mode quorum check counting `config_keys`.
    #[datastore_span(name = "command_upsert_operator", system = "postgresql")]
    pub async fn upsert_operator(
        &mut self,
        pubkey: &[u8],
        role: &str,
        config_operator_exists: bool,
        config_keys: &[Vec<u8>],
    ) -> Result<()> {
        let actor = self.command.proposed_by.clone();
        upsert_in_transaction(
            &mut self.tx,
            pubkey,
            role,
            &actor,
            config_operator_exists,
            config_keys,
        )
        .await
    }

    /// Remove a roster row inside this command; `true` if one was removed.
    #[datastore_span(name = "command_remove_operator", system = "postgresql")]
    pub async fn remove_operator(
        &mut self,
        pubkey: &[u8],
        config_operator_exists: bool,
        config_keys: &[Vec<u8>],
    ) -> Result<bool> {
        let actor = self.command.proposed_by.clone();
        remove_in_transaction(
            &mut self.tx,
            pubkey,
            &actor,
            config_operator_exists,
            None,
            config_keys,
        )
        .await
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use sqlx::PgPool;

    const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1

    async fn setup_pool() -> PgPool {
        let url =
            std::env::var("BUZZ_TEST_DATABASE_URL").unwrap_or_else(|_| TEST_DB_URL.to_string());
        PgPool::connect(&url).await.expect("connect to test DB")
    }

    /// One audit row per mutation, capturing the pre-image role across a
    /// grant → role-change → revoke sequence — the history the in-place
    /// upsert/delete would otherwise destroy.
    #[tokio::test]
    #[ignore = "requires Postgres — roster audit trail across grant/change/revoke"]
    async fn roster_mutations_write_pre_image_audit_rows() {
        let pool = setup_pool().await;
        let actor = vec![7u8; 32];
        let target: Vec<u8> = {
            let id = uuid::Uuid::new_v4();
            id.as_bytes().iter().chain(id.as_bytes()).copied().collect()
        };

        async fn audit_rows(
            pool: &PgPool,
            target: &[u8],
        ) -> Vec<(String, Option<String>, Option<String>)> {
            sqlx::query_as(
                "SELECT op, prev_role, new_role FROM relay_operator_audit \
                 WHERE target_pubkey = $1 ORDER BY seq ASC",
            )
            .bind(target)
            .fetch_all(pool)
            .await
            .expect("read audit rows")
        }

        // Grant moderator: no prior row → prev_role NULL, new_role moderator.
        upsert(&pool, &target, "moderator", &actor, true)
            .await
            .expect("grant");
        // Elevate to operator: prev_role moderator, new_role operator.
        upsert(&pool, &target, "operator", &actor, true)
            .await
            .expect("elevate");
        // Revoke: prev_role operator, new_role NULL.
        assert!(remove(&pool, &target, &actor, true).await.expect("revoke"));
        // Idempotent no-op revoke writes no audit row.
        assert!(!remove(&pool, &target, &actor, true)
            .await
            .expect("no-op revoke"));

        let rows = audit_rows(&pool, &target).await;
        assert_eq!(
            rows,
            vec![
                ("grant".to_string(), None, Some("moderator".to_string())),
                (
                    "grant".to_string(),
                    Some("moderator".to_string()),
                    Some("operator".to_string())
                ),
                ("revoke".to_string(), Some("operator".to_string()), None),
            ],
            "audit trail must record pre-image on every mutation and nothing for the no-op delete"
        );
    }

    /// The per-target advisory lock serializes concurrent roster mutations so
    /// the audit pre-image can never be misread. Two facets, both required:
    ///
    /// - *Causality of the lock:* holding the exact advisory key `upsert` takes
    ///   must block a concurrent first grant. Removing the lock from `upsert`
    ///   makes the spawned call return immediately and fails this assertion.
    /// - *Semantics:* the second committed upsert must record the FIRST
    ///   committed role as its pre-image, never NULL — the false pre-image the
    ///   absent-row race would otherwise produce.
    #[tokio::test]
    #[ignore = "requires Postgres — per-target lock serializes concurrent roster mutations"]
    async fn concurrent_upserts_serialize_and_record_true_pre_image() {
        let pool = setup_pool().await;
        let actor_a = vec![8u8; 32];
        let actor_b = vec![9u8; 32];
        let target: Vec<u8> = {
            let id = uuid::Uuid::new_v4();
            id.as_bytes().iter().chain(id.as_bytes()).copied().collect()
        };

        // Phase 1 — hold the exact advisory key upsert() takes; a concurrent
        // first grant must make no progress until the key is released.
        let mut holder = pool.begin().await.expect("begin lock holder");
        acquire_operator_lock(&mut holder, &target)
            .await
            .expect("hold operator key");

        let (pool2, t2, a2) = (pool.clone(), target.clone(), actor_a.clone());
        let mut grant =
            tokio::spawn(async move { upsert(&pool2, &t2, "moderator", &a2, true).await });
        let blocked = tokio::time::timeout(std::time::Duration::from_millis(750), &mut grant).await;
        assert!(
            blocked.is_err(),
            "first grant must serialize on the per-target operator key"
        );

        // Release the key; the first grant commits with prev_role NULL.
        holder.rollback().await.expect("release operator key");
        tokio::time::timeout(std::time::Duration::from_secs(10), grant)
            .await
            .expect("grant must proceed once the key is released")
            .expect("join grant task")
            .expect("grant");

        // Phase 2 — a second upsert reads the first committed role, not NULL.
        upsert(&pool, &target, "operator", &actor_b, true)
            .await
            .expect("elevate");

        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT op, prev_role, new_role FROM relay_operator_audit \
             WHERE target_pubkey = $1 ORDER BY seq ASC",
        )
        .bind(&target)
        .fetch_all(&pool)
        .await
        .expect("read audit rows");
        assert_eq!(
            rows,
            vec![
                ("grant".to_string(), None, Some("moderator".to_string())),
                (
                    "grant".to_string(),
                    Some("moderator".to_string()),
                    Some("operator".to_string())
                ),
            ],
            "second committed upsert must record the first committed role as its pre-image"
        );
    }

    /// Ordered audit reads must follow `seq` (insertion order under the
    /// serializing lock), never `created_at`. A wall clock is not monotonic:
    /// an NTP step backward between two serialized mutations can hand the later
    /// mutation a smaller `clock_timestamp()`, so ordering by the timestamp
    /// would still invert the privilege chain. `seq` is the sole ordering
    /// authority; the timestamp is informational.
    ///
    /// This inserts same-target rows with DELIBERATELY INVERTED `created_at`
    /// (the grant, inserted first, gets a *future* stamp; the revoke, inserted
    /// second, gets a *past* stamp) to simulate the backward-clock step. The
    /// `ORDER BY seq` read must still return grant→revoke — the true insertion
    /// order. Ordering by `created_at` instead would return the impossible
    /// revoke→grant, so dropping `seq` from the read fails this assertion.
    #[tokio::test]
    #[ignore = "requires Postgres — audit order follows seq, not the non-monotonic wall clock"]
    async fn audit_order_follows_seq_under_backward_clock() {
        let pool = setup_pool().await;
        let actor = vec![5u8; 32];
        let target: Vec<u8> = {
            let id = uuid::Uuid::new_v4();
            id.as_bytes().iter().chain(id.as_bytes()).copied().collect()
        };

        // Grant inserted FIRST (lower seq) but stamped in the FUTURE.
        sqlx::query(
            "INSERT INTO relay_operator_audit \
             (actor_pubkey, target_pubkey, op, prev_role, new_role, created_at) \
             VALUES ($1, $2, 'grant', NULL, 'moderator', now() + interval '1 hour')",
        )
        .bind(&actor)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("insert grant audit row");

        // Revoke inserted SECOND (higher seq) but stamped in the PAST — the
        // inversion a backward clock step would produce.
        sqlx::query(
            "INSERT INTO relay_operator_audit \
             (actor_pubkey, target_pubkey, op, prev_role, new_role, created_at) \
             VALUES ($1, $2, 'revoke', 'moderator', NULL, now() - interval '1 hour')",
        )
        .bind(&actor)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("insert revoke audit row");

        // ORDER BY seq must return grant→revoke (insertion order); ordering by
        // created_at would return the impossible revoke→grant.
        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT op, prev_role, new_role FROM relay_operator_audit \
             WHERE target_pubkey = $1 ORDER BY seq ASC",
        )
        .bind(&target)
        .fetch_all(&pool)
        .await
        .expect("read audit rows");
        assert_eq!(
            rows,
            vec![
                ("grant".to_string(), None, Some("moderator".to_string())),
                ("revoke".to_string(), Some("moderator".to_string()), None),
            ],
            "ordered read must follow seq (insertion order), not the non-monotonic wall clock"
        );
    }

    /// The roster mutation and its audit row share one transaction, so an audit
    /// INSERT failure must roll the roster mutation back. Injected via a BEFORE
    /// INSERT trigger that raises only for a fixed sentinel target pubkey (the
    /// `WHEN` guard keeps every other target — including concurrent audit tests
    /// — unaffected). Moving the audit INSERT outside the transaction would
    /// leave the roster row behind and fail this test.
    #[tokio::test]
    #[ignore = "requires Postgres — audit INSERT failure rolls back the roster mutation"]
    async fn audit_insert_failure_rolls_back_roster_mutation() {
        let pool = setup_pool().await;
        let actor = vec![4u8; 32];
        // Fixed sentinel the trigger's WHEN guard matches (see the trigger DDL).
        let target = vec![0xABu8; 32];

        // Clean any prior roster row for the sentinel so the assertion is about
        // this run's rollback, not a leaked row.
        sqlx::query("DELETE FROM relay_operators WHERE pubkey = $1")
            .bind(&target)
            .execute(&pool)
            .await
            .expect("clear sentinel roster row");

        // Install a trigger that fails the audit INSERT for the sentinel only.
        // Static SQL (no interpolation): fixed names + fixed sentinel bytea.
        sqlx::query(
            "CREATE OR REPLACE FUNCTION reject_operator_audit_sentinel() RETURNS trigger \
             AS $$ BEGIN RAISE EXCEPTION 'injected audit failure'; END; $$ LANGUAGE plpgsql",
        )
        .execute(&pool)
        .await
        .expect("create reject fn");
        sqlx::query(
            "DROP TRIGGER IF EXISTS trg_reject_operator_audit_sentinel ON relay_operator_audit",
        )
        .execute(&pool)
        .await
        .expect("drop stale trigger");
        sqlx::query(
            "CREATE TRIGGER trg_reject_operator_audit_sentinel BEFORE INSERT ON relay_operator_audit \
             FOR EACH ROW WHEN (NEW.target_pubkey = \
             '\\xabababababababababababababababababababababababababababababababab'::bytea) \
             EXECUTE FUNCTION reject_operator_audit_sentinel()",
        )
        .execute(&pool)
        .await
        .expect("create reject trigger");

        // The in-transaction audit INSERT raises, so the upsert must error.
        let result = upsert(&pool, &target, "moderator", &actor, true).await;
        assert!(result.is_err(), "audit failure must surface as an error");

        // Coupling: the roster mutation shares the audit transaction, so it
        // must have rolled back — no roster row for the target.
        let roster = get(&pool, &target).await.expect("get roster");
        assert!(
            roster.is_none(),
            "roster row must roll back when the audit INSERT fails"
        );

        // Remove the trigger/function to keep the shared DB clean.
        sqlx::query(
            "DROP TRIGGER IF EXISTS trg_reject_operator_audit_sentinel ON relay_operator_audit",
        )
        .execute(&pool)
        .await
        .ok();
        sqlx::query("DROP FUNCTION IF EXISTS reject_operator_audit_sentinel()")
            .execute(&pool)
            .await
            .ok();
    }

    /// Fresh unique 32-byte pubkey for a last-operator test, so parallel or
    /// repeated runs never collide on the same target row.
    fn unique_pubkey() -> Vec<u8> {
        let id = uuid::Uuid::new_v4();
        id.as_bytes().iter().chain(id.as_bytes()).copied().collect()
    }

    /// Empty the roster so `db_operator_count` reflects only rows this test
    /// creates — the last-operator invariant counts every `role='operator'`
    /// row in the table. Safe for `#[ignore]` PG tests run individually.
    async fn clear_roster(pool: &PgPool) {
        sqlx::query("DELETE FROM relay_operators")
            .execute(pool)
            .await
            .expect("clear roster");
    }

    async fn audit_count(pool: &PgPool, target: &[u8]) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM relay_operator_audit WHERE target_pubkey = $1")
            .bind(target)
            .fetch_one(pool)
            .await
            .expect("count audit rows")
    }

    /// Demoting the sole DB operator with no config-backed operator must roll
    /// back with `LastOperator`: the row stays `operator` and no demotion audit
    /// row is written. Without the in-transaction invariant the demotion would
    /// commit and empty the effective roster.
    #[tokio::test]
    #[ignore = "requires Postgres — last-operator invariant on self-demotion"]
    async fn demoting_sole_db_operator_without_config_is_rejected() {
        let pool = setup_pool().await;
        clear_roster(&pool).await;
        let target = unique_pubkey();

        upsert(&pool, &target, "operator", &target, false)
            .await
            .expect("grant sole operator");

        let result = upsert(&pool, &target, "moderator", &target, false).await;
        assert!(
            matches!(result, Err(DbError::LastOperator)),
            "demoting the sole operator with no config fallback must be rejected, got {result:?}"
        );

        let row = get(&pool, &target)
            .await
            .expect("get")
            .expect("row present");
        assert_eq!(row.role, "operator", "demotion must have rolled back");
        assert_eq!(
            audit_count(&pool, &target).await,
            1,
            "only the grant audit row survives; the rejected demotion writes none"
        );
    }

    /// Deleting the sole DB operator with no config-backed operator must roll
    /// back with `LastOperator`: the row stays and no revoke audit row is
    /// written.
    #[tokio::test]
    #[ignore = "requires Postgres — last-operator invariant on self-delete"]
    async fn deleting_sole_db_operator_without_config_is_rejected() {
        let pool = setup_pool().await;
        clear_roster(&pool).await;
        let target = unique_pubkey();

        upsert(&pool, &target, "operator", &target, false)
            .await
            .expect("grant sole operator");

        let result = remove(&pool, &target, &target, false).await;
        assert!(
            matches!(result, Err(DbError::LastOperator)),
            "deleting the sole operator with no config fallback must be rejected, got {result:?}"
        );

        assert!(
            get(&pool, &target).await.expect("get").is_some(),
            "delete must have rolled back — row still present"
        );
        assert_eq!(
            audit_count(&pool, &target).await,
            1,
            "only the grant audit row survives; the rejected delete writes none"
        );
    }

    /// A config-backed operator (or active owner fallback) is signalled by
    /// `config_operator_exists = true`; with it set, deleting the last DB
    /// operator is allowed because config still guarantees an effective
    /// operator — the invariant only guards the empty-config case.
    #[tokio::test]
    #[ignore = "requires Postgres — config fallback allows emptying the DB roster"]
    async fn config_present_allows_deleting_last_db_operator() {
        let pool = setup_pool().await;
        clear_roster(&pool).await;
        let target = unique_pubkey();

        upsert(&pool, &target, "operator", &target, true)
            .await
            .expect("grant operator");

        let removed = remove(&pool, &target, &target, true)
            .await
            .expect("delete allowed when config operator exists");
        assert!(removed, "row was deleted");
        assert!(
            get(&pool, &target).await.expect("get").is_none(),
            "row must be gone"
        );
    }

    /// The roster-wide advisory lock serializes operator-removing mutations
    /// ACROSS targets — the property the per-target lock cannot provide. Two
    /// facets, both required:
    ///
    /// - *Causality:* while a holder transaction owns the roster lock, a
    ///   concurrent `remove` of a DIFFERENT operator must make no progress
    ///   (it blocks acquiring the same roster lock). Dropping the roster lock
    ///   from `remove` makes the spawned call return immediately and fails the
    ///   block assertion — the per-target lock keys on the pubkey and never
    ///   contends across targets.
    /// - *Semantics:* once serialized, the second delete sees the first's
    ///   committed removal, so the two operators cannot both race to zero — the
    ///   loser is rejected with `LastOperator`, leaving one operator standing.
    #[tokio::test]
    #[ignore = "requires Postgres — roster lock serializes concurrent cross-target deletes"]
    async fn concurrent_deletes_racing_to_zero_leave_one_operator() {
        let pool = setup_pool().await;
        clear_roster(&pool).await;
        let a = unique_pubkey();
        let b = unique_pubkey();

        upsert(&pool, &a, "operator", &a, false)
            .await
            .expect("grant operator a");
        upsert(&pool, &b, "operator", &b, false)
            .await
            .expect("grant operator b");

        // Phase 1 — hold the roster lock; a concurrent delete of a DIFFERENT
        // target must serialize on it and make no progress until released.
        let mut holder = pool.begin().await.expect("begin lock holder");
        acquire_roster_lock(&mut holder)
            .await
            .expect("hold roster lock");

        let (p2, t2) = (pool.clone(), a.clone());
        let mut del_a = tokio::spawn(async move { remove(&p2, &t2, &t2, false).await });
        let blocked = tokio::time::timeout(std::time::Duration::from_millis(750), &mut del_a).await;
        assert!(
            blocked.is_err(),
            "a delete of a different target must serialize on the roster-wide lock"
        );

        // Release the roster lock; the first delete now commits (b still an
        // operator, so the roster is not emptied).
        holder.rollback().await.expect("release roster lock");
        let removed_a = tokio::time::timeout(std::time::Duration::from_secs(10), del_a)
            .await
            .expect("delete a must proceed once the lock is released")
            .expect("join delete a")
            .expect("delete a");
        assert!(removed_a, "first delete removes operator a");

        // Phase 2 — b is now the sole operator; deleting it races the roster to
        // zero and must be rejected, leaving one operator standing.
        let result_b = remove(&pool, &b, &b, false).await;
        assert!(
            matches!(result_b, Err(DbError::LastOperator)),
            "deleting the last remaining operator must be rejected, got {result_b:?}"
        );

        let remaining = db_operator_count(&mut pool.begin().await.expect("begin"))
            .await
            .expect("count operators");
        assert_eq!(remaining, 1, "operator b must remain standing");
    }
}
