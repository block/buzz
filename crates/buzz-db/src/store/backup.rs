//! Deployment-wide backup lock and the reads `buzz-admin backup` needs.
//!
//! A backup holds [`BACKUP_LOCK_KEY`] exclusively from its first copy to its
//! last; the commands that delete stored objects hold it shared while they
//! run. Either side refuses rather than waits, so a backup never copies a
//! database that names objects a concurrent purge is removing.

use sqlx::postgres::PgConnection;

use crate::error::Result;
use crate::{observability, Db};

/// Deployment-wide advisory-lock key shared by backups and object deletion.
///
/// The bytes are permanent (`"buzzbkup"`): an older `buzz-admin` holding the
/// key must keep excluding a newer one.
pub const BACKUP_LOCK_KEY: i64 = 0x6275_7a7a_626b_7570;

/// How a session holds [`BACKUP_LOCK_KEY`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupLockMode {
    /// A backup or restore: no deletion may run.
    Exclusive,
    /// A command that deletes stored objects: any number may run, no backup.
    Shared,
}

/// One git repository as Postgres records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepositoryRecord {
    /// The repository's community.
    pub community_id: uuid::Uuid,
    /// The owner's hex public key, as the pointer key spells it.
    pub owner_pubkey: String,
    /// The repository id.
    pub repo_id: String,
    /// The committed manifest digest, absent until a repository's first land.
    pub manifest: Option<String>,
}

/// The detached session holding [`BACKUP_LOCK_KEY`]. Dropping it closes the
/// session, which releases the lock.
pub struct BackupLock {
    connection: PgConnection,
}

impl Db {
    /// Take [`BACKUP_LOCK_KEY`] in `mode` without waiting; `None` when the
    /// other mode holds it.
    pub async fn try_lock_backup(&self, mode: BackupLockMode) -> Result<Option<BackupLock>> {
        let mut connection = observability::acquire_writer_with_legacy_metrics(
            &self.pool,
            observability::WriterOperation::Maintenance,
        )
        .await?;
        let sql = match mode {
            BackupLockMode::Exclusive => "SELECT pg_try_advisory_lock($1)",
            BackupLockMode::Shared => "SELECT pg_try_advisory_lock_shared($1)",
        };
        // scope-lint: manual: deployment-wide advisory lock touches no table
        let acquired = sqlx::query_scalar::<_, bool>(sql)
            .bind(BACKUP_LOCK_KEY)
            .fetch_one(&mut *connection)
            .await?;
        Ok(acquired.then(|| BackupLock {
            connection: connection.detach(),
        }))
    }
}

impl BackupLock {
    /// Client sessions connected to this database other than this one,
    /// including those whose `backend_type` this role can't see but which
    /// have a user.
    pub async fn other_sessions(&mut self) -> Result<i64> {
        // scope-lint: fleet: a backup checks every session on the database
        Ok(sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND pid <> pg_backend_pid() \
               AND (backend_type = 'client backend' \
                    OR (backend_type IS NULL AND usename IS NOT NULL))",
        )
        .fetch_one(&mut self.connection)
        .await?)
    }

    /// The server's `server_version_num`, e.g. `170004`.
    pub async fn server_version_num(&mut self) -> Result<i32> {
        // scope-lint: manual: reads a server setting, touches no table
        let version: String = sqlx::query_scalar("SHOW server_version_num")
            .fetch_one(&mut self.connection)
            .await?;
        version
            .parse()
            .map_err(|_| crate::DbError::InvalidData(format!("server_version_num {version:?}")))
    }

    /// The newest successfully applied migration, `None` before any.
    pub async fn schema_version(&mut self) -> Result<Option<i64>> {
        // scope-lint: fleet: the migration ledger is deployment-wide
        let table: Option<String> =
            sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations')::text")
                .fetch_one(&mut self.connection)
                .await?;
        if table.is_none() {
            return Ok(None);
        }
        // scope-lint: fleet: the migration ledger is deployment-wide
        Ok(
            sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
                .fetch_one(&mut self.connection)
                .await?,
        )
    }

    /// Whether the database holds no relations outside the system schemas.
    pub async fn database_is_empty(&mut self) -> Result<bool> {
        // scope-lint: fleet: a restore target must be empty everywhere
        Ok(sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') \
               AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%')",
        )
        .fetch_one(&mut self.connection)
        .await?)
    }

    /// Deletions stopped between removing stored objects and the Postgres
    /// rows that name them. A backup taken then names files it can't copy.
    pub async fn unfinished_purges(&mut self) -> Result<Vec<String>> {
        // scope-lint: fleet: a backup checks every community's deletions
        let mut found: Vec<String> = sqlx::query_scalar(
            "SELECT 'community deletion ' || id::text || ' at stage ' || stage \
             FROM community_deletion_requests \
             WHERE stage IN ('drained', 'bindings_removed') ORDER BY id",
        )
        .fetch_all(&mut self.connection)
        .await?;
        // scope-lint: fleet: a backup checks every user deletion
        found.extend(
            sqlx::query_scalar::<_, String>(
                "SELECT 'user deletion ' || h.request_id::text || ' at stage purge_media (' \
                     || h.status || ')' \
                 FROM entity_deletion_stage_history h \
                 JOIN entity_deletion_requests r ON r.id = h.request_id \
                 WHERE h.is_current AND h.stage = 'purge_media' \
                   AND h.status IN ('running', 'failed') \
                   AND r.target NOT LIKE 'read-only:%' \
                 ORDER BY h.request_id",
            )
            .fetch_all(&mut self.connection)
            .await?,
        );
        Ok(found)
    }

    /// Every git repository Postgres records, in key order.
    pub async fn git_repositories(&mut self) -> Result<Vec<GitRepositoryRecord>> {
        // scope-lint: fleet: a backup lists every community's repositories
        let rows: Vec<(uuid::Uuid, String, String, Option<String>)> = sqlx::query_as(
            "SELECT community_id, owner_pubkey, repo_id, manifest FROM git_repo_names \
             ORDER BY community_id, owner_pubkey, repo_id",
        )
        .fetch_all(&mut self.connection)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(community_id, owner_pubkey, repo_id, manifest)| GitRepositoryRecord {
                    community_id,
                    owner_pubkey,
                    repo_id,
                    manifest,
                },
            )
            .collect())
    }
}

/// What a verify request for a backup came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// The request queued a verify run.
    Started,
    /// No backup has that id.
    NotFound,
    /// A verify of that backup is already running.
    Running,
    /// The request id was first used for another backup or operator.
    Reused,
}

impl VerifyOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::NotFound => "backup_not_found",
            Self::Running => "backup_verify_running",
            Self::Reused => "request_id_reused",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "started" => Self::Started,
            "backup_not_found" => Self::NotFound,
            _ => Self::Running,
        }
    }
}

/// The answer to one verify request: its outcome, and whether it repeats the
/// answer an earlier use of the same request id got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyAnswer {
    /// The outcome, original when replayed.
    pub outcome: VerifyOutcome,
    /// True when the request id was already settled.
    pub replayed: bool,
}

/// The latest verify of one backup.
#[derive(Debug, Clone, PartialEq)]
pub struct BackupVerification {
    /// The backup id.
    pub backup_id: String,
    /// `running`, `passed` or `failed`.
    pub state: String,
    /// The request that started the run.
    pub request_id: uuid::Uuid,
    /// When the run was requested.
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// When the run finished.
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Sanitized `{kind, detail}` findings, at most the format's cap.
    pub findings: serde_json::Value,
    /// True when findings were cut at the cap.
    pub truncated: bool,
    /// Why the run itself failed, apart from findings.
    pub error: Option<String>,
}

/// A verify run a worker holds until `generation` moves on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyClaim {
    /// The backup to verify.
    pub backup_id: String,
    /// The claim's generation; completion must match it.
    pub generation: i64,
}

impl Db {
    /// Settle verify request `request_id` from `actor` for `backup_id`, in one
    /// transaction: replay an earlier answer for the same id, refuse an id
    /// used for another backup or operator, refuse a missing backup or a
    /// running verify, otherwise queue a run. Every first answer is recorded.
    pub async fn request_backup_verify(
        &self,
        request_id: uuid::Uuid,
        actor: &[u8],
        backup_id: &str,
        exists: bool,
    ) -> Result<VerifyAnswer> {
        let mut tx = self.pool.begin().await?;
        // scope-lint: manual: deployment-wide advisory lock touches no table
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("buzz.backup.verify:{request_id}"))
            .execute(&mut *tx)
            .await?;
        // scope-lint: manual: operator-global backup_verify_requests table
        let owner: Option<(String, Vec<u8>, String)> = sqlx::query_as(
            "SELECT backup_id, actor_pubkey, outcome FROM backup_verify_requests \
             WHERE request_id = $1",
        )
        .bind(request_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((owner_backup, owner_actor, outcome)) = owner {
            let outcome = if owner_backup == backup_id && owner_actor == actor {
                VerifyOutcome::parse(&outcome)
            } else {
                VerifyOutcome::Reused
            };
            return Ok(VerifyAnswer {
                outcome,
                replayed: outcome != VerifyOutcome::Reused,
            });
        }
        let outcome = if !exists {
            VerifyOutcome::NotFound
        } else {
            // scope-lint: manual: operator-global backup_verifications table
            let started = sqlx::query(
                "INSERT INTO backup_verifications (backup_id, state, request_id, started_at) \
                 VALUES ($1, 'running', $2, now()) \
                 ON CONFLICT (backup_id) DO UPDATE SET state = 'running', \
                   request_id = EXCLUDED.request_id, claim_until = NULL, \
                   started_at = now(), finished_at = NULL, findings = '[]'::jsonb, \
                   truncated = false, error = NULL \
                 WHERE backup_verifications.state <> 'running'",
            )
            .bind(backup_id)
            .bind(request_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if started == 1 {
                VerifyOutcome::Started
            } else {
                VerifyOutcome::Running
            }
        };
        // scope-lint: manual: operator-global backup_verify_requests table
        sqlx::query(
            "INSERT INTO backup_verify_requests (request_id, backup_id, actor_pubkey, outcome) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(request_id)
        .bind(backup_id)
        .bind(actor)
        .bind(outcome.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(VerifyAnswer {
            outcome,
            replayed: false,
        })
    }

    /// The latest verify of each of `backup_ids` that has one.
    pub async fn backup_verifications(
        &self,
        backup_ids: &[String],
    ) -> Result<Vec<BackupVerification>> {
        // scope-lint: manual: operator-global backup_verifications table
        let rows = sqlx::query_as::<_, (String, String, uuid::Uuid, chrono::DateTime<chrono::Utc>, Option<chrono::DateTime<chrono::Utc>>, serde_json::Value, bool, Option<String>)>(
            "SELECT backup_id, state, request_id, started_at, finished_at, findings, truncated, error \
             FROM backup_verifications WHERE backup_id = ANY($1)",
        )
        .bind(backup_ids)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    backup_id,
                    state,
                    request_id,
                    started_at,
                    finished_at,
                    findings,
                    truncated,
                    error,
                )| {
                    BackupVerification {
                        backup_id,
                        state,
                        request_id,
                        started_at,
                        finished_at,
                        findings,
                        truncated,
                        error,
                    }
                },
            )
            .collect())
    }

    /// Claim one queued or abandoned verify run for `lease`, bumping its
    /// generation so an earlier holder can no longer complete it.
    pub async fn claim_backup_verify(
        &self,
        lease: std::time::Duration,
    ) -> Result<Option<VerifyClaim>> {
        // scope-lint: manual: operator-global backup_verifications table
        let claim: Option<(String, i64)> = sqlx::query_as(
            "UPDATE backup_verifications SET generation = generation + 1, \
               claim_until = now() + make_interval(secs => $1) \
             WHERE backup_id = (SELECT backup_id FROM backup_verifications \
               WHERE state = 'running' AND (claim_until IS NULL OR claim_until < now()) \
               ORDER BY started_at LIMIT 1 FOR UPDATE SKIP LOCKED) \
             RETURNING backup_id, generation",
        )
        .bind(lease.as_secs_f64())
        .fetch_optional(&self.pool)
        .await?;
        Ok(claim.map(|(backup_id, generation)| VerifyClaim {
            backup_id,
            generation,
        }))
    }

    /// Extend `claim` by `lease`; false once another worker took it over.
    pub async fn renew_backup_verify(
        &self,
        claim: &VerifyClaim,
        lease: std::time::Duration,
    ) -> Result<bool> {
        // scope-lint: manual: operator-global backup_verifications table
        let renewed = sqlx::query(
            "UPDATE backup_verifications SET claim_until = now() + make_interval(secs => $3) \
             WHERE backup_id = $1 AND generation = $2 AND state = 'running'",
        )
        .bind(&claim.backup_id)
        .bind(claim.generation)
        .bind(lease.as_secs_f64())
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(renewed == 1)
    }

    /// Record the result of `claim`; false once another worker took it over.
    pub async fn finish_backup_verify(
        &self,
        claim: &VerifyClaim,
        passed: bool,
        findings: serde_json::Value,
        truncated: bool,
        error: Option<&str>,
    ) -> Result<bool> {
        // scope-lint: manual: operator-global backup_verifications table
        let finished = sqlx::query(
            "UPDATE backup_verifications SET state = $3, finished_at = now(), claim_until = NULL, \
               findings = $4, truncated = $5, error = $6 \
             WHERE backup_id = $1 AND generation = $2 AND state = 'running'",
        )
        .bind(&claim.backup_id)
        .bind(claim.generation)
        .bind(if passed { "passed" } else { "failed" })
        .bind(findings)
        .bind(truncated)
        .bind(error)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(finished == 1)
    }
}
