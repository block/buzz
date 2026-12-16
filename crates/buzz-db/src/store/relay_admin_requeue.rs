//! Moves pending rows of the retired `relay_admin_outbox` into the generic
//! outbox.
//!
//! Admin deliveries are queued in the generic outbox ([`ADMIN_DELIVERY_KIND`]),
//! and no worker reads the old table. A pod that still runs an older build can
//! write the old table during a rolling deploy, and a pod that died holding a
//! lease leaves its row behind. [`Db::run_legacy_admin_outbox_requeue`] keeps
//! moving such rows for the life of the process, so none is stranded.
//!
//! A row moves in one transaction: the generic item is queued with the row's
//! dedup key, retry time, attempt count and creation time, and the row is
//! deleted. A delivered or failed row never moves, and neither does one under
//! a live lease. When the table is gone the loop logs once and stops.
//!
//! Remove this module with the table.

use std::time::Duration;

use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::AssertSqlSafe;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use super::relay_admin_actions::{ADMIN_DELIVERY_KIND, OUTBOX_MAX_ATTEMPTS};
use crate::observability::WriterOperation;
use crate::outbox::{enqueue_carrying, Carryover, NewOutboxItem};
use crate::{begin_community_sweep_transaction, Db, DbError, Result, Scope};

/// Rows one pass looks at.
const BATCH: usize = 50;

/// A row the requeue may move: pending, and not under a live lease.
const MOVABLE: &str =
    "state = 'pending' AND (lease_expires_at IS NULL OR lease_expires_at < now())";

/// What one pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequeuePass {
    /// Rows moved, or dropped because the generic outbox already held them.
    Handled(usize),
    /// `relay_admin_outbox` no longer exists.
    TableGone,
}

/// A candidate row of `relay_admin_outbox`.
#[derive(Debug, sqlx::FromRow)]
struct LegacyRow {
    id: Uuid,
    action_id: Uuid,
    task_type: String,
    payload: serde_json::Value,
    dedup_key: Option<String>,
    attempt_count: i32,
    created_at: DateTime<Utc>,
    retry_in_secs: Option<f64>,
    action_community_id: Option<Uuid>,
}

/// What happened to one candidate.
enum RowOutcome {
    Moved,
    /// Not touched: leased or finished meanwhile, or its community is being
    /// deleted.
    Left,
    /// The row cannot become a generic item.
    Unmovable(String),
}

impl LegacyRow {
    /// The community and, for a channel delivery, the channel.
    fn target(&self) -> std::result::Result<(Uuid, Option<Uuid>), String> {
        let id_in = |key: &str| {
            self.payload[key]
                .as_str()
                .and_then(|text| text.parse::<Uuid>().ok())
        };
        let community = self
            .action_community_id
            .or_else(|| id_in("community_id"))
            .ok_or("no community")?;
        let channel = match self.task_type.as_str() {
            "tombstone" | "system_message" => Some(id_in("channel_id").ok_or("no channel")?),
            _ => None,
        };
        Ok((community, channel))
    }

    /// The payload the generic worker reads, shaped as the writer shapes it.
    fn item_payload(&self) -> serde_json::Value {
        let mut payload = self.payload.clone();
        if let Some(fields) = payload.as_object_mut() {
            fields.insert("action_id".into(), self.action_id.to_string().into());
            fields.insert("task_type".into(), self.task_type.clone().into());
        }
        payload
    }

    fn item_dedup_key(&self) -> String {
        self.dedup_key
            .clone()
            .filter(|key| !key.is_empty())
            .unwrap_or_else(|| format!("{}:{}", self.task_type, self.action_id))
    }

    fn run_after(&self) -> Duration {
        self.retry_in_secs
            .filter(|secs| *secs > 0.0)
            .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
            .unwrap_or(Duration::ZERO)
    }
}

fn is_missing_table(error: &DbError) -> bool {
    matches!(
        error.driver(),
        Some(sqlx::Error::Database(database)) if database.code().as_deref() == Some("42P01")
    )
}

impl Db {
    /// Move up to [`BATCH`] movable rows of `relay_admin_outbox` into the
    /// generic outbox.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "requeue_legacy_admin_outbox", system = "postgresql")]
    pub async fn requeue_legacy_admin_outbox(&self, scope: Scope) -> Result<RequeuePass> {
        scope.fleet_key()?;
        let candidates: std::result::Result<Vec<LegacyRow>, _> =
            sqlx::query_as(AssertSqlSafe(format!(
                "SELECT o.id, o.action_id, o.task_type, o.payload, o.dedup_key, \
                        o.attempt_count, o.created_at, \
                        EXTRACT(EPOCH FROM (o.retry_after - now()))::float8 AS retry_in_secs, \
                        (SELECT a.report_community_id FROM relay_admin_actions a \
                          WHERE a.id = o.action_id) AS action_community_id \
                 FROM relay_admin_outbox o \
                 WHERE {MOVABLE} \
                 ORDER BY o.created_at LIMIT {BATCH}"
            )))
            .fetch_all(&self.pool)
            .await;
        let candidates = match candidates.map_err(DbError::from) {
            Ok(rows) => rows,
            Err(error) if is_missing_table(&error) => return Ok(RequeuePass::TableGone),
            Err(error) => return Err(error),
        };
        let mut handled = 0;
        for row in &candidates {
            let outcome = match self.requeue_row(row).await {
                Ok(outcome) => outcome,
                Err(error) if is_missing_table(&error) => return Ok(RequeuePass::TableGone),
                Err(error) if error.is_connection_unavailable() => return Err(error),
                Err(DbError::InvalidData(reason)) => RowOutcome::Unmovable(reason),
                Err(error) => {
                    warn!(legacy_id = %row.id, %error, "requeueing a legacy admin outbox row failed");
                    continue;
                }
            };
            match outcome {
                RowOutcome::Moved => handled += 1,
                RowOutcome::Left => {}
                RowOutcome::Unmovable(reason) => {
                    warn!(legacy_id = %row.id, %reason, "legacy admin outbox row cannot be requeued");
                    self.fail_legacy_row(row.id, &reason).await?;
                }
            }
        }
        Ok(RequeuePass::Handled(handled))
    }

    /// Move one row, or leave it as it is.
    async fn requeue_row(&self, row: &LegacyRow) -> Result<RowOutcome> {
        let (community, channel_id) = match row.target() {
            Ok(target) => target,
            Err(reason) => return Ok(RowOutcome::Unmovable(reason.to_owned())),
        };
        let Some(mut tx) = begin_community_sweep_transaction(
            &self.pool,
            buzz_core::CommunityId::from_uuid(community),
            WriterOperation::Authorization,
        )
        .await?
        else {
            return Ok(RowOutcome::Left);
        };
        // Lock the row and check it again: another pod may have leased or
        // finished it since the candidates were read.
        let locked = sqlx::query(AssertSqlSafe(format!(
            "SELECT 1 FROM relay_admin_outbox WHERE id = $1 AND {MOVABLE} \
             FOR UPDATE SKIP LOCKED"
        )))
        .bind(row.id)
        .fetch_optional(tx.conn())
        .await?;
        if locked.is_none() {
            tx.rollback().await?;
            return Ok(RowOutcome::Left);
        }
        let dedup_key = row.item_dedup_key();
        let payload = row.item_payload();
        enqueue_carrying(
            &mut tx,
            &NewOutboxItem {
                channel_id,
                kind: ADMIN_DELIVERY_KIND,
                dedup_key: Some(&dedup_key),
                payload: &payload,
                max_attempts: OUTBOX_MAX_ATTEMPTS,
                run_after: row.run_after(),
                expires_after: None,
            },
            Carryover {
                attempts: row.attempt_count,
                created_at: Some(row.created_at),
            },
        )
        .await?;
        sqlx::query("DELETE FROM relay_admin_outbox WHERE id = $1")
            .bind(row.id)
            .execute(tx.conn())
            .await?;
        tx.commit().await?;
        Ok(RowOutcome::Moved)
    }

    /// Mark a row that cannot be requeued failed, so passes stop picking it.
    async fn fail_legacy_row(&self, id: Uuid, reason: &str) -> Result<()> {
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE relay_admin_outbox \
             SET state = 'failed', error_message = $2, updated_at = now() \
             WHERE id = $1 AND {MOVABLE}"
        )))
        .bind(id)
        .bind(format!("requeue: {reason}"))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Run [`Self::requeue_legacy_admin_outbox`] every `interval` (plus up to
    /// a tenth more, so pods that started together drift apart) until
    /// `shutdown`, or until the table is gone. A full batch is followed by
    /// another pass at once.
    pub async fn run_legacy_admin_outbox_requeue(
        &self,
        interval: Duration,
        shutdown: CancellationToken,
    ) {
        loop {
            match self.requeue_legacy_admin_outbox(Scope::Fleet).await {
                Ok(RequeuePass::TableGone) => {
                    info!("relay_admin_outbox is gone; legacy admin outbox requeue stopped");
                    return;
                }
                Ok(RequeuePass::Handled(count)) => {
                    if count > 0 {
                        info!(count, "requeued legacy admin outbox rows");
                    }
                    if count == BATCH && !shutdown.is_cancelled() {
                        continue;
                    }
                }
                Err(error) => warn!(%error, "legacy admin outbox requeue pass failed"),
            }
            let jitter = interval.mul_f64(rand::random::<f64>() / 10.0);
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(interval + jitter) => {}
            }
        }
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::outbox::enqueue_in_transaction;
    use crate::test_support::ScratchDb;
    use crate::DbConfig;

    struct Fixture {
        db: Db,
        community: Uuid,
        _scratch: ScratchDb,
    }

    async fn fixture() -> Fixture {
        let scratch =
            ScratchDb::create(&crate::test_support::database_url(), "admin_requeue").await;
        let db = Db::new(&DbConfig {
            database_url: scratch.url().to_owned(),
            max_connections: 5,
            min_connections: 0,
            ..DbConfig::default()
        })
        .await
        .expect("connect scratch DB");
        db.migrate().await.expect("migrate scratch DB");
        let community = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community)
            .bind(format!("requeue-{}.example", community.simple()))
            .execute(&db.pool)
            .await
            .expect("insert community");
        Fixture {
            db,
            community,
            _scratch: scratch,
        }
    }

    /// Where a legacy row stands: `state`, plus a lease or retry time in the
    /// database's terms (`NULL` or an interval from now).
    struct Legacy {
        task_type: &'static str,
        state: &'static str,
        lease: &'static str,
        retry: &'static str,
        attempts: i32,
    }

    impl Legacy {
        fn pending(task_type: &'static str) -> Self {
            Self {
                task_type,
                state: "pending",
                lease: "NULL",
                retry: "NULL",
                attempts: 0,
            }
        }
    }

    /// Insert a legacy row for a fresh action; returns its id and dedup key.
    async fn insert_legacy(fx: &Fixture, legacy: Legacy) -> (Uuid, String) {
        let action = Uuid::new_v4();
        let channel = Uuid::new_v4();
        let dedup = format!("{}:{action}", legacy.task_type);
        let payload = serde_json::json!({
            "community_id": fx.community.to_string(),
            "channel_id": channel.to_string(),
            "action_id": action.to_string(),
        });
        let sql = format!(
            "INSERT INTO relay_admin_outbox \
             (action_id, task_type, payload, state, dedup_key, attempt_count, \
              lease_expires_at, retry_after, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, {lease}, {retry}, now() - interval '1 hour') \
             RETURNING id",
            lease = legacy.lease,
            retry = legacy.retry,
        );
        let id = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(action)
            .bind(legacy.task_type)
            .bind(payload)
            .bind(legacy.state)
            .bind(&dedup)
            .bind(legacy.attempts)
            .fetch_one(&fx.db.pool)
            .await
            .expect("insert legacy row");
        (id, dedup)
    }

    async fn pass(fx: &Fixture) -> RequeuePass {
        fx.db
            .requeue_legacy_admin_outbox(Scope::Fleet)
            .await
            .expect("requeue pass")
    }

    async fn legacy_state(fx: &Fixture, id: Uuid) -> Option<String> {
        sqlx::query_scalar("SELECT state FROM relay_admin_outbox WHERE id = $1")
            .bind(id)
            .fetch_optional(&fx.db.pool)
            .await
            .expect("read legacy row")
    }

    async fn generic_count(fx: &Fixture, dedup: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE kind = $1 AND dedup_key = $2")
            .bind(ADMIN_DELIVERY_KIND)
            .bind(dedup)
            .fetch_one(&fx.db.pool)
            .await
            .expect("count generic items")
    }

    /// A row waiting out a retry keeps its retry time, attempts and creation
    /// time, and lands in its channel with the writer's dedup key.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn pending_row_with_a_future_retry_keeps_its_state() {
        let fx = fixture().await;
        let (id, dedup) = insert_legacy(
            &fx,
            Legacy {
                retry: "now() + interval '1 hour'",
                attempts: 2,
                ..Legacy::pending("tombstone")
            },
        )
        .await;
        let legacy_created: DateTime<Utc> =
            sqlx::query_scalar("SELECT created_at FROM relay_admin_outbox WHERE id = $1")
                .bind(id)
                .fetch_one(&fx.db.pool)
                .await
                .expect("legacy created_at");

        assert_eq!(pass(&fx).await, RequeuePass::Handled(1));

        assert_eq!(legacy_state(&fx, id).await, None);
        let (channel, attempts, state, due_in_secs, created, payload): (
            Uuid,
            i32,
            String,
            f64,
            DateTime<Utc>,
            serde_json::Value,
        ) = sqlx::query_as(
            "SELECT channel_id, attempts, state, \
                    EXTRACT(EPOCH FROM (next_attempt_at - now()))::float8, created_at, payload \
             FROM outbox WHERE kind = $1 AND dedup_key = $2",
        )
        .bind(ADMIN_DELIVERY_KIND)
        .bind(&dedup)
        .fetch_one(&fx.db.pool)
        .await
        .expect("generic item");
        assert_eq!(payload["task_type"], "tombstone");
        assert_eq!(channel.to_string(), payload["channel_id"]);
        assert_eq!((attempts, state.as_str()), (2, "pending"));
        assert!(
            due_in_secs > 3000.0,
            "retry time kept, due in {due_in_secs}"
        );
        assert_eq!(created, legacy_created);
    }

    /// A notice has no channel: it goes to the community's home.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn notice_goes_to_the_home_scope() {
        let fx = fixture().await;
        let (_, dedup) = insert_legacy(&fx, Legacy::pending("reporter_notice")).await;
        assert_eq!(pass(&fx).await, RequeuePass::Handled(1));
        let channel: Uuid =
            sqlx::query_scalar("SELECT channel_id FROM outbox WHERE dedup_key = $1")
                .bind(&dedup)
                .fetch_one(&fx.db.pool)
                .await
                .expect("generic item");
        assert_eq!(channel, crate::HOME_CHANNEL_ID);
    }

    /// A lease that ended leaves a row anyone may take; a live one does not.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn only_a_row_with_an_expired_lease_moves() {
        let fx = fixture().await;
        let (expired, expired_key) = insert_legacy(
            &fx,
            Legacy {
                lease: "now() - interval '1 minute'",
                ..Legacy::pending("reporter_notice")
            },
        )
        .await;
        let (live, live_key) = insert_legacy(
            &fx,
            Legacy {
                lease: "now() + interval '1 hour'",
                ..Legacy::pending("reporter_notice")
            },
        )
        .await;

        assert_eq!(pass(&fx).await, RequeuePass::Handled(1));

        assert_eq!(legacy_state(&fx, expired).await, None);
        assert_eq!(generic_count(&fx, &expired_key).await, 1);
        assert_eq!(legacy_state(&fx, live).await.as_deref(), Some("pending"));
        assert_eq!(generic_count(&fx, &live_key).await, 0);

        sqlx::query("UPDATE relay_admin_outbox SET lease_expires_at = now() - interval '1 second'")
            .execute(&fx.db.pool)
            .await
            .expect("end the lease");
        assert_eq!(pass(&fx).await, RequeuePass::Handled(1));
        assert_eq!(generic_count(&fx, &live_key).await, 1);
    }

    /// A delivered or failed row is history: never moved, never changed.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn delivered_and_failed_rows_never_move() {
        let fx = fixture().await;
        let mut rows = Vec::new();
        for state in ["delivered", "failed"] {
            rows.push(
                insert_legacy(
                    &fx,
                    Legacy {
                        state,
                        ..Legacy::pending("reporter_notice")
                    },
                )
                .await,
            );
        }

        assert_eq!(pass(&fx).await, RequeuePass::Handled(0));

        for ((id, dedup), state) in rows.iter().zip(["delivered", "failed"]) {
            assert_eq!(legacy_state(&fx, *id).await.as_deref(), Some(state));
            assert_eq!(generic_count(&fx, dedup).await, 0);
        }
    }

    /// An item already queued under the row's dedup key absorbs the row.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_queued_duplicate_absorbs_the_row() {
        let fx = fixture().await;
        let (id, dedup) = insert_legacy(&fx, Legacy::pending("reporter_notice")).await;
        let mut tx = crate::begin_community_write_transaction(
            &fx.db.pool,
            buzz_core::CommunityId::from_uuid(fx.community),
            WriterOperation::Authorization,
        )
        .await
        .expect("begin");
        let payload = serde_json::json!({"task_type": "reporter_notice"});
        let queued = enqueue_in_transaction(
            &mut tx,
            &NewOutboxItem {
                channel_id: None,
                kind: ADMIN_DELIVERY_KIND,
                dedup_key: Some(&dedup),
                payload: &payload,
                max_attempts: OUTBOX_MAX_ATTEMPTS,
                run_after: Duration::ZERO,
                expires_after: None,
            },
        )
        .await
        .expect("enqueue");
        assert!(queued);
        tx.commit().await.expect("commit");

        assert_eq!(pass(&fx).await, RequeuePass::Handled(1));

        assert_eq!(legacy_state(&fx, id).await, None);
        assert_eq!(generic_count(&fx, &dedup).await, 1);
    }

    /// A pod on an older build can write a row after a pass; the next pass
    /// moves it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_second_pass_moves_a_row_written_after_the_first() {
        let fx = fixture().await;
        assert_eq!(pass(&fx).await, RequeuePass::Handled(0));
        let (id, dedup) = insert_legacy(&fx, Legacy::pending("tombstone")).await;
        assert_eq!(pass(&fx).await, RequeuePass::Handled(1));
        assert_eq!(legacy_state(&fx, id).await, None);
        assert_eq!(generic_count(&fx, &dedup).await, 1);
    }

    /// A row that cannot become an item is failed once, not retried forever.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_row_without_a_community_is_failed_once() {
        let fx = fixture().await;
        let (id, dedup) = insert_legacy(&fx, Legacy::pending("reporter_notice")).await;
        sqlx::query("UPDATE relay_admin_outbox SET payload = '{}'::jsonb")
            .execute(&fx.db.pool)
            .await
            .expect("strip the payload");

        assert_eq!(pass(&fx).await, RequeuePass::Handled(0));

        assert_eq!(legacy_state(&fx, id).await.as_deref(), Some("failed"));
        assert_eq!(generic_count(&fx, &dedup).await, 0);
        assert_eq!(pass(&fx).await, RequeuePass::Handled(0));
    }

    /// The loop keeps moving rows written after it started, and ends quietly
    /// when the table is dropped under it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_loop_follows_new_rows_and_stops_when_the_table_is_dropped() {
        let fx = fixture().await;
        let shutdown = CancellationToken::new();
        let looped = tokio::spawn({
            let db = fx.db.clone();
            let shutdown = shutdown.clone();
            async move {
                db.run_legacy_admin_outbox_requeue(Duration::from_millis(20), shutdown)
                    .await
            }
        });

        let (id, _) = insert_legacy(&fx, Legacy::pending("reporter_notice")).await;
        let moved = async {
            while legacy_state(&fx, id).await.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), moved)
            .await
            .expect("the loop moves a row written while it runs");

        sqlx::query("DROP TABLE relay_admin_outbox")
            .execute(&fx.db.pool)
            .await
            .expect("drop the table");
        tokio::time::timeout(Duration::from_secs(10), looped)
            .await
            .expect("the loop stops once the table is gone")
            .expect("the loop does not panic");
        assert!(!shutdown.is_cancelled(), "it stopped by itself");
    }

    /// With no table at all, a pass reports it and changes nothing.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_pass_without_the_table_reports_it() {
        let fx = fixture().await;
        sqlx::query("DROP TABLE relay_admin_outbox")
            .execute(&fx.db.pool)
            .await
            .expect("drop the table");
        assert_eq!(pass(&fx).await, RequeuePass::TableGone);
    }
}
