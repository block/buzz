//! Atomic cleanup of the records associated with a community relay host.
use super::{StoreError, Uuid};
use sqlx::PgPool;

pub(super) async fn delete(pool: &PgPool, host: &str) -> Result<(), StoreError> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql("SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '30s'")
        .execute(&mut *tx)
        .await?;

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
    // Fan-out updates its delivery before inserting messages. Wait for that write
    // first, then use a fresh snapshot to remove messages and their group keys.
    sqlx::query("DELETE FROM webhook_gateway_deliveries WHERE integration_id = ANY($1)")
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "WITH removed AS (
             DELETE FROM webhook_gateway_messages WHERE integration_id = ANY($1) RETURNING group_id
         )
         DELETE FROM webhook_gateway_message_groups
         WHERE id IN (SELECT group_id FROM removed WHERE group_id IS NOT NULL)",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    for query in [
        "DELETE FROM webhook_gateway_integration_secrets WHERE integration_id = ANY($1)",
        "DELETE FROM webhook_gateway_agent_bindings WHERE integration_id = ANY($1)",
        "DELETE FROM webhook_gateway_applied_operations WHERE integration_id = ANY($1)",
    ] {
        sqlx::query(query).bind(&ids).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}
