//! Postgres-backed store: migrations, runtime-role grants, readiness, and
//! retention for the gateway's own tables.
mod outbox;
#[cfg(test)]
mod postgres_tests;

use crate::store::{
    transition, AppliedOperation, ApplyOutcome, ClaimedDelivery, DeliveryMode, DeliveryPage,
    DeliveryState, DeliverySummary, InsertOutcome, Integration, IntegrationConfig,
    IntegrationExpressions, IntegrationSecret, IntegrationView, MessageCounts, Mutation,
    NewDelivery, Operation, OwnedIntegration, Provider, Store, StoreError, VerifiedOwner,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use sqlx::{postgres::PgRow, AssertSqlSafe, PgPool, Postgres, Row, Transaction};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use uuid::Uuid;

static GATEWAY_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

const GATEWAY_TABLES: [&str; 10] = [
    "webhook_gateway_integrations",
    "webhook_gateway_integration_secrets",
    "webhook_gateway_applied_operations",
    "webhook_gateway_deliveries",
    "webhook_gateway_delivery_quotas",
    "webhook_gateway_messages",
    "webhook_gateway_message_groups",
    "webhook_gateway_user_proofs",
    "webhook_gateway_agent_bindings",
    "webhook_gateway_channel_name_bindings",
];

pub struct PostgresStore {
    pool: PgPool,
    admission_locks: Mutex<HashMap<Uuid, Weak<tokio::sync::Mutex<()>>>>,
}

impl PostgresStore {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            admission_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Run the bootstrap guard and all pending migrations, then grant the
    /// runtime role data access only. The runtime role never owns DDL.
    pub async fn apply_migrations_and_grants(
        pool: &PgPool,
        runtime_role: &str,
    ) -> Result<(), StoreError> {
        sqlx::raw_sql(include_str!("postgres/bootstrap_guard.sql"))
            .execute(pool)
            .await?;
        GATEWAY_MIGRATOR.run(pool).await?;
        if !is_postgres_identifier(runtime_role) {
            return Err(StoreError::Invalid(
                "runtime database role must be a PostgreSQL identifier",
            ));
        }
        let database: String = sqlx::query_scalar("SELECT current_database()")
            .fetch_one(pool)
            .await?;
        let quote_ident = |value: &str| format!("\"{}\"", value.replace('"', "\"\""));
        let role = quote_ident(runtime_role);
        let database = quote_ident(&database);
        let grants = format!(
            "REVOKE CREATE ON DATABASE {database} FROM {role};
             REVOKE CREATE ON SCHEMA public FROM PUBLIC;
             REVOKE CREATE ON SCHEMA public FROM {role};
             GRANT CONNECT ON DATABASE {database} TO {role};
             GRANT USAGE ON SCHEMA public TO {role};
             GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE {tables} TO {role};",
            tables = GATEWAY_TABLES.join(", "),
        );
        sqlx::raw_sql(AssertSqlSafe(grants)).execute(pool).await?;
        Ok(())
    }

    /// Apply pending migrations without the bootstrap guard or grants, for
    /// tests against a scratch database. Kept here so the gateway runs its
    /// migrator from one file only.
    #[cfg(test)]
    pub(crate) async fn migrate_scratch(pool: &PgPool) -> Result<(), StoreError> {
        GATEWAY_MIGRATOR.run(pool).await?;
        Ok(())
    }

    /// Delete terminal deliveries and messages, applied operations, and retired
    /// secrets older than the retention window.
    /// Queued deliveries and messages are never reaped here.
    pub async fn reap_expired(
        &self,
        now: DateTime<Utc>,
        retention_days: i64,
    ) -> Result<u64, StoreError> {
        let cutoff = now - Duration::days(retention_days);
        let proofs = sqlx::query("DELETE FROM webhook_gateway_user_proofs WHERE seen_at < $1")
            .bind(now - Duration::minutes(5))
            .execute(&self.pool)
            .await?
            .rows_affected();
        let deliveries = sqlx::query(
            "DELETE FROM webhook_gateway_deliveries
             WHERE state <> 'queued' AND completed_at < $1",
        )
        .bind(cutoff)
        .execute(&self.pool)
        .await?
        .rows_affected();
        let messages = sqlx::query(
            "DELETE FROM webhook_gateway_messages
             WHERE state <> 'queued' AND completed_at < $1",
        )
        .bind(cutoff)
        .execute(&self.pool)
        .await?
        .rows_affected();
        let operations =
            sqlx::query("DELETE FROM webhook_gateway_applied_operations WHERE applied_at < $1")
                .bind(cutoff)
                .execute(&self.pool)
                .await?
                .rows_affected();
        let secrets = sqlx::query(
            "DELETE FROM webhook_gateway_integration_secrets
             WHERE expires_at < $1",
        )
        .bind(cutoff)
        .execute(&self.pool)
        .await?
        .rows_affected();
        let groups = sqlx::query(
            "DELETE FROM webhook_gateway_message_groups g
             WHERE updated_at < $1
               AND NOT EXISTS (
                 SELECT 1 FROM webhook_gateway_messages m
                 WHERE m.group_id = g.id AND m.state = 'queued')
               AND NOT EXISTS (
                 SELECT 1 FROM webhook_gateway_messages t
                 WHERE t.thread_group_id = g.id AND t.state = 'queued')",
        )
        .bind(cutoff)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(proofs + deliveries + messages + operations + secrets + groups)
    }
}

fn integration_from_row(row: PgRow) -> Result<Integration, StoreError> {
    integration_from_row_ref(&row)
}

fn public_key_column(row: &PgRow, column: &str) -> Result<Option<nostr::PublicKey>, StoreError> {
    row.try_get::<Option<String>, _>(column)?
        .map(|key| {
            nostr::PublicKey::from_hex(&key)
                .map_err(|_| StoreError::Invalid("invalid source-agent public key"))
        })
        .transpose()
}

fn config_from_row(row: &PgRow) -> Result<IntegrationConfig, StoreError> {
    let delivery_mode: String = row.try_get("delivery_mode")?;
    Ok(IntegrationConfig {
        delivery_mode: DeliveryMode::parse(&delivery_mode).ok_or(StoreError::Invalid(
            "unknown delivery mode stored for integration",
        ))?,
        expressions: IntegrationExpressions {
            channel_expr: row.try_get("channel_expr")?,
            message_expr: row.try_get("message_expr")?,
            message_data_expr: row.try_get("message_data_expr")?,
            group_key_expr: row.try_get("group_key_expr")?,
            mentions_expr: row.try_get("mentions_expr")?,
            thread_key_expr: row.try_get("thread_key_expr")?,
        },
        group_key_action: row.try_get("group_key_action")?,
    })
}

fn integration_from_row_ref(row: &PgRow) -> Result<Integration, StoreError> {
    let provider: String = row.try_get("provider")?;
    Ok(Integration {
        id: row.try_get("id")?,
        community_host: row.try_get("community_host")?,
        provider: Provider::parse(&provider).ok_or(StoreError::Invalid(
            "unknown provider stored for integration",
        ))?,
        config: config_from_row(row)?,
        revision: row.try_get("revision")?,
        disabled_at: row.try_get("disabled_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn secret_from_row(row: PgRow) -> Result<IntegrationSecret, StoreError> {
    Ok(IntegrationSecret {
        id: row.try_get("id")?,
        integration_id: row.try_get("integration_id")?,
        ciphertext: row.try_get("secret_ciphertext")?,
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
    })
}

fn operation_from_row(row: PgRow) -> Result<AppliedOperation, StoreError> {
    Ok(AppliedOperation {
        operation_id: row.try_get("operation_id")?,
        integration_id: row.try_get("integration_id")?,
        fingerprint: row.try_get("request_fingerprint")?,
        response: row.try_get("response")?,
        applied_at: row.try_get("applied_at")?,
    })
}

const VERIFYING_SECRETS_SQL: &str =
    "SELECT id, integration_id, secret_ciphertext, created_at, expires_at
     FROM webhook_gateway_integration_secrets
     WHERE integration_id = $1
       AND (expires_at IS NULL OR expires_at > $2)
     ORDER BY expires_at IS NOT NULL, created_at DESC, id DESC";

async fn load_verifying_secrets(
    tx: &mut Transaction<'_, Postgres>,
    integration_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<IntegrationSecret>, StoreError> {
    sqlx::query(VERIFYING_SECRETS_SQL)
        .bind(integration_id)
        .bind(now)
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .map(secret_from_row)
        .collect()
}

async fn lock_integration(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<(), StoreError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[async_trait]
impl Store for PostgresStore {
    async fn consume_proof(
        &self,
        id: nostr::EventId,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query("INSERT INTO webhook_gateway_user_proofs (event_id, seen_at) VALUES ($1,$2) ON CONFLICT DO NOTHING")
            .bind(id.to_hex()).bind(now).execute(&self.pool).await?;
        Ok(result.rows_affected() == 1)
    }

    /// Readiness: every gateway table is reachable with the runtime role.
    async fn ready(&self) -> Result<(), StoreError> {
        for table in GATEWAY_TABLES {
            sqlx::raw_sql(AssertSqlSafe(format!("SELECT 1 FROM {table} LIMIT 0")))
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    async fn integration(&self, id: Uuid) -> Result<Option<Integration>, StoreError> {
        sqlx::query(
            "SELECT id, community_host, provider, delivery_mode, channel_expr, message_expr,
                    message_data_expr, group_key_expr, mentions_expr, thread_key_expr, group_key_action, revision, disabled_at, updated_at
             FROM webhook_gateway_integrations WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .map(integration_from_row)
        .transpose()
    }

    async fn individual_binding(
        &self,
        id: Uuid,
        community: &str,
    ) -> Result<Option<VerifiedOwner>, StoreError> {
        let row = sqlx::query(
            "SELECT b.agent_pubkey, b.owner_pubkey FROM webhook_gateway_agent_bindings b
             JOIN webhook_gateway_integrations i ON i.id = b.integration_id
             WHERE i.id = $1 AND i.community_host = $2",
        )
        .bind(id)
        .bind(community)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let agent = public_key_column(&row, "agent_pubkey")?;
        let owner = public_key_column(&row, "owner_pubkey")?;
        Ok(agent
            .zip(owner)
            .map(|(agent, owner)| VerifiedOwner { agent, owner }))
    }

    async fn owned_integrations(
        &self,
        community: &str,
        owner: nostr::PublicKey,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<OwnedIntegration>, StoreError> {
        sqlx::query(
            "SELECT i.id, i.provider, i.revision, i.delivery_mode, i.channel_expr, i.message_expr,
                    i.message_data_expr, i.group_key_expr, i.mentions_expr, i.thread_key_expr, i.group_key_action, b.agent_pubkey
             FROM webhook_gateway_integrations i
             JOIN webhook_gateway_agent_bindings b ON b.integration_id = i.id
             WHERE i.community_host = $1 AND b.owner_pubkey = $2
               AND ($3::uuid IS NULL OR i.id > $3)
             ORDER BY i.id LIMIT $4",
        )
        .bind(community)
        .bind(owner.to_hex())
        .bind(after)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|row| {
            let provider: String = row.try_get("provider")?;
            Ok(OwnedIntegration {
                id: row.try_get("id")?,
                source_agent: public_key_column(&row, "agent_pubkey")?
                    .ok_or(StoreError::Invalid("missing integration source agent"))?,
                provider: Provider::parse(&provider)
                    .ok_or(StoreError::Invalid("unknown provider stored"))?,
                revision: row.try_get("revision")?,
                config: config_from_row(&row)?,
            })
        })
        .collect()
    }

    async fn delete_owned_integration(
        &self,
        id: Uuid,
        community: &str,
        owner: nostr::PublicKey,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_integration(&mut tx, id).await?;
        let owner = owner.to_hex();
        let removed = sqlx::query(
            "DELETE FROM webhook_gateway_integrations i USING webhook_gateway_agent_bindings b
             WHERE i.id = $1 AND i.community_host = $2 AND b.integration_id = i.id
               AND b.owner_pubkey = $3",
        )
        .bind(id)
        .bind(community)
        .bind(&owner)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if removed == 0 {
            return Ok(false);
        }
        sqlx::query("DELETE FROM webhook_gateway_integration_secrets WHERE integration_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM webhook_gateway_channel_name_bindings WHERE integration_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM webhook_gateway_delivery_quotas WHERE integration_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM webhook_gateway_agent_bindings WHERE integration_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE webhook_gateway_deliveries SET state = 'failed', next_attempt_at = NULL, completed_at = $2, last_error = 'integration deleted' WHERE integration_id = $1 AND state = 'queued'")
            .bind(id).bind(now).execute(&mut *tx).await?;
        sqlx::query("UPDATE webhook_gateway_messages SET state = 'failed', next_attempt_at = NULL, completed_at = $2, last_error = 'integration deleted' WHERE integration_id = $1 AND state = 'queued'")
            .bind(id).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn integration_with_secrets(
        &self,
        id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<(Integration, Vec<IntegrationSecret>)>, StoreError> {
        let rows = sqlx::query(
            "SELECT i.id, i.community_host, i.provider, i.delivery_mode, i.channel_expr,
                    i.message_expr, i.message_data_expr, i.group_key_expr, i.mentions_expr, i.thread_key_expr, i.group_key_action, i.revision,
                    i.disabled_at, i.updated_at,
                    s.id AS secret_id, s.secret_ciphertext,
                    s.created_at AS secret_created_at, s.expires_at
             FROM webhook_gateway_integrations i
             LEFT JOIN webhook_gateway_integration_secrets s
               ON s.integration_id = i.id
              AND (s.expires_at IS NULL OR s.expires_at > $2)
             WHERE i.id = $1
             ORDER BY s.created_at DESC, s.id DESC",
        )
        .bind(id)
        .bind(now)
        .fetch_all(&self.pool)
        .await?;
        let Some(first) = rows.first() else {
            return Ok(None);
        };
        let integration = integration_from_row_ref(first)?;
        let mut secrets = Vec::with_capacity(rows.len());
        for row in &rows {
            let secret_id: Option<Uuid> = row.try_get("secret_id")?;
            if let Some(secret_id) = secret_id {
                secrets.push(IntegrationSecret {
                    id: secret_id,
                    integration_id: id,
                    ciphertext: row.try_get("secret_ciphertext")?,
                    created_at: row.try_get("secret_created_at")?,
                    expires_at: row.try_get("expires_at")?,
                });
            }
        }
        Ok(Some((integration, secrets)))
    }

    async fn verifying_secrets(
        &self,
        integration_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Vec<IntegrationSecret>, StoreError> {
        sqlx::query(VERIFYING_SECRETS_SQL)
            .bind(integration_id)
            .bind(now)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(secret_from_row)
            .collect()
    }

    async fn applied_operation(
        &self,
        operation_id: Uuid,
    ) -> Result<Option<AppliedOperation>, StoreError> {
        sqlx::query("SELECT operation_id, integration_id, request_fingerprint, response, applied_at FROM webhook_gateway_applied_operations
             WHERE operation_id = $1 AND EXISTS (
                 SELECT 1 FROM webhook_gateway_integrations WHERE id = webhook_gateway_applied_operations.integration_id
             )")
        .bind(operation_id)
        .fetch_optional(&self.pool)
        .await?
        .map(operation_from_row)
        .transpose()
    }

    async fn apply(
        &self,
        operation: Operation,
        now: DateTime<Utc>,
    ) -> Result<ApplyOutcome, StoreError> {
        let mut tx = self.pool.begin().await?;
        // Create retries can carry different generated IDs. Lock the operation
        // first so the journal and creation commit together under one key.
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtext('webhook_gateway_applied_operations'), hashtext($1::text))",
        )
        .bind(operation.operation_id)
        .execute(&mut *tx)
        .await?;
        if let Some(row) = sqlx::query("SELECT operation_id, integration_id, request_fingerprint, response, applied_at FROM webhook_gateway_applied_operations
             WHERE operation_id = $1")
        .bind(operation.operation_id)
        .fetch_optional(&mut *tx)
        .await?
        {
            let applied = operation_from_row(row)?;
            if !applied.matches(&operation) {
                return Ok(ApplyOutcome::Conflict);
            }
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM webhook_gateway_integrations WHERE id = $1)",
            )
            .bind(applied.integration_id)
            .fetch_one(&mut *tx)
            .await?;
            return Ok(if exists {
                ApplyOutcome::Replayed(applied)
            } else {
                ApplyOutcome::NotFound
            });
        }

        lock_integration(&mut tx, operation.integration_id).await?;
        let integration = sqlx::query(
            "SELECT id, community_host, provider, delivery_mode, channel_expr, message_expr,
                    message_data_expr, group_key_expr, mentions_expr, thread_key_expr, group_key_action, revision, disabled_at, updated_at
             FROM webhook_gateway_integrations WHERE id = $1 FOR UPDATE",
        )
        .bind(operation.integration_id)
        .fetch_optional(&mut *tx)
        .await?
        .map(integration_from_row)
        .transpose()?;
        if let Err(outcome) = operation.check_target(integration.is_some()) {
            return Ok(outcome);
        }
        if let Some(r) = operation.verified_owner() {
            // The integration advisory lock covers unbound rows too. The unique agent key
            // arbitrates concurrent creates for the same agent at different URLs.
            // An edit replaces only the owner it was verified against.
            let bound = if integration.is_some() {
                sqlx::query("UPDATE webhook_gateway_agent_bindings SET owner_pubkey = $3 WHERE integration_id = $1 AND agent_pubkey = $2 AND owner_pubkey = $4")
                    .bind(operation.integration_id).bind(r.agent.to_hex()).bind(r.owner.to_hex())
                    .bind(operation.recorded_owner().map(|owner| owner.to_hex()))
            } else {
                sqlx::query("INSERT INTO webhook_gateway_agent_bindings (integration_id, agent_pubkey, owner_pubkey) VALUES ($1,$2,$3) ON CONFLICT DO NOTHING")
                    .bind(operation.integration_id).bind(r.agent.to_hex()).bind(r.owner.to_hex())
            }
            .execute(&mut *tx).await?;
            if bound.rows_affected() != 1 {
                tx.rollback().await?;
                return Ok(ApplyOutcome::BindingConflict);
            }
        }
        let mut secrets = load_verifying_secrets(&mut tx, operation.integration_id, now).await?;
        let before: Vec<Uuid> = secrets.iter().map(|s| s.id).collect();
        let next = match transition(integration, &mut secrets, &operation, now) {
            Ok(next) => next,
            Err(outcome) => {
                tx.rollback().await?;
                return Ok(outcome);
            }
        };
        sqlx::query(
            "INSERT INTO webhook_gateway_integrations
                 (id, community_host, provider, revision, disabled_at, updated_at,
                  delivery_mode, channel_expr, message_expr, message_data_expr, group_key_expr, mentions_expr,
                  thread_key_expr, group_key_action)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
             ON CONFLICT (id) DO UPDATE SET
                 channel_expr = EXCLUDED.channel_expr,
                 message_expr = EXCLUDED.message_expr,
                 message_data_expr = EXCLUDED.message_data_expr,
                 group_key_expr = EXCLUDED.group_key_expr,
                 mentions_expr = EXCLUDED.mentions_expr,
                 thread_key_expr = EXCLUDED.thread_key_expr,
                 revision = EXCLUDED.revision,
                 disabled_at = EXCLUDED.disabled_at,
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(next.id)
        .bind(&next.community_host)
        .bind(next.provider.as_str())
        .bind(next.revision)
        .bind(next.disabled_at)
        .bind(next.updated_at)
        .bind(next.config.delivery_mode.as_str())
        .bind(&next.config.expressions.channel_expr)
        .bind(&next.config.expressions.message_expr)
        .bind(&next.config.expressions.message_data_expr)
        .bind(&next.config.expressions.group_key_expr)
        .bind(&next.config.expressions.mentions_expr)
        .bind(&next.config.expressions.thread_key_expr)
        .bind(next.config.group_key_action)
        .execute(&mut *tx)
        .await?;
        if let Some(secret) = secrets.iter().find(|s| !before.contains(&s.id)) {
            let grace = match &operation.mutation {
                Mutation::PutSecret { grace, .. } => *grace,
                _ => Duration::zero(),
            };
            // Immediate rotation also expires the secret if the caller's clock is ahead.
            sqlx::query(
                "UPDATE webhook_gateway_integration_secrets
                 SET expires_at = CASE WHEN $3 THEN LEAST($2, clock_timestamp()) ELSE $2 END
                 WHERE integration_id = $1 AND expires_at IS NULL",
            )
            .bind(operation.integration_id)
            .bind(now + grace)
            .bind(grace.is_zero())
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO webhook_gateway_integration_secrets
                         (id, integration_id, secret_ciphertext, created_at)
                     VALUES ($1, $2, $3, $4)",
            )
            .bind(secret.id)
            .bind(secret.integration_id)
            .bind(&secret.ciphertext)
            .bind(secret.created_at)
            .execute(&mut *tx)
            .await?;
        }
        let verifying: Vec<_> = secrets
            .iter()
            .filter(|s| s.verifies_at(now))
            .cloned()
            .collect();
        let response = serde_json::to_value(IntegrationView::new(&next, &verifying, now))
            .map_err(|_| StoreError::Invalid("integration view is not serializable"))?;
        let applied = AppliedOperation {
            operation_id: operation.operation_id,
            integration_id: operation.integration_id,
            fingerprint: operation.fingerprint(),
            response,
            applied_at: now,
        };
        // The advisory lock serializes operations per integration only, so a
        // concurrent request reusing this operation_id on another integration
        // can race past the replay check and lose here on the primary key.
        let inserted = sqlx::query(
            "INSERT INTO webhook_gateway_applied_operations
                 (operation_id, integration_id, request_fingerprint, response, applied_at)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(applied.operation_id)
        .bind(applied.integration_id)
        .bind(&applied.fingerprint)
        .bind(&applied.response)
        .bind(applied.applied_at)
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(_) => {}
            Err(sqlx::Error::Database(db)) if db.is_unique_violation() => {
                tx.rollback().await?;
                return Ok(ApplyOutcome::Conflict);
            }
            Err(e) => return Err(e.into()),
        }
        tx.commit().await?;
        Ok(ApplyOutcome::Applied(applied))
    }

    async fn admit_delivery(
        &self,
        delivery: NewDelivery,
        per_minute: u32,
    ) -> Result<InsertOutcome, StoreError> {
        // Wait locally before checking out a connection, so a blocked integration
        // cannot occupy the whole pool. Weak entries are pruned on each admission;
        // their number is bounded by concurrent admissions, not integration history.
        let lock = {
            let mut locks = self
                .admission_locks
                .lock()
                .map_err(|_| StoreError::Unavailable(None))?;
            locks.retain(|_, lock| lock.strong_count() > 0);
            locks
                .entry(delivery.integration_id)
                .or_default()
                .upgrade()
                .unwrap_or_else(|| {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(delivery.integration_id, Arc::downgrade(&lock));
                    lock
                })
        };
        let _admission_guard = lock.lock().await;
        let mut tx = self.pool.begin().await?;
        // Rotation and deletion take the exclusive lock on this same key.
        sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1::text, 0))")
            .bind(delivery.integration_id)
            .execute(&mut *tx)
            .await?;
        // Serialize quota updates separately from the shared rotation lock. Read
        // the database clock only after waiting, so a delayed request cannot
        // move a minute window backwards.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 1))")
            .bind(delivery.integration_id)
            .execute(&mut *tx)
            .await?;
        let (exists, valid_secret, admitted, inserted): (bool, bool, bool, bool) = sqlx::query_as(
            "WITH integration AS (
                 SELECT id FROM webhook_gateway_integrations WHERE id = $1
             ), verifying_secret AS (
                 SELECT 1 FROM webhook_gateway_integration_secrets
                 WHERE integration_id = $1 AND id = $6
                   AND (expires_at IS NULL OR expires_at > clock_timestamp())
             ), quota AS (
                 INSERT INTO webhook_gateway_delivery_quotas AS q (integration_id, minute, attempts)
                 SELECT id, floor(extract(epoch FROM clock_timestamp()) / 60)::bigint, 1
                 FROM integration WHERE EXISTS (SELECT 1 FROM verifying_secret)
                 ON CONFLICT (integration_id) DO UPDATE
                 SET minute = EXCLUDED.minute,
                     attempts = CASE WHEN q.minute = EXCLUDED.minute THEN q.attempts + 1 ELSE 1 END
                 WHERE q.minute <> EXCLUDED.minute OR q.attempts < $7
                 RETURNING 1
             ), inserted AS (
                 INSERT INTO webhook_gateway_deliveries
                     (integration_id, delivery_id, event_type, body,
                      state, next_attempt_at, received_at)
                 SELECT id, $2, $3, $4, 'queued', $5, $5 FROM integration
                 WHERE EXISTS (SELECT 1 FROM quota)
                 ON CONFLICT (integration_id, delivery_id) DO NOTHING RETURNING 1
             ) SELECT EXISTS (SELECT 1 FROM integration),
                      EXISTS (SELECT 1 FROM verifying_secret),
                      EXISTS (SELECT 1 FROM quota),
                      EXISTS (SELECT 1 FROM inserted)",
        )
        .bind(delivery.integration_id)
        .bind(&delivery.delivery_id)
        .bind(&delivery.event_type)
        .bind(&delivery.body)
        .bind(delivery.received_at)
        .bind(delivery.secret_id)
        .bind(i64::from(per_minute))
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(match (exists, valid_secret, admitted, inserted) {
            (false, _, _, _) => InsertOutcome::MissingIntegration,
            (true, false, _, _) => InsertOutcome::InvalidSecret,
            (true, true, false, _) => InsertOutcome::RateLimited,
            (true, true, true, false) => InsertOutcome::Duplicate,
            (true, true, true, true) => InsertOutcome::Inserted,
        })
    }

    async fn list_deliveries(
        &self,
        integration_id: Uuid,
        page: DeliveryPage,
    ) -> Result<Vec<DeliverySummary>, StoreError> {
        let limit = i64::try_from(page.limit).unwrap_or(i64::MAX);
        sqlx::query(
            "SELECT d.delivery_id, d.event_type, d.state, d.attempts, d.received_at,
                    d.completed_at, d.last_error, m.queued, m.accepted, m.failed
             FROM webhook_gateway_deliveries d
             CROSS JOIN LATERAL (
                 SELECT count(*) FILTER (WHERE state = 'queued') AS queued,
                        count(*) FILTER (WHERE state = 'accepted') AS accepted,
                        count(*) FILTER (WHERE state = 'failed') AS failed
                 FROM webhook_gateway_messages
                 WHERE integration_id = d.integration_id AND delivery_id = d.delivery_id
             ) m
             WHERE d.integration_id = $1
               AND ($2::timestamptz IS NULL OR d.received_at > $2)
               AND ($3::timestamptz IS NULL OR (d.received_at, d.delivery_id) < ($3, $4::text))
               AND ($5::text IS NULL OR d.state = $5)
             ORDER BY d.received_at DESC, d.delivery_id DESC
             LIMIT $6",
        )
        .bind(integration_id)
        .bind(page.since)
        .bind(page.before.as_ref().map(|c| c.received_at))
        .bind(page.before.as_ref().map(|c| c.delivery_id.as_str()))
        .bind(page.state.map(DeliveryState::as_str))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|row| {
            let state: String = row.try_get("state")?;
            Ok(DeliverySummary {
                delivery_id: row.try_get("delivery_id")?,
                event_type: row.try_get("event_type")?,
                state: DeliveryState::parse(&state)
                    .ok_or(StoreError::Invalid("unknown delivery state stored"))?,
                attempts: row.try_get("attempts")?,
                received_at: row.try_get("received_at")?,
                completed_at: row.try_get("completed_at")?,
                last_error: row.try_get("last_error")?,
                messages: MessageCounts {
                    queued: row.try_get("queued")?,
                    accepted: row.try_get("accepted")?,
                    failed: row.try_get("failed")?,
                },
            })
        })
        .collect()
    }

    async fn claim_due(
        &self,
        now: DateTime<Utc>,
        lease: Duration,
        limit: usize,
    ) -> Result<Vec<ClaimedDelivery>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        sqlx::query(
            "WITH due AS (
                 SELECT d.integration_id, d.delivery_id
                 FROM webhook_gateway_deliveries d
                 JOIN webhook_gateway_integrations i ON i.id = d.integration_id
                 WHERE d.state = 'queued' AND d.next_attempt_at <= $1
                   AND ((i.group_key_expr IS NULL AND i.thread_key_expr IS NULL) OR NOT EXISTS (
                       SELECT 1 FROM webhook_gateway_deliveries older
                       WHERE older.integration_id = d.integration_id AND older.state = 'queued'
                         AND (older.received_at, older.delivery_id) < (d.received_at, d.delivery_id)))
                 ORDER BY d.next_attempt_at
                 LIMIT $3
                 FOR UPDATE OF d SKIP LOCKED
             ), claimed AS (
                 UPDATE webhook_gateway_deliveries d
                 SET attempts = d.attempts + 1, next_attempt_at = $2
                 FROM due
                 WHERE d.integration_id = due.integration_id
                   AND d.delivery_id = due.delivery_id
                 RETURNING d.integration_id, d.delivery_id, d.event_type, d.body,
                           d.received_at, d.attempts
             )
             SELECT c.integration_id, c.delivery_id, c.event_type, c.body, c.received_at,
                    c.attempts, i.community_host, i.provider, i.delivery_mode, i.channel_expr, i.message_expr,
                    i.message_data_expr, i.group_key_expr, i.mentions_expr, i.thread_key_expr, i.group_key_action, b.agent_pubkey
             FROM claimed c
             JOIN webhook_gateway_integrations i ON i.id = c.integration_id
             LEFT JOIN webhook_gateway_agent_bindings b ON b.integration_id = i.id",
        )
        .bind(now)
        .bind(now + lease)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|row| {
            let provider: String = row.try_get("provider")?;
            Ok(ClaimedDelivery {
                community_host: row.try_get("community_host")?,
                source_agent: public_key_column(&row, "agent_pubkey")?,
                config: config_from_row(&row)?,
                integration_id: row.try_get("integration_id")?,
                delivery_id: row.try_get("delivery_id")?,
                provider: Provider::parse(&provider)
                    .ok_or(StoreError::Invalid("unknown provider stored"))?,
                event_type: row.try_get("event_type")?,
                body: row.try_get("body")?,
                received_at: row.try_get("received_at")?,
                attempts: row.try_get("attempts")?,
            })
        })
        .collect()
    }
}

fn is_postgres_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    fn crate_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn strip_comments(text: &str) -> String {
        text.lines()
            .map(|line| line.split_once("--").map_or(line, |(code, _)| code))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn created_tables(sql: &str) -> BTreeSet<String> {
        strip_comments(sql)
            .split_whitespace()
            .collect::<Vec<_>>()
            .windows(3)
            .filter(|w| w[0] == "CREATE" && w[1] == "TABLE")
            .map(|w| w[2].trim_end_matches('(').to_owned())
            .collect()
    }

    #[test]
    fn runtime_role_identifier_rules() {
        assert!(is_postgres_identifier("ingress_runtime"));
        assert!(is_postgres_identifier("_r1"));
        assert!(!is_postgres_identifier(""));
        assert!(!is_postgres_identifier("1abc"));
        assert!(!is_postgres_identifier("role;DROP"));
        assert!(!is_postgres_identifier(&"a".repeat(64)));
    }

    #[test]
    fn migrations_declare_exactly_the_granted_tables() {
        let mut from_migrations = BTreeSet::new();
        for entry in std::fs::read_dir(crate_dir().join("migrations")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "sql") {
                from_migrations.extend(created_tables(&std::fs::read_to_string(path).unwrap()));
            }
        }
        let granted: BTreeSet<String> = GATEWAY_TABLES.iter().map(|t| (*t).to_owned()).collect();
        assert_eq!(from_migrations, granted);
    }

    #[test]
    fn desired_state_schema_matches_migrations() {
        let schema_dir = crate_dir().join("schema");
        let manifest = std::fs::read_to_string(schema_dir.join("schema.sql")).unwrap();
        let mut included = BTreeSet::new();
        for line in strip_comments(&manifest).lines().map(str::trim) {
            if line.is_empty() {
                continue;
            }
            let include = line
                .strip_prefix("\\i ")
                .unwrap_or_else(|| panic!("schema.sql may only hold \\i includes: {line}"));
            assert!(
                included.insert(include.trim().to_owned()),
                "duplicate include {include}"
            );
        }
        let mut on_disk = BTreeSet::new();
        for entry in std::fs::read_dir(schema_dir.join("tables/public")).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(&schema_dir).unwrap();
            on_disk.insert(relative.to_str().unwrap().to_owned());
            let table = Path::new(&path)
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            let sql = std::fs::read_to_string(&path).unwrap();
            assert_eq!(
                created_tables(&sql),
                BTreeSet::from([table.clone()]),
                "{table}.sql must declare exactly that table"
            );
            assert!(
                !sql.contains("IF NOT EXISTS") && !sql.contains("CONCURRENTLY"),
                "{table}.sql uses syntax declarative schema tools refuse"
            );
            assert!(
                GATEWAY_TABLES.contains(&table.as_str()),
                "{table} is not a gateway table"
            );
        }
        assert_eq!(
            included, on_disk,
            "schema.sql must include every table file once"
        );
        assert_eq!(on_disk.len(), GATEWAY_TABLES.len());
    }
}
