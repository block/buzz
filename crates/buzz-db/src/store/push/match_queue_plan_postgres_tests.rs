//! Each matcher stage must claim through `push_match_queue_due_stage`, so one
//! stage's backlog costs the other stage nothing. These tests seed a large backlog of
//! one stage plus two jobs of the other, due after all of it, and read the
//! executed plan of the production claim and candidate statements.

use super::*;
use crate::test_support::{database_url, ScratchDb};
use serde_json::Value;

const BACKLOG: i32 = 5_000;
/// Rows a claim may touch in the stage it owns. The backlog of the other stage
/// is 5,000, so touching even a tenth of it means the index did not isolate.
const TOUCH_LIMIT: u64 = 50;

/// Executed `push_match_queue` scans: `(node type, index name, rows touched)`,
/// where rows touched are the rows returned plus the rows the filter removed.
fn queue_scans(node: &Value, scans: &mut Vec<(String, Option<String>, u64)>) {
    let is_scan = node["Node Type"]
        .as_str()
        .is_some_and(|t| t.ends_with("Scan"));
    if is_scan
        && node["Relation Name"] == "push_match_queue"
        && node["Actual Loops"].as_f64() > Some(0.0)
    {
        let loops = node["Actual Loops"].as_u64().unwrap_or(1);
        let rows = (node["Actual Rows"].as_u64().unwrap_or(0)
            + node["Rows Removed by Filter"].as_u64().unwrap_or(0))
            * loops;
        scans.push((
            node["Node Type"].as_str().unwrap_or_default().to_owned(),
            node["Index Name"].as_str().map(str::to_owned),
            rows,
        ));
    }
    for child in node["Plans"].as_array().into_iter().flatten() {
        queue_scans(child, scans);
    }
}

/// Run `sql` under EXPLAIN ANALYZE inside a transaction that is rolled back
/// (the claim is an UPDATE), and assert that it reaches the queue only through
/// `push_match_queue_due_stage` plus primary-key lookups, touching at most
/// `TOUCH_LIMIT` rows, and returns `found` of them.
async fn assert_uses_due_stage_index(
    pool: &PgPool,
    sql: &str,
    found: u64,
    bind: impl FnOnce(
        sqlx::query::QueryScalar<'_, sqlx::Postgres, Value, sqlx::postgres::PgArguments>,
    ) -> sqlx::query::QueryScalar<
        '_,
        sqlx::Postgres,
        Value,
        sqlx::postgres::PgArguments,
    >,
) {
    const INDEX: &str = "push_match_queue_due_stage";
    // Only a fixed EXPLAIN prefix and the production SQL constant are concatenated.
    let explain = format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {sql}");
    let mut tx = pool.begin().await.unwrap();
    let plan: Value = bind(sqlx::query_scalar(sqlx::AssertSqlSafe(explain.as_str())))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(
        plan[0]["Plan"]["Actual Rows"].as_f64(),
        Some(found as f64),
        "{plan}"
    );
    let mut scans = Vec::new();
    queue_scans(&plan[0]["Plan"], &mut scans);
    assert!(
        scans
            .iter()
            .any(|(_, name, _)| name.as_deref() == Some(INDEX)),
        "the due-stage index was not used: {plan}"
    );
    for (node, name, rows) in &scans {
        let name = name.as_deref().unwrap_or_default();
        assert!(
            name == INDEX || name == "push_match_queue_pkey",
            "unexpected {node} on push_match_queue ({name}): {plan}"
        );
        assert!(
            *rows <= TOUCH_LIMIT,
            "{node} {name} touched {rows} rows: {plan}"
        );
    }
}

/// `backlog_done` is the stage of the backlog. Two jobs of the other stage are
/// seeded in the same community, both due but later than the whole backlog, so
/// a scan in due order alone would read the backlog first: one pending, and one
/// a worker claimed and let expire.
async fn seed(pool: &PgPool, backlog_done: bool) -> Uuid {
    let community = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("plan-{}.example", community.simple()))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO push_match_queue (community_id, event_id, ordinary_done, next_attempt_at, created_at, \
            state, claim_id, lease_until, attempts) \
         SELECT $1, decode(lpad(to_hex(n), 64, '0'), 'hex'), \
                CASE WHEN n > $3 THEN $2 WHEN $2 THEN NULL ELSE true END, \
                now() - interval '1 hour' + n * interval '1 millisecond', \
                now() - interval '1 hour' + n * interval '1 millisecond', \
                CASE WHEN n = $3 + 2 THEN 'matching' ELSE 'pending' END, \
                CASE WHEN n = $3 + 2 THEN gen_random_uuid() END, \
                CASE WHEN n = $3 + 2 THEN now() - interval '1 minute' END, \
                CASE WHEN n = $3 + 2 THEN 1 ELSE 0 END \
         FROM generate_series(1, $3 + 2) n",
    )
    .bind(community)
    .bind(!backlog_done)
    .bind(BACKLOG)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE push_match_queue")
        .execute(pool)
        .await
        .unwrap();
    community
}

async fn assert_stage_isolated(pool: &PgPool, community: Uuid, handed_off: bool) {
    assert_uses_due_stage_index(pool, MATCH_CANDIDATE_SQL, 1, |q| {
        q.bind(MAX_MATCH_ATTEMPTS)
            .bind(Vec::<Uuid>::new())
            .bind(handed_off)
    })
    .await;
    assert_uses_due_stage_index(pool, MATCH_CLAIM_SQL, 2, |q| {
        q.bind(Uuid::new_v4())
            .bind(Utc::now() + chrono::Duration::minutes(1))
            .bind(MAX_MATCH_ATTEMPTS)
            .bind(16_i64)
            .bind(community)
            .bind(handed_off)
    })
    .await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn ordinary_claim_ignores_a_group_stage_backlog() {
    let (pool, _scratch) = ScratchDb::migrated(&database_url(), "push_plan_ordinary").await;
    let community = seed(&pool, true).await;
    assert_stage_isolated(&pool, community, false).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn group_claim_ignores_an_ordinary_stage_backlog() {
    let (pool, _scratch) = ScratchDb::migrated(&database_url(), "push_plan_group").await;
    let community = seed(&pool, false).await;
    assert_stage_isolated(&pool, community, true).await;
}
