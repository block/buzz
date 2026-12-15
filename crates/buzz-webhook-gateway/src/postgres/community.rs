//! A deleted relay host is permanently reserved. Keep only the host and the
//! deletion job's operation ID, outside the normal operation retention window.
use super::{Postgres, StoreError, Transaction, Uuid};
use sqlx::PgPool;

impl super::PostgresStore {
    pub(crate) async fn deleted_hosts(
        &self,
        hosts: &[String],
    ) -> Result<std::collections::BTreeSet<String>, StoreError> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT community_host FROM webhook_gateway_community_deletions WHERE community_host = ANY($1)",
        )
        .bind(hosts)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }
}

pub(super) async fn allow_creation(
    tx: &mut Transaction<'_, Postgres>,
    host: &str,
) -> Result<bool, StoreError> {
    // Take the lock before reading so a waiter sees the committed tombstone.
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtext('webhook_community'), hashtext($1))")
        .bind(host)
        .execute(&mut **tx)
        .await?;
    Ok(sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM webhook_gateway_community_deletions WHERE community_host = $1)",
    )
    .bind(host)
    .fetch_one(&mut **tx)
    .await?)
}

pub(super) async fn delete(pool: &PgPool, host: &str, operation: Uuid) -> Result<bool, StoreError> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql("SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '30s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('webhook_community'), hashtext($1))")
        .bind(host)
        .execute(&mut *tx)
        .await?;
    let inserted = sqlx::query(
        "INSERT INTO webhook_gateway_community_deletions (community_host, operation_id)
         VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(host)
    .bind(operation)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM webhook_gateway_community_deletions
                            WHERE community_host = $1 AND operation_id = $2)",
        )
        .bind(host)
        .bind(operation)
        .fetch_one(&mut *tx)
        .await?);
    }

    // DELETE waits for admission's KEY SHARE and edits' UPDATE locks. Include
    // retained history from integrations their owners already removed.
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "WITH removed AS (
             DELETE FROM webhook_gateway_integrations WHERE community_host = $1 RETURNING id
         )
         SELECT id FROM removed
         UNION
         SELECT integration_id FROM webhook_gateway_applied_operations o
         WHERE response->>'community_host' = $1
           AND NOT EXISTS (SELECT FROM webhook_gateway_integrations i
                           WHERE i.id = o.integration_id AND i.community_host <> $1)",
    )
    .bind(host)
    .fetch_all(&mut *tx)
    .await?;
    purge_history(&mut tx, &ids).await?;
    for query in [
        "DELETE FROM webhook_gateway_integration_secrets WHERE integration_id = ANY($1)",
        "DELETE FROM webhook_gateway_agent_bindings WHERE integration_id = ANY($1)",
        "DELETE FROM webhook_gateway_applied_operations WHERE integration_id = ANY($1)",
    ] {
        sqlx::query(query).bind(&ids).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(true)
}

// Fan-out updates its delivery before inserting messages. Wait for that write
// first, then use a fresh snapshot to remove all messages and their group keys.
pub(super) async fn purge_history(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[Uuid],
) -> Result<(), StoreError> {
    sqlx::query("DELETE FROM webhook_gateway_deliveries WHERE integration_id = ANY($1)")
        .bind(ids)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "WITH removed AS (
             DELETE FROM webhook_gateway_messages WHERE integration_id = ANY($1) RETURNING group_id
         )
         DELETE FROM webhook_gateway_message_groups
         WHERE id IN (SELECT group_id FROM removed WHERE group_id IS NOT NULL)",
    )
    .bind(ids)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
