use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::deletion::{
    ClaimedDeletion, DeletionCheckpoint, DeletionStage, LeaseToken, DEFAULT_LEASE_DURATION,
    SEARCH_INDEX_RESWEEP_UNIT,
};
use buzz_db::search_outbox::SearchDocument;
use buzz_db::Db;
use buzz_search::opensearch::{OpenSearchConfig, SearchIndex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{resweep_search_index, SEARCH_INDEX_RESWEEP_DELAY};
use crate::postgres_tests::{claimed_test_deletion, empty_storage_manifest};
use crate::{purge_search_index, run_loop, LoopMode, Services, RETRY_DELAY};

/// A deletion at `postgres_purged` whose community and a bystander each
/// have documents in a fresh OpenSearch index.
struct Fixture {
    db: Db,
    services: Services,
    token: LeaseToken,
    index: SearchIndex,
    target: CommunityId,
    bystander: CommunityId,
}

/// A document with a fresh event ID, so fixtures sharing an index never
/// overwrite each other's documents.
fn document(text: &str) -> SearchDocument {
    let mut event_id = [0; 32];
    event_id[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    event_id[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    SearchDocument {
        event_id,
        kind: 9,
        pubkey: [0x33; 32],
        channel_id: None,
        channel_type: None,
        author_owner: None,
        thread_root: None,
        mentions: Vec::new(),
        has: Vec::new(),
        created_at: chrono::Utc::now(),
        content: text.to_string(),
    }
}

impl Fixture {
    async fn postgres_purged(prefix: &str, target_documents: u8) -> Self {
        let index = SearchIndex::new(&OpenSearchConfig {
            url: std::env::var("BUZZ_TEST_OPENSEARCH_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:9200".to_string()),
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: format!("buzz-test-{}-", Uuid::new_v4().simple()),
            index_settings: Default::default(),
        })
        .expect("create OpenSearch test client");
        index.ensure().await.expect("ensure test index");
        Self::postgres_purged_in(prefix, target_documents, index).await
    }

    /// [`Self::postgres_purged`] with its documents in `index`.
    async fn postgres_purged_in(prefix: &str, target_documents: u8, index: SearchIndex) -> Self {
        let (db, mut services, claim) = claimed_test_deletion(prefix).await;
        db.enable_search_outbox()
            .await
            .expect("enable search outbox");
        services.search = Some(index.clone());
        let mut fixture = Self {
            target: claim.request.community_id,
            bystander: CommunityId::from_uuid(Uuid::new_v4()),
            db,
            token: claim.lease.clone(),
            services,
            index,
        };
        let documents = (1..=target_documents)
            .map(|_| document("resweep target"))
            .collect::<Vec<_>>();
        fixture.write(fixture.target, &documents).await;
        fixture
            .write(fixture.bystander, &[document("resweep bystander")])
            .await;

        let store = &fixture.services.store;
        store.begin_quiescing(&claim.lease).await.expect("quiesce");
        let generation = store.fence(&claim.lease).await.expect("fence");
        let token = LeaseToken {
            fence_generation: Some(generation),
            ..claim.lease
        };
        store
            .freeze_destructive_storage_manifest(&token, &empty_storage_manifest(fixture.target))
            .await
            .expect("freeze manifest");
        store.mark_drained(&token).await.expect("drained");
        store
            .mark_bindings_removed(&token, serde_json::json!({"deleted_keys": 0}))
            .await
            .expect("bindings removed");
        store.purge_postgres(&token).await.expect("purge postgres");
        fixture.token = token;
        fixture
    }

    /// Index `documents` for `community` with a fresh version, as an indexer
    /// bulk request would.
    async fn write(&self, community: CommunityId, documents: &[SearchDocument]) {
        let version = self
            .services
            .store
            .next_search_index_version()
            .await
            .expect("version");
        self.write_at(community, documents, version).await;
    }

    /// Index `documents` for `community` at `version`.
    async fn write_at(&self, community: CommunityId, documents: &[SearchDocument], version: i64) {
        let outcome = self
            .index
            .write(community, documents, &[], version)
            .await
            .expect("index documents");
        assert!(outcome.failed.is_empty() && outcome.rejected.is_empty());
        self.index.refresh().await.expect("refresh");
    }

    /// Documents for `community` in the configured index itself, not through
    /// the read alias, which may also cover a recorded generation.
    async fn count(&self, community: CommunityId) -> u64 {
        self.index
            .at_index(self.index.index_name())
            .count_community_documents(community)
            .await
            .expect("count documents")
    }

    async fn purge(&self, stage: DeletionStage) -> u64 {
        purge_search_index(
            &self.services,
            &self.index,
            &self.token,
            stage,
            &CancellationToken::new(),
        )
        .await
        .expect("purge search index")
    }

    /// Purge the community's documents and finish the deletion.
    async fn finish(&self) {
        let store = &self.services.store;
        let token = &self.token;
        assert!(self.purge(DeletionStage::PostgresPurged).await > 0);
        store
            .mark_cache_purged(token, serde_json::json!({}))
            .await
            .expect("cache purged");
        store
            .mark_logically_verified(token, serde_json::json!({"search_index": true}))
            .await
            .expect("logically verified");
        store
            .mark_retention_pending(token, serde_json::json!({}))
            .await
            .expect("retention pending");
    }

    /// Make the finished request due for its re-sweep, finished `minutes` ago.
    async fn age(&self, minutes: i32) {
        sqlx::query(
            "UPDATE community_deletion_requests \
             SET completed_at = now() - make_interval(mins => $2) WHERE id = $1",
        )
        .bind(self.token.request_id)
        .bind(minutes)
        .execute(self.db.pool())
        .await
        .expect("age the finished request");
    }

    async fn claim_resweep(&self) -> Option<ClaimedDeletion> {
        self.services
            .store
            .claim_search_index_resweep(
                Some(self.token.request_id),
                &[],
                "resweep-executor",
                DEFAULT_LEASE_DURATION,
                SEARCH_INDEX_RESWEEP_DELAY,
            )
            .await
            .expect("claim re-sweep")
    }

    async fn checkpoint(&self, stage: &str, unit_key: &str) -> DeletionCheckpoint {
        self.services
            .store
            .inspect(self.token.request_id)
            .await
            .expect("inspect")
            .checkpoints
            .into_iter()
            .find(|checkpoint| checkpoint.stage == stage && checkpoint.unit_key == unit_key)
            .unwrap_or_else(|| panic!("{stage}/{unit_key} checkpoint"))
    }
}

/// Capture this module's warnings on this thread.
fn capture() -> (CapturedLogs, tracing::subscriber::DefaultGuard) {
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::WARN)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (logs, guard)
}

/// Log output captured from a test subscriber.
#[derive(Clone, Default)]
struct CapturedLogs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl CapturedLogs {
    /// This module's captured records, each parsed from a JSON log line.
    fn records(&self) -> Vec<serde_json::Value> {
        String::from_utf8_lossy(&self.0.lock().expect("log buffer"))
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON log line"))
            .filter(|record| record["target"] == "buzz_deletion::search_resweep")
            .collect()
    }
}

impl std::io::Write for CapturedLogs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Bulk writes that land after verification passed, in any index the purge
/// covers, are removed by the drain's re-sweep once the request has been
/// finished long enough, counted on its checkpoint, and reported. Mutation oracles: drop the re-sweep's
/// purge, or purge only the configured index → a planted document survives; drop the warning → RED; purge without the community filter → the bystander is gone.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn resweep_removes_documents_written_after_verification() {
    let fixture = Fixture::postgres_purged("deletion-search-resweep", 2).await;
    fixture.finish().await;
    assert_eq!(
        fixture
            .checkpoint("postgres_purged", "search_index_purge")
            .await
            .status,
        "completed",
        "a finished search purge does not show as running"
    );

    // Timed-out indexer bulk requests land after verification: one in the
    // configured index, one in a generation recorded by a later rebuild.
    fixture
        .write(fixture.target, &[document("late resweep target")])
        .await;
    assert_eq!(fixture.count(fixture.target).await, 1);
    let generation = buzz_db::search_index::register_first(
        fixture.db.pool(),
        fixture.index.generation_names(1),
        buzz_search::opensearch::MAPPING_VERSION as i32,
        false,
    )
    .await
    .expect("record an index generation");
    let rebuilt = fixture.index.at(&generation);
    rebuilt
        .ensure()
        .await
        .expect("create the generation's index");
    let version = fixture
        .services
        .store
        .next_search_index_version()
        .await
        .expect("version");
    assert!(rebuilt
        .write(
            fixture.target,
            &[document("late rebuilt target")],
            &[],
            version
        )
        .await
        .expect("write to the generation")
        .failed
        .is_empty());
    rebuilt.refresh().await.expect("refresh the generation");

    assert!(
        fixture.claim_resweep().await.is_none(),
        "a write can still land right after the request finished"
    );
    fixture.age(16).await;

    let (logs, _logs) = capture();
    let resweep = fixture.claim_resweep().await.expect("re-sweep is due");
    let output = resweep_search_index(
        &fixture.services,
        LoopMode::Drain,
        resweep,
        &CancellationToken::new(),
    )
    .await
    .expect("re-sweep");
    assert_eq!(output.error, None);
    assert_eq!(output.deleted_search_documents, 2);

    assert_eq!(fixture.count(fixture.target).await, 0);
    assert_eq!(
        rebuilt
            .count_community_documents(fixture.target)
            .await
            .expect("count the generation"),
        0
    );
    assert_eq!(fixture.count(fixture.bystander).await, 1);

    let request = fixture
        .services
        .store
        .get(fixture.token.request_id)
        .await
        .expect("reload request");
    assert_eq!(request.stage, DeletionStage::RetentionPending);
    assert_eq!(request.lease_owner, None);
    let checkpoint = fixture
        .checkpoint("retention_pending", SEARCH_INDEX_RESWEEP_UNIT)
        .await;
    assert_eq!(checkpoint.status, "completed");
    assert_eq!(
        checkpoint.detail,
        serde_json::json!({"search_index": true, "deleted_search_documents": 2})
    );

    let warnings = logs.records();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["level"], "WARN");
    assert_eq!(warnings[0]["fields"]["deleted"], 2);

    assert!(
        fixture.claim_resweep().await.is_none(),
        "a finished re-sweep runs once"
    );
    rebuilt
        .delete()
        .await
        .expect("delete the generation's index");
    fixture.index.delete().await.expect("delete test index");
}

/// A re-sweep attempt that deletes documents and then fails, for example on
/// the index refresh, leaves nothing for the retry to find. The retry still
/// reports and warns about what the failed attempt deleted, and the failure neither blocks
/// the finished request nor records an error on it. Mutation oracle: report
/// only the finishing attempt's purge → it reports 0 → RED.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn resweep_retry_reports_documents_a_failed_attempt_deleted() {
    let fixture = Fixture::postgres_purged("deletion-search-resweep-retry", 1).await;
    fixture.finish().await;
    fixture.age(16).await;
    fixture
        .write(
            fixture.target,
            &[document("late target"), document("late target")],
        )
        .await;
    let store = &fixture.services.store;

    let first = fixture.claim_resweep().await.expect("re-sweep is due");
    let deleted = purge_search_index(
        &fixture.services,
        &fixture.index,
        &first.lease,
        DeletionStage::RetentionPending,
        &CancellationToken::new(),
    )
    .await
    .expect("first attempt purges");
    assert_eq!(deleted, 2);
    store
        .record_search_index_resweep_failure(&first.lease, "refresh timed out", Duration::ZERO)
        .await
        .expect("record failure");
    let request = store
        .get(fixture.token.request_id)
        .await
        .expect("reload request");
    assert_eq!(request.blocked_reason, None);
    assert_eq!(request.last_error, None);
    let failed = fixture
        .checkpoint("retention_pending", SEARCH_INDEX_RESWEEP_UNIT)
        .await;
    assert_eq!(failed.status, "failed");

    let (logs, _logs) = capture();
    let retry = fixture
        .claim_resweep()
        .await
        .expect("failed re-sweep is retried");
    let output = resweep_search_index(
        &fixture.services,
        LoopMode::Drain,
        retry,
        &CancellationToken::new(),
    )
    .await
    .expect("re-sweep");
    assert_eq!(output.error, None);
    assert_eq!(output.deleted_search_documents, 2);
    assert_eq!(
        fixture
            .checkpoint("retention_pending", SEARCH_INDEX_RESWEEP_UNIT)
            .await
            .detail,
        serde_json::json!({"search_index": true, "deleted_search_documents": 2})
    );
    let warnings = logs.records();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["fields"]["deleted"], 2);
    fixture.index.delete().await.expect("delete test index");
}

/// A bulk delete that removes some documents and fails on others made
/// progress, so its failure does not count toward the eight-attempt block.
/// Mutation oracle: record progress only for a fully applied batch → the
/// eighth attempt blocks → RED.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn search_purge_progress_keeps_the_retry_streak_from_blocking() {
    let fixture = Fixture::postgres_purged("deletion-search-progress", 3).await;
    let store = &fixture.services.store;
    let token = &fixture.token;
    // Seven earlier attempts at this stage failed without progress.
    sqlx::query(
        "UPDATE community_deletion_requests \
         SET retry_count = 7, retry_stage = 'postgres_purged' WHERE id = $1",
    )
    .bind(token.request_id)
    .execute(fixture.db.pool())
    .await
    .expect("seed retry streak");
    // Newer than any purge version, so its delete in the same bulk request
    // conflicts while the other three apply.
    fixture
        .write_at(
            fixture.target,
            &[document("conflicting target")],
            i64::MAX / 2,
        )
        .await;

    let error = purge_search_index(
        &fixture.services,
        &fixture.index,
        token,
        DeletionStage::PostgresPurged,
        &CancellationToken::new(),
    )
    .await
    .expect_err("the conflicting delete fails the batch");
    // The failed purge returns before its refresh.
    fixture.index.refresh().await.expect("refresh");
    assert_eq!(fixture.count(fixture.target).await, 1);
    assert_eq!(
        fixture
            .checkpoint("postgres_purged", "search_index_purge")
            .await
            .detail["rows"],
        3
    );
    store
        .record_retry(
            token,
            DeletionStage::PostgresPurged,
            "stage",
            &format!("{error:#}"),
            RETRY_DELAY,
        )
        .await
        .expect("record retry");

    let request = store.get(token.request_id).await.expect("reload request");
    assert_eq!(request.blocked_reason, None);
    assert_eq!(request.retry_count, 0);
    assert_eq!(fixture.count(fixture.bystander).await, 1);
    fixture.index.delete().await.expect("delete test index");
}

/// A re-sweep that keeps failing does not hold back the requests behind it:
/// the drain tries each due request once, re-sweeps the newer one, and still
/// exits non-zero. Mutation oracle: stop the drain at the first failed
/// re-sweep → the newer request is never re-swept → RED.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn drain_resweeps_past_a_failing_request() {
    let older = Fixture::postgres_purged("deletion-resweep-older", 1).await;
    let newer = Fixture::postgres_purged_in("deletion-resweep-newer", 1, older.index.clone()).await;
    older.finish().await;
    newer.finish().await;
    older.age(20).await;
    newer.age(16).await;
    // Newer than any purge version, so every re-sweep of the older request
    // fails on it.
    older
        .write_at(older.target, &[document("stuck late target")], i64::MAX / 2)
        .await;
    newer.write(newer.target, &[document("late target")]).await;

    let exit = run_loop(
        older.services.clone(),
        LoopMode::Drain,
        None,
        "resweep-drain".to_string(),
    )
    .await
    .expect("drain");
    assert_eq!(exit, 1, "a failed re-sweep still fails the drain");

    assert_eq!(newer.count(newer.target).await, 0);
    let swept = newer
        .checkpoint("retention_pending", SEARCH_INDEX_RESWEEP_UNIT)
        .await;
    assert_eq!(swept.status, "completed");
    let stuck = older
        .checkpoint("retention_pending", SEARCH_INDEX_RESWEEP_UNIT)
        .await;
    assert_eq!(stuck.status, "failed");
    older.index.delete().await.expect("delete test index");
}
