//! Atomic cleanup of the records associated with a community relay host.
use super::{CommunityDeletionCounts, StoreError, Uuid};
use sqlx::PgPool;

pub(super) async fn delete(
    pool: &PgPool,
    host: &str,
) -> Result<CommunityDeletionCounts, StoreError> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql("SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '30s'")
        .execute(&mut *tx)
        .await?;

    // DELETE waits for admission's KEY SHARE and edits' UPDATE locks. Count only
    // deleted integrations, but also purge history for ones already removed.
    let (integrations, ids): (i64, Vec<Uuid>) = sqlx::query_as(
        "WITH removed AS (
             DELETE FROM webhook_gateway_integrations WHERE community_host = $1 RETURNING id
         )
         SELECT (SELECT count(*) FROM removed), ARRAY(
             SELECT id FROM removed
             UNION
             SELECT integration_id FROM webhook_gateway_applied_operations o
             WHERE response->>'community_host' = $1
               AND NOT EXISTS (SELECT FROM webhook_gateway_integrations i
                               WHERE i.id = o.integration_id AND i.community_host <> $1)
         )",
    )
    .bind(host)
    .fetch_one(&mut *tx)
    .await?;
    // Fan-out updates its delivery before inserting messages. Wait for that write
    // first, then use a fresh snapshot to remove messages and their group keys.
    let deliveries =
        sqlx::query("DELETE FROM webhook_gateway_deliveries WHERE integration_id = ANY($1)")
            .bind(&ids)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    let (messages, message_groups): (i64, i64) = sqlx::query_as(
        "WITH removed AS (
             DELETE FROM webhook_gateway_messages WHERE integration_id = ANY($1) RETURNING group_id
         ), removed_groups AS (
             DELETE FROM webhook_gateway_message_groups
             WHERE id IN (SELECT group_id FROM removed WHERE group_id IS NOT NULL)
             RETURNING 1
         )
         SELECT (SELECT count(*) FROM removed), (SELECT count(*) FROM removed_groups)",
    )
    .bind(&ids)
    .fetch_one(&mut *tx)
    .await?;
    let mut counts = CommunityDeletionCounts {
        integrations: integrations as u64,
        deliveries,
        messages: messages as u64,
        message_groups: message_groups as u64,
        ..Default::default()
    };
    for (query, count) in [
        (
            "DELETE FROM webhook_gateway_integration_secrets WHERE integration_id = ANY($1)",
            &mut counts.integration_secrets,
        ),
        (
            "DELETE FROM webhook_gateway_agent_bindings WHERE integration_id = ANY($1)",
            &mut counts.agent_bindings,
        ),
        (
            "DELETE FROM webhook_gateway_applied_operations WHERE integration_id = ANY($1)",
            &mut counts.applied_operations,
        ),
    ] {
        *count = sqlx::query(query)
            .bind(&ids)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    }
    tx.commit().await?;
    Ok(counts)
}
