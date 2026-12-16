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
//! dedup key, retry deadline, attempt count and creation time, read under the
//! row lock, and the row is deleted. A delivered or failed row never moves,
//! and neither does one under a live lease. A pass reads one page after a
//! cursor and the loop pages through the table, so rows that stay put (their
//! community's deletion is under way) cannot hide the rows behind them. When
//! the table is gone the loop logs once and stops.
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
    created_at: DateTime<Utc>,
    action_community_id: Option<Uuid>,
}

/// Where a pass stops reading: the last row of the previous page, by
/// creation time and id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequeueCursor {
    created_at: DateTime<Utc>,
    id: Uuid,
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
}

fn is_missing_table(error: &DbError) -> bool {
    matches!(
        error.driver(),
        Some(sqlx::Error::Database(database)) if database.code().as_deref() == Some("42P01")
    )
}

impl Db {
    /// Move the movable rows of one page of `relay_admin_outbox` into the
    /// generic outbox: up to [`BATCH`] rows after `cursor`, oldest first.
    ///
    /// `cursor` is where the previous page ended, or `None` to start from the
    /// oldest row. The pass sets it to the end of this page, or to `None` when
    /// the page is short, so the next pass starts over and sees again the rows
    /// that stayed put. A row that stays put (its community's deletion is
    /// under way) therefore cannot hide the rows behind it.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "requeue_legacy_admin_outbox", system = "postgresql")]
    pub async fn requeue_legacy_admin_outbox(
        &self,
        scope: Scope,
        cursor: &mut Option<RequeueCursor>,
    ) -> Result<RequeuePass> {
        scope.fleet_key()?;
        let candidates = match self.read_candidates(*cursor).await {
            Ok(rows) => rows,
            Err(error) if self.means_table_gone(&error).await => {
                *cursor = None;
                return Ok(RequeuePass::TableGone);
            }
            Err(error) => return Err(error),
        };
        let mut handled = 0;
        for row in &candidates {
            let outcome = match self.requeue_row(row).await {
                Ok(outcome) => outcome,
                Err(error) if self.means_table_gone(&error).await => {
                    *cursor = None;
                    return Ok(RequeuePass::TableGone);
                }
                Err(error) if error.is_connection_unavailable() => return Err(error),
                Err(DbError::InvalidData(reason)) => RowOutcome::Unmovable(reason),
                Err(error) => {
                    warn!(legacy_id = %row.id, error_kind = %error.kind(), "requeueing a legacy admin outbox row failed");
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
        *cursor = match candidates.last() {
            Some(last) if candidates.len() == BATCH => Some(RequeueCursor {
                created_at: last.created_at,
                id: last.id,
            }),
            _ => None,
        };
        Ok(RequeuePass::Handled(handled))
    }

    /// The next page of movable rows after `cursor`.
    async fn read_candidates(&self, cursor: Option<RequeueCursor>) -> Result<Vec<LegacyRow>> {
        // scope-lint: manual: relay_admin_outbox has no community_id; it is the retired operator-global queue, read by id or by page
        let rows = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT o.id, o.action_id, o.task_type, o.payload, o.dedup_key, o.created_at, \
                    (SELECT a.report_community_id FROM relay_admin_actions a \
                      WHERE a.id = o.action_id) AS action_community_id \
             FROM relay_admin_outbox o \
             WHERE {MOVABLE} AND ($1::timestamptz IS NULL OR (o.created_at, o.id) > ($1, $2)) \
             ORDER BY o.created_at, o.id LIMIT {BATCH}"
        )))
        .bind(cursor.map(|cursor| cursor.created_at))
        .bind(cursor.map(|cursor| cursor.id))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Whether `error` says `relay_admin_outbox` is gone, as opposed to some
    /// other missing relation (a renamed actions table, say), which is an
    /// ordinary failure the next pass may recover from.
    async fn means_table_gone(&self, error: &DbError) -> bool {
        is_missing_table(error)
            && sqlx::query_scalar("SELECT to_regclass('public.relay_admin_outbox') IS NULL")
                .fetch_one(&self.pool)
                .await
                .unwrap_or(false)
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
        // Lock the row and read its state under the lock: another pod may have
        // leased, failed or finished it since the candidates were read, and a
        // retry it scheduled must not be undone by an older reading.
        // scope-lint: manual: relay_admin_outbox has no community_id; it is the retired operator-global queue, read by id or by page
        let locked: Option<(i32, Option<DateTime<Utc>>)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT attempt_count, retry_after FROM relay_admin_outbox \
             WHERE id = $1 AND {MOVABLE} FOR UPDATE SKIP LOCKED"
        )))
        .bind(row.id)
        .fetch_optional(tx.conn())
        .await?;
        let Some((attempts, retry_after)) = locked else {
            tx.rollback().await?;
            return Ok(RowOutcome::Left);
        };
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
                run_after: Duration::ZERO,
                expires_after: None,
            },
            Carryover {
                attempts,
                created_at: Some(row.created_at),
                next_attempt_at: retry_after,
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
        // scope-lint: manual: relay_admin_outbox has no community_id; it is the retired operator-global queue, read by id or by page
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
    /// `shutdown`, or until the table is gone. After a full page the next
    /// page follows at once, so one cycle pages through the whole table.
    pub async fn run_legacy_admin_outbox_requeue(
        &self,
        interval: Duration,
        shutdown: CancellationToken,
    ) {
        let mut cursor = None;
        loop {
            match self
                .requeue_legacy_admin_outbox(Scope::Fleet, &mut cursor)
                .await
            {
                Ok(RequeuePass::TableGone) => {
                    info!("relay_admin_outbox is gone; legacy admin outbox requeue stopped");
                    return;
                }
                Ok(RequeuePass::Handled(count)) => {
                    if count > 0 {
                        info!(count, "requeued legacy admin outbox rows");
                    }
                    if cursor.is_some() && !shutdown.is_cancelled() {
                        continue;
                    }
                }
                Err(error) => {
                    warn!(error_kind = %error.kind(), "legacy admin outbox requeue pass failed")
                }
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
        let community = new_community(&db).await;
        Fixture {
            db,
            community,
            _scratch: scratch,
        }
    }

    async fn new_community(db: &Db) -> Uuid {
        let community = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community)
            .bind(format!("requeue-{}.example", community.simple()))
            .execute(&db.pool)
            .await
            .expect("insert community");
        community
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
        insert_legacy_for(fx, fx.community, legacy).await
    }

    async fn insert_legacy_for(fx: &Fixture, community: Uuid, legacy: Legacy) -> (Uuid, String) {
        let action = Uuid::new_v4();
        let channel = Uuid::new_v4();
        let dedup = format!("{}:{action}", legacy.task_type);
        let payload = serde_json::json!({
            "community_id": community.to_string(),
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
        pass_from(fx, &mut None).await
    }

    async fn pass_from(fx: &Fixture, cursor: &mut Option<RequeueCursor>) -> RequeuePass {
        fx.db
            .requeue_legacy_admin_outbox(Scope::Fleet, cursor)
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
        let (legacy_created, legacy_retry): (DateTime<Utc>, DateTime<Utc>) =
            sqlx::query_as("SELECT created_at, retry_after FROM relay_admin_outbox WHERE id = $1")
                .bind(id)
                .fetch_one(&fx.db.pool)
                .await
                .expect("legacy row times");

        assert_eq!(pass(&fx).await, RequeuePass::Handled(1));

        assert_eq!(legacy_state(&fx, id).await, None);
        let (channel, attempts, state, due, created, payload): (
            Uuid,
            i32,
            String,
            DateTime<Utc>,
            DateTime<Utc>,
            serde_json::Value,
        ) = sqlx::query_as(
            "SELECT channel_id, attempts, state, next_attempt_at, created_at, payload \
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
        assert_eq!(due, legacy_retry, "the retry deadline is kept exactly");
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

    /// Put `count` pending rows of a community whose deletion has started
    /// ahead of everything else.
    async fn fenced_rows(fx: &Fixture, count: usize) -> Uuid {
        let fenced = new_community(&fx.db).await;
        for _ in 0..count {
            insert_legacy_for(fx, fenced, Legacy::pending("reporter_notice")).await;
        }
        crate::test_support::set_deletion_state(&fx.db.pool, fenced, "quiescing").await;
        fenced
    }

    /// Rows that stay put because their community is being deleted must not
    /// hide the row behind them, from a worker that has just started.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_page_of_fenced_rows_does_not_hide_the_next_row() {
        let fx = fixture().await;
        let fenced = fenced_rows(&fx, BATCH).await;
        let (active, _) = insert_legacy(&fx, Legacy::pending("reporter_notice")).await;

        // A fresh worker: the loop starts with no cursor and, after the full
        // page of rows that stay put, reads the next page at once.
        let shutdown = CancellationToken::new();
        let looped = tokio::spawn({
            let db = fx.db.clone();
            let shutdown = shutdown.clone();
            async move {
                db.run_legacy_admin_outbox_requeue(Duration::from_secs(3600), shutdown)
                    .await
            }
        });
        let moved = async {
            while legacy_state(&fx, active).await.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), moved)
            .await
            .expect("the active row moves while the fence is up");
        shutdown.cancel();
        looped.await.expect("the loop ends");

        let left: i64 =
            sqlx::query_scalar("SELECT count(*) FROM relay_admin_outbox WHERE state = 'pending'")
                .fetch_one(&fx.db.pool)
                .await
                .expect("count");
        assert_eq!(left, i64::try_from(BATCH).expect("batch fits"));

        // The deletion is aborted: a later pass moves the rest.
        crate::test_support::set_deletion_state(&fx.db.pool, fenced, "active").await;
        let mut cursor = None;
        assert_eq!(
            pass_from(&fx, &mut cursor).await,
            RequeuePass::Handled(BATCH)
        );
        assert_eq!(pass_from(&fx, &mut cursor).await, RequeuePass::Handled(0));
        assert_eq!(cursor, None, "an empty page wraps to the start");
    }

    /// Rows written in one transaction share a creation time, so the cursor
    /// must order by id within it: with every row at one instant, the row
    /// behind a full page of rows that stay put is still reached.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn equal_creation_times_do_not_hide_the_next_row() {
        let fx = fixture().await;
        fenced_rows(&fx, BATCH).await;
        let (active, _) = insert_legacy(&fx, Legacy::pending("reporter_notice")).await;
        // One instant for all 51 rows, and the active row last by id.
        let last = Uuid::from_u128(u128::MAX);
        sqlx::query("UPDATE relay_admin_outbox SET created_at = '2026-01-01T00:00:00Z'")
            .execute(&fx.db.pool)
            .await
            .expect("equalize creation times");
        sqlx::query("UPDATE relay_admin_outbox SET id = $2 WHERE id = $1")
            .bind(active)
            .bind(last)
            .execute(&fx.db.pool)
            .await
            .expect("order the active row last");

        let shutdown = CancellationToken::new();
        let looped = tokio::spawn({
            let db = fx.db.clone();
            let shutdown = shutdown.clone();
            async move {
                db.run_legacy_admin_outbox_requeue(Duration::from_secs(3600), shutdown)
                    .await
            }
        });
        let moved = async {
            while legacy_state(&fx, last).await.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), moved)
            .await
            .expect("the active row moves while the fence is up");
        shutdown.cancel();
        looped.await.expect("the loop ends");
    }

    /// A page ends at its last row, and a short page starts over.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_cursor_pages_and_wraps() {
        let fx = fixture().await;
        let fenced = fenced_rows(&fx, BATCH + 1).await;
        let mut cursor = None;
        assert_eq!(pass_from(&fx, &mut cursor).await, RequeuePass::Handled(0));
        assert!(cursor.is_some(), "a full page leaves a cursor");
        assert_eq!(pass_from(&fx, &mut cursor).await, RequeuePass::Handled(0));
        assert_eq!(cursor, None, "the short page wraps");
        crate::test_support::set_deletion_state(&fx.db.pool, fenced, "active").await;
        assert_eq!(
            pass_from(&fx, &mut cursor).await,
            RequeuePass::Handled(BATCH)
        );
    }

    /// An older worker can fail the row between discovery and the lock, and
    /// the requeue keeps what it wrote: its attempts and its exact deadline.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_failure_between_discovery_and_the_lock_is_kept() {
        let fx = fixture().await;
        let (id, dedup) = insert_legacy(&fx, Legacy::pending("tombstone")).await;
        let stale = fx
            .db
            .read_candidates(None)
            .await
            .expect("discover")
            .pop()
            .expect("one candidate");
        assert_eq!(stale.id, id);

        let failed_retry: DateTime<Utc> = sqlx::query_scalar(
            "UPDATE relay_admin_outbox \
             SET attempt_count = 3, retry_after = now() + interval '90 seconds', \
                 lease_expires_at = NULL \
             WHERE id = $1 RETURNING retry_after",
        )
        .bind(id)
        .fetch_one(&fx.db.pool)
        .await
        .expect("an older worker fails the row");

        assert!(matches!(
            fx.db.requeue_row(&stale).await,
            Ok(RowOutcome::Moved)
        ));

        let (attempts, due): (i32, DateTime<Utc>) = sqlx::query_as(
            "SELECT attempts, next_attempt_at FROM outbox WHERE kind = $1 AND dedup_key = $2",
        )
        .bind(ADMIN_DELIVERY_KIND)
        .bind(&dedup)
        .fetch_one(&fx.db.pool)
        .await
        .expect("generic item");
        assert_eq!(attempts, 3);
        assert_eq!(due, failed_retry);
    }

    /// A missing relation other than the legacy table is an ordinary failure:
    /// the loop goes on and recovers once the relation is back.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_loop_survives_another_missing_table_and_recovers() {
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

        sqlx::query("ALTER TABLE relay_admin_actions RENAME TO relay_admin_actions_moved")
            .execute(&fx.db.pool)
            .await
            .expect("rename the actions table");
        let (id, _) = insert_legacy(&fx, Legacy::pending("reporter_notice")).await;

        // With the actions table missing, a pass fails with an undefined-table
        // error that is not the legacy table being gone.
        let failed = fx
            .db
            .requeue_legacy_admin_outbox(Scope::Fleet, &mut None)
            .await;
        assert!(
            matches!(&failed, Err(error) if is_missing_table(error)),
            "a pass must fail with a missing-table error: {failed:?}"
        );
        assert!(legacy_state(&fx, id).await.is_some());
        assert!(!looped.is_finished(), "the loop keeps running");

        sqlx::query("ALTER TABLE relay_admin_actions_moved RENAME TO relay_admin_actions")
            .execute(&fx.db.pool)
            .await
            .expect("restore the actions table");
        let moved = async {
            while legacy_state(&fx, id).await.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), moved)
            .await
            .expect("the loop recovers");
        shutdown.cancel();
        looped.await.expect("the loop ends");
    }
}
